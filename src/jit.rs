//! Copy-and-patch baseline JIT (see `docs/future-work.md`, milestones 1–3).
//!
//! Each reachable bytecode instruction becomes a copy of a stencil
//! (`stencils/stencils.rs`) with its holes patched. Stencils are chosen per
//! instruction from inferred types and register homes:
//!
//! 1. [`infer`]: forward dataflow from the entry instruction over the
//!    lattice `I32 < F64 < Any`, for `acc` and each register, seeded with the
//!    exact types of the live values at entry.
//! 2. [`assign_homes`] (milestone 3): each VM register lives, for the whole
//!    region, in an FP slot as an unboxed double (if it's only ever int32 or
//!    double, and at least once double; it's then *pinned* as double and
//!    inference runs again), in a GPR slot as an unboxed int32 (if it's only
//!    ever int32), in a GPR slot boxed, or in memory. Registers not live at
//!    entry start as `Bot`, and may be pinned only if definitely assigned
//!    before any spill ([`pinnable`]). Slots go
//!    to the most used registers: [`GPR_SLOTS`] is 6 on x86-64 and 12 on
//!    arm64, [`FP_SLOTS`] 7 on both.
//! 3. [`select`] and [`stencil_for`]: a specialized stencil without type
//!    checks when operand types are known (`add_ii_g0`, `add_ff_f1`,
//!    `jlt_smi_i`, …), the generic one otherwise, for the operand's home.
//!    int32 arithmetic side-exits on overflow (see [`JitFunction`]). A double
//!    accumulator lives unboxed in `facc`.
//! 4. Where a join widens a type, the edge gets conversions: int32 → double,
//!    or `facc` → boxed `acc`. They go inline on fall-through edges and in a
//!    cold stub on jumps.
//! 5. [`Fusion`]: common sequences on slot registers (`ldar r; add_smi k;
//!    star r`, the loop tail `ldar i; inc; star i; jlt_smi n`, …) become a
//!    single fused stencil that bypasses `acc`, guided by accumulator
//!    liveness ([`acc_live_out`]).
//!
//! Layout of the generated code:
//!
//! ```text
//! [ hot: entry (load cached registers, convert); per instruction:        ]
//! [      fall-through conversions, then (at its label) e.g. spills       ]
//! [      before `return`, then the instruction's stencil                 ]
//! [ cold: edge stubs, exit stubs (spill, then exit), `__slow` helpers    ]
//! [ runtime-call wrappers: one per `cloison_rt_*` referenced, saving the     ]
//! [      slot registers this region uses (for `cloison_rt_enter`, the call   ]
//! [      into compiled code itself, inline)                              ]
//! ```
//!
//! Code larger than its short branches reach (arm64's `b.cond`, ±1 MiB)
//! gets islands of veneers between its pieces ([`Islands`]).
//!
//! Most stencils come from family templates: `build.rs` stores one template
//! per family of slot variants (on x86-64, per REX class) plus the
//! positions of its register fields, and [`Instance::copy_to`] writes the
//! slot registers in while copying (see `compact_arm64` and `compact_x86`
//! in `build.rs`).
//!
//! A stencil whose last instruction jumps to `cloison_continue` falls through
//! into the next piece with that jump trimmed. Calls to runtime functions
//! go to wrappers in JIT memory ([`arch::runtime_wrapper`]), so `rel32` /
//! `CALL26` relocations only ever reach inside JIT memory. The wrappers save
//! only the slot registers the region uses, instead of every stencil
//! saving all of them around a C call. Operand holes are absolute
//! relocations (x86-64: immediates and displacements, some folded into the
//! instruction through inline asm; arm64: `movz`/`movk`), so JIT memory can
//! be anywhere.

use crate::bytecode::Op;
use crate::interp::{self, Frame, Run};
use crate::layout::InstanceOfEntry;
use crate::object::{Atom, Class, FieldType, Obj, Object, Shape, page_size};
use crate::raw::{Live, ObjectPtr};
use crate::value::{NumberTag, Value};

/// At a full collection, free the versions call sites were bound to before
/// (`Caches::retired`, see `CallSite::bind`) that nothing runs or names any
/// more: kept for good, with their code and the cells they embed, as one
/// might be running when its call site is bound to another (sass retired
/// 2,483 of 2,701 versions, the TypeScript app 3,873 of 5,690). One is
/// running while a word of the stacks `words` gives points into its code (a
/// return address, a frame's exit code) or at it (a direct call's exit
/// finishing it); it is named while another `Rc` holds it (a call site, its
/// function's versions) or a call site of its snapshot calls it as its own
/// (`CallSite::self_code`).
pub(crate) fn free_retired(vm: &mut crate::vm::Vm, words: &[usize]) {
    let retired = &mut vm.jit_caches.retired;
    if retired.is_empty() {
        return;
    }
    // (Each retired version's ranges, by start, to look the words up in.)
    let mut ranges: Vec<(usize, usize, usize)> = Vec::with_capacity(2 * retired.len());
    for (k, c) in retired.iter().enumerate() {
        ranges.push((c.mem.ptr as usize, c.mem.ptr as usize + c.len.max(1), k));
        let at = Rc::as_ptr(c) as usize;
        ranges.push((at, at + std::mem::size_of::<JitCode>(), k));
    }
    ranges.sort_unstable();
    let mut used = vec![false; retired.len()];
    for &w in words {
        let i = ranges.partition_point(|r| r.0 <= w);
        if i > 0 && w < ranges[i - 1].1 {
            used[ranges[i - 1].2] = true;
        }
    }
    let mut k = 0;
    retired.retain(|c| {
        let keep = used[k]
            || Rc::strong_count(c) > 1
            || c.snap.as_ref().is_some_and(|s| {
                s.sites.iter().any(|site| std::ptr::eq(unsafe { (*site.get()).self_code }, Rc::as_ptr(c)))
            });
        k += 1;
        keep
    });
}

thread_local! {
    /// The snapshots and versions made and not dropped (see
    /// [`mark_referenced_codes`]): a version may be held by a frame running
    /// it alone, its function's versions changed since. (Their addresses,
    /// each taken out as it drops: a `Weak` would keep a dropped one's
    /// memory, which moved what `malloc` gave the shapes after, and how
    /// the caches hashing their addresses collided: RayTrace +0.85%.)
    static ALIVE: std::cell::RefCell<(HashSet<*const Snapshot>, HashSet<*const JitCode>)> =
        Default::default();
    /// Lowerings under way (see [`compiling`]).
    static LOWERING: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// The innermost compiled run's mark (see [`RunMark`]), 0 if none.
    static RUN_MARK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// A mark on the native stack above where Rust enters compiled code
/// (`JitCode::enter`, `rt_construct`'s `cloison_rt_enter`): the compiled
/// run, and whatever it calls, is below it. Linked to the run's outer
/// one, if any; set while the run lasts, unwinding included.
///
/// The collector marks what native stack words below the outermost mark
/// point to (compiled code keeps cells there, in its stack, its
/// wrappers' saves and the callee-saved registers Rust frames under it
/// saved), and above it only pins it under `CLOISON_GC_NO_NATIVE_ROOTS`:
/// the Rust frames there, older than any compiled code on the stack,
/// hold cells across safepoints only as roots of their own (`Vm::rooted`).
#[repr(C)]
struct RunMark {
    prev: usize,
}

impl RunMark {
    /// Run `f` (entering compiled code) under a mark.
    #[inline(always)]
    fn run<T>(f: impl FnOnce() -> T) -> T {
        let mark = RunMark { prev: RUN_MARK.with(|m| m.get()) };
        RUN_MARK.with(|m| m.set(&raw const mark as usize));
        let r = f();
        drop(mark);
        r
    }
}

impl Drop for RunMark {
    #[inline(always)]
    fn drop(&mut self) {
        let prev = self.prev;
        RUN_MARK.with(|m| m.set(prev));
    }
}

/// The address of the outermost compiled run's mark between `sp` and
/// `base` (the native stack's live part), or 0 if no compiled code is
/// running there (see [`RunMark`]).
pub(crate) fn outermost_run(sp: usize, base: usize) -> usize {
    let mut at = RUN_MARK.with(|m| m.get());
    let mut out = 0;
    while at != 0 && at < base {
        if at >= sp {
            out = at;
        }
        at = unsafe { (*(at as *const RunMark)).prev };
    }
    out
}

impl Snapshot {
    /// A function's before its first lowering.
    fn empty() -> Snapshot {
        Snapshot {
            insns: Rc::from([]),
            exit_at: Box::default(),
            mats: HashMap::default(),
            frames: Vec::new(),
            frame_regs: Vec::new(),
            aliases: Vec::new(),
            restores: Vec::new(),
            split: Vec::new(),
            exit_live: RegSets::default(),
            sites: Vec::new(),
            caches: Vec::new(),
            kept: Default::default(),
        }
    }

    /// Its call sites unbound from their versions (see
    /// `JitFunction::unbind_targets`).
    fn drop_targets(&self) {
        for site in &self.sites {
            unsafe { (*site.get()).drop_targets() };
        }
    }
}

impl JitCode {
    /// Its snapshot's call sites and its own unbound from their versions.
    fn drop_targets(&self) {
        if let Some(s) = &self.snap {
            s.drop_targets();
        }
        for site in &self.forks {
            unsafe { (*site.get()).drop_targets() };
        }
    }
}

/// The 4-byte index operand (an inline-cache slot, a constant, a nested
/// function) of the bytecode at `at`.
fn index_at(code: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(code[at..at + 4].try_into().unwrap())
}

fn note_snapshot(s: &Rc<Snapshot>) {
    ALIVE.with(|a| a.borrow_mut().0.insert(Rc::as_ptr(s)));
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        let _ = ALIVE.try_with(|a| a.borrow_mut().0.remove(&(self as *const Snapshot)));
    }
}

impl Drop for JitCode {
    fn drop(&mut self) {
        let _ = ALIVE.try_with(|a| a.borrow_mut().1.remove(&(self as *const JitCode)));
    }
}

/// At a full marking: mark (`mark`, which says whether the code wasn't
/// yet) each code that compiled code alive refers to, which it may run or
/// read (inlined, a frame its exits make; called directly, bound to a call
/// site; a call site's caller and the function its inline cache names):
/// the codes it took, found live with it (#35: they were kept for good).
/// Compiled code counts while its function (its frame 0) is `live`, or a
/// frame runs it: a word of the stacks `words` points into its code or at
/// it (as for `free_retired`; its function's versions may have changed
/// since). Whether a code was marked: the caller repeats until none is.
pub(crate) fn mark_referenced_codes(
    words: &mut dyn FnMut() -> Vec<usize>,
    live: &dyn Fn(*const crate::vm::Code) -> bool,
    mark: &mut dyn FnMut(*const crate::vm::Code) -> bool,
) -> bool {
    ALIVE.with(|a| {
        let (snaps, codes) = &*a.borrow();
        let counts = |s: &Snapshot| s.frames.first().is_some_and(|f| live(f.code));
        let mut more = false;
        for s in snaps.iter().map(|&s| unsafe { &*s }) {
            if counts(s) {
                more |= mark_codes_of(&s.frames, &s.sites, mark);
            }
        }
        // The versions of functions not live: counted if a frame runs one.
        let mut others: Vec<&JitCode> = Vec::new();
        for c in codes.iter().map(|&c| unsafe { &*c }) {
            let Some(s) = &c.snap else { continue };
            if counts(s) {
                more |= mark_codes_of(&s.frames, &s.sites, mark);
                more |= mark_codes_of(&[], &c.forks, mark);
            } else {
                others.push(c);
            }
        }
        if others.is_empty() {
            return more;
        }
        // (Each one's ranges, by start, to look the words up in.)
        let mut ranges: Vec<(usize, usize, usize)> = Vec::with_capacity(2 * others.len());
        for (k, &c) in others.iter().enumerate() {
            ranges.push((c.mem.ptr as usize, c.mem.ptr as usize + c.len.max(1), k));
            let at = c as *const JitCode as usize;
            ranges.push((at, at + std::mem::size_of::<JitCode>(), k));
        }
        ranges.sort_unstable();
        let mut running = vec![false; others.len()];
        for w in words() {
            let i = ranges.partition_point(|r| r.0 <= w);
            if i > 0 && w < ranges[i - 1].1 {
                running[ranges[i - 1].2] = true;
            }
        }
        for (c, run) in others.iter().zip(running) {
            if run {
                let s = c.snap.as_ref().unwrap();
                more |= mark_codes_of(&s.frames, &s.sites, mark);
                more |= mark_codes_of(&[], &c.forks, mark);
            }
        }
        more
    })
}

/// What a function's compiled code keeps (see [`kept_by_function`]).
pub(crate) struct KeptBy {
    pub(crate) code: *const crate::vm::Code,
    /// The addresses its lowerings and versions alive refer to (see
    /// `gc::KeptCells`).
    pub(crate) addrs: Vec<usize>,
    /// Those of them its call sites' dispatch tables refer to (see
    /// [`Dispatch`]).
    pub(crate) dispatched: Vec<usize>,
    /// The codes they compiled: its own and those inlined, whose inline
    /// caches' cells they took (see `Vm::weak_kept`).
    pub(crate) codes: Vec<*const crate::vm::Code>,
    /// Its code can't be dropped now: its state is in use.
    pub(crate) held: bool,
    /// Its versions a frame runs, which stay if it is retired; and of
    /// `addrs` and `dispatched`, the addresses they and their lowerings
    /// refer to.
    pub(crate) running: Vec<*const JitCode>,
    pub(crate) running_addrs: Vec<usize>,
}

/// At a full marking, the cells compiled code alive keeps and the codes it
/// compiled, by the function compiled (its frame 0, one of `mine`: this
/// VM's codes not freed), for the marking to hold the cells weakly (see
/// `Vm::weak_kept`). A function is
/// held while a frame runs a version of it, a word of the stacks `words`
/// pointing into its code or at it (as for [`free_retired`]), or its
/// state is borrowed.
pub(crate) fn kept_by_function(words: &[usize], mine: &dyn Fn(*const crate::vm::Code) -> bool) -> Vec<KeptBy> {
    fn site_addrs(site: &CallSite, out: &mut Vec<usize>) {
        if let Some(d) = &site.dispatch {
            out.extend_from_slice(d.kept.addrs());
            for s in d.sites.values() {
                site_addrs(unsafe { &*s.get() }, out);
            }
        }
    }
    ALIVE.with(|a| {
        let (snaps, codes) = &*a.borrow();
        let mut by: Vec<KeptBy> = Vec::new();
        let mut index: HashMap<*const crate::vm::Code, usize> = HashMap::default();
        let mut of = |by: &mut Vec<KeptBy>, s: &Snapshot| -> Option<usize> {
            let code = s.frames.first()?.code;
            if !mine(code) {
                return None;
            }
            Some(*index.entry(code).or_insert_with(|| {
                let held = code.live().jit.try_borrow_mut().is_err();
                by.push(KeptBy {
                    code,
                    addrs: Vec::new(),
                    dispatched: Vec::new(),
                    codes: Vec::new(),
                    held,
                    running: Vec::new(),
                    running_addrs: Vec::new(),
                });
                by.len() - 1
            }))
        };
        for s in snaps.iter().map(|&s| unsafe { &*s }) {
            let Some(k) = of(&mut by, s) else { continue };
            by[k].addrs.extend_from_slice(s.kept.addrs());
            by[k].codes.extend(s.frames.iter().map(|f| f.code));
            for site in &s.sites {
                site_addrs(unsafe { &*site.get() }, &mut by[k].dispatched);
            }
        }
        // (Each version's ranges, by start, to look the words up in.)
        let mut ranges: Vec<(usize, usize, usize)> = Vec::with_capacity(2 * codes.len());
        for c in codes.iter().map(|&c| unsafe { &*c }) {
            let Some(k) = c.snap.as_ref().and_then(|s| of(&mut by, s)) else { continue };
            by[k].addrs.extend_from_slice(c.kept.addrs());
            for site in &c.forks {
                site_addrs(unsafe { &*site.get() }, &mut by[k].dispatched);
            }
            ranges.push((c.mem.ptr as usize, c.mem.ptr as usize + c.len.max(1), k));
            let at = c as *const JitCode as usize;
            ranges.push((at, at + std::mem::size_of::<JitCode>(), k));
        }
        ranges.sort_unstable();
        // (The versions a word of the stacks points into, or at.)
        let mut on: HashSet<usize> = HashSet::default();
        for &w in words {
            let i = ranges.partition_point(|r| r.0 <= w);
            if i > 0 && w < ranges[i - 1].1 {
                on.insert(ranges[i - 1].0);
            }
        }
        for c in codes.iter().map(|&c| unsafe { &*c }) {
            let at = c as *const JitCode as usize;
            if !on.contains(&(c.mem.ptr as usize)) && !on.contains(&at) {
                continue;
            }
            let Some(s) = c.snap.as_ref() else { continue };
            let Some(k) = of(&mut by, s) else { continue };
            let k = &mut by[k];
            k.running.push(c);
            k.running_addrs.extend_from_slice(c.kept.addrs());
            k.running_addrs.extend_from_slice(s.kept.addrs());
            for site in c.forks.iter().chain(&s.sites) {
                site_addrs(unsafe { &*site.get() }, &mut k.running_addrs);
            }
        }
        for k in by.iter_mut() {
            k.codes.sort_unstable();
            k.codes.dedup();
        }
        by
    })
}

/// Drop the compiled code of the functions `gone` (of one VM, none held:
/// see [`kept_by_function`]), which refers to cells nothing else reaches: their
/// versions and lowerings, those retired too, and every call site bound to
/// one unbound, to bind again at its next call (as `unbind_calls` leaves
/// it). What the functions learned stays (see `JitFunction::retire`).
pub(crate) fn retire_functions(
    vm: &mut crate::vm::Vm,
    gone: &HashSet<*const crate::vm::Code>,
    running: &HashSet<*const JitCode>,
) {
    let of = |c: &JitCode| c.snap.as_ref().is_some_and(|s| s.frames.first().is_some_and(|f| gone.contains(&f.code)));
    // (Dropped at the end: a version dropping leaves `ALIVE`, and the
    // sites of one dropped are still to visit.)
    let mut versions: Vec<Rc<JitCode>> = Vec::new();
    let mut snaps: Vec<Rc<Snapshot>> = Vec::new();
    fn unbind(site: &mut CallSite, of: &dyn Fn(&JitCode) -> bool, out: &mut Vec<Rc<JitCode>>) {
        if site.target.as_ref().is_some_and(|t| of(t)) {
            out.extend(site.target.take());
            if site.entry != 0 {
                site.entry = 0;
                site.pending = site.claim.is_some();
                site.rebind = true;
            }
        }
        if let Some(d) = &mut site.dispatch {
            for s in d.sites.values_mut() {
                unbind(s.get_mut(), of, out);
            }
        }
    }
    let (alive_snaps, alive_codes): (Vec<_>, Vec<_>) = ALIVE.with(|a| {
        let a = a.borrow();
        (a.0.iter().copied().collect(), a.1.iter().copied().collect())
    });
    for s in alive_snaps {
        for site in unsafe { &(*s).sites } {
            unbind(unsafe { &mut *site.get() }, &of, &mut versions);
        }
    }
    for c in alive_codes {
        for site in unsafe { &(*c).forks } {
            unbind(unsafe { &mut *site.get() }, &of, &mut versions);
        }
    }
    let retired = std::mem::take(&mut vm.jit_caches.retired);
    let (theirs, others): (Vec<_>, Vec<_>) = retired.into_iter().partition(|c| of(c));
    vm.jit_caches.retired = others;
    versions.extend(theirs);
    for &code in gone {
        if let Ok(mut j) = code.live().jit.try_borrow_mut()
            && let Some(j) = j.as_mut()
        {
            j.retire(&mut versions, &mut snaps);
        }
    }
    // Those a frame runs stay until it has left them (`free_retired`), each
    // held once.
    let mut kept: HashSet<*const JitCode> = HashSet::default();
    for v in versions {
        if running.contains(&Rc::as_ptr(&v)) && kept.insert(Rc::as_ptr(&v)) {
            vm.jit_caches.retired.push(v);
        }
    }
    drop(snaps);
}

/// After this many full collections in which a function's compiled code
/// wasn't used, the direct calls into it are unbound; after this many more,
/// it is retired (see [`age_functions`]).
const IDLE_UNBIND: u8 = 2;
const IDLE_RETIRE: u8 = 2;
/// (The first doubles, up to this, each time the function turns out to be
/// in use after its calls were unbound: Splay, a full collection every few
/// milliseconds, lost 2% to its calls binding again.)
const IDLE_UNBIND_MAX: u8 = 16;

/// Code aging, at a full collection: the functions of `kept` (see
/// [`kept_by_function`]) to retire, their compiled code not used for
/// `IDLE_UNBIND + IDLE_RETIRE` full collections (or more: see
/// `IDLE_UNBIND_MAX`). A function is used when
/// a frame runs it at a collection, when the runtime enters it
/// (`vm_prepare`) or binds a call site to it (`direct_version`). Direct
/// calls enter it unseen: once it looks idle for `IDLE_UNBIND`
/// collections, the sites bound to it are unbound (as `unbind_calls`
/// leaves them), and one that still calls it binds again through the
/// runtime, which counts as a use. Code that ran once and doesn't any more
/// (a program's setup, a phase gone by) is dropped so, with its lowering
/// and what they keep.
pub(crate) fn age_functions(vm: &mut crate::vm::Vm, kept: &[KeptBy]) -> HashSet<*const crate::vm::Code> {
    let (unbind_at, retire_at) = age_limits();
    let mut gone = HashSet::default();
    let mut unbind: HashSet<*const crate::vm::Code> = HashSet::default();
    if unbind_at == 0 {
        return gone;
    }
    for k in kept {
        let Ok(mut j) = k.code.live().jit.try_borrow_mut() else { continue };
        let Some(f) = j.as_mut() else { continue };
        let patience = f.patience.max(unbind_at);
        if f.used.replace(false) || !k.running.is_empty() {
            // (Used since its calls were unbound: likely called directly
            // all along, and asked less often.)
            if f.idle >= patience {
                f.patience = patience.saturating_mul(2).min(IDLE_UNBIND_MAX.max(unbind_at));
            }
            f.idle = 0;
            continue;
        }
        f.idle = f.idle.saturating_add(1);
        if f.idle == patience {
            unbind.insert(k.code);
        } else if f.idle >= patience.saturating_add(retire_at) {
            gone.insert(k.code);
        }
    }
    if unbind.is_empty() {
        return gone;
    }
    // (The versions unbound stay their functions'; one a site held alone
    // goes with the others retired, once no frame runs it.)
    let mut versions: Vec<Rc<JitCode>> = Vec::new();
    fn unbind_site(site: &mut CallSite, of: &HashSet<*const crate::vm::Code>, out: &mut Vec<Rc<JitCode>>) {
        if of.contains(&site.callee) && !site.self_call && site.target.is_some() {
            out.extend(site.target.take());
            if site.entry != 0 {
                site.entry = 0;
                site.pending = site.claim.is_some();
                site.rebind = true;
            }
        }
        if let Some(d) = &mut site.dispatch {
            for s in d.sites.values_mut() {
                unbind_site(s.get_mut(), of, out);
            }
        }
    }
    let (alive_snaps, alive_codes): (Vec<_>, Vec<_>) = ALIVE.with(|a| {
        let a = a.borrow();
        (a.0.iter().copied().collect(), a.1.iter().copied().collect())
    });
    for s in alive_snaps {
        for site in unsafe { &(*s).sites } {
            unbind_site(unsafe { &mut *site.get() }, &unbind, &mut versions);
        }
    }
    for c in alive_codes {
        for site in unsafe { &(*c).forks } {
            unbind_site(unsafe { &mut *site.get() }, &unbind, &mut versions);
        }
    }
    for v in versions {
        if Rc::strong_count(&v) == 1 {
            vm.jit_caches.retired.push(v);
        }
    }
    gone
}

fn age_limits() -> (u8, u8) {
    static L: std::sync::OnceLock<(u8, u8)> = std::sync::OnceLock::new();
    *L.get_or_init(|| {
        let v = |n: &str, d: u8| std::env::var(n).ok().and_then(|v| v.parse().ok()).unwrap_or(d);
        (v("CLOISON_JIT_IDLE_UNBIND", IDLE_UNBIND), v("CLOISON_JIT_IDLE_RETIRE", IDLE_RETIRE))
    })
}

/// [`mark_referenced_codes`] for the frames and call sites of a snapshot
/// or a version.
fn mark_codes_of(
    frames: &[InlineFrame],
    sites: &[Box<std::cell::UnsafeCell<CallSite>>],
    mark: &mut dyn FnMut(*const crate::vm::Code) -> bool,
) -> bool {
    let mut more = false;
    for fr in frames {
        more |= mark(fr.code);
    }
    for site in sites {
        unsafe { (*site.get()).each_code(&mut |c| more |= mark(c)) };
    }
    more
}

/// The snapshots and versions alive on this thread (for tests: a VM's
/// dropped leave none, see `Vm::drop`).
pub fn alive() -> (usize, usize) {
    ALIVE.with(|a| {
        let (s, c) = &*a.borrow();
        (s.len(), c.len())
    })
}

/// A lowering is under way: the codes it took (inlined, bound) are in no
/// snapshot yet, which a collection then must not free.
pub(crate) fn compiling() -> bool {
    LOWERING.with(|l| l.get() > 0)
}

/// An `instanceof` site's cache (`Prop::InstanceOf`): two entries, the
/// latest first, then two of functions' (see `layout::InstanceOfEntry`).
type InstanceOfCache = [std::cell::Cell<InstanceOfEntry>; 4];
use std::hash::{BuildHasherDefault, Hash, Hasher};
use std::rc::Rc;

/// The JIT's maps and sets, keyed by small integers and pointers, use
/// FxHash (as rustc does): `std`'s SipHash dominated entering compiled code
/// at a function call.
pub(crate) type HashMap<K, V> = std::collections::HashMap<K, V, BuildHasherDefault<FxHasher>>;
pub(crate) type HashSet<K> = std::collections::HashSet<K, BuildHasherDefault<FxHasher>>;

#[derive(Default, Clone, Copy)]
pub(crate) struct FxHasher(u64);

impl FxHasher {
    #[inline]
    fn add(&mut self, x: u64) {
        self.0 = (self.0.rotate_left(5) ^ x).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
}

impl Hasher for FxHasher {
    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut b = [0u8; 8];
            b[..chunk.len()].copy_from_slice(chunk);
            self.add(u64::from_le_bytes(b));
        }
    }
    fn write_u8(&mut self, x: u8) {
        self.add(x as u64);
    }
    fn write_u16(&mut self, x: u16) {
        self.add(x as u64);
    }
    fn write_u32(&mut self, x: u32) {
        self.add(x as u64);
    }
    fn write_u64(&mut self, x: u64) {
        self.add(x);
    }
    fn write_usize(&mut self, x: usize) {
        self.add(x as u64);
    }
    // (Rotated, as rustc-hash 2 does: the multiply leaves entropy in the
    // high bits, and hashbrown picks a bucket by the low ones. Without
    // it, names differing in a last few characters, as symbols' atoms,
    // `\u{FDD0}` and a count, fell in a few buckets: a million symbols took
    // 1.5 s, in `Vm::intern`.)
    fn finish(&self) -> u64 {
        self.0.rotate_left(26)
    }
}

/// The largest slot offset the property stencils take: on arm64 the
/// access's `imm12`, scaled by 8 (`ldst_imm!` in `stencils/stencils.rs`).
const MAX_SLOT_OFF: i32 = if cfg!(target_arch = "aarch64") { 0x7FF8 } else { 0xFFFF };

/// What a stencil relocation refers to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Sym {
    HoleImm,
    /// A 64-bit immediate (`mod_smi_i`'s magic multiplier, a shape).
    HoleImm64,
    /// A second one (an address, a transition's new shape).
    HoleImm64b,
    HoleReg,
    Continue,
    JumpTarget,
    Exit,
    /// The stencil's own `__slow` helper.
    Slow,
    /// A runtime function, `cloison_rt_*`: an index into `RT_NAMES`.
    Rt(u8),
}

/// A relocation in a stencil, from `build.rs`: offset of the patched field,
/// ELF relocation type, symbol, addend.
pub(crate) struct R(u16, u16, Sym, i32);

pub(crate) struct Stencil {
    /// The stencil's name, or for a family template its key, with
    /// `{}` for each slot number (`addr_ii_u{}_u{}`).
    name: &'static str,
    code: &'static [u8],
    relocs: &'static [R],
    /// For a family template, its register fields.
    template: Option<&'static Template>,
}

/// What makes a stencil a family template (see `compact_arm64` and
/// `compact_x86` in `build.rs`).
pub(crate) struct Template {
    /// (instruction or byte offset, bit position, parameter): the JIT
    /// writes the parameter's register into the field, 5 bits on arm64, the
    /// low 3 on x86-64 (`arch::patch_reg`).
    fields: &'static [(u16, u8, u8)],
}

include!(concat!(env!("OUT_DIR"), "/stencils.rs"));

/// FNV-1a, 64-bit: `fnv1a` in `build.rs`, which hashes `BY_NAME`'s keys.
fn name_hash(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3))
}

/// The `NAMES` index of the stencil named `name`, in `BY_NAME` (a hash
/// table `build.rs` emits, so there is none to build at startup).
fn named(name: &str) -> Option<usize> {
    let mask = BY_NAME.len() - 1;
    let mut h = name_hash(name.as_bytes()) as usize & mask;
    loop {
        let i = BY_NAME[h] as usize;
        if i == 0 {
            return None;
        }
        if NAMES[i - 1].0 == name {
            return Some(i - 1);
        }
        h = (h + 1) & mask;
    }
}

/// A stencil to copy, with the registers to patch into a family template's
/// fields.
#[derive(Clone, Copy)]
struct Instance {
    /// The stencil's index in `STENCILS` (small: pieces hold instances).
    at: u16,
    regs: [u8; 2],
}

impl Instance {
    fn stencil(self) -> &'static Stencil {
        &STENCILS[self.at as usize]
    }

    /// The stencil named `name`: a concrete stencil, or an instance of the
    /// family template it belongs to.
    fn find(name: &str) -> Option<Instance> {
        named(name).map(|k| Instance::at(k).0)
    }

    /// `NAMES[k]`'s instance, and its `__slow` helper's `NAMES` index + 1.
    fn at(k: usize) -> (Instance, usize) {
        let (_, at, regs, slow) = NAMES[k];
        (Instance { at, regs }, slow as usize)
    }

    fn get(name: &str) -> Instance {
        Instance::find(name).unwrap_or_else(|| panic!("no stencil `{name}`"))
    }

    /// Copy the stencil's first `len` bytes to `buf` and patch in the
    /// registers of a family template.
    fn copy_to(&self, buf: &mut [u8], len: usize) {
        buf[..len].copy_from_slice(&self.stencil().code[..len]);
        let Some(template) = self.stencil().template else {
            return;
        };
        for &(at, shift, p) in template.fields {
            arch::patch_reg(buf, at as usize, shift, self.regs[p as usize]);
        }
    }
}

fn has_stencil(name: &str) -> bool {
    Instance::find(name).is_some()
}

// ---- Runtime functions called from stencil slow paths (C ABI) ----
//
// A panic in one (the heap limit's, `Heap::fresh_blocks`) can't unwind
// out of it: not out of an `extern "C"` function, and as `extern
// "C-unwind"` it would have the stencils' frames to unwind through,
// copied code with no unwind tables registered (compiled with
// `-Cpanic=abort`, jumping from one to the next), where the unwinder
// finds none and gives up. Each catches it, keeps it and has the
// compiled code leave, for `vm_run` to resume the unwinding from Rust
// (see `unwinding`).

/// Stencils call it as `(acc, rhs)`. `Add r` computes `r + acc`, so the
/// operands go to the generic runtime in that order. `AddSmi` (`acc + imm`)
/// shares it, which is fine while `+` is only numeric; strings will need a
/// helper per order.
extern "C" fn cloison_rt_add(a: Value, b: Value, regs: *mut Value) -> u64 {
    unwinding(RT_REDO, || rt_add(a, b, regs))
}

fn rt_add(acc: Value, r: Value, regs: *mut Value) -> u64 {
    match (r.as_number(), acc.as_number()) {
        (Some(x), Some(y)) => Value::from_f64_arith(x + y).to_bits(),
        _ => {
            // (A string's concatenation allocates.)
            let vm = crate::interp::current_vm();
            if !vm.is_null() {
                unsafe { (*vm).safepoint(regs) };
            }
            converting(|| crate::interp::generic_add(r, acc).to_bits())
        }
    }
}

/// `f`, a runtime call compiled code makes, or `leave` if it panicked:
/// the copied stencils have no unwind tables, so a panic can't unwind
/// through compiled code (the process aborted, #324: the heap limit's, an
/// embedder's `catch_unwind` around `Vm::run` couldn't catch it). The
/// panic is kept ([`JIT_PANIC`]), and `leave` (the call's "leave"
/// result: `RT_REDO`, 0, `EMPTY`) has the code leave at once, to
/// `vm_run`, which resumes it ([`resume_panic`]). A call from a frame
/// under that code, made through the runtime (`cloison_rt_call`), catches
/// it again and leaves in turn. Until then the code runs only its way out
/// (exit stubs, the `EMPTY` a direct call's exit gives its caller); what
/// of the runtime that reaches does nothing once a panic is kept
/// ([`panic_pending`]): the panic may have left a collection unfinished,
/// or a native's state (`native_top`) unrestored. (Built with `panic =
/// "abort"`, as cloison's own release profile is, a panic never returns:
/// this is only a call then. An embedder's profile decides for its build.)
///
/// Every runtime call that can panic is made so, and its stencil tests
/// for `leave` before it uses the result (#358: where the code used it
/// at once, a test added after the call, off the fast paths; closing
/// upvalues and `construct_done` hand `EMPTY` to the test the call's
/// return already makes). One isn't: `cloison_rt_to_boolean`, which has
/// nothing to panic in (it reads a cell's header) and no way to leave.
/// A compiled regular expression's three calls (`regexp::rx_wide_rt` and
/// the like) are made so too: they give `rx::LEAVE` in a panic's place,
/// which their pieces leave the attempt on at once (as on a bail), and
/// the attempt's caller resumes the panic as the code returns, before it
/// reads the result.
#[inline(always)]
pub(crate) fn unwinding<R>(leave: R, f: impl FnOnce() -> R) -> R {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(r) => r,
        Err(p) => {
            keep_panic(p);
            leave
        }
    }
}

/// The runtime calls a test can make panic (`fail_at`): those that
/// don't reach the heap limit on their own in a script a test can write
/// (a type's name is allocated once, closing upvalues allocates nothing).
#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Failpoint {
    TypeOf,
    CreateArguments,
    ArgumentsOf,
    CreateClosureLocal,
    CloseUpvalues,
    StrictEq,
    ConstructDone,
    RxWide,
    RxFold,
    RxAstral,
}

#[cfg(test)]
thread_local! {
    /// The runtime call to panic in, at which of its calls from now (1:
    /// the next), and how many it had since `fail_at`.
    static FAIL_AT: std::cell::Cell<Option<(Failpoint, u32)>> = const { std::cell::Cell::new(None) };
    static FAIL_CALLS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// Whether the failpoint fired, and the calls of any (the runtime
    /// functions with one) since: what compiled code ran after the panic,
    /// which is to be nothing.
    static FAIL_FIRED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static CALLS_AFTER: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Have the thread's `nth` call of runtime function `point` by compiled
/// code panic ("failpoint <point>"), once; `None`: none.
#[cfg(test)]
pub(crate) fn fail_at(at: Option<(Failpoint, u32)>) {
    FAIL_AT.with(|f| f.set(at));
    FAIL_CALLS.with(|c| c.set(0));
    FAIL_FIRED.with(|f| f.set(false));
    CALLS_AFTER.with(|c| c.set(0));
}

/// Calls of runtime functions with a failpoint, any, made after the one
/// set last panicked (until the next `fail_at`).
#[cfg(test)]
pub(crate) fn calls_after_failpoint() -> u32 {
    CALLS_AFTER.with(|c| c.get())
}

/// How many calls the failpoint set last had (the one that panicked
/// included).
#[cfg(test)]
pub(crate) fn failpoint_calls() -> u32 {
    FAIL_CALLS.with(|c| c.get())
}

#[cfg(test)]
pub(crate) fn hit_failpoint(point: Failpoint) {
    if FAIL_FIRED.with(|f| f.get()) {
        CALLS_AFTER.with(|c| c.set(c.get() + 1));
        return;
    }
    let Some((p, nth)) = FAIL_AT.with(|f| f.get()) else { return };
    if p != point {
        return;
    }
    let calls = FAIL_CALLS.with(|c| c.replace(c.get() + 1)) + 1;
    if calls == nth {
        FAIL_AT.with(|f| f.set(None));
        FAIL_FIRED.with(|f| f.set(true));
        panic!("failpoint {point:?}");
    }
}

/// In a runtime call compiled code makes: where a test has it panic
/// (see [`fail_at`]); nothing in other builds.
macro_rules! failpoint {
    ($point:ident) => {
        #[cfg(test)]
        crate::jit::hit_failpoint(crate::jit::Failpoint::$point);
    };
}
pub(crate) use failpoint;

thread_local! {
    /// A panic in a runtime call compiled code made, kept till the code
    /// has left, as it can't unwind through it (see [`unwinding`]). The
    /// thread's: the code entered last on it leaves first.
    static JIT_PANIC: std::cell::Cell<Option<Box<dyn std::any::Any + Send>>> = const { std::cell::Cell::new(None) };
    /// Whether `JIT_PANIC` holds one: what entering code tests after (a
    /// flag, without a destructor, is cheaper to reach).
    static PANIC_KEPT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cold]
#[inline(never)]
fn keep_panic(p: Box<dyn std::any::Any + Send>) {
    // (The first one: a panic in what the code ran while leaving, a
    // nested call's, is a consequence.)
    JIT_PANIC.with(|k| {
        let first = k.take().unwrap_or(p);
        k.set(Some(first));
    });
    PANIC_KEPT.with(|f| f.set(true));
}

/// Whether a runtime call's panic waits for compiled code to leave.
#[inline(always)]
pub(crate) fn panic_pending() -> bool {
    cfg!(panic = "unwind") && PANIC_KEPT.with(|f| f.get())
}

/// After compiled code returned: the panic a runtime call it made kept, if
/// any, on its way now (see [`unwinding`]).
#[inline(always)]
pub(crate) fn resume_panic() {
    if panic_pending() {
        resume_kept();
    }
}

#[cold]
#[inline(never)]
fn resume_kept() -> ! {
    PANIC_KEPT.with(|f| f.set(false));
    let p = JIT_PANIC.with(|k| k.take()).expect("a panic kept");
    std::panic::resume_unwind(p)
}

/// What a runtime call compiled code makes for an operation returns for
/// the code to leave before it: a conversion needed a bytecode `valueOf`
/// or `toString` (see `interp::to_primitive_hint`), which the interpreter
/// then calls. No value, order or int32 is all ones.
pub(crate) const RT_REDO: u64 = u64::MAX;

/// `f`, a runtime call's conversions: [`RT_REDO`] if one needed a call
/// or threw (a `conv_thrown` left pending, which compiled code doesn't
/// check), what one threw dropped with it, thrown by the interpreter's
/// redo (see [`reading`]). (Called only where a value is a cell: numbers'
/// calls, the most, skip the VM's flag.)
fn converting(f: impl FnOnce() -> u64) -> u64 {
    let vm = crate::interp::current_vm();
    // (No VM: code compiled for bytecode run by itself, without objects.)
    if vm.is_null() {
        return f();
    }
    let vm = unsafe { &mut *vm };
    vm.conv_redo = false;
    // (Redone if a conversion asks: see `Vm::conv_replays`.)
    let outer = std::mem::replace(&mut vm.conv_replays, vm.native_top.is_null());
    let r = f();
    vm.conv_replays = outer;
    if std::mem::take(&mut vm.conv_redo) || vm.conv_failed() {
        vm.drop_conv_error();
        return RT_REDO;
    }
    r
}

extern "C" fn cloison_rt_inc(a: Value) -> u64 {
    unwinding(RT_REDO, || rt_inc(a))
}

fn rt_inc(a: Value) -> u64 {
    match a.as_number() {
        Some(x) => Value::from_f64_arith(x + 1.0).to_bits(),
        None => converting(|| crate::interp::generic_inc(a, 1).to_bits()),
    }
}

extern "C" fn cloison_rt_less_than(a: Value, b: Value) -> u64 {
    unwinding(RT_REDO, || rt_less_than(a, b))
}

fn rt_less_than(a: Value, b: Value) -> u64 {
    match (a.as_number(), b.as_number()) {
        (Some(x), Some(y)) => (x < y) as u64,
        _ => converting(|| crate::interp::generic_less_than(a, b) as u64),
    }
}

/// `for … in`'s keys of `v` (`for_in_keys`; `vm` is the VM's address); 0
/// for a proxy's, which its traps, bytecode functions, find: the
/// interpreter calls them.
extern "C" fn cloison_rt_for_in_keys(a: Value, b: Value, regs: *mut Value) -> u64 {
    unwinding(0, || rt_for_in_keys(a, b, regs))
}

fn rt_for_in_keys(vm: Value, v: Value, regs: *mut Value) -> u64 {
    unsafe {
        let vm = &mut *(vm.to_bits() as *mut crate::vm::Vm);
        if v.is_cell() && crate::proxy::chain_has_proxy(vm, Obj::from_ptr(crate::object::as_object(v))) {
            return 0;
        }
        vm.safepoint(regs);
        vm.for_in_key_array(v).to_bits()
    }
}

/// An `Intrinsic`, `IteratorOpen` or `IteratorNext` compiled code makes
/// through the runtime (`rt_intrinsic` in the stencils; see
/// [`Insn::rt_intrinsic`]), described by `desc` ([`rt_intrinsic_desc`]):
/// its result, or `EMPTY` on an error (left in `vm.error`), compiled code
/// then leaving after it, as after a call.
extern "C" fn cloison_rt_intrinsic(a: Value, b: Value, regs: *mut Value) -> u64 {
    unwinding(0, || rt_intrinsic(a, b, regs))
}

/// Whether intrinsic `k` (an [`Insn::ic`]) is `iterator_close` or
/// `iterator_close_quiet` (see [`iter_desc`]).
fn is_iterator_close(k: u32) -> bool {
    k == crate::intrinsics::ITERATOR_CLOSE as u32 || k == crate::intrinsics::ITERATOR_CLOSE_QUIET as u32
}

/// [`Insn::ic`] of an `IteratorOpen` compiled as a runtime call (an
/// intrinsic's is its id).
const RT_ITERATOR_OPEN: u32 = 256;
/// ... of an `IteratorNext`.
const RT_ITERATOR_NEXT: u32 = 257;

/// The descriptor `cloison_rt_intrinsic` takes: what to run (`kind`, an
/// intrinsic's id or [`RT_ITERATOR_OPEN`] or [`RT_ITERATOR_NEXT`]), its
/// first register and count, and where frames it runs may start, past
/// every register the compiled code keeps a value in across it (`top`,
/// from the compiled frame's registers, a frame header included, as a
/// call's `CallSite::frame`).
fn rt_intrinsic_desc(kind: u32, first: u8, n: u8, top: usize) -> u64 {
    assert!(kind < 1 << 16 && top < 1 << 16, "an intrinsic's descriptor's kind and top");
    kind as u64 | (n as u64) << 16 | (first as u64) << 24 | (top as u64) << 32
}

/// The descriptor of an `IteratorOpen` (`kind` 0) or an `iterator_close`
/// (1) or `iterator_close_quiet` (2) that compiled code makes itself when
/// it can (`iter_open`, `iter_close` in the stencils), else through
/// `cloison_rt_iter`: the VM's `IterGuard`'s address (bits 3 to 47, the
/// kind below), the state's first register, and `top` less the header,
/// less one, in a byte. `None` if `top` doesn't fit there (inlined frames
/// and their extra registers may take it past 256 registers): the
/// instruction is then `rt_intrinsic`'s, whose descriptor has room. (Cut
/// to a byte, `top` would put the frames the runtime runs inside the
/// compiled frame's live registers.)
fn iter_desc(guard: *const crate::layout::IterGuard, kind: u64, first: u8, top: usize) -> Option<u64> {
    let g = guard as u64;
    assert!(g & 7 == 0 && g < 1 << 48 && kind < 3, "an iterator descriptor's guard and kind");
    let regs = top.checked_sub(interp::HEADER + 1).filter(|&r| r < 256)?;
    Some(g | kind | (first as u64) << 48 | (regs as u64) << 56)
}

/// An [`iter_desc`]'s kind, first register and `top`.
fn iter_desc_parts(d: u64) -> (u64, u8, usize) {
    (d & 7, (d >> 48) as u8, (d >> 56) as usize + interp::HEADER + 1)
}

/// [`cloison_rt_intrinsic`] of an [`iter_desc`]'s instruction, which the
/// stencil didn't make itself.
extern "C" fn cloison_rt_iter(a: Value, b: Value, regs: *mut Value) -> u64 {
    let (kind, first, top) = iter_desc_parts(a.to_bits());
    let desc = match kind {
        0 => rt_intrinsic_desc(RT_ITERATOR_OPEN, first, 1, top),
        k => {
            let id = if k == 1 { crate::intrinsics::ITERATOR_CLOSE } else { crate::intrinsics::ITERATOR_CLOSE_QUIET };
            rt_intrinsic_desc(id as u32, first, 2, top)
        }
    };
    unwinding(0, || rt_intrinsic(Value::from_bits(desc), b, regs))
}

fn rt_intrinsic(desc: Value, _: Value, regs: *mut Value) -> u64 {
    let d = desc.to_bits();
    let (kind, n, first, top) =
        ((d & 0xFFFF) as u32, (d >> 16) as u8 as usize, (d >> 24) as u8 as usize, (d >> 32) as usize);
    unsafe {
        let vm = &mut *crate::interp::current_vm();
        vm.safepoint(regs);
        // (Frames it runs past the compiled code's registers, as a call
        // through the runtime's: see `interp::call_from_jit`.)
        let saved = vm.native_top;
        vm.native_top = regs.add(top - interp::HEADER);
        let replays = std::mem::replace(&mut vm.conv_replays, false);
        // (Its arguments where they are, in the frame's registers, read
        // after the safepoint: a collection moving cells updates them.)
        let slots = regs.add(first);
        let r = match kind {
            RT_ITERATOR_OPEN => crate::symbol::iterator_open(vm, slots).map(|()| Value::UNDEFINED),
            RT_ITERATOR_NEXT => crate::symbol::iterator_next(vm, slots),
            // An array pattern's elision: a builtin's state stepped in its
            // registers, as `IteratorNext` does (see `interp::op_intrinsic`).
            id if crate::intrinsics::steps_state(id as u8)
                && ((*slots).is_undefined() || crate::symbol::is_open_state(*slots)) =>
            {
                crate::symbol::iterator_next(vm, slots).map(|v| if v == Value::HOLE { v } else { Value::UNDEFINED })
            }
            id => {
                let f = crate::intrinsics::INTRINSICS[id as usize].1;
                let args = std::slice::from_raw_parts(slots, n);
                vm.run_native(|vm| f(vm, args))
            }
        };
        let r = if vm.conv_thrown { Err(vm.take_conv_error()) } else { r };
        vm.conv_replays = replays;
        vm.native_top = saved;
        match r {
            Ok(v) => v.to_bits(),
            Err(e) => {
                vm.error = Some(e);
                0
            }
        }
    }
}

/// A new object of shape `shape` (`create_object` and `create_array`,
/// when the heap's chunk is full).
extern "C" fn cloison_rt_create_object(a: Value, b: Value, regs: *mut Value) -> u64 {
    unwinding(0, || rt_create_object(a, b, regs))
}

fn rt_create_object(shape: Value, _: Value, regs: *mut Value) -> u64 {
    unsafe {
        let vm = crate::interp::current_vm();
        (*vm).safepoint(regs);
        let o = (*vm).heap.alloc_object(&*(shape.to_bits() as *const Shape));
        crate::object::object_value(o).to_bits()
    }
}

/// How `a` compares with `b`: 0 less, 1 equal, 2 greater, 3 unordered.
extern "C" fn cloison_rt_compare(a: Value, b: Value) -> u64 {
    unwinding(RT_REDO, || rt_compare(a, b))
}

fn rt_compare(a: Value, b: Value) -> u64 {
    if a.is_cell() || b.is_cell() { converting(|| compare(a, b)) } else { compare(a, b) }
}

fn compare(a: Value, b: Value) -> u64 {
    let (a, b) = (crate::interp::to_primitive(a), crate::interp::to_primitive(b));
    if let (Some(p), Some(q)) = (crate::vm::string_units(a), crate::vm::string_units(b)) {
        return match p.cmp(q) {
            std::cmp::Ordering::Less => 0,
            std::cmp::Ordering::Equal => 1,
            std::cmp::Ordering::Greater => 2,
        };
    }
    let (x, y) = (crate::interp::to_number(a), crate::interp::to_number(b));
    match x.partial_cmp(&y) {
        Some(std::cmp::Ordering::Less) => 0,
        Some(std::cmp::Ordering::Equal) => 1,
        Some(std::cmp::Ordering::Greater) => 2,
        None => 3,
    }
}

/// Stencils call these as `(acc, r)` for `r - acc` (and `DivSmi`'s as
/// `(k, acc)` for `acc / k`).
extern "C" fn cloison_rt_sub(a: Value, b: Value) -> u64 {
    unwinding(RT_REDO, || rt_sub(a, b))
}

fn rt_sub(acc: Value, r: Value) -> u64 {
    arith(Op::Sub, r, acc)
}

extern "C" fn cloison_rt_mul(a: Value, b: Value) -> u64 {
    unwinding(RT_REDO, || rt_mul(a, b))
}

fn rt_mul(acc: Value, r: Value) -> u64 {
    arith(Op::Mul, r, acc)
}

extern "C" fn cloison_rt_div(a: Value, b: Value) -> u64 {
    unwinding(RT_REDO, || rt_div(a, b))
}

fn rt_div(acc: Value, r: Value) -> u64 {
    arith(Op::Div, r, acc)
}

/// `a op b` (`Sub`, `Mul`, `Div`) for compiled code.
#[inline(always)]
fn arith(op: Op, a: Value, b: Value) -> u64 {
    if a.is_cell() || b.is_cell() {
        converting(|| crate::interp::generic_arith(op, a, b).to_bits())
    } else {
        crate::interp::generic_arith(op, a, b).to_bits()
    }
}

/// `a === b` (the strict tests' `__slow` helpers, for two strings or two
/// BigInts): a boolean, or [`RT_REDO`] to leave (a panic: flattening a
/// cons string to compare its units allocates).
extern "C" fn cloison_rt_strict_eq(a: Value, b: Value) -> u64 {
    unwinding(RT_REDO, || {
        failpoint!(StrictEq);
        crate::interp::strict_equals(a, b) as u64
    })
}

/// `a % b` (`ModSmi`'s slow path; `b` is the immediate).
extern "C" fn cloison_rt_mod(a: Value, b: Value) -> u64 {
    unwinding(RT_REDO, || rt_mod(a, b))
}

fn rt_mod(a: Value, b: Value) -> u64 {
    let f = || Value::number(crate::interp::to_number(a) % crate::interp::to_number(b)).to_bits();
    if a.is_cell() || b.is_cell() { converting(f) } else { f() }
}

/// ToInt32(ToNumber(a)), in the low 32 bits.
extern "C" fn cloison_rt_to_int32(a: Value, b: Value) -> u64 {
    unwinding(RT_REDO, || rt_to_int32(a, b))
}

fn rt_to_int32(a: Value, _: Value) -> u64 {
    let f = || crate::interp::to_int32(crate::interp::to_number(a)) as u32 as u64;
    if a.is_cell() { converting(f) } else { f() }
}

/// `a == b`.
extern "C" fn cloison_rt_loose_eq(a: Value, b: Value) -> u64 {
    unwinding(RT_REDO, || rt_loose_eq(a, b))
}

fn rt_loose_eq(a: Value, b: Value) -> u64 {
    let f = || crate::interp::loose_equals(a, b).unwrap_or_else(|e| panic!("JIT code: {e}")) as u64;
    if a.is_cell() || b.is_cell() { converting(f) } else { f() }
}

/// `a[b]` for any `a` (a string, a typed array, …: what `get_keyed`
/// stencils don't read themselves), or 0 where it would throw or call a
/// function (the interpreter does), as an object key's ToPropertyKey may,
/// or a native getter's conversion (see [`reading`]).
extern "C" fn cloison_rt_get_keyed(a: Value, b: Value) -> u64 {
    unwinding(0, || rt_get_keyed(a, b))
}

fn rt_get_keyed(a: Value, b: Value) -> u64 {
    if crate::props::is_object(b) {
        return 0;
    }
    // A typed array's element at a number (a double key: an index summed
    // with a `Uint32Array`'s element, pdf.js's `getLinearizedBlockData`),
    // without making a property key of it.
    if let Some(i) = typed_index(a, b) {
        unsafe {
            let o = Obj::of(a);
            let kind = crate::object::TypedKind::from_u8(o.kind());
            return kind.load(o.elems().cast(), i).to_bits();
        }
    }
    let vm = unsafe { &mut *crate::interp::current_vm() };
    // A string key whose atom it keeps (not an index): as a megamorphic
    // named load (Snap!'s `this[selector]`, ECharts' option tables, 77 M
    // and 47 M a run), through the table, noted there on a second miss
    // (see `Vm::mega_note_keyed`).
    if a.is_cell()
        && let Some(name) = crate::vm::Vm::cached_atom(b)
    {
        if let Some(v) = vm.mega_get(Obj::of(a), name) {
            return v.to_bits();
        }
        let v = reading(vm, |vm| vm.get_keyed(a, b).map_or(0, |v| v.to_bits()));
        if v != 0 {
            vm.mega_note_keyed(a, name);
        }
        return v;
    }
    reading(vm, |vm| vm.get_keyed(a, b).map_or(0, |v| v.to_bits()))
}

/// `key` as an index within typed array `o`'s length, if `o` is one of
/// a kind with no BigInts and `key` is a number naming such an index.
#[inline(always)]
fn typed_index(o: Value, key: Value) -> Option<usize> {
    use crate::object::{Class, TypedKind};
    if !o.is_cell() {
        return None;
    }
    let p = Obj::of(o);
    if p.class() != Class::TypedArray || TypedKind::from_u8(p.kind()).is_big() {
        return None;
    }
    let i = if key.is_int32() {
        usize::try_from(key.as_i32_unchecked()).ok()?
    } else {
        let d = key.as_number()?;
        if !(d >= 0.0 && d < u32::MAX as f64 && d.trunc() == d) {
            return None;
        }
        d as usize
    };
    (i < crate::typed::ta_length(p).unwrap_or(0)).then_some(i)
}

/// `f`, a runtime call that may run a native (`String.prototype.trim` as
/// `o.t`'s getter, a proxy's `has` trap, a `Symbol.hasInstance` method):
/// 0, for the interpreter to redo the instruction, if a conversion needed
/// a bytecode `valueOf` or `toString` (`Vm::conv_redo`: the native went on
/// with the `undefined` it was given, #129) or threw (a `conv_thrown` left
/// pending), what one threw dropped with it, thrown by the redo. Replay-
/// checked (`Vm::conv_replays`): of the natives, only those that read run
/// here (the built-ins' getters), the others left to the redo before they
/// write what it would write again (`Object.assign` as a `get` trap).
#[inline(always)]
fn reading(vm: &mut crate::vm::Vm, f: impl FnOnce(&mut crate::vm::Vm) -> u64) -> u64 {
    vm.conv_redo = false;
    let outer = std::mem::replace(&mut vm.conv_replays, vm.native_top.is_null());
    let r = f(vm);
    vm.conv_replays = outer;
    if std::mem::take(&mut vm.conv_redo) || vm.conv_failed() {
        vm.drop_conv_error();
        return 0;
    }
    r
}

/// A new closure of `callee` (a `Code`) taking its upvalues from function
/// `current` (`create_closure` stencils); 0 if it would capture the
/// frame's registers (a function doing that isn't compiled).
extern "C" fn cloison_rt_create_closure(a: Value, b: Value) -> u64 {
    unwinding(0, || rt_create_closure(a, b))
}

fn rt_create_closure(callee: Value, current: Value) -> u64 {
    let vm = unsafe { &mut *crate::interp::current_vm() };
    let callee = callee.to_bits() as *const crate::vm::Code;
    if callee.live().upvalues.iter().any(|&(local, _)| local) {
        return 0;
    }
    let current = current.to_bits() as *const Object;
    vm.closure_of(callee, std::ptr::null_mut(), current.cast_mut()).to_bits()
}

/// `CreateClosure` of `callee` (a `Code`) in the compiled frame `regs` of
/// a function whose registers it captures (`create_closure_local`
/// stencils).
///
/// 0 to leave (a panic).
extern "C" fn cloison_rt_create_closure_local(regs: Value, callee: Value) -> u64 {
    unwinding(0, || unsafe {
        failpoint!(CreateClosureLocal);
        crate::interp::create_closure_of(regs.to_bits() as *mut Value, callee.to_bits() as *const crate::vm::Code)
            .to_bits()
    })
}

/// Before compiled frame `regs` returns `acc`: its open upvalues closed
/// (`close_upvalues` stencils); `acc`. `EMPTY` if it panicked: what the
/// frame's `Return`, the next stencil, then returns, which a compiled
/// caller leaves on as on an error (`leave_after_call`), `vm_run`
/// resuming the panic before it looks (the frame is the code's own: one
/// whose registers closures capture isn't inlined).
extern "C" fn cloison_rt_close_upvalues(regs: Value, acc: Value) -> u64 {
    unwinding(Value::EMPTY.to_bits(), || unsafe {
        failpoint!(CloseUpvalues);
        let vm = &mut *crate::interp::current_vm();
        interp::close_frame_upvalues(vm, regs.to_bits() as *mut Value);
        acc.to_bits()
    })
}

/// The `arguments` of the compiled frame `regs` (`create_arguments`
/// stencils): found through its header, as `CreateArguments` does. 0 to
/// leave (a panic).
extern "C" fn cloison_rt_create_arguments(regs: Value, _: Value) -> u64 {
    unwinding(0, || unsafe {
        failpoint!(CreateArguments);
        let vm = &mut *crate::interp::current_vm();
        let mut spread = Vec::new();
        let (args, n) = interp::frame_args(vm, regs.to_bits() as *mut Value, &mut spread);
        let callee = interp::frame_callee(regs.to_bits() as *mut Value);
        crate::builtins::arguments_object_of(vm, std::slice::from_raw_parts(args, n), callee).to_bits()
    })
}

/// The `arguments` of an inlined frame running function `func`, its
/// call's arguments the elements of `array`, which the compiled code made
/// for them (`arguments_of` stencils). (Nothing collects here: `array`'s
/// elements stay where they are while the object is made.) 0 to leave (a
/// panic).
extern "C" fn cloison_rt_arguments_of(array: Value, func: Value) -> u64 {
    unwinding(0, || unsafe {
        failpoint!(ArgumentsOf);
        let vm = &mut *crate::interp::current_vm();
        let a = crate::object::as_object(array);
        crate::builtins::arguments_object_of(vm, Object::elems(a), func.to_bits() as *mut Object).to_bits()
    })
}

/// `delete a[b]` (`delete_m` stencils): a boolean; 0 where it throws or
/// would call a function (an object key's ToPropertyKey), or a proxy's
/// native trap's conversion would (see [`reading`]).
extern "C" fn cloison_rt_delete(a: Value, b: Value) -> u64 {
    unwinding(0, || rt_delete(a, b))
}

fn rt_delete(a: Value, b: Value) -> u64 {
    if crate::props::is_object(b) {
        return 0;
    }
    let vm = unsafe { &mut *crate::interp::current_vm() };
    reading(vm, |vm| vm.delete_property(a, b).map_or(0, |r| Value::from_bool(r).to_bits()))
}

/// `delete g`, `b` the global's name (`delete_global_m` stencils).
extern "C" fn cloison_rt_delete_global(a: Value, b: Value) -> u64 {
    unwinding(0, || rt_delete_global(a, b))
}

fn rt_delete_global(_: Value, b: Value) -> u64 {
    let vm = unsafe { &mut *crate::interp::current_vm() };
    let name = crate::js::lex::units_to_string(crate::vm::string_units(b).unwrap_or(&[]));
    let a = vm.intern_name(&name);
    Value::from_bool(vm.delete_global(a)).to_bits()
}

/// `typeof a`: a string constant (`type_of` stencils); 0 to leave (a
/// panic: a type's name is allocated the first time it is asked for).
extern "C" fn cloison_rt_type_of(a: Value, _: Value) -> u64 {
    unwinding(0, || {
        failpoint!(TypeOf);
        let vm = unsafe { &mut *crate::interp::current_vm() };
        vm.type_of_own(a).to_bits()
    })
}

/// A regular expression literal's new `RegExp`, of pattern `p` and flags
/// `f` (`create_regexp` stencils); 0 where it would throw (the
/// interpreter does it).
extern "C" fn cloison_rt_create_regexp(a: Value, b: Value) -> u64 {
    unwinding(0, || rt_create_regexp(a, b))
}

fn rt_create_regexp(p: Value, f: Value) -> u64 {
    let vm = unsafe { &mut *crate::interp::current_vm() };
    crate::builtins::regexp_literal(vm, p, f).map(crate::brand::Fresh::take).map_or(0, |v| v.to_bits())
}

/// `args[0][args[1]] = args[2]` (what `set_keyed` stencils don't store
/// themselves: a typed array's element, one past an array's length, a
/// named property, …); 0 where it would throw or run code (the
/// interpreter does it), a native that writes too, as a proxy's trap or a
/// setter (see [`reading`]: it could change other objects' elements, which
/// no epoch says, #333). It may change the elements' type, so the
/// receiver's shape: `set_keyed_rt` forgets exact shapes (a named
/// property's transition gives a shape extending the old one).
extern "C" fn cloison_rt_set_keyed(a: Value, b: Value, regs: *mut Value) -> u64 {
    unwinding(0, || rt_set_keyed(a, b, regs))
}

fn rt_set_keyed(args: Value, _: Value, regs: *mut Value) -> u64 {
    use crate::object::Class;
    let vm = unsafe { &mut *crate::interp::current_vm() };
    let a = unsafe { std::slice::from_raw_parts(args.to_bits() as *const Value, 3) };
    let (o, key, v) = (a[0], a[1], a[2]);
    // A named property (a table keyed by strings: TypeScript's hash
    // tables left at each `this.table[key] = data` once given up on, 391
    // times a run in `find`; a symbol's, Sass's `target[init.arrayRti] =
    // rti` on arrays, 4.5 M exits a run). If that changed what compiled
    // code relies on (an epoch moved), leave: the interpreter stores
    // again, the same.
    if o.is_cell() && key.is_cell() && matches!(Obj::of(key).class(), Class::String | Class::Symbol) {
        let before = (vm.proto_epoch, vm.field_epoch, vm.code_epoch);
        vm.store_failed = false;
        return reading(vm, |vm| {
            u64::from(
                vm.set_named_plain(o, key, v).is_some()
                    && (vm.proto_epoch, vm.field_epoch, vm.code_epoch) == before
                    && !vm.store_failed,
            )
        });
    }
    if !o.is_cell() || !key.is_int32() || key.as_i32_unchecked() < 0 {
        // (A double naming an index of a typed array, as below: SiYuan's
        // typed arrays indexed by sums of doubles left 0.4 M times a run.)
        return u64::from(
            key.is_number() && v.is_number() && typed_index(o, key).is_some_and(|i| typed_store_at(o, i, v)),
        );
    }
    // A number into a mutable typed array within its length: stored as
    // is (its conversion calls no code), no property key made.
    if v.is_number()
        && let Some(i) = typed_index(o, key)
        && typed_store_at(o, i, v)
    {
        return 1;
    }
    let p = Obj::of(o);
    match p.class() {
        // A value whose conversion may call code (an object's
        // `valueOf`, which a runtime call skips, see
        // `interp::to_primitive_hint`) or throws (a BigInt for a
        // number's element): the interpreter stores it, before
        // anything is stored here.
        Class::TypedArray
            if v.is_cell()
                && !crate::vm::is_string(v)
                && !(crate::bigint::is_bigint(v) && crate::object::TypedKind::from_u8(p.kind()).is_big()) =>
        {
            return 0;
        }
        Class::TypedArray => {}
        // (Far past a plain object's elements, where `Vm::set_keyed` makes
        // it a named property, a transition (`Vm::sparse_key`): stored as
        // the named stores above are, not on a prototype or the global
        // object, and leaving if an epoch moved. Sass's hash tables,
        // `Object.create(null)` keyed by 30-bit hash codes, left at each
        // new key, 0.9 M times a run. An array's far elements are no
        // property: see `far`.)
        Class::Plain => {
            if vm.sparse_key(p, key.as_i32_unchecked() as u32) {
                if p.flags() & crate::object::PROTOTYPE != 0 || p == vm.global_obj() {
                    return 0;
                }
                let before = (vm.proto_epoch, vm.field_epoch, vm.code_epoch);
                vm.store_failed = false;
                return reading(vm, |vm| {
                    u64::from(
                        vm.set_keyed(o, key, v).is_ok()
                            && (vm.proto_epoch, vm.field_epoch, vm.code_epoch) == before
                            && !vm.store_failed,
                    )
                });
            }
        }
        Class::Array => {}
        _ => return 0,
    }
    // (It may grow the elements: a collection asked for is made first, as
    // compiled code growing an array by index may reach no other
    // safepoint, 1.1 GB of dead elements left for the next one.)
    vm.safepoint(regs);
    // (A store that did nothing: the interpreter's again, which throws in
    // strict code. One whose conversion needed a call too.)
    vm.store_failed = false;
    reading(vm, |vm| u64::from(vm.set_keyed(o, key, v).is_ok() && !vm.store_failed))
}

/// Number `v` stored at index `i` (within its length) of typed array `o`,
/// unless its view is immutable.
#[inline(always)]
fn typed_store_at(o: Value, i: usize, v: Value) -> bool {
    let p = Obj::of(o);
    if crate::typed::is_immutable_view(p) {
        return false;
    }
    unsafe {
        let kind = crate::object::TypedKind::from_u8(p.kind());
        kind.store_value(p.elems().cast(), i, v);
    }
    true
}

/// `o.name` (`name` an `Atom`), or 0 where it would throw or call a
/// bytecode getter, or a native one's conversion would (`get_named_rt`
/// stencils; see [`reading`]).
extern "C" fn cloison_rt_get_named(a: Value, b: Value) -> u64 {
    unwinding(0, || rt_get_named(a, b))
}

fn rt_get_named(o: Value, name: Value) -> u64 {
    let vm = unsafe { &mut *crate::interp::current_vm() };
    let name = crate::object::Atom(name.to_bits() as u32);
    let v = reading(vm, |vm| vm.get_named_rt(o, name).map_or(0, |v| v.to_bits()));
    if v != 0 {
        vm.mega_note(o, name);
    }
    v
}

/// `o.name` (`name` an `Atom`) at a load made a call (`get_named_rt_j`
/// stencils; see `Lowering::via_call`): its value, or a function for the
/// site to call with `o` as `this` and no argument, its bits tagged with
/// `layout::CALL_TAG`: the bytecode getter `Vm::get` would call
/// (`Vm::getter_of`), else, where the runtime's path would leave, the
/// native that loads (`vm::get_named_via`), given the name in
/// `Vm::via_name`.
extern "C" fn cloison_rt_get_named_call(a: Value, b: Value) -> u64 {
    unwinding(0, || rt_get_named_call(a, b))
}

fn rt_get_named_call(o: Value, name: Value) -> u64 {
    let vm = unsafe { &mut *crate::interp::current_vm() };
    let name = crate::object::Atom(name.to_bits() as u32);
    let f = if let Some(g) = vm.getter_of(o, name) {
        vm.mega_note(o, name);
        g
    } else {
        let v = reading(vm, |vm| vm.get_named_rt(o, name).map_or(0, |v| v.to_bits()));
        if v != 0 {
            vm.mega_note(o, name);
            return v;
        }
        vm.via_name = name;
        crate::object::object_value(vm.get_named_via_fn)
    };
    vm.via_loads += 1;
    f.to_bits() | crate::layout::CALL_TAG
}

/// `o.name = v` (`args`: `o`, `name` an `Atom`, `v`): 1, or 0 to leave
/// (`set_named_rt` stencils). As `cloison_rt_set_keyed`'s named stores: if
/// the store changed what compiled code relies on (an epoch moved), leave;
/// the interpreter stores again, the same.
extern "C" fn cloison_rt_set_named(a: Value, b: Value) -> u64 {
    unwinding(0, || rt_set_named(a, b))
}

fn rt_set_named(args: Value, _: Value) -> u64 {
    let vm = unsafe { &mut *crate::interp::current_vm() };
    let a = unsafe { std::slice::from_raw_parts(args.to_bits() as *const Value, 3) };
    let name = crate::object::Atom(a[1].to_bits() as u32);
    let before = (vm.proto_epoch, vm.field_epoch, vm.code_epoch);
    vm.store_failed = false;
    let old = if a[0].is_cell() { Obj::of(a[0]).shape() } else { std::ptr::null() };
    // (Replay-checked, as the store may run a native, a proxy's `set`
    // trap: one that writes, `Array.prototype.unshift` bound, could change
    // an array's elements under code that holds its type, moving no epoch
    // (#333). It is left to the redo.)
    let ok = reading(vm, |vm| {
        u64::from(
            vm.set_named_rt(a[0], name, a[2]).is_some()
                && (vm.proto_epoch, vm.field_epoch, vm.code_epoch) == before
                && !vm.store_failed,
        )
    }) != 0;
    if ok {
        vm.mega_store_note(a[0], old, name);
    }
    u64::from(ok)
}

/// `a instanceof b`, or 0 where it would throw (the interpreter does), or
/// a native `Symbol.hasInstance`'s conversion would call a function (see
/// [`reading`]).
extern "C" fn cloison_rt_instance_of(a: Value, b: Value) -> u64 {
    unwinding(0, || rt_instance_of(a, b))
}

fn rt_instance_of(args: Value, _: Value) -> u64 {
    let vm = unsafe { &mut *crate::interp::current_vm() };
    let a = unsafe { std::slice::from_raw_parts(args.to_bits() as *const Value, 3) };
    let (v, f, cache) = (a[0], a[1], a[2].to_bits() as *const InstanceOfCache);
    let r = reading(vm, |vm| vm.instance_of(v, f).map_or(0, |r| Value::from_bool(r).to_bits()));
    if r == 0 {
        return 0;
    }
    let r = Value::from_bits(r);
    // The site's cache: the function's shape and where its `prototype`
    // is, if it has the plain `instanceof` (see `plain_has_instance`), in
    // the fourth entry for the plain function shape, else in the third (a
    // site seeing plain functions and one other shape hits with both);
    // then the receiver's shape and the prototype, read as the stencil reads
    // them (see `test_instanceof_m`). The receiver's shape
    // fixes its prototype chain only while the prototypes on it keep
    // theirs: they are relied on, and a change to one drops the code with
    // its cache. Not for a proxy, nor through one: its `getPrototypeOf` is
    // its target's, which no shape tells.
    if cache.is_null() || !f.is_cell() {
        return r.to_bits();
    }
    let fo = Obj::of(f);
    let cache = unsafe { &*cache };
    let shape = fo.shape() as u64;
    let off = if let Some(e) = cache[2..].iter().find(|e| e.get().shape == shape) {
        e.get().proto as i32
    } else {
        let Some(off) = plain_has_instance(vm, fo) else { return r.to_bits() };
        let k = if std::ptr::eq(fo.shape(), vm.function_shape) { 3 } else { 2 };
        cache[k].set(InstanceOfEntry { shape, proto: off as u64, result: 0 });
        off
    };
    if v.is_cell() && !(vm.proxies_exist && proxy_on_chain(vm, v)) {
        unsafe {
            rely_on_protos_in(vm, Obj::of(v).shape().live().proto);
            let p = *fo.ptr().cast::<u8>().add(off as usize).cast::<Value>();
            // The new entry first, the first one moved to second.
            cache[1].set(cache[0].get());
            cache[0].set(InstanceOfEntry { shape: Obj::of(v).shape() as u64, proto: p.to_bits(), result: r.to_bits() });
        }
    }
    r.to_bits()
}

/// Where function `f`'s `prototype` is (its byte offset in `f`), if `f`'s
/// shape tells that `instanceof` with it is OrdinaryHasInstance reading
/// that slot: a bytecode function (no bound one, no proxy: those are
/// natives) whose prototype is `Function.prototype` (whose
/// `Symbol.hasInstance` can't change), with no `Symbol.hasInstance` of
/// its own and `prototype` a data property in the object. Snap!'s
/// constructors have an `uber` too, and plain functions' shape no more.
fn plain_has_instance(vm: &crate::vm::Vm, f: Obj) -> Option<i32> {
    use crate::object::{ACCESSOR, Class};
    let s = f.shape().live();
    if f.class() != Class::Function
        || s.dictionary
        || s.proto != crate::object::object_value(vm.function_prototype)
        || s.lookup(vm.a_sym_has_instance).is_some()
    {
        return None;
    }
    let k = s.lookup(vm.a_prototype)?;
    let at = s.location(k);
    (s.attrs()[k as usize] & ACCESSOR == 0 && at >= 0).then_some(at)
}

/// `a in b`, or 0 where it would throw or call a function, as an object
/// key's ToPropertyKey may, or a proxy's native `has` trap's conversion
/// (the interpreter does; see [`reading`]).
extern "C" fn cloison_rt_in(a: Value, b: Value) -> u64 {
    unwinding(0, || rt_in(a, b))
}

/// Whether `for … in` still visits key `a` of `b` (`for_in_has_m`
/// stencils): a boolean, 0 where the interpreter is to tell.
extern "C" fn cloison_rt_for_in_has(a: Value, b: Value) -> u64 {
    unwinding(0, || rt_for_in_has(a, b))
}

fn rt_for_in_has(a: Value, b: Value) -> u64 {
    rt_has(a, b, true)
}

fn rt_in(a: Value, b: Value) -> u64 {
    if crate::props::is_object(a) {
        return 0;
    }
    rt_has(a, b, false)
}

/// Whether `b` has key `a` (`for_in`: as `for … in` checks it, see
/// `intrinsics::for_in_has`), through no user code.
fn rt_has(a: Value, b: Value, for_in: bool) -> u64 {
    let vm = unsafe { &mut *crate::interp::current_vm() };
    if !for_in {
        return reading(vm, |vm| vm.has_property(b, a).map_or(0, |r| Value::from_bool(r).to_bits()));
    }
    if let Some(r) = crate::intrinsics::for_in_has_fast(vm, b, a) {
        return Value::from_bool(r).to_bits();
    }
    reading(vm, |vm| crate::intrinsics::for_in_has(vm, b, a).map_or(0, |r| Value::from_bool(r).to_bits()))
}

/// ToBoolean of a string, a BigInt or (the `_dda` stencils') a native
/// function (`jtotrue` and `jtofalse`'s helpers tell the rest
/// themselves). The one runtime call whose result compiled
/// code uses with no way to leave, and so not under [`unwinding`]: it
/// can't panic. `interp::to_boolean` reads the cell's class and its
/// length (a cons string's without flattening it, a BigInt's digits'),
/// both in the header, behind a test that it is a cell: no allocation,
/// no safepoint, no user code, no index, no assertion.
extern "C" fn cloison_rt_to_boolean(a: Value, _: Value) -> bool {
    crate::interp::to_boolean(a)
}

/// Whether runtime function `name` takes the running frame's registers as
/// its third argument (`layout::TAKES_FRAME`, which the stencils check
/// their calls against as they compile).
fn takes_frame(name: &str) -> bool {
    crate::layout::takes_frame(name)
}

fn runtime_function(name: &str) -> usize {
    match name {
        "cloison_rt_leaf" => cloison_rt_leaf as *const () as usize,
        "cloison_rt_leaf2" => cloison_rt_leaf2 as *const () as usize,
        "cloison_rt_leaf_this" => cloison_rt_leaf_this as *const () as usize,
        "cloison_rt_alloc_this" => cloison_rt_alloc_this as *const () as usize,
        "cloison_rt_mod" => cloison_rt_mod as *const () as usize,
        "cloison_rt_instance_of" => cloison_rt_instance_of as *const () as usize,
        "cloison_rt_get_keyed" => cloison_rt_get_keyed as *const () as usize,
        "cloison_rt_get_named" => cloison_rt_get_named as *const () as usize,
        "cloison_rt_get_named_call" => cloison_rt_get_named_call as *const () as usize,
        "cloison_rt_set_named" => cloison_rt_set_named as *const () as usize,
        "cloison_rt_create_regexp" => cloison_rt_create_regexp as *const () as usize,
        "cloison_rt_type_of" => cloison_rt_type_of as *const () as usize,
        "cloison_rt_create_closure" => cloison_rt_create_closure as *const () as usize,
        "cloison_rt_delete" => cloison_rt_delete as *const () as usize,
        "cloison_rt_create_arguments" => cloison_rt_create_arguments as *const () as usize,
        "cloison_rt_arguments_of" => cloison_rt_arguments_of as *const () as usize,
        "cloison_rt_create_closure_local" => cloison_rt_create_closure_local as *const () as usize,
        "cloison_rt_close_upvalues" => cloison_rt_close_upvalues as *const () as usize,
        "cloison_rt_delete_global" => cloison_rt_delete_global as *const () as usize,
        "cloison_rt_set_keyed" => cloison_rt_set_keyed as *const () as usize,
        "cloison_rt_in" => cloison_rt_in as *const () as usize,
        "cloison_rt_for_in_has" => cloison_rt_for_in_has as *const () as usize,
        "cloison_rt_call" => cloison_rt_call as *const () as usize,
        "cloison_rt_enter" => cloison_rt_enter as *const () as usize,
        "cloison_rt_construct" => cloison_rt_construct as *const () as usize,
        "cloison_rt_super" => cloison_rt_super as *const () as usize,
        "cloison_rt_construct_done" => cloison_rt_construct_done as *const () as usize,
        "cloison_rt_array_push" => cloison_rt_array_push as *const () as usize,
        "cloison_rt_char_code_at" => cloison_rt_char_code_at as *const () as usize,
        "cloison_rt_props_room" => cloison_rt_props_room as *const () as usize,
        "cloison_rt_from_char_code" => cloison_rt_from_char_code as *const () as usize,
        "cloison_rt_pow" => cloison_rt_pow as *const () as usize,
        "cloison_rt_materialize" => cloison_rt_materialize as *const () as usize,
        "cloison_rt_to_int32" => cloison_rt_to_int32 as *const () as usize,
        "cloison_rt_loose_eq" => cloison_rt_loose_eq as *const () as usize,
        "cloison_rt_to_boolean" => cloison_rt_to_boolean as *const () as usize,
        "cloison_rt_add" => cloison_rt_add as *const () as usize,
        "cloison_rt_inc" => cloison_rt_inc as *const () as usize,
        "cloison_rt_less_than" => cloison_rt_less_than as *const () as usize,
        "cloison_rt_compare" => cloison_rt_compare as *const () as usize,
        "cloison_rt_create_object" => cloison_rt_create_object as *const () as usize,
        "cloison_rt_for_in_keys" => cloison_rt_for_in_keys as *const () as usize,
        "cloison_rt_intrinsic" => cloison_rt_intrinsic as *const () as usize,
        "cloison_rt_iter" => cloison_rt_iter as *const () as usize,
        "cloison_rt_sub" => cloison_rt_sub as *const () as usize,
        "cloison_rt_mul" => cloison_rt_mul as *const () as usize,
        "cloison_rt_div" => cloison_rt_div as *const () as usize,
        "cloison_rt_strict_eq" => cloison_rt_strict_eq as *const () as usize,
        _ => panic!("unknown runtime function `{name}`"),
    }
}

pub(crate) mod rx;

// ---- Architecture specifics ----

#[cfg(target_arch = "x86_64")]
mod arch {
    /// Length of the trailing `jmp rel32` dropped on fall-through.
    pub const TRAILING_JUMP: usize = 5;
    pub const CODE_ALIGN: usize = 16;

    /// The most bytes one function's code may take (see
    /// `super::code_limit`): its jumps and calls are rel32, ±2 GiB.
    pub const MAX_CODE: usize = i32::MAX as usize;

    /// No branch between pieces is shorter than rel32 (see
    /// `super::Islands`).
    pub const SHORT_REACH: usize = MAX_CODE;

    /// Bytes of [`write_jump`]'s jump.
    pub const JUMP_LEN: usize = 5;

    /// Whether relocation `r_type` is a short branch's: none is.
    pub fn short_branch(_: u32) -> bool {
        false
    }

    /// Whether the branch of [`direct_call`]'s code at `code` is short:
    /// none is.
    pub fn short_link(_: &[u8]) -> bool {
        false
    }

    /// Write a `jmp rel32` at `at` to `to`: false if out of reach.
    #[must_use]
    pub fn write_jump(buf: &mut [u8], at: usize, to: usize) -> bool {
        buf[at] = 0xE9;
        link_raw(buf, at + 5, to)
    }

    /// Bytes of a counting prefix (see `count_prefix` in the parent).
    pub const COUNT_PREFIX: usize = 13;

    /// `movabs rax, counter; inc qword ptr [rax]`: rax and the flags carry
    /// nothing between stencils (r11 may: a keyed store's key, `key_*`).
    pub fn count_prefix(buf: &mut [u8], counter: *mut u64) {
        buf[..2].copy_from_slice(&[0x48, 0xB8]);
        buf[2..10].copy_from_slice(&(counter as u64).to_le_bytes());
        buf[10..13].copy_from_slice(&[0x48, 0xFF, 0x00]);
    }

    /// Whether the stencil ends with `jmp cloison_continue`.
    pub fn ends_with_continue(code: &[u8], relocs: &[super::R]) -> bool {
        let n = code.len();
        n >= 5 && code[n - 5] == 0xE9 && relocs.iter().any(|r| r.2 == super::Sym::Continue && r.0 as usize == n - 4)
    }

    /// Write register `reg` into a family template's field: the 3 bits at
    /// `shift` of the ModRM, SIB or opcode byte at `at` (its REX bit is the
    /// template's: templates are per REX class, see `compact_x86` in
    /// `build.rs`).
    pub fn patch_reg(buf: &mut [u8], at: usize, shift: u8, reg: u8) {
        buf[at] = buf[at] & !(7 << shift) | (reg & 7) << shift;
    }

    /// The register number of GPR slot `k` (rdi rsi rdx rcx r8 r9), if the
    /// C ABI doesn't preserve it, so a runtime-call wrapper must. On x86-64
    /// all GPR slots are caller-saved.
    pub fn caller_saved_gpr_slot(k: u8) -> Option<u8> {
        Some(slot_gpr(k))
    }

    /// The register number of GPR slot `k`: rdi rsi rdx rcx r8 r9. Must
    /// match `x86_slot_reg` in `build.rs`, which patches templates'
    /// registers by it.
    pub fn slot_gpr(k: u8) -> u8 {
        [7, 6, 2, 1, 8, 9][k as usize]
    }

    /// Link a jump of [`direct_call`]'s code, once placed: the rel32 field
    /// ending at `at` jumps to `to`. False if `to` is out of its reach.
    #[must_use]
    pub fn link_raw(buf: &mut [u8], at: usize, to: usize) -> bool {
        let Ok(d) = i32::try_from(to as i64 - at as i64) else {
            return false;
        };
        buf[at - 4..at].copy_from_slice(&d.to_le_bytes());
        true
    }

    /// A runtime-call wrapper (see `rt_call!` in `stencils/stencils.rs`):
    /// called with the arguments in rax and r11, it saves GPRs `gprs` and
    /// xmm registers `fprs`, calls the C function `target` (with `frame`,
    /// the frame register r13 as its third argument: see [`super::takes_frame`]),
    /// restores them and returns the result in rax. Position-independent.
    ///
    /// Entered with rsp ≡ 8 (mod 16), as from any call at an aligned site.
    pub fn runtime_wrapper(target: u64, frame: bool, gprs: &[u8], fprs: &[u8]) -> Vec<u8> {
        let (mut c, restore) = saves(gprs, fprs);
        c.extend([0x48, 0x89, 0xC7]); // mov rdi, rax
        c.extend([0x4C, 0x89, 0xDE]); // mov rsi, r11
        if frame {
            c.extend([0x4C, 0x89, 0xEA]); // mov rdx, r13
        }
        call_abs(&mut c, target);
        c.extend(restore);
        c
    }

    /// The wrapper for `cloison_rt_enter` (see [`super::cloison_rt_enter`]), which
    /// does its work inline, for compiled code calling compiled code: with
    /// `regs` in rax and the site in r11, and the slot registers `gprs` and
    /// `fprs` saved as for any runtime call, it checks the native stack
    /// (else calls `cloison_rt_call`), sets up the callee's frame register,
    /// flags and `acc`, and calls its entry. The callee shares the caller's
    /// `ctx` (the exit cell, `NO_EXIT` while code runs) and tag. The
    /// callee's code uses every register; the caller relies on r13, rbx
    /// and rbp (which LLVM may keep values in across the call), so those
    /// are saved; `acc` (r12) is declared clobbered by `call_direct`. If the
    /// callee exited, its record is in the cell: `cloison_direct_exit` finishes
    /// the call, and the cell is reset.
    pub fn enter_wrapper(gprs: &[u8], fprs: &[u8], k: &super::EnterConsts) -> Vec<u8> {
        let disp8 = |d: usize| u8::try_from(d).ok().filter(|&d| d < 0x80).unwrap();
        let (mut c, restore) = saves(gprs, fprs);
        c.extend([0x4D, 0x8B, 0x53, disp8(k.limit)]); // mov r10, [r11 + limit]
        c.extend([0x49, 0x3B, 0x22]); // cmp rsp, [r10]
        c.extend([0x0F, 0x82, 0, 0, 0, 0]); // jb slow
        let to_slow = c.len();
        c.extend([0x53, 0x55, 0x41, 0x53, 0x41, 0x55]); // push rbx, rbp, r11, r13
        c.extend([0x4D, 0x8B, 0x53, disp8(k.frame)]); // mov r10, [r11 + frame]
        c.extend([0x4E, 0x8D, 0x2C, 0xD0]); // lea r13, [rax + r10 * 8]
        // mov qword ptr [r13 - flags], 0
        c.extend([0x49, 0xC7, 0x45, (disp8(k.flags) as i8).wrapping_neg() as u8, 0, 0, 0, 0]);
        c.extend([0x41, 0xBC]); // mov r12d, undefined
        c.extend(u32::try_from(k.undefined).unwrap().to_le_bytes());
        c.extend([0x41, 0xFF, 0x13]); // call [r11]
        c.extend([0x41, 0x5D, 0x41, 0x5B, 0x5D, 0x5B]); // pop r13, r11, rbp, rbx
        c.extend([0x41, 0x83, 0x3F, 0xFF]); // cmp dword ptr [r15], NO_EXIT
        c.extend([0x0F, 0x85, 0, 0, 0, 0]); // jne exit
        let to_exit = c.len();
        let done = c.len();
        c.extend(restore);
        let rel = |c: &mut Vec<u8>, from: usize, to: usize| {
            let d = (to as i32 - from as i32).to_le_bytes();
            c[from - 4..from].copy_from_slice(&d);
        };
        let jmp_done = |c: &mut Vec<u8>| {
            c.extend([0xE9, 0, 0, 0, 0]);
            let at = c.len();
            rel(c, at, done);
        };
        // exit: cloison_direct_exit(regs, site, record, acc).
        let at = c.len();
        rel(&mut c, to_exit, at);
        c.extend([0x4C, 0x89, 0xEF]); // mov rdi, r13
        c.extend([0x4C, 0x89, 0xDE]); // mov rsi, r11
        c.extend([0x41, 0x8B, 0x17]); // mov edx, [r15]
        c.extend([0x41, 0xC7, 0x07, 0xFF, 0xFF, 0xFF, 0xFF]); // mov dword ptr [r15], NO_EXIT
        c.extend([0x48, 0x89, 0xC1]); // mov rcx, rax
        call_abs(&mut c, k.exit);
        jmp_done(&mut c);
        // slow: cloison_rt_call(regs, site).
        let at = c.len();
        rel(&mut c, to_slow, at);
        c.extend([0x48, 0x89, 0xC7]); // mov rdi, rax
        c.extend([0x4C, 0x89, 0xDE]); // mov rsi, r11
        call_abs(&mut c, k.call);
        jmp_done(&mut c);
        c
    }

    /// A direct call without a wrapper (see `call_done` in the stencils):
    /// a piece of its own between stencils, where only the stencil state
    /// registers carry values, so it saves just the slot registers live
    /// after the call (GPRs `gprs`, xmm registers `fprs`) on the native
    /// stack. Then, if call site `site` (a `CallSite`) has an entry, the
    /// callee register (at byte `f_off` of the frame, if `Some`) holds its
    /// closure, and the VM and native stacks have room: enter the callee's
    /// frame (`frame` bytes on) and call the entry. If the callee exited,
    /// `cloison_direct_exit` finishes the call; if the checks failed,
    /// `cloison_rt_call` makes it: both in the cold part, which jumps back. The
    /// result goes to `acc` (r12).
    ///
    /// Entered as stencils are, with rsp ≡ 8 (mod 16).
    pub fn direct_call(
        gprs: &[u8],
        fprs: &[u8],
        site: u64,
        f_off: Option<u32>,
        frame: u32,
        k: &super::DirectConsts,
    ) -> super::RawCall {
        let disp8 = |d: usize| u8::try_from(d).ok().filter(|&d| d < 0x80).unwrap();
        let mut c = Vec::new();
        for &g in gprs {
            if g >= 8 {
                c.push(0x41);
            }
            c.push(0x50 + (g & 7)); // push g
        }
        // At the call rsp ≡ 0 (mod 16): the saves take 8 (mod 16).
        let mut area = 8 * fprs.len();
        if (8 * gprs.len() + area) % 16 != 8 {
            area += 8;
        }
        if area > 0 {
            c.extend([0x48, 0x83, 0xEC, area as u8]); // sub rsp, area
        }
        for (i, &x) in fprs.iter().enumerate() {
            c.extend([0xF2, 0x0F, 0x11, 0x44 | (x << 3), 0x24, (8 * i) as u8]); // movsd [rsp+8i], x
        }
        c.extend([0x49, 0xBB]); // movabs r11, site
        c.extend(site.to_le_bytes());
        // Jumps to the cold part: (field end, where).
        #[derive(Clone, Copy)]
        enum To {
            Slow,
            Exit,
            Dispatch,
        }
        let mut to_cold: Vec<(usize, To)> = Vec::new();
        let jcc = |c: &mut Vec<u8>, cc: u8, to: To, list: &mut Vec<(usize, To)>| {
            c.extend([0x0F, cc, 0, 0, 0, 0]);
            list.push((c.len(), to));
        };
        c.extend([0x49, 0x8B, 0x03]); // mov rax, [r11]: the entry
        c.extend([0x48, 0x85, 0xC0]); // test rax, rax
        jcc(&mut c, 0x84, To::Slow, &mut to_cold); // jz slow
        if let Some(off) = f_off {
            c.extend([0x4D, 0x8B, 0x95]); // mov r10, [r13 + off]
            c.extend(off.to_le_bytes());
            c.extend([0x4D, 0x3B, 0x53, disp8(k.closure)]); // cmp r10, [r11 + closure]
            jcc(&mut c, 0x85, To::Dispatch, &mut to_cold); // jne dispatch
        }
        // The checks and the call, with the site in r11 and the entry in
        // rax (`check` jumps to its cold target on failure).
        let call = |c: &mut Vec<u8>, check: &mut dyn FnMut(&mut Vec<u8>, u8)| {
            c.extend([0x4D, 0x8B, 0x53, disp8(k.end_off)]); // mov r10, [r11 + end_off]
            c.extend([0x4D, 0x01, 0xEA]); // add r10, r13
            c.extend([0x4D, 0x3B, 0x53, disp8(k.stack_end)]); // cmp r10, [r11 + stack_end]
            check(c, 0x87); // ja
            c.extend([0x4D, 0x8B, 0x53, disp8(k.limit)]); // mov r10, [r11 + limit]
            c.extend([0x49, 0x3B, 0x22]); // cmp rsp, [r10]
            check(c, 0x82); // jb
            c.extend([0x4D, 0x8D, 0xAD]); // lea r13, [r13 + frame]
            c.extend(frame.to_le_bytes());
            // mov qword ptr [r13 - flags], 0
            c.extend([0x49, 0xC7, 0x45, (disp8(k.flags) as i8).wrapping_neg() as u8, 0, 0, 0, 0]);
            c.extend([0x41, 0xBC]); // mov r12d, undefined
            c.extend(u32::try_from(k.undefined).unwrap().to_le_bytes());
        };
        call(&mut c, &mut |c, cc| jcc(c, cc, To::Slow, &mut to_cold));
        c.extend([0xFF, 0xD0]); // call rax
        c.extend([0x4D, 0x8D, 0xAD]); // lea r13, [r13 - frame]
        c.extend(frame.wrapping_neg().to_le_bytes());
        c.extend([0x41, 0x83, 0x3F, 0xFF]); // cmp dword ptr [r15], NO_EXIT
        jcc(&mut c, 0x85, To::Exit, &mut to_cold); // jne exit
        let done = c.len();
        c.extend([0x49, 0x89, 0xC4]); // mov r12, rax
        for (i, &x) in fprs.iter().enumerate() {
            c.extend([0xF2, 0x0F, 0x10, 0x44 | (x << 3), 0x24, (8 * i) as u8]); // movsd x, [rsp+8i]
        }
        if area > 0 {
            c.extend([0x48, 0x83, 0xC4, area as u8]); // add rsp, area
        }
        for &g in gprs.iter().rev() {
            if g >= 8 {
                c.push(0x41);
            }
            c.push(0x58 + (g & 7)); // pop g
        }
        // The cold part. exit: cloison_direct_exit(regs, site, record, acc),
        // the site in rsi.
        let mut d = Vec::new();
        let mut to_done = Vec::new();
        let exit = d.len();
        d.extend([0x48, 0xBE]); // movabs rsi, site
        d.extend(site.to_le_bytes());
        let exit_rsi = d.len();
        d.extend([0x4C, 0x89, 0xEF]); // mov rdi, r13
        d.extend([0x41, 0x8B, 0x17]); // mov edx, [r15]
        d.extend([0x41, 0xC7, 0x07, 0xFF, 0xFF, 0xFF, 0xFF]); // mov dword ptr [r15], NO_EXIT
        d.extend([0x48, 0x89, 0xC1]); // mov rcx, rax
        call_abs(&mut d, k.exit);
        d.extend([0xE9, 0, 0, 0, 0]); // jmp done
        to_done.push(d.len());
        // reslow: the site back in r11; slow: cloison_rt_call(regs, site).
        let reslow = d.len();
        d.extend([0x49, 0xBB]); // movabs r11, site
        d.extend(site.to_le_bytes());
        let slow = d.len();
        d.extend([0x4C, 0x89, 0xEF]); // mov rdi, r13
        d.extend([0x4C, 0x89, 0xDE]); // mov rsi, r11
        call_abs(&mut d, k.call);
        d.extend([0xE9, 0, 0, 0, 0]); // jmp done
        to_done.push(d.len());
        // dispatch: the callee (in r10) another closure; its site from the
        // table, if any (else reslow), called as the bound one is; an exit
        // of its callee goes through `exit` with that site.
        let dispatch = d.len();
        let jcc_back = |d: &mut Vec<u8>, cc: u8, to: usize| {
            d.extend([0x0F, cc, 0, 0, 0, 0]);
            let at = d.len();
            d[at - 4..at].copy_from_slice(&(to as i32 - at as i32).to_le_bytes());
        };
        if f_off.is_some() {
            d.extend([0x49, 0x8B, 0x83]); // mov rax, [r11 + table]
            d.extend(u32::try_from(k.table).unwrap().to_le_bytes());
            d.extend([0x48, 0x85, 0xC0]); // test rax, rax
            jcc_back(&mut d, 0x84, slow); // jz slow
            d.extend([0x44, 0x89, 0xD1]); // mov ecx, r10d
            d.extend([0xC1, 0xE9, 0x04]); // shr ecx, 4
            d.extend([0x81, 0xE1]); // and ecx, DISPATCH - 1
            d.extend((super::DISPATCH as u32 - 1).to_le_bytes());
            d.extend([0x4C, 0x8B, 0x1C, 0xC8]); // mov r11, [rax + rcx * 8]
            d.extend([0x4D, 0x85, 0xDB]); // test r11, r11
            jcc_back(&mut d, 0x84, reslow); // jz reslow
            d.extend([0x4D, 0x3B, 0x53, disp8(k.closure)]); // cmp r10, [r11 + closure]
            jcc_back(&mut d, 0x85, reslow); // jne reslow
            d.extend([0x49, 0x8B, 0x03]); // mov rax, [r11]: the entry
            d.extend([0x48, 0x85, 0xC0]); // test rax, rax
            jcc_back(&mut d, 0x84, reslow); // jz reslow
            call(&mut d, &mut |d, cc| jcc_back(d, cc, reslow));
            d.extend([0x41, 0x53, 0x41, 0x53]); // push r11; push r11
            d.extend([0xFF, 0xD0]); // call rax
            d.extend([0x41, 0x5B, 0x41, 0x5B]); // pop r11; pop r11
            d.extend([0x4D, 0x8D, 0xAD]); // lea r13, [r13 - frame]
            d.extend(frame.wrapping_neg().to_le_bytes());
            d.extend([0x4C, 0x89, 0xDE]); // mov rsi, r11
            d.extend([0x41, 0x83, 0x3F, 0xFF]); // cmp dword ptr [r15], NO_EXIT
            jcc_back(&mut d, 0x85, exit_rsi); // jne exit (site in rsi)
            d.extend([0xE9, 0, 0, 0, 0]); // jmp done
            to_done.push(d.len());
        }
        super::RawCall {
            hot: c,
            cold: d,
            hot_to_cold: (to_cold.into_iter())
                .map(|(f, to)| match to {
                    To::Slow => (f, slow),
                    To::Exit => (f, exit),
                    To::Dispatch => (f, dispatch),
                })
                .collect(),
            cold_to_hot: to_done.into_iter().map(|f| (f, done)).collect(),
        }
    }

    /// `movabs rax, target; call rax`.
    fn call_abs(c: &mut Vec<u8>, target: u64) {
        c.extend([0x48, 0xB8]);
        c.extend(target.to_le_bytes());
        c.extend([0xFF, 0xD0]);
    }

    /// A wrapper's saves of GPRs `gprs` and xmm registers `fprs`, leaving
    /// rsp aligned for a call, and the restores and `ret` after it.
    fn saves(gprs: &[u8], fprs: &[u8]) -> (Vec<u8>, Vec<u8>) {
        let mut c = Vec::new();
        let mut r = Vec::new();
        for &g in gprs {
            if g >= 8 {
                c.push(0x41);
            }
            c.push(0x50 + (g & 7)); // push g
        }
        // Spill area for xmm registers, padded so the call site is aligned.
        let mut frame = 8 * fprs.len();
        if !(8 + 8 * gprs.len() + frame).is_multiple_of(16) {
            frame += 8;
        }
        if frame > 0 {
            c.extend([0x48, 0x83, 0xEC, frame as u8]); // sub rsp, frame
        }
        let movsd = |c: &mut Vec<u8>, op: u8, x: u8, i: usize| {
            // movsd [rsp + 8i], xmm / movsd xmm, [rsp + 8i]
            c.extend([0xF2, 0x0F, op, 0x44 | (x << 3), 0x24, (8 * i) as u8]);
        };
        for (i, &x) in fprs.iter().enumerate() {
            movsd(&mut c, 0x11, x, i);
            movsd(&mut r, 0x10, x, i);
        }
        if frame > 0 {
            r.extend([0x48, 0x83, 0xC4, frame as u8]); // add rsp, frame
        }
        for &g in gprs.iter().rev() {
            if g >= 8 {
                r.push(0x41);
            }
            r.push(0x58 + (g & 7)); // pop g
        }
        r.push(0xC3); // ret
        (c, r)
    }

    /// Apply relocation `r_type` at `buf[0..]` (the field), located at
    /// address `p`, for symbol value `s` and addend `a`. False if a
    /// pc-relative field can't reach its target (see `super::code_limit`).
    #[must_use]
    pub fn patch(buf: &mut [u8], r_type: u32, s: u64, a: i64, p: u64) -> bool {
        let v = s.wrapping_add(a as u64);
        match r_type {
            // R_X86_64_64
            1 => buf[..8].copy_from_slice(&v.to_le_bytes()),
            // R_X86_64_PC32, R_X86_64_PLT32
            2 | 4 => {
                let Ok(d) = i32::try_from(v.wrapping_sub(p) as i64) else {
                    return false;
                };
                buf[..4].copy_from_slice(&d.to_le_bytes());
            }
            // R_X86_64_32, R_X86_64_32S: operand holes. Stencils only use the
            // low 32 bits, so the same bits work for both extensions.
            10 | 11 => {
                let v = u32::try_from(v).expect("32-bit hole out of range");
                buf[..4].copy_from_slice(&v.to_le_bytes());
            }
            _ => panic!("unsupported x86-64 relocation type {r_type}"),
        }
        true
    }

    pub fn flush_icache(_mem: *const u8, _len: usize) {
        // x86 instruction caches are coherent with data writes.
    }
}

#[cfg(target_arch = "aarch64")]
mod arch {
    const R_AARCH64_ABS64: u32 = 257;
    const R_AARCH64_MOVW_UABS_G0_NC: u32 = 264;
    const R_AARCH64_MOVW_UABS_G1_NC: u32 = 266;
    const R_AARCH64_MOVW_UABS_G2_NC: u32 = 268;
    const R_AARCH64_MOVW_UABS_G3: u32 = 269;
    const R_AARCH64_ADR_PREL_PG_HI21: u32 = 275;
    const R_AARCH64_ADD_ABS_LO12_NC: u32 = 277;
    const R_AARCH64_LDST8_ABS_LO12_NC: u32 = 278;
    const R_AARCH64_TSTBR14: u32 = 279;
    const R_AARCH64_CONDBR19: u32 = 280;
    const R_AARCH64_JUMP26: u32 = 282;
    const R_AARCH64_CALL26: u32 = 283;
    const R_AARCH64_LDST16_ABS_LO12_NC: u32 = 284;
    const R_AARCH64_LDST32_ABS_LO12_NC: u32 = 285;
    const R_AARCH64_LDST64_ABS_LO12_NC: u32 = 286;
    const R_AARCH64_LDST128_ABS_LO12_NC: u32 = 299;

    pub const TRAILING_JUMP: usize = 4;
    pub const CODE_ALIGN: usize = 16;

    /// The most bytes one function's code may take (see
    /// `super::code_limit`): `b` and `bl` reach ±128 MiB (`adrp` ±4 GiB).
    pub const MAX_CODE: usize = 1 << 27;

    /// A conditional branch (`b.cond`, `cbz`; the stencils' `tbz` are
    /// widened to `b.cond` by `build.rs`) reaches ±1 MiB, and the hot
    /// code's go to the cold part, after all of it: larger code gets
    /// veneers (`super::Islands`).
    pub const SHORT_REACH: usize = 1 << 20;

    /// Bytes of [`write_jump`]'s `b`.
    pub const JUMP_LEN: usize = 4;

    /// Whether relocation `r_type` is a short branch's (19 or 14 bits).
    pub fn short_branch(r_type: u32) -> bool {
        matches!(r_type, R_AARCH64_CONDBR19 | R_AARCH64_TSTBR14)
    }

    /// Whether the branch of [`direct_call`]'s code at `code` is short:
    /// not a `b` (see [`link_raw`]).
    pub fn short_link(code: &[u8]) -> bool {
        read(code) & 0xFC00_0000 != 0x1400_0000
    }

    /// Write a `b` at `at` to `to`: false if out of reach.
    #[must_use]
    pub fn write_jump(buf: &mut [u8], at: usize, to: usize) -> bool {
        write(&mut buf[at..], 0x1400_0000);
        link_raw(buf, at, to)
    }

    /// No counting prefix on arm64 (see `count_prefix` in the parent).
    pub const COUNT_PREFIX: usize = 0;

    pub fn count_prefix(_: &mut [u8], _: *mut u64) {}

    pub fn ends_with_continue(code: &[u8], relocs: &[super::R]) -> bool {
        let n = code.len();
        n >= 4
            && relocs
                .iter()
                .any(|r| r.2 == super::Sym::Continue && r.0 as usize == n - 4 && r.1 as u32 == R_AARCH64_JUMP26)
    }

    /// The register of a slot parameter: GPR slots 0–4 are x24–x28, 5–11
    /// are x0–x6; FP slot k is d(k+1). Must match `arm64_slot_reg` in
    /// `build.rs`, which patches templates' registers by it.
    pub fn slot_reg((class, k): (char, u8)) -> u8 {
        match class {
            'f' => k + 1,
            _ if k < 5 => 24 + k,
            _ => k - 5,
        }
    }

    /// Write register `reg` into a family template's field: the 5 bits at
    /// `shift` of the instruction at `at`.
    pub fn patch_reg(buf: &mut [u8], at: usize, shift: u8, reg: u8) {
        let w = u32::from_le_bytes(buf[at..at + 4].try_into().unwrap());
        let w = (w & !(31 << shift)) | (reg as u32) << shift;
        buf[at..at + 4].copy_from_slice(&w.to_le_bytes());
    }

    /// The register number of GPR slot `k`, if the C ABI doesn't preserve
    /// it, so a runtime-call wrapper must. Slots 0–4 are x24–x28,
    /// callee-saved; slots 5–11 are x0–x6.
    pub fn caller_saved_gpr_slot(k: u8) -> Option<u8> {
        (k >= 5).then(|| k - 5)
    }

    /// The register number of GPR slot `k`: x24–x28, then x0–x6.
    pub fn slot_gpr(k: u8) -> u8 {
        slot_reg(('g', k))
    }

    /// Link a branch of [`direct_call`]'s code, once placed: the `b`,
    /// `b.cond` or `cbz` at `at` branches to `to`. False if `to` is out of
    /// its reach.
    #[must_use]
    pub fn link_raw(buf: &mut [u8], at: usize, to: usize) -> bool {
        let insn = read(&buf[at..]);
        let d = (to as i64 - at as i64) / 4;
        let patched = if insn & 0xFC00_0000 == 0x1400_0000 {
            if !(-(1 << 25)..1 << 25).contains(&d) {
                return false;
            }
            insn | (d as u32 & 0x03FF_FFFF)
        } else {
            if !(-(1 << 18)..1 << 18).contains(&d) {
                return false;
            }
            insn | (d as u32 & 0x7_FFFF) << 5
        };
        write(&mut buf[at..], patched);
        true
    }

    /// `movz`/`movk` loading the 64-bit `v` into `x{rd}`.
    fn mov64(c: &mut Vec<u32>, rd: u32, v: u64) {
        c.push(0xD280_0000 | ((v & 0xFFFF) as u32) << 5 | rd); // movz
        for hw in 1..4 {
            let part = ((v >> (16 * hw)) & 0xFFFF) as u32;
            c.push(0xF280_0000 | hw << 21 | part << 5 | rd); // movk
        }
    }

    /// `ldr x{rt}, [x{rn}, #off]` (unsigned, scaled offset).
    fn ldr(rt: u32, rn: u32, off: usize) -> u32 {
        assert!(off.is_multiple_of(8) && off < 8 * 4096);
        0xF940_0000 | ((off / 8) as u32) << 10 | rn << 5 | rt
    }

    /// A direct call without a wrapper: see the x86-64 version. Between
    /// stencils only the stencil state registers carry values (x20 `acc`,
    /// x21 `regs`, x22 the tag, x23 `ctx`, the slot registers); the
    /// callee's code may use every other register and preserves only x29
    /// and x30 (`preserve_none`), so the piece saves the link register
    /// (which `blr` overwrites) and the slot registers live after the call,
    /// GPRs `gprs` and FP registers `fprs` (d1–d7), on the native stack.
    /// The callee shares the tag and `ctx`, returns its result in x0 and
    /// leaves x21 as it found it. The site is in x9; the rare paths are in
    /// the cold part, which branches back. Branches to link are recorded at
    /// their instruction (see [`link_raw`]).
    pub fn direct_call(
        gprs: &[u8],
        fprs: &[u8],
        site: u64,
        f_off: Option<u32>,
        frame: u32,
        k: &super::DirectConsts,
    ) -> super::RawCall {
        let mut c: Vec<u32> = Vec::new();
        c.push(0xA9BF_7BFD); // stp x29, x30, [sp, #-16]!
        let n = gprs.len() + fprs.len();
        let area = (8 * n).next_multiple_of(16) as u32;
        if area > 0 {
            c.push(0xD100_03FF | area << 10); // sub sp, sp, #area
        }
        // str / ldr x or d register at [sp, #8i]
        let slot = |op: u32, r: u8, i: usize| op | (i as u32) << 10 | (31 << 5) | r as u32;
        let saves: Vec<(u32, u32, u8)> = (gprs.iter().map(|&r| (0xF900_0000, 0xF940_0000, r)))
            .chain(fprs.iter().map(|&r| (0xFD00_0000, 0xFD40_0000, r)))
            .collect();
        for (i, &(st, _, r)) in saves.iter().enumerate() {
            c.push(slot(st, r, i));
        }
        mov64(&mut c, 9, site);
        // Branches to the cold part: (instruction, where).
        #[derive(Clone, Copy)]
        enum To {
            Slow,
            Exit,
            Dispatch,
        }
        let mut to_cold: Vec<(usize, To)> = Vec::new();
        c.push(ldr(10, 9, 0)); // ldr x10, [x9]: the entry
        to_cold.push((c.len(), To::Slow));
        c.push(0xB400_000A); // cbz x10, slow
        if let Some(off) = f_off {
            c.push(ldr(16, 21, off as usize)); // ldr x16, [x21, #off]
            c.push(ldr(17, 9, k.closure)); // ldr x17, [x9, #closure]
            c.push(0xEB11_021F); // cmp x16, x17
            to_cold.push((c.len(), To::Dispatch));
            c.push(0x5400_0001); // b.ne dispatch
        }
        // The checks and the call's setup, with the site in x9 and the entry
        // in x10; `check` gets each conditional branch's condition.
        let setup = |c: &mut Vec<u32>, check: &mut dyn FnMut(&mut Vec<u32>, u32)| {
            c.push(ldr(16, 9, k.end_off)); // ldr x16, [x9, #end_off]
            c.push(0x8B15_0210); // add x16, x16, x21
            c.push(ldr(17, 9, k.stack_end)); // ldr x17, [x9, #stack_end]
            c.push(0xEB11_021F); // cmp x16, x17
            check(c, 8); // b.hi
            c.push(ldr(16, 9, k.limit)); // ldr x16, [x9, #limit]
            c.push(0xF940_0210); // ldr x16, [x16]
            c.push(0x9100_03F1); // mov x17, sp
            c.push(0xEB10_023F); // cmp x17, x16
            check(c, 3); // b.lo
            assert!(frame < 4096);
            c.push(0x9100_02B5 | frame << 10); // add x21, x21, #frame
            assert!(k.flags < 256);
            let imm9 = (k.flags as u32).wrapping_neg() & 0x1FF;
            c.push(0xF800_02BF | imm9 << 12); // stur xzr, [x21, #-flags]
            assert!(k.undefined < 1 << 16);
            c.push(0xD280_0014 | (k.undefined as u32) << 5); // mov x20, #undefined
        };
        setup(&mut c, &mut |c, cond| {
            to_cold.push((c.len(), To::Slow));
            c.push(0x5400_0000 | cond); // b.<cond> slow
        });
        c.push(0xD63F_0140); // blr x10
        c.push(0xD100_02B5 | frame << 10); // sub x21, x21, #frame
        c.push(0xB940_02F0); // ldr w16, [x23]
        c.push(0x3100_061F); // cmn w16, #1
        to_cold.push((c.len(), To::Exit));
        c.push(0x5400_0001); // b.ne exit
        let done = c.len();
        c.push(0xAA00_03F4); // mov x20, x0
        for (i, &(_, ld, r)) in saves.iter().enumerate() {
            c.push(slot(ld, r, i));
        }
        if area > 0 {
            c.push(0x9100_03FF | area << 10); // add sp, sp, #area
        }
        c.push(0xA8C1_7BFD); // ldp x29, x30, [sp], #16
        // The cold part. exit: cloison_direct_exit(regs, site, record, acc),
        // the site in x1.
        let mut d: Vec<u32> = Vec::new();
        let mut to_done = Vec::new();
        let exit = d.len();
        mov64(&mut d, 1, site);
        let exit_x1 = d.len();
        d.push(0xAA00_03E3); // mov x3, x0
        d.push(0xAA15_03E0); // mov x0, x21
        d.push(0xB940_02E2); // ldr w2, [x23]
        d.push(0x1280_0010); // mov w16, #-1
        d.push(0xB900_02F0); // str w16, [x23]
        mov64(&mut d, 16, k.exit);
        d.push(0xD63F_0200); // blr x16
        to_done.push(d.len());
        d.push(0x1400_0000); // b done
        // reslow: the site back in x9; slow: cloison_rt_call(regs, site).
        let reslow = d.len();
        mov64(&mut d, 9, site);
        let slow = d.len();
        d.push(0xAA15_03E0); // mov x0, x21
        d.push(0xAA09_03E1); // mov x1, x9
        mov64(&mut d, 16, k.call);
        d.push(0xD63F_0200); // blr x16
        to_done.push(d.len());
        d.push(0x1400_0000); // b done
        // dispatch: the callee (in x16) another closure; its site from the
        // table, if any (else reslow), called as the bound one is; an exit
        // of its callee goes through `exit` with that site.
        let dispatch = d.len();
        if f_off.is_some() {
            let back = |d: &mut Vec<u32>, op: u32, to: usize| {
                let at = d.len();
                let rel = (to as i32 - at as i32) as u32 & 0x7FFFF;
                d.push(op | rel << 5);
            };
            d.push(ldr(10, 9, k.table)); // ldr x10, [x9, #table]
            back(&mut d, 0xB400_000A, slow); // cbz x10, slow
            const { assert!(super::DISPATCH == 1024) };
            d.push(0xD340_0000 | 4 << 16 | 13 << 10 | 16 << 5 | 17); // ubfx x17, x16, #4, #10
            d.push(0xF860_7800 | 17 << 16 | 10 << 5 | 9); // ldr x9, [x10, x17, lsl #3]
            back(&mut d, 0xB400_0009, reslow); // cbz x9, reslow
            d.push(ldr(17, 9, k.closure)); // ldr x17, [x9, #closure]
            d.push(0xEB11_021F); // cmp x16, x17
            back(&mut d, 0x5400_0001, reslow); // b.ne reslow
            d.push(ldr(10, 9, 0)); // ldr x10, [x9]: the entry
            back(&mut d, 0xB400_000A, reslow); // cbz x10, reslow
            setup(&mut d, &mut |d, cond| back(d, 0x5400_0000 | cond, reslow));
            d.push(0xF81F_0FE9); // str x9, [sp, #-16]!
            d.push(0xD63F_0140); // blr x10
            d.push(0xF841_07E9); // ldr x9, [sp], #16
            d.push(0xD100_02B5 | frame << 10); // sub x21, x21, #frame
            d.push(0xAA09_03E1); // mov x1, x9
            d.push(0xB940_02F0); // ldr w16, [x23]
            d.push(0x3100_061F); // cmn w16, #1
            back(&mut d, 0x5400_0001, exit_x1); // b.ne exit (site in x1)
            to_done.push(d.len());
            d.push(0x1400_0000); // b done
        }
        let bytes = |c: &[u32]| c.iter().flat_map(|i| i.to_le_bytes()).collect::<Vec<u8>>();
        super::RawCall {
            hot: bytes(&c),
            cold: bytes(&d),
            hot_to_cold: (to_cold.into_iter())
                .map(|(at, to)| {
                    let to = match to {
                        To::Slow => slow,
                        To::Exit => exit,
                        To::Dispatch => dispatch,
                    };
                    (4 * at, 4 * to)
                })
                .collect(),
            cold_to_hot: to_done.into_iter().map(|at| (4 * at, 4 * done)).collect(),
        }
    }

    /// A runtime-call wrapper (see `rt_call!` in `stencils/stencils.rs`):
    /// called with `bl` and the arguments in x8 and x9, it saves GPRs `gprs`
    /// and FP registers `fprs` (d0–d7), calls the C function `target` (with
    /// `frame`, the frame register x21 as its third argument: see
    /// [`super::takes_frame`]), restores them and returns the result in x8.
    /// Position-independent; the target address is a literal after the code.
    pub fn runtime_wrapper(target: u64, frame: bool, gprs: &[u8], fprs: &[u8]) -> Vec<u8> {
        let (mut c, restore) = saves(gprs, fprs);
        c.push(0xAA08_03E0); // mov x0, x8
        c.push(0xAA09_03E1); // mov x1, x9
        if frame {
            c.push(0xAA15_03E2); // mov x2, x21
        }
        let call = c.len();
        c.push(0); // ldr x16, literal (patched below)
        c.push(0xD63F_0200); // blr x16
        c.push(0xAA00_03E8); // mov x8, x0
        c.extend(restore);
        with_literals(c, &[(call, target)])
    }

    /// The wrapper for `cloison_rt_enter`, doing its work inline: see the
    /// x86-64 version. Besides the slot registers saved as for any runtime
    /// call, it saves the C ABI's callee-saved registers the caller may
    /// rely on and the callee's code may use (`preserve_none` preserves
    /// only x29 and x30): x19, x21 (`regs`), x24–x28 and d8–d15; `acc`
    /// (x20) is declared clobbered by `call_direct`.
    pub fn enter_wrapper(gprs: &[u8], fprs: &[u8], k: &super::EnterConsts) -> Vec<u8> {
        let ldr_x16_x9 = |off: usize| {
            assert!(off.is_multiple_of(8) && off < 8 * 4096);
            0xF940_0130 | ((off / 8) as u32) << 10
        };
        let (mut c, restore) = saves(gprs, fprs);
        c.push(ldr_x16_x9(k.limit)); // ldr x16, [x9, #limit]
        c.push(0xF940_0210); // ldr x16, [x16]
        c.push(0x9100_03F1); // mov x17, sp
        c.push(0xEB10_023F); // cmp x17, x16
        let to_slow = c.len();
        c.push(0x5400_0003); // b.lo slow
        c.push(0xD102_03FF); // sub sp, sp, #128
        let pairs = [
            0xA900_57F3u32, // stp x19, x21, [sp]
            0xA901_67F8,    // stp x24, x25, [sp, #16]
            0xA902_6FFA,    // stp x26, x27, [sp, #32]
            0xA903_27FC,    // stp x28, x9, [sp, #48]
            0x6D04_27E8,    // stp d8, d9, [sp, #64]
            0x6D05_2FEA,    // stp d10, d11, [sp, #80]
            0x6D06_37EC,    // stp d12, d13, [sp, #96]
            0x6D07_3FEE,    // stp d14, d15, [sp, #112]
        ];
        c.extend(pairs);
        c.push(ldr_x16_x9(k.frame)); // ldr x16, [x9, #frame]
        c.push(0x8B10_0D15); // add x21, x8, x16, lsl #3
        assert!(k.flags < 256);
        let imm9 = (k.flags as u32).wrapping_neg() & 0x1FF;
        c.push(0xF800_02BF | imm9 << 12); // stur xzr, [x21, #-flags]
        assert!(k.undefined < 1 << 16);
        c.push(0xD280_0014 | (k.undefined as u32) << 5); // mov x20, #undefined
        c.push(0xF940_0130); // ldr x16, [x9]
        c.push(0xD63F_0200); // blr x16
        c.extend(pairs.map(|p| p | 1 << 22)); // ldp, the same
        c.push(0x9102_03FF); // add sp, sp, #128
        c.push(0xAA00_03E8); // mov x8, x0
        c.push(0xB940_02F0); // ldr w16, [x23]
        c.push(0x3100_061F); // cmn w16, #1
        let to_exit = c.len();
        c.push(0x5400_0001); // b.ne exit
        let done = c.len();
        c.extend(restore);
        let branch = |c: &mut Vec<u32>, from: usize, to: usize, bits: u32, shift: u32| {
            let d = (to as i64 - from as i64) as u32 & ((1 << bits) - 1);
            c[from] |= d << shift;
        };
        // exit: cloison_direct_exit(regs, site, record, acc).
        let at = c.len();
        branch(&mut c, to_exit, at, 19, 5);
        c.push(0xAA15_03E0); // mov x0, x21
        c.push(0xAA09_03E1); // mov x1, x9
        c.push(0x2A10_03E2); // mov w2, w16
        c.push(0xAA08_03E3); // mov x3, x8
        c.push(0x1280_0010); // mov w16, #-1
        c.push(0xB900_02F0); // str w16, [x23]
        let exit = c.len();
        c.push(0); // ldr x16, literal
        c.push(0xD63F_0200); // blr x16
        c.push(0xAA00_03E8); // mov x8, x0
        let at = c.len();
        c.push(0x1400_0000); // b done
        branch(&mut c, at, done, 26, 0);
        // slow: cloison_rt_call(regs, site).
        let at = c.len();
        branch(&mut c, to_slow, at, 19, 5);
        c.push(0xAA08_03E0); // mov x0, x8
        c.push(0xAA09_03E1); // mov x1, x9
        let call = c.len();
        c.push(0); // ldr x16, literal
        c.push(0xD63F_0200); // blr x16
        c.push(0xAA00_03E8); // mov x8, x0
        let at = c.len();
        c.push(0x1400_0000); // b done
        branch(&mut c, at, done, 26, 0);
        with_literals(c, &[(exit, k.exit), (call, k.call)])
    }

    /// A wrapper's frame and saves of GPRs `gprs` and FP registers `fprs`,
    /// and the restores and `ret` after its call.
    fn saves(gprs: &[u8], fprs: &[u8]) -> (Vec<u32>, Vec<u32>) {
        let mut c: Vec<u32> = Vec::new();
        let mut r: Vec<u32> = Vec::new();
        c.push(0xA9BF_7BFD); // stp x29, x30, [sp, #-16]!
        c.push(0x9100_03FD); // mov x29, sp
        let n = gprs.len() + fprs.len();
        let frame = (8 * n).next_multiple_of(16) as u32;
        if frame > 0 {
            c.push(0xD100_03FF | frame << 10); // sub sp, sp, #frame
        }
        // str / ldr x or d register at [sp, #8i]
        let slot = |op: u32, r: u8, i: usize| op | (i as u32) << 10 | (31 << 5) | r as u32;
        let saves = gprs.iter().map(|&r| (0xF900_0000, 0xF940_0000, r));
        let saves = saves.chain(fprs.iter().map(|&r| (0xFD00_0000, 0xFD40_0000, r)));
        for (i, (st, ld, g)) in saves.enumerate() {
            c.push(slot(st, g, i));
            r.push(slot(ld, g, i));
        }
        if frame > 0 {
            r.push(0x9100_03FF | frame << 10); // add sp, sp, #frame
        }
        r.push(0xA8C1_7BFD); // ldp x29, x30, [sp], #16
        r.push(0xD65F_03C0); // ret
        (c, r)
    }

    /// Code `c` as bytes, followed by 64-bit literals, each loaded into x16
    /// by the `ldr` (literal) placeholder at its index.
    fn with_literals(mut c: Vec<u32>, lits: &[(usize, u64)]) -> Vec<u8> {
        for (k, &(at, _)) in lits.iter().enumerate() {
            let lit = c.len() + 2 * k;
            c[at] = 0x5800_0010 | ((lit - at) as u32) << 5;
        }
        let mut bytes: Vec<u8> = c.iter().flat_map(|i| i.to_le_bytes()).collect();
        for &(_, v) in lits {
            bytes.extend(v.to_le_bytes());
        }
        bytes
    }

    fn read(buf: &[u8]) -> u32 {
        u32::from_le_bytes(buf[..4].try_into().unwrap())
    }

    fn write(buf: &mut [u8], insn: u32) {
        buf[..4].copy_from_slice(&insn.to_le_bytes());
    }

    /// A pc-relative branch displacement in instructions, checked to fit
    /// `bits` signed bits: `None` if it doesn't.
    fn branch_disp(v: u64, p: u64, bits: u32) -> Option<u32> {
        let d = v.wrapping_sub(p) as i64;
        assert!(d & 3 == 0, "misaligned branch target");
        let d = d >> 2;
        let limit = 1i64 << (bits - 1);
        (-limit..limit).contains(&d).then_some((d as u32) & ((1 << bits) - 1))
    }

    /// Apply relocation `r_type` at `buf[0..]` (the field), located at
    /// address `p`, for symbol value `s` and addend `a`. False if a
    /// pc-relative field can't reach its target (see `super::code_limit`).
    #[must_use]
    pub fn patch(buf: &mut [u8], r_type: u32, s: u64, a: i64, p: u64) -> bool {
        let v = s.wrapping_add(a as u64);
        match r_type {
            R_AARCH64_ABS64 => buf[..8].copy_from_slice(&v.to_le_bytes()),
            // movz / movk: imm16 at [20:5], bits 0–15, 16–31, 32–47 or 48–63
            // of the value.
            R_AARCH64_MOVW_UABS_G0_NC
            | R_AARCH64_MOVW_UABS_G1_NC
            | R_AARCH64_MOVW_UABS_G2_NC
            | R_AARCH64_MOVW_UABS_G3 => {
                let shift = match r_type {
                    R_AARCH64_MOVW_UABS_G0_NC => 0,
                    R_AARCH64_MOVW_UABS_G1_NC => 16,
                    R_AARCH64_MOVW_UABS_G2_NC => 32,
                    _ => 48,
                };
                let imm16 = ((v >> shift) & 0xFFFF) as u32;
                write(buf, (read(buf) & !(0xFFFF << 5)) | imm16 << 5);
            }
            R_AARCH64_JUMP26 | R_AARCH64_CALL26 | R_AARCH64_CONDBR19 | R_AARCH64_TSTBR14 => {
                let (bits, mask, shift) = match r_type {
                    R_AARCH64_CONDBR19 => (19, 0x7FFFF, 5),
                    R_AARCH64_TSTBR14 => (14, 0x3FFF, 5),
                    _ => (26, 0x03FF_FFFF, 0),
                };
                let Some(d) = branch_disp(v, p, bits) else {
                    return false;
                };
                write(buf, (read(buf) & !(mask << shift)) | d << shift);
            }
            R_AARCH64_ADR_PREL_PG_HI21 => {
                let pages = ((v & !0xFFF) as i64 - (p & !0xFFF) as i64) >> 12;
                if !(-(1 << 20)..(1 << 20)).contains(&pages) {
                    return false;
                }
                let (lo, hi) = ((pages as u32) & 3, ((pages as u32) >> 2) & 0x7FFFF);
                write(buf, (read(buf) & !(3 << 29 | 0x7FFFF << 5)) | lo << 29 | hi << 5);
            }
            R_AARCH64_ADD_ABS_LO12_NC => {
                write(buf, (read(buf) & !(0xFFF << 10)) | ((v as u32 & 0xFFF) << 10));
            }
            R_AARCH64_LDST8_ABS_LO12_NC
            | R_AARCH64_LDST16_ABS_LO12_NC
            | R_AARCH64_LDST32_ABS_LO12_NC
            | R_AARCH64_LDST64_ABS_LO12_NC
            | R_AARCH64_LDST128_ABS_LO12_NC => {
                let scale = match r_type {
                    R_AARCH64_LDST8_ABS_LO12_NC => 0,
                    R_AARCH64_LDST16_ABS_LO12_NC => 1,
                    R_AARCH64_LDST32_ABS_LO12_NC => 2,
                    R_AARCH64_LDST64_ABS_LO12_NC => 3,
                    _ => 4,
                };
                // The hole's whole value (an offset, not an address's low 12
                // bits): `imm12`, scaled by the access size.
                assert!(v.is_multiple_of(1 << scale), "misaligned imm12 offset");
                let imm12 = v >> scale;
                assert!(imm12 < 1 << 12, "imm12 offset {v:#x} out of range");
                write(buf, (read(buf) & !(0xFFF << 10)) | (imm12 as u32) << 10);
            }
            _ => panic!("unsupported AArch64 relocation type {r_type}"),
        }
        true
    }

    #[cfg(target_os = "macos")]
    pub fn flush_icache(mem: *const u8, len: usize) {
        // The system's own cache maintenance (libkern/OSCacheControl.h).
        unsafe extern "C" {
            fn sys_icache_invalidate(start: *const core::ffi::c_void, len: usize);
        }
        unsafe { sys_icache_invalidate(mem.cast(), len) }
    }

    #[cfg(not(target_os = "macos"))]
    pub fn flush_icache(mem: *const u8, len: usize) {
        // Clean the data cache to the point of unification, then invalidate
        // the instruction cache, line by line (CTR_EL0 gives line sizes).
        unsafe {
            let ctr: u64;
            core::arch::asm!("mrs {}, ctr_el0", out(reg) ctr);
            let dline = 4usize << ((ctr >> 16) & 0xF);
            let iline = 4usize << (ctr & 0xF);
            let (start, end) = (mem as usize, mem as usize + len);
            let mut a = start & !(dline - 1);
            while a < end {
                core::arch::asm!("dc cvau, {}", in(reg) a);
                a += dline;
            }
            core::arch::asm!("dsb ish");
            let mut a = start & !(iline - 1);
            while a < end {
                core::arch::asm!("ic ivau, {}", in(reg) a);
                a += iline;
            }
            core::arch::asm!("dsb ish", "isb");
        }
    }
}

// ---- Executable memory ----

/// An anonymous RW mapping, made RX by [`ExecMem::seal`].
/// Executable memory: pages of a reserved range, never reused for other
/// code once freed. Code mapped where freed code was ran up to a third
/// slower in some runs (frontend stalls, 13-missing-arguments' recompile
/// landing on its first version's page: 46M or 61M cycles from one run to
/// the next), as if the CPU kept state for the old code.
///
/// Each piece of code has pages of its own, but starts where the one before
/// it ended within a page (`EXEC_RANGE`'s offset), so consecutive pieces
/// use the instruction cache's sets as if they were packed. Starting each
/// at a page boundary put every piece's first lines (the entry, its
/// `cloison_rt_enter` wrapper) in the same few sets: on DeltaBlue, any change
/// to code size moved which of them conflicted, up to twice the L1i misses
/// and 3% of the cycles.
struct ExecMem {
    /// Where the code starts, `offset` bytes into the pages.
    ptr: *mut u8,
    len: usize,
    offset: usize,
}

/// Measuring: `CLOISON_CODE_SHIFT=<bytes>` (0 to 63) starts every piece that
/// much past where it would, to sample how alignment alone moves a
/// benchmark: on DeltaBlue, builds running the same instructions differ by
/// up to 3% in cycles as the hot code's alignment changes.
fn code_shift() -> usize {
    static SHIFT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *SHIFT.get_or_init(|| std::env::var("CLOISON_CODE_SHIFT").ok().and_then(|s| s.parse().ok()).unwrap_or(0) % 64)
}

/// The reserved range code is carved from: (next free address, end, the
/// next piece's offset into its first page).
static EXEC_RANGE: std::sync::Mutex<(usize, usize, usize)> = std::sync::Mutex::new((0, 0, 0));
const EXEC_RESERVE: usize = 1 << 30;

impl ExecMem {
    fn new(len: usize) -> Self {
        let len = len.max(1);
        let mut range = EXEC_RANGE.lock().unwrap();
        let offset = range.2 + code_shift();
        let page = page_size();
        let pages = (offset + len).next_multiple_of(page);
        if range.1 - range.0 < pages {
            let size = EXEC_RESERVE.max(pages);
            let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
            let base = unsafe { libc::mmap(std::ptr::null_mut(), size, libc::PROT_NONE, flags, -1, 0) };
            assert!(base != libc::MAP_FAILED, "mmap failed");
            (range.0, range.1) = (base as usize, base as usize + size);
        }
        let start = range.0 as *mut u8;
        range.0 += pages;
        range.2 = (offset + len).next_multiple_of(64) % page;
        let r = unsafe { libc::mprotect(start.cast(), pages, libc::PROT_READ | libc::PROT_WRITE) };
        assert_eq!(r, 0, "mprotect failed");
        ExecMem { ptr: unsafe { start.add(offset) }, len, offset }
    }

    #[expect(clippy::disallowed_methods, reason = "the JIT's executable memory, not the heap")]
    fn bytes(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }

    /// The pages: their start and length.
    fn pages(&self) -> (*mut u8, usize) {
        let start = unsafe { self.ptr.sub(self.offset) };
        let len = (self.offset + self.len).next_multiple_of(page_size());
        (start, len)
    }

    fn seal(&mut self) {
        arch::flush_icache(self.ptr, self.len);
        let (start, len) = self.pages();
        let r = unsafe { libc::mprotect(start.cast(), len, libc::PROT_READ | libc::PROT_EXEC) };
        assert_eq!(r, 0, "mprotect failed");
    }
}

impl Drop for ExecMem {
    /// The pages go back to the system; their addresses stay reserved.
    fn drop(&mut self) {
        let (start, len) = self.pages();
        unsafe {
            libc::madvise(start.cast(), len, libc::MADV_DONTNEED);
            libc::mprotect(start.cast(), len, libc::PROT_NONE);
        }
    }
}

// ---- Decoding ----

/// The frame and bytecode offset of the load a hoisted check checked for
/// (see [`Insn::hoisted`]), or none: five bytes, where an `Option` of the
/// pair takes twelve of every instruction.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(Rust, packed)]
struct Hoisted {
    pc: u32,
    frame: u8,
}

impl Hoisted {
    const NONE: Hoisted = Hoisted { pc: u32::MAX, frame: 0 };

    fn at(frame: u8, pc: u32) -> Hoisted {
        debug_assert!(pc != u32::MAX);
        Hoisted { pc, frame }
    }

    fn get(self) -> Option<(u8, u32)> {
        (self.pc != u32::MAX).then_some((self.frame, self.pc))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Insn {
    /// Bytecode offset, in the code of frame `frame`.
    pc: usize,
    op: Op,
    /// `cloison_hole_imm`: the immediate operand (1 for `inc`; a call's
    /// argument count).
    imm: i32,
    /// `cloison_hole_reg`: the register operand, if any (a call's callee,
    /// `Mov`'s source).
    reg: u8,
    /// A second register operand: a call's argument window, `Mov`'s
    /// destination.
    reg2: u8,
    /// Instruction index of the jump target, if any.
    target: usize,
    /// Not compiled: the code exits to the interpreter before it (see
    /// [`JitFunction::for_vm`]).
    bail: bool,
    /// The (inlined) frame the instruction belongs to; 0 is the function
    /// compiled. See [`lower`].
    frame: u8,
    /// A call's inline-cache slot.
    ic: u32,
    /// For a guard [`lower`] adds before an inlined call: the function the
    /// callee register must hold (and `op` is `Nop`). A closure whose
    /// code runs past it (inlined, called directly, jumped to by a self
    /// tail call) is kept by the lowering (`Heap::keep`), which pins it
    /// too: versions compiled from it later compare with its address,
    /// which nothing updates. (A polymorphic call's case calling
    /// through the runtime calls what the register holds: a function
    /// at a dead one's address only takes that case.) A native's is the
    /// VM's; a code's, with `CODE_GUARD` or `CALL_CODE_GUARD`, lives while
    /// the lowering's frames or sites name it.
    guard: u64,
    /// The guard is before a self tail call (see `Lowering::tail_call`):
    /// the frame must not be a `new` one, either.
    tail: bool,
    /// The guard is a case of a polymorphic inlined call, not the last:
    /// on a mismatch it jumps to `target`, the next case, instead of
    /// exiting (see `Lowering::inline_poly`).
    next_case: bool,
    /// For a `Nop` [`lower`] adds in a case of a polymorphic inlined call:
    /// the register operand is known to hold an object of this shape there
    /// (see `Lowering::receiver_shapes`); no code.
    assume: u64,
    /// The guard (`guard`) is on the receiver's shape, not the callee: a
    /// case of a polymorphic inlined call whose callee load was dropped
    /// (see `Lowering::inline_poly`); `guard` 1 is the receiver's cell
    /// check before the cases.
    on_shape: bool,
    /// For a `Nop` [`lower`] adds before an inlined constructor (with
    /// `guard` its function): the `CallSite` whose `ctor` allocates `this`
    /// (into `acc`); see `Lowering::inline_construct`.
    alloc: u64,
    /// A call [`lower`] compiles as `Array.prototype.push` (1) or `pop`
    /// (2) of its receiver, `String.prototype.charCodeAt` (4) or
    /// `String.fromCharCode` (5), `Math.sqrt` (6), `Math.pow` (7),
    /// `Math.max` (8) or `Math.min` (9) of two, after a guard on the callee.
    /// (3: see `scalar_replace`.) A `CreateArguments` of an inlined frame
    /// (10) makes the frame's `arguments` from the array of its call's
    /// arguments in `acc` (see `Prop::ArgumentsOf`). `Math.abs` (12). A
    /// leaf native (`Code::leaf`: `Math.floor`, `Math.sin`, …) of one
    /// argument (13), called directly (see `Prop::Leaf`), a `Call` or a
    /// `CallUndefined` (`isNaN(x)`); of two (14: `Math.atan2`); one of a
    /// receiver and an argument (15, `Code::leaf_this`: `Map.prototype.
    /// has`, `codePointAt`); `Math.imul` (16); one of a receiver and at
    /// most one argument that may allocate (17, `Code::alloc_this`:
    /// `Set.prototype.add`, `trim`), its argument `undefined` if none.
    native: u8,
    /// For a `push` (`native` 1): onto an array this code made, not a
    /// call in the program. An array literal's element (`PushLiteral`,
    /// which `decode` makes a `Call`) or an inlined frame's `arguments`
    /// object's (`CreateArguments` in `lower`). Its callee and receiver
    /// are both the array's register (there is no callee to guard and no
    /// inline cache), and its element is in `acc`, never in its window: it
    /// reads the array's register alone (`call_reads`). This flag, not
    /// `reg == reg2`, tells it from a real `a.push(v)` inlined (the
    /// method's register then a register of its own, its window the
    /// receiver and the argument), which nothing guarantees never to share
    /// a register.
    own_push: bool,
    /// For a `GetNamed`: only its receiver's shape check, the value unused
    /// (a proven callee's load; see `Lowering::drop_callee_load`). For the
    /// `Star` of that value: no code (analyses still see the register
    /// overwritten, by something not an object they track).
    check_only: bool,
    /// For a `check_only` `GetNamed` standing for a `SetNamed` whose
    /// setter is called (see `Lowering::accessor`): an exit resumes at the
    /// store, which takes `acc`, so it reads `acc` and leaves it.
    store_check: bool,
    /// For a `push` or `pop` whose callee's load was dropped: the callee,
    /// which an exit before it stores to the callee's register (the
    /// interpreter makes the call again).
    exit_const: u64,
    /// An `AddSmi` decoded from `SubSmi`: on numbers `x - k` is `x + -k`,
    /// but not on other values (`"12" - 1`), so its generic case subtracts.
    sub: bool,
    /// A check [`hoist_guards`] moved before a loop: the frame and bytecode
    /// offset of the load it checked for.
    hoisted: Hoisted,
    /// A call through `f.call(that, …)` whose `that` may be `undefined` or
    /// `null`, which the callee would see as the global object: not the
    /// caller's own `this` (see [`Lowering::nullable_this`]).
    nullable_this: bool,
    /// A `Call` whose receiver is its sloppy frame's `this`, so an object
    /// (see [`Lowering::receiver_is_object`]).
    this_object: bool,
    /// A `Call` decoded from `CallApplyArguments` (`g.apply(x, arguments)`
    /// with the frame's arguments), its window `g` and `x` (`imm` 1): made
    /// through the runtime, which reads the arguments from the frame's
    /// header. A function with one isn't inlined or called directly
    /// (frames without a header).
    forward: bool,
    /// A `TestIn` decoded from `DeleteProperty` (1; `reg` the object, the
    /// key in `acc`, as `TestIn`'s operands) or `DeleteGlobal` (2; `reg`
    /// 0, unused): through the runtime, after which no object's shape is
    /// known, and which code moved or reused across it must not cross, as
    /// a call (see `delete_m` in the stencils).
    delete: u8,
    /// A `TestIn` decoded from `ForInHas` (`reg` the key, the object in
    /// `acc`): whether `for … in` still visits the key, through the
    /// runtime (`for_in_has_m`), which runs no user code.
    for_in: bool,
    /// A `Nop` [`lower`] adds before the `Return` of a function whose
    /// registers closures capture: its open upvalues closed.
    close: bool,
    /// A named load whose cache missed in compiled code before: a miss
    /// goes through the runtime and on, instead of exiting (see
    /// [`SOFT_EXITS`]).
    soft: bool,
    /// A `Construct` the lowering made of `super(…)` (`super_call_n`):
    /// its callee the parent constructor, `new.target` and `this` in the
    /// two registers after it, its window the arguments (see
    /// [`Lowering::super_call`]).
    superc: bool,
}

impl Insn {
    fn falls_through(&self) -> bool {
        !self.bail && !matches!(self.op, Op::Jump | Op::Return)
    }

    fn jumps(&self) -> bool {
        !self.bail
            && matches!(
                self.op,
                Op::Jump | Op::JumpIfTrue | Op::JumpIfFalse | Op::JumpIfToBooleanTrue | Op::JumpIfToBooleanFalse
            )
            || !self.bail && is_compare_jump(self.op)
            || !self.bail && self.next_case
    }

    /// An inlined native taking its argument in `acc` (`push`,
    /// `charCodeAt`, `fromCharCode`, `Math.sqrt`, `Math.abs`, `Math.pow`'s
    /// exponent, a leaf native's; see [`Insn::native`]), or an inlined
    /// frame's `arguments`
    /// made from an array.
    fn takes_acc(&self) -> bool {
        matches!(self.native, 1 | 4 | 5 | 6 | 7 | 8 | 9 | 10 | 12..=17) || self.store_check
    }

    fn reads_reg(&self) -> bool {
        self.guard != 0
            // (An `assume` refines its register's copies: they must still
            // be its copies there.)
            || self.assume != 0
            || !self.bail
                && matches!(
                    self.op,
                    Op::Ldar
                        | Op::Star
                        | Op::Add
                        | Op::Sub
                        | Op::Mul
                        | Op::Div
                        | Op::Mod
                        | Op::BitAnd
                        | Op::BitOr
                        | Op::BitXor
                        | Op::ShiftLeft
                        | Op::ShiftRight
                        | Op::ShiftRightLogical
                        | Op::JumpIfLess
                        | Op::JumpIfLessEqual
                        | Op::JumpIfGreater
                        | Op::JumpIfGreaterEqual
                        | Op::TestLessThan
                        | Op::TestGreaterThan
                        | Op::TestLessThanOrEqual
                        | Op::TestGreaterThanOrEqual
                        | Op::TestEqual
                        | Op::TestStrictEqual
                        | Op::TestInstanceOf
                        | Op::TestIn
                        | Op::GetNamed
                        | Op::SetNamed
                        | Op::GetKeyed
                        | Op::SetKeyed
                )
    }

    fn is_call(&self) -> bool {
        matches!(self.op, Op::Call | Op::CallUndefined | Op::Construct)
    }

    /// An `Intrinsic` (one of `intrinsics::runs_compiled`), `IteratorOpen`
    /// or `IteratorNext` that compiled code makes through the runtime
    /// (`rt_intrinsic`), as a `CallUndefined` whose callee is the first
    /// register of its window: what to run in `ic`, the window `reg2` and
    /// `imm` registers long. It may run any JS, as a call, and leaves
    /// after it on an error.
    fn rt_intrinsic(&self) -> bool {
        self.native == 11
    }

    /// A call compiled as one of the natives `lower` inlines or calls
    /// directly, after its callee's guard (unless proven) and its
    /// argument's load, at its place: the instruction an exit there is
    /// counted to (see [`Snapshot::exit_at`]).
    fn inlined_native(&self) -> bool {
        matches!(self.op, Op::Call | Op::CallUndefined) && self.native != 0 && !self.own_push && !self.rt_intrinsic()
    }

    /// The first of the two registers of `IteratorOpen`'s state, if the
    /// instruction writes them in memory, through the runtime (see
    /// [`Insn::rt_intrinsic`]): `IteratorOpen`, `IteratorNext` or
    /// `pattern_skip`. They stay in memory, typed `Any` and copies of no
    /// other, as registers closures capture are.
    fn state_regs(&self) -> Option<usize> {
        let steps = self.ic == RT_ITERATOR_OPEN
            || self.ic == RT_ITERATOR_NEXT
            || self.ic < 256 && crate::intrinsics::steps_state(self.ic as u8);
        (self.rt_intrinsic() && !self.bail && steps).then_some(self.reg as usize)
    }

    /// The registers a call reads: the callee and the argument window
    /// (receiver first, for `Call`). A `push` onto an array this code made
    /// ([`Insn::own_push`]) reads the array's register alone: its element
    /// is in `acc`, and the register after it is no argument (it may be a
    /// variable not written yet, whose stale value nothing may look at).
    fn call_reads(&self) -> impl Iterator<Item = usize> {
        let n = if self.own_push { 0 } else { self.imm as usize + usize::from(self.op == Op::Call) };
        let (f, w) = (self.reg as usize, self.reg2 as usize);
        // (`super(…)`'s `new.target` and `this` too, after its callee.)
        let extra = if self.superc { f + 1..f + 3 } else { 0..0 };
        std::iter::once(f).chain(extra).chain(w..w + n)
    }

    /// What an exit before it records: its frame and bytecode offset
    /// (below 2^22; see [`AFTER_CALL`] and [`BAD_RESULT`]).
    fn exit_record(&self) -> i32 {
        debug_assert!(self.pc < 1 << 21);
        ((self.frame as u32) << 24 | self.pc as u32) as i32
    }

    /// Whether it is a property access, whose stencil exits when the
    /// receiver's shape isn't the one its inline cache held.
    fn is_property(&self) -> bool {
        matches!(self.op, Op::GetNamed | Op::SetNamed | Op::LdaGlobal | Op::StaGlobal | Op::GetKeyed | Op::SetKeyed)
    }

    /// Whether it reads the register operand's value (`star` only writes it).
    /// The frame whose feedback (inline caches, names) the instruction's
    /// `ic` indexes: its own, or for a load moved out of a loop (in the
    /// frame the loop is in, see `hoist_loads`) the one it was moved from.
    fn ic_frame(&self) -> usize {
        match (self.op, self.hoisted.get()) {
            (Op::GetNamed, Some((f, _))) => f as usize,
            _ => self.frame as usize,
        }
    }

    fn uses_reg_value(&self) -> bool {
        self.reads_reg() && self.op != Op::Star
    }
}

/// The compare-and-jumps (plain forms): `acc OP r` or `acc OP imm`.
fn is_compare_jump(op: Op) -> bool {
    matches!(
        op,
        Op::JumpIfLess
            | Op::JumpIfLessSmi
            | Op::JumpIfLessEqual
            | Op::JumpIfGreater
            | Op::JumpIfGreaterEqual
            | Op::JumpIfLessEqualSmi
            | Op::JumpIfGreaterSmi
            | Op::JumpIfGreaterEqualSmi
            | Op::JumpIfStrictEqualSmi
    )
}

/// Decode `code`. With `vm`, instructions the JIT doesn't compile are
/// marked `bail`; otherwise they're an error.
fn decode(code: &[u8], vm: bool) -> Vec<Insn> {
    let imm_at = |at: usize| i32::from_le_bytes(code[at..at + 4].try_into().unwrap());
    let mut starts = HashMap::default();
    let mut raw = Vec::with_capacity(code.len() / 2);
    let mut pc = 0;
    while pc < code.len() {
        let op = Op::from_u8(code[pc]).unwrap_or_else(|| panic!("bad opcode {} at {pc}", code[pc]));
        starts.insert(pc, raw.len());
        // Loop opcodes only count iterations in the interpreter.
        raw.push((pc, op.plain()));
        pc += op.size();
    }
    assert_eq!(pc, code.len(), "truncated instruction");
    let index_of = |pc: usize, off: i32| {
        let to = pc.checked_add_signed(off as isize).expect("jump out of range");
        *starts.get(&to).unwrap_or_else(|| panic!("jump into the middle of an instruction at {to}"))
    };
    let mut insns: Vec<Insn> = raw
        .into_iter()
        .map(|(pc, op)| {
            let (mut imm, mut reg, mut target, mut bail) = (0, 0, 0, false);
            let (mut reg2, mut ic) = (0, 0);
            // On numbers `x - k` is `x + -k`, so `SubSmi` shares every
            // typed `AddSmi` stencil and fusion (but for k = INT32_MIN).
            let mut sub = false;
            let mut forward = false;
            let mut delete = 0;
            let mut for_in = false;
            // `PushLiteral`: a `push` onto the literal's array (see
            // `Insn::native`, `Insn::own_push`).
            let mut native = 0;
            let op = match op {
                Op::PushLiteral if vm => {
                    native = 1;
                    Op::Call
                }
                // Through the runtime, as a call (`Insn::rt_intrinsic`).
                Op::Intrinsic if vm && crate::intrinsics::runs_compiled(code[pc + 1]) && code[pc + 3] > 0 => {
                    native = 11;
                    Op::CallUndefined
                }
                Op::IteratorOpen | Op::IteratorNext if vm => {
                    native = 11;
                    Op::CallUndefined
                }
                Op::DeleteProperty if vm => {
                    delete = 1;
                    Op::TestIn
                }
                Op::DeleteGlobal if vm => {
                    delete = 2;
                    Op::TestIn
                }
                Op::ForInHas if vm => {
                    for_in = true;
                    Op::TestIn
                }
                Op::SubSmi if imm_at(pc + 1) != i32::MIN => {
                    imm = -imm_at(pc + 1);
                    sub = true;
                    Op::AddSmi
                }
                // (`SubSmi 1`, a BigInt apart: where the runtime meets
                // one, the interpreter redoes the instruction.)
                Op::Dec => {
                    imm = -1;
                    sub = true;
                    Op::AddSmi
                }
                Op::ToNumeric => Op::ToNumber,
                Op::CallApplyArguments if vm => {
                    forward = true;
                    Op::Call
                }
                // (`typeof g`'s load: its cache is `LdaGlobal`'s, and
                // compiled code leaves where that misses, where the
                // interpreter gives `undefined` for a missing global.)
                Op::LdaGlobalInsideTypeof if vm => Op::LdaGlobal,
                op => op,
            };
            match op {
                Op::LdaSmi => imm = imm_at(pc + 1),
                // (A `SubSmi`'s negated immediate is already in `imm`.)
                Op::AddSmi if code[pc] == Op::AddSmi as u8 => imm = imm_at(pc + 1),
                Op::AddSmi => {}
                Op::Inc => imm = 1,
                Op::Ldar | Op::Star | Op::Add => reg = code[pc + 1],
                Op::JumpIfLess | Op::JumpIfLessEqual | Op::JumpIfGreater | Op::JumpIfGreaterEqual => {
                    (reg, target) = (code[pc + 1], index_of(pc, imm_at(pc + 2)))
                }
                // (`delete g`: no register; `reg` 0, unused.)
                Op::TestIn if delete == 2 => {}
                Op::JumpIfLessSmi
                | Op::JumpIfLessEqualSmi
                | Op::JumpIfGreaterSmi
                | Op::JumpIfGreaterEqualSmi
                | Op::JumpIfStrictEqualSmi => (imm, target) = (imm_at(pc + 1), index_of(pc, imm_at(pc + 5))),
                Op::Jump | Op::JumpIfTrue | Op::JumpIfFalse | Op::JumpIfToBooleanTrue | Op::JumpIfToBooleanFalse => {
                    target = index_of(pc, imm_at(pc + 1))
                }
                Op::ModSmi
                | Op::BitAndSmi
                | Op::BitOrSmi
                | Op::TestEqualSmi
                | Op::MulSmi
                | Op::DivSmi
                | Op::ShiftLeftSmi
                | Op::ShiftRightSmi
                | Op::ShiftRightLogicalSmi => imm = imm_at(pc + 1),
                Op::TestLessThan
                | Op::TestEqual
                | Op::TestGreaterThan
                | Op::TestLessThanOrEqual
                | Op::TestGreaterThanOrEqual
                | Op::TestStrictEqual
                | Op::TestInstanceOf
                | Op::TestIn
                | Op::Sub
                | Op::Mul
                | Op::Div
                | Op::Mod
                | Op::BitAnd
                | Op::BitOr
                | Op::BitXor
                | Op::ShiftLeft
                | Op::ShiftRight
                | Op::ShiftRightLogical => reg = code[pc + 1],
                Op::TestUndefined
                | Op::TestNull
                | Op::TestNullish
                | Op::TypeOf
                | Op::ToNumber
                | Op::Negate
                | Op::BitNot => {}
                Op::LdaUpvalue | Op::StaUpvalue if vm => imm = index_at(code, pc + 1) as i32,
                // (`imm`: where the function is, which the lowering sets.)
                Op::LdaCallee if vm => {}
                // (The VM's pending target's address: the lowering's.)
                Op::LdaNewTarget if vm => {}
                Op::Nop | Op::Return | Op::LdaTrue | Op::LdaFalse | Op::LdaUndefined | Op::LdaNull | Op::LdaHole => {}
                // (The binding's name, for the interpreter's error: an
                // exit leaves the throw to it.)
                Op::CheckHole => {}
                // (Not a class: the interpreter throws.)
                Op::SuperConstructor => {}
                op if op.plain() != op => unreachable!("decoded as plain jumps"),
                // The inline-cache slot goes in `imm`.
                Op::GetNamed | Op::SetNamed if vm => (reg, imm) = (code[pc + 1], index_at(code, pc + 2) as i32),
                Op::LdaGlobal | Op::StaGlobal if vm => imm = index_at(code, pc + 1) as i32,
                Op::Mov if vm => (reg, reg2) = (code[pc + 1], code[pc + 2]),
                // The capacity in `imm`.
                Op::CreateArray if vm => imm = code[pc + 1] as i32,
                Op::ForInKeys if vm => {}
                // The capacity in `imm`, the shape's cache slot in `ic`.
                Op::CreateObject if vm => {
                    imm = code[pc + 1] as i32;
                    ic = index_at(code, pc + 2);
                }
                Op::LdaConstant if vm => imm = index_at(code, pc + 1) as i32,
                // Its register: where the `arguments` go. (`imm`: the
                // function's parameter count, which `decoded` sets.)
                Op::CreateArguments if vm => reg = code[pc + 1],
                // The nested function's index in `imm`.
                Op::CreateClosure if vm => imm = index_at(code, pc + 1) as i32,
                // The pattern's constant in `imm`, the flags' in `ic`.
                Op::CreateRegExp if vm => {
                    imm = index_at(code, pc + 1) as i32;
                    ic = index_at(code, pc + 5);
                }
                // Its registers as a call's window (its first the callee
                // too: there is none), what to run in `ic`: the
                // intrinsic's id, or `RT_ITERATOR_OPEN` or `_NEXT`. A step
                // of `IteratorOpen`'s state reads both its registers.
                Op::CallUndefined if native == 11 => {
                    let (r, n, kind) = match Op::from_u8(code[pc]) {
                        Some(Op::IteratorOpen) => (code[pc + 1], 1, RT_ITERATOR_OPEN),
                        Some(Op::IteratorNext) => (code[pc + 1], 2, RT_ITERATOR_NEXT),
                        _ if crate::intrinsics::steps_state(code[pc + 1]) => (code[pc + 2], 2, code[pc + 1] as u32),
                        _ => (code[pc + 2], code[pc + 3] as i32, code[pc + 1] as u32),
                    };
                    (reg, reg2, imm, ic) = (r, r, n, kind);
                }
                // The array the callee too (the callee's register a guard
                // would check: there is none), the value in `acc`.
                Op::Call if native == 1 => (reg, reg2, imm) = (code[pc + 1], code[pc + 1], 1),
                Op::Call | Op::CallUndefined | Op::Construct if vm => {
                    (reg, reg2, imm) = (code[pc + 1], code[pc + 2], code[pc + 3] as i32);
                    ic = index_at(code, pc + 4);
                    // A tail call: the interpreter's, which reuses the
                    // frame (see `interp::op_tail_call`).
                    bail |= matches!(Op::from_u8(code[pc]), Some(Op::TailCall | Op::TailCallUndefined));
                    // `g` and `x`: the runtime passes the arguments.
                    if forward {
                        imm = 1;
                    }
                }
                Op::GetKeyed if vm => (reg, imm) = (code[pc + 1], index_at(code, pc + 2) as i32),
                // The object in `reg`, the key in `reg2`.
                // The inline-cache slot in `imm`, as `GetKeyed`'s.
                Op::SetKeyed if vm => (reg, reg2, imm) = (code[pc + 1], code[pc + 2], index_at(code, pc + 3) as i32),
                _ if vm => bail = true,
                op => panic!("the JIT does not compile {op:?} yet"),
            }
            Insn {
                pc,
                op,
                imm,
                reg,
                reg2,
                target,
                bail,
                frame: 0,
                ic,
                guard: 0,
                tail: false,
                next_case: false,
                assume: 0,
                on_shape: false,
                alloc: 0,
                native,
                own_push: native == 1,
                check_only: false,
                store_check: false,
                exit_const: 0,
                sub,
                hoisted: Hoisted::NONE,
                nullable_this: false,
                this_object: false,
                forward,
                delete,
                for_in,
                close: false,
                soft: false,
                superc: false,
            }
        })
        .collect();
    unswap_backward_jumps(&mut insns);
    insns
}

/// The bytecode has no backward conditional jumps (the interpreter counts
/// iterations only at `Jump` and the compare-and-jumps' loop forms), so
/// the front end writes one as its negation over a `Jump`: a loop whose
/// test isn't a compare-and-jump (`i < this.size()`) ends `JumpIfFalse
/// exit; Jump body; exit:`. Compiled code counts nothing: one conditional
/// jump, taken each iteration, and a `Nop`. Measured on DeltaBlue: 135M
/// unconditional jumps a run (`Plan.execute`'s loop, 89M).
fn unswap_backward_jumps(insns: &mut [Insn]) {
    let mut targeted = vec![false; insns.len() + 1];
    for i in insns.iter().filter(|i| i.jumps()) {
        targeted[i.target] = true;
    }
    for k in 0..insns.len().saturating_sub(1) {
        let negated = match insns[k].op {
            Op::JumpIfTrue => Op::JumpIfFalse,
            Op::JumpIfFalse => Op::JumpIfTrue,
            Op::JumpIfToBooleanTrue => Op::JumpIfToBooleanFalse,
            Op::JumpIfToBooleanFalse => Op::JumpIfToBooleanTrue,
            _ => continue,
        };
        let next = insns[k + 1];
        if insns[k].target == k + 2 && next.op == Op::Jump && next.target <= k && !targeted[k + 1] {
            (insns[k].op, insns[k].target) = (negated, next.target);
            insns[k + 1] = Insn { op: Op::Nop, target: 0, ..next };
        }
    }
}

/// The registers live into each instruction `insns` of the function with
/// bytecode `code` (decoded) as the interpreter runs it. Conservative:
/// every register operand is read, but the destinations of `Star` and
/// `Mov`, and it covers instructions the JIT doesn't compile (which
/// [`reg_live_in`] doesn't), and a `CreateClosure` reads the registers
/// its closure captures (`closures`: the function's nested codes), and
/// `arguments` or a rest parameter the `nparams` parameters' registers
/// (which hold the arguments in a frame a tail call reused). Live
/// into the first: what the function may read before writing, when called
/// (see [`Lowering::entry_live`]). An instruction in a `try` may go on at
/// its handler (`handlers`, as `Code::handlers`), which the interpreter
/// runs after an exception in compiled code: what that reads is live there.
fn bytecode_live(
    code: &[u8],
    insns: &[Insn],
    closures: &[*const crate::vm::Code],
    handlers: &[(u32, u32, u32)],
    nparams: usize,
) -> Vec<RegSet> {
    use crate::bytecode::Operand;
    // Per instruction: registers read, and the register written.
    // Per instruction: registers read, and those written (all of them,
    // whatever the path: a register written only sometimes is not).
    let effects: Vec<(RegSet, RegSet)> = insns
        .iter()
        .map(|insn| {
            let op = Op::from_u8(code[insn.pc]).unwrap().plain();
            let (mut at, mut regs, mut count) = (insn.pc + 1, Vec::new(), 0);
            for &k in op.operands() {
                match k {
                    Operand::Reg => regs.push(code[at] as usize),
                    Operand::Count => count = code[at] as usize,
                    _ => {}
                }
                at += k.width();
            }
            let mut reads = [0; 4];
            let mut writes = [0; 4];
            let write = match op {
                Op::Star => Some(regs[0]),
                // (The iterable in `r`, then its state in `r` and `r + 1`,
                // both written once it opened.)
                Op::IteratorOpen => {
                    rs_add(&mut reads, regs[0]);
                    rs_add(&mut writes, regs[0]);
                    rs_add(&mut writes, regs[0] + 1);
                    None
                }
                // (It reads its state, and writes it but for a record's.)
                Op::IteratorNext => {
                    rs_add(&mut reads, regs[0]);
                    rs_add(&mut reads, regs[0] + 1);
                    None
                }
                // (Its arguments are `n` registers: `IteratorOpen`'s state
                // for the closes and the rest.)
                Op::Intrinsic => {
                    for r in regs[0]..regs[0] + count {
                        rs_add(&mut reads, r);
                    }
                    None
                }
                Op::Mov => {
                    rs_add(&mut reads, regs[0]);
                    Some(regs[1])
                }
                // (In a frame a tail call reused, the arguments are the
                // parameters' registers: see `interp::frame_args`.)
                Op::CreateArguments | Op::CreateMappedArguments | Op::CreateRest => {
                    regs.iter().for_each(|&r| rs_add(&mut reads, r));
                    (1..=nparams.min(255)).for_each(|r| rs_add(&mut reads, r));
                    None
                }
                Op::Call | Op::CallUndefined | Op::Construct => {
                    let n = count + usize::from(op == Op::Call);
                    for r in std::iter::once(regs[0]).chain(regs[1]..regs[1] + n) {
                        rs_add(&mut reads, r);
                    }
                    None
                }
                // (A direct call sets a missing parameter to `undefined`
                // only if it is live: `(() => p)()` captured the previous
                // call's argument.)
                Op::CreateClosure => {
                    let k = index_at(code, insn.pc + 1) as usize;
                    for &(local, r) in unsafe { (*closures[k]).upvalues.iter() } {
                        if local {
                            rs_add(&mut reads, r as usize);
                        }
                    }
                    None
                }
                _ => {
                    regs.iter().for_each(|&r| rs_add(&mut reads, r));
                    None
                }
            };
            if let Some(w) = write {
                rs_add(&mut writes, w);
            }
            (reads, writes)
        })
        .collect();
    let n = insns.len();
    // Per instruction, the handler an exception there goes to (the first
    // covering it: inner `try`s come first).
    let at: HashMap<usize, usize> = insns.iter().enumerate().map(|(k, i)| (i.pc, k)).collect();
    let handler: Vec<Option<usize>> = insns
        .iter()
        .map(|i| {
            let pc = i.pc as u32;
            let &(_, _, h) = handlers.iter().find(|&&(start, end, _)| start <= pc && pc < end)?;
            at.get(&(h as usize)).copied()
        })
        .collect();
    let mut live_in: Vec<RegSet> = vec![[0; 4]; n];
    let mut changed = true;
    while changed {
        changed = false;
        for k in (0..n).rev() {
            let insn = &insns[k];
            let mut live = [0; 4];
            if let Some(h) = handler[k] {
                rs_or(&mut live, &live_in[h]);
            }
            let falls = !matches!(insn.op, Op::Jump | Op::Return | Op::Throw);
            let jumps = is_compare_jump(insn.op)
                || matches!(
                    insn.op,
                    Op::Jump | Op::JumpIfTrue | Op::JumpIfFalse | Op::JumpIfToBooleanTrue | Op::JumpIfToBooleanFalse
                );
            let succs = [falls.then_some(k + 1), jumps.then_some(insn.target)];
            for s in succs.into_iter().flatten().filter(|&s| s < n) {
                rs_or(&mut live, &live_in[s]);
            }
            let (reads, writes) = &effects[k];
            for (l, w) in live.iter_mut().zip(writes) {
                *l &= !w;
            }
            // (`IteratorOpen` may throw before it writes: what its handler
            // reads stays live.)
            if insn.op == Op::IteratorOpen
                && let Some(h) = handler[k]
            {
                rs_or(&mut live, &live_in[h]);
            }
            rs_or(&mut live, reads);
            if !rs_eq(&live, &live_in[k]) {
                live_in[k] = live;
                changed = true;
            }
        }
    }
    live_in
}

// ---- Inline-cache feedback (VM frames) ----

/// A lowering's [`Prop`]s at rest, per instruction: most have none (a
/// `Prop` each took TypeScript 24 MB).
#[derive(Default)]
pub(crate) struct Props {
    /// Per instruction, 0 or its place in `some`, plus 1.
    at: Box<[u32]>,
    some: Box<[Prop]>,
}

impl Props {
    fn pack(props: &[Prop]) -> Props {
        let mut some = Vec::new();
        let at = (props.iter())
            .map(|p| {
                if *p == Prop::None {
                    return 0;
                }
                some.push(*p);
                some.len() as u32
            })
            .collect();
        Props { at, some: some.into() }
    }

    /// As a slice's: `None` past the last instruction.
    fn get(&self, i: usize) -> Option<&Prop> {
        self.at.get(i).map(|&k| if k == 0 { &Prop::None } else { &self.some[k as usize - 1] })
    }

    fn is_empty(&self) -> bool {
        self.at.is_empty()
    }

    fn bytes(&self) -> usize {
        std::mem::size_of_val(&*self.at) + std::mem::size_of_val(&*self.some)
    }
}

impl std::ops::Index<usize> for Props {
    type Output = Prop;
    fn index(&self, i: usize) -> &Prop {
        self.get(i).expect("an instruction")
    }
}

/// What a property instruction's inline cache held when compiling, as
/// stencil operands: the receiver's shape, where the property is, and the
/// field's type (see `object::FieldType`): what a load gives, or what a
/// store must check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Prop {
    /// Not a property instruction, or nothing cached: bail.
    None,
    /// A keyed load left to the runtime: a site that read a typed array's,
    /// a buffer's or a string's elements (`vm::BYTES_LOC`; see
    /// `get_keyed_rt` in the stencils).
    Runtime,
    /// An upvalue: of an inlined frame's function, known, its cell
    /// (`vm::Upvalue`) at address `cell` (0: the frame's function's, found
    /// through the frame); `int` if it held an int32 when lowered, which
    /// the load then checks (exiting, and the site isn't speculated on
    /// again: `VmState::widened`).
    Upvalue { cell: u64, int: bool },
    /// An upvalue of an inlined frame's function, known by its code only
    /// (`CODE_GUARD`): through the function its guard wrote to the
    /// frame's header, `off` bytes from the compiled frame's registers.
    UpvalueAt { off: i32 },
    /// A `delete` (`Insn::delete`): the compiled function's epoch, and
    /// its address (`Code::field_deps`), checked after it.
    Delete { epoch: u32, addr: u64 },
    /// A `CreateClosure` capturing registers of the compiled function's
    /// own frame: the callee's code (see `create_closure_local`).
    ClosureLocal { callee: u64 },
    /// The compiled function's own `new.target` (`lda_new_target`): the
    /// address of the VM's pending one (`Vm::new_target`).
    NewTarget { at: u64 },
    /// An intrinsic through the runtime ([`Insn::rt_intrinsic`]): its
    /// descriptor ([`rt_intrinsic_desc`]), then, as after a call, the
    /// compiled function's epoch, and its address (`Code::field_deps`).
    /// `iter`: an [`iter_desc`], for `iter_open` or `iter_close`.
    Intrinsic { desc: u64, iter: bool, epoch: u32, addr: u64 },
    /// An inlined frame's `arguments` (`Insn::native` 10): its function,
    /// or (0) the one its guard wrote to the frame's header, `off` bytes
    /// from the compiled frame's registers (see `arguments_of`).
    ArgumentsOf { func: u64, off: i32 },
    /// A `CreateClosure`: the callee's code, and the function whose
    /// upvalues it takes (an inlined frame's; 0: the frame's own).
    Closure { callee: u64, func: u64 },
    /// A keyed load whose receivers were typed arrays of element kind
    /// `kind` (`object::TypedKind`; see `tget_*` in the stencils).
    Typed { kind: u8 },
    /// In the receiver, at byte offset `off`.
    Own { shape: u64, off: i32, ft: FieldType },
    /// In the receiver's out-of-line slots, at byte offset `off`.
    Oop { shape: u64, off: i32, ft: FieldType },
    /// In a prototype, at address `addr` (stable while no prototype
    /// changes shape; see [`JitFunction::vm_enter`]).
    Proto { shape: u64, addr: u64, ft: FieldType },
    /// A store adding the property: write `new_shape`, then the in-object
    /// slot at `off`, or (`oop`) the out-of-line one at byte `off` of the
    /// object's `props`, if they have room for it (`set_tro`).
    Transition { shape: u64, new_shape: u64, off: i32, ft: FieldType, oop: bool },
    /// A load folded to the value it had when compiled, `value`, of a
    /// field of type `ft`, after a check that the word at `at` still is
    /// `expect` (no check if `at` is 0). See [`fold_constant_loads`].
    Const {
        value: u64,
        at: u64,
        expect: u64,
        ft: FieldType,
        /// The object the word is in (or 0).
        obj: u64,
    },
    /// A global, in the global object at `global`.
    Global { shape: u64, global: u64, off: i32, oop: bool, ft: FieldType },
    /// A keyed load whose receivers had shape `shape`, with elements of
    /// type `elems`.
    Keyed { shape: u64, elems: FieldType },
    /// A `GetNamed` that read an array's or a string's `length`.
    Length,
    /// A `GetNamed` of a typed array's `length` by %TypedArray%.prototype's
    /// getter, after a check of its shape (see `Lowering::typed_length`).
    TypedLength,
    /// A `SetKeyed` that appended to an array (`vm::APPEND_LOC`): in its
    /// elements, at its length too, else through the runtime (see
    /// `set_keyed_ap` in the stencils).
    Append,
    /// An `instanceof`: its cache, two entries of three words at `cache`
    /// (see `test_instanceof_m` in the stencils), which the snapshot owns.
    InstanceOf { cache: u64 },
    /// A named access whose cache holds several receiver shapes: one
    /// guard dispatching to `n` accesses, one per shape: the lowering's
    /// [`Case`]s at `at` (see [`Lowered::polys`]; kept apart, they would
    /// make every `Prop` several times larger).
    Poly { n: u8, at: u32 },
    /// A call, described by `CallSite` number `site` of the lowering:
    /// straight into the callee's compiled code if `direct`, else through
    /// the runtime. The VM's code epoch, at `epoch_addr`, must still be
    /// `epoch` after it (and before, to call directly).
    /// A leaf native's call (`Insn::native` 13): its function object,
    /// `func` (as a `Value`), whose Rust function is called with the
    /// argument in `acc`.
    Leaf { func: u64 },
    Call {
        site: u32,
        direct: bool,
        /// The callee register holds the site's closure for sure (a guard
        /// passed, or `Lowering::proven_callee`): `call_direct_nc`, without
        /// that check.
        proven: bool,
        /// A direct `new` of a derived class's constructor: `this` is the
        /// hole (`super()` makes it), not allocated (`call_direct`, not
        /// `construct_direct`).
        derived: bool,
        /// `super(…)` (see [`Insn::superc`]): direct, through
        /// `cloison_rt_super` (`super_direct`), which makes `this`.
        superc: bool,
        epoch: u32,
        epoch_addr: u64,
    },
}

impl Prop {
    /// A monomorphic property access's stencil operands `(imm, imm64,
    /// imm64b)`: the offset, the receiver's shape, and a prototype's slot
    /// address or the new shape.
    fn operands(self) -> Option<(i32, u64, u64)> {
        match self {
            Prop::Own { shape, off, .. } | Prop::Oop { shape, off, .. } => Some((off, shape, 0)),
            Prop::Proto { shape, addr, .. } => Some((0, shape, addr)),
            Prop::Transition { shape, new_shape, off, .. } => Some((off, shape, new_shape)),
            _ => None,
        }
    }
}

/// A polymorphic access's cases, in [`Lowered::polys`].
pub(crate) type Cases = [Case; crate::vm::IC_WAYS];

/// The cases of polymorphic access `n`, `at` in `polys`.
fn poly_cases(polys: &[Cases], n: u8, at: u32) -> &[Case] {
    &polys[at as usize][..n as usize]
}

/// One shape of a polymorphic access ([`Prop::Poly`]): a receiver of shape
/// `shape` has the property at `loc`, of type `ft`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Case {
    pub shape: u64,
    pub loc: CaseLoc,
    pub ft: FieldType,
}

/// Where a [`Case`]'s property is, as in the monomorphic [`Prop`]s.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CaseLoc {
    Own(i32),
    Oop(i32),
    Proto(u64),
    Transition { new_shape: u64, off: i32, oop: bool },
}

/// Bit 0 of a [`Case`]'s `shape`: the case stands for every shape of a
/// family (see `Shape::family`), the rest of the word being the family.
const FAMILY: u64 = 1;

impl Case {
    /// Whether the case stands for a family of shapes ([`FAMILY`]).
    fn is_family(&self) -> bool {
        self.shape & FAMILY != 0
    }

    /// Whether a receiver of shape `s` takes this case.
    fn admits(&self, s: u64) -> bool {
        self.shape == s || self.is_family() && (unsafe { (*(s as *const Shape)).family } as u64 | FAMILY) == self.shape
    }

    /// A shape every receiver taking this case extends (see [`extends`]):
    /// its own, or its family's.
    fn base(&self) -> u64 {
        self.shape & !FAMILY
    }

    /// The guard dispatching to the case: `shape_*`, or `family_*`.
    fn guard(&self, kind: &str) -> String {
        format!("{}_{kind}", if self.is_family() { "family" } else { "shape" })
    }

    const NONE: Case = Case { shape: 0, loc: CaseLoc::Own(0), ft: FieldType::None };

    /// The case of a monomorphic property access, if it is one.
    fn of(prop: Prop) -> Option<Case> {
        let (shape, loc, ft) = match prop {
            Prop::Own { shape, off, ft } => (shape, CaseLoc::Own(off), ft),
            Prop::Oop { shape, off, ft } => (shape, CaseLoc::Oop(off), ft),
            Prop::Proto { shape, addr, ft } => (shape, CaseLoc::Proto(addr), ft),
            Prop::Transition { shape, new_shape, off, ft, oop } => {
                (shape, CaseLoc::Transition { new_shape, off, oop }, ft)
            }
            _ => return None,
        };
        Some(Case { shape, loc, ft })
    }

    /// The monomorphic access for this case alone.
    fn prop(&self) -> Prop {
        let (shape, ft) = (self.shape, self.ft);
        match self.loc {
            CaseLoc::Own(off) => Prop::Own { shape, off, ft },
            CaseLoc::Oop(off) => Prop::Oop { shape, off, ft },
            CaseLoc::Proto(addr) => Prop::Proto { shape, addr, ft },
            CaseLoc::Transition { new_shape, off, oop } => Prop::Transition { shape, new_shape, off, ft, oop },
        }
    }

    /// The access for a receiver known to have the case's shape: its
    /// `_nc` stencil family (load or store) and operands `(imm, imm64b)`.
    fn access(&self, load: bool) -> (&'static str, i32, u64) {
        match (self.loc, load) {
            (CaseLoc::Own(off), true) => ("get_own", off, 0),
            (CaseLoc::Oop(off), true) => ("get_oop", off, 0),
            (CaseLoc::Proto(addr), true) => ("get_proto", 0, addr),
            (CaseLoc::Own(off), false) => ("set_own", off, 0),
            (CaseLoc::Oop(off), false) => ("set_oop", off, 0),
            (CaseLoc::Transition { new_shape, off, oop: false }, false) => ("set_tr", off, new_shape),
            (CaseLoc::Transition { new_shape, off, oop: true }, false) => ("set_tro", off, new_shape),
            _ => unreachable!("a load's case is no transition, a store's no prototype's"),
        }
    }
}

/// The VM state the JIT reads to compile a function's property accesses.
#[derive(Clone, Copy)]
pub(crate) struct Feedback {
    pub ics: *const crate::vm::Ic,
    /// The property name of each inline-cache slot.
    pub names: *const Atom,
    pub global: *mut crate::object::Object,
    /// For stencils calling into it (`create_array`).
    pub vm: *mut crate::vm::Vm,
    /// The function's constants (`LdaConstant`).
    pub constants: *const Value,
}

/// See the `SetNamed` case of `select_cached`: the transition adding
/// `name` to plain objects of shape `s`, if `s` has one and no prototype of
/// theirs has `name` as an accessor or read-only.
fn exact_transition(s: u64, name: Atom) -> Option<Prop> {
    use crate::object::{ACCESSOR, Class, READ_ONLY};
    let vm = unsafe { &*crate::interp::current_vm() };
    let shape = unsafe { &*(s as *const Shape) };
    if shape.class != Class::Plain || shape.unique || vm.proxy_protos || shape.lookup(name).is_some() {
        return None;
    }
    let new = vm.find_transition(shape, name, 0)?;
    let mut p = shape.proto;
    while p.is_cell() {
        let ps = unsafe { &*Obj::of(p).shape() };
        if ps.class != Class::Plain {
            return None;
        }
        if let Some(k) = ps.lookup(name) {
            if ps.attrs()[k as usize] & (ACCESSOR | READ_ONLY) != 0 {
                return None;
            }
            break;
        }
        p = ps.proto;
    }
    let ns = new.live();
    let slot = ns.lookup(name)?;
    let (oop, off) = split_location(ns.location(slot));
    if off <= MAX_SLOT_OFF {
        rely_on_protos(shape.proto);
    }
    (off <= MAX_SLOT_OFF).then(|| Prop::Transition {
        shape: s,
        new_shape: new as u64,
        off,
        ft: ns.field_type_relied(slot),
        oop,
    })
}

/// Whether a load of `name` by objects of shape `s`, cached under an
/// older prototype epoch as found in prototype `holder` at slot location
/// `loc` (or nowhere: `Vm::missing_holder`), still finds it there: what
/// the interpreter would cache now (`Vm::get_named_miss`). No prototype
/// a proxy, nor the receivers' shape a dictionary's (whose properties
/// change in place), nor an object on the way, the holder included, one
/// that may answer for `name` without a slot (an array's `length`, a
/// function's `name`, a typed array's `NaN`: `Vm::may_answer_slotless`),
/// which the interpreter never caches: one may have been put on the
/// chain since.
fn proto_load_holds(s: u64, name: Atom, holder: *mut Object, loc: i32) -> bool {
    use crate::object::ACCESSOR;
    let vm = unsafe { &*crate::interp::current_vm() };
    let shape = (s as *const Shape).live();
    if shape.dictionary || vm.proxy_protos || shape.lookup(name).is_some() || vm.may_answer_slotless(shape.class, name)
    {
        return false;
    }
    let mut p = shape.proto;
    while p.is_cell() {
        let o = Obj::of(p);
        let ps = o.shape().live();
        if vm.may_answer_slotless(ps.class, name) {
            return false;
        }
        if let Some(k) = ps.lookup(name) {
            return o.ptr() == holder && ps.attrs()[k as usize] & ACCESSOR == 0 && ps.location(k) == loc;
        }
        p = ps.proto;
    }
    holder == vm.missing_holder && loc == crate::object::HEADER_BYTES as i32
}

/// A slot location (`Shape::location`) as `(out of line, byte offset)`.
fn split_location(loc: i32) -> (bool, i32) {
    if loc >= 0 { (false, loc) } else { (true, !loc * 8) }
}

impl Feedback {
    /// Way 0 of inline-cache slot `k`, the other ways following.
    fn ic(&self, k: usize) -> *const crate::vm::Ic {
        unsafe { self.ics.add(k * crate::vm::IC_WAYS) }
    }

    /// The property name a property instruction accesses.
    fn name(&self, insn: &Insn) -> Atom {
        unsafe { *self.names.add(insn.imm as usize) }
    }

    /// What instruction `insn`'s inline cache says, for the stencil, under
    /// prototype epoch `epoch`. A prototype load or a transition cached
    /// under another epoch is looked up again: its holder may be shadowed
    /// now, a setter added on the way, and the interpreter hasn't re-run
    /// the access to find out (see [`Feedback::way`]).
    fn prop(&self, insn: &Insn, epoch: u32, polys: &mut Vec<Cases>) -> Prop {
        if insn.bail
            || !matches!(
                insn.op,
                Op::GetNamed | Op::SetNamed | Op::LdaGlobal | Op::StaGlobal | Op::GetKeyed | Op::SetKeyed
            )
        {
            return Prop::None;
        }
        let ic = unsafe { *self.ic(insn.imm as usize) };
        if insn.op == Op::GetNamed && ic.loc == crate::vm::LENGTH_LOC {
            return Prop::Length;
        }
        if matches!(insn.op, Op::GetKeyed | Op::SetKeyed) && ic.loc == crate::vm::BYTES_LOC {
            // (Once a fixed-length buffer has been detached, a view's
            // length may be stale: the stencils check its buffer then, see
            // `Spec::views_detached`.)
            return match ic.epoch {
                k @ 1..=9 => Prop::Typed { kind: k as u8 - 1 },
                _ if insn.op == Op::SetKeyed => Prop::None,
                _ => Prop::Runtime,
            };
        }
        // (A store's cache records typed arrays and appends only.)
        if insn.op == Op::SetKeyed {
            return if ic.loc == crate::vm::APPEND_LOC { Prop::Append } else { Prop::None };
        }
        if ic.shape.is_null() {
            return Prop::None;
        }
        if insn.op == Op::GetKeyed {
            if keyed_log() {
                eprintln!("keyed pc{} shape {:p} elems {:?}", insn.pc, ic.shape, ic.shape.live().elems);
            }
            return Prop::Keyed { shape: ic.shape as u64, elems: ic.shape.live().elems };
        }
        if !matches!(insn.op, Op::GetNamed | Op::SetNamed) {
            return self.way(insn, ic, epoch);
        }
        // Named accesses: every way that caches something usable.
        let mut cases = [Case::NONE; crate::vm::IC_WAYS];
        let mut n = 0;
        let mut first = Prop::None;
        let mut runtime = false;
        for k in 0..crate::vm::IC_WAYS {
            let w = unsafe { *self.ic(insn.imm as usize).add(k) };
            if w.shape.is_null() {
                break;
            }
            let p = self.way(insn, w, epoch);
            runtime |= p == Prop::Runtime;
            let Some(c) = Case::of(p) else { continue };
            // Loads from one prototype slot by shapes of one family (arrays
            // whose elements' types differ, say): one case for the family,
            // which takes the family's shapes not cached yet too.
            let family = |c: &Case| match c.loc {
                CaseLoc::Proto(_) if insn.op == Op::GetNamed => {
                    (unsafe { (*(c.base() as *const Shape)).family }) as u64
                }
                _ => 0,
            };
            if let f @ 1.. = family(&c)
                && let Some(d) = cases[..n].iter_mut().find(|d| d.loc == c.loc && d.ft == c.ft && family(d) == f)
            {
                d.shape = f | FAMILY;
                continue;
            }
            if n == 0 {
                first = p;
            }
            cases[n] = c;
            n += 1;
        }
        match n {
            // (A way only the runtime takes, a store adding a property out
            // of line: there, not an exit.)
            0 if runtime => Prop::Runtime,
            // An access that met more shapes than its ways hold: through
            // the runtime's megamorphic tables, not on the ways' shapes of
            // the moment (they rotate: TypeScript's syntax tree walks went
            // from one four-shape version to the next, its constructors'
            // stores, of every subclass's objects, too).
            crate::vm::IC_WAYS
                if unsafe {
                    (*crate::interp::current_vm()).megamorphic.contains(&(self.ic(insn.imm as usize) as usize))
                } =>
            {
                Prop::Runtime
            }
            0 => Prop::None,
            1 if !cases[0].is_family() => first,
            _ => {
                polys.push(cases);
                Prop::Poly { n: n as u8, at: polys.len() as u32 - 1 }
            }
        }
    }

    /// What one way `ic` of instruction `insn`'s inline cache says (see
    /// [`Feedback::prop`]).
    fn way(&self, insn: &Insn, ic: crate::vm::Ic, epoch: u32) -> Prop {
        let shape = ic.shape as u64;
        let (oop, off) = split_location(ic.loc);
        if off > MAX_SLOT_OFF {
            return Prop::None;
        }
        let name = self.name(insn);
        let field = |s: *const Shape| {
            let s = s.live();
            s.lookup(name).map_or(FieldType::Any, |k| s.field_type_relied(k))
        };
        // For loads, `holder` is a prototype; for stores, the field's type.
        let holder = ic.holder;
        // A way cached under an older prototype epoch: unless what it
        // says still holds, looked up again now. MathJax sets attributes
        // into objects other objects inherit from, which moves the epoch
        // at nearly every call of its base class constructors: their
        // prototype loads and transitions, each cached a moment before,
        // compiled to exits, each costing a compilation.
        let stale = || {
            ic.epoch != epoch
                && match insn.op {
                    Op::GetNamed => !proto_load_holds(shape, name, holder, ic.loc),
                    _ => !matches!(exact_transition(shape, name),
                        Some(Prop::Transition { new_shape, .. }) if new_shape == ic.new_shape as u64),
                }
        };
        match insn.op {
            Op::GetNamed if !holder.is_null() && stale() => Prop::None,
            Op::GetNamed if !holder.is_null() => {
                rely_on_protos_of(shape);
                Prop::Proto {
                    shape,
                    addr: unsafe { Object::slot(holder, ic.loc) } as u64,
                    ft: field(unsafe { Obj::from_ptr(holder) }.shape()),
                }
            }
            // (A setter or a read-only property may be on the prototype
            // chain since: see `Ic`.)
            Op::SetNamed if !ic.new_shape.is_null() && stale() => Prop::None,
            // (No setter nor read-only property on the way.)
            Op::SetNamed if !ic.new_shape.is_null() => {
                rely_on_protos_of(shape);
                Prop::Transition { shape, new_shape: ic.new_shape as u64, off, ft: field(ic.new_shape), oop }
            }
            Op::GetNamed | Op::SetNamed if oop => Prop::Oop { shape, off, ft: field(ic.shape) },
            Op::GetNamed | Op::SetNamed => Prop::Own { shape, off, ft: field(ic.shape) },
            // Only own properties of the global object are compiled.
            Op::LdaGlobal if !holder.is_null() => Prop::None,
            Op::StaGlobal if !ic.new_shape.is_null() => Prop::None,
            _ => Prop::Global {
                shape,
                // (Or the global scope's block-scoped binding: see
                // `Vm::get_global_lexical`.)
                global: match unsafe { (*self.vm).global_lexicals } {
                    l if unsafe { Obj::from_ptr(l) }.shape() == ic.shape => l,
                    _ => self.global,
                } as u64,
                off,
                oop,
                ft: field(ic.shape),
            },
        }
    }
}

// ---- Type inference ----

/// The type lattice: `Bot < I32 < F64 < Any`, and `Bot < Obj(s) < Any` for
/// each shape `s` (see [`Ty::join`]). The join of `I32` and `F64` is `F64`:
/// an int32 converts losslessly to a double, so an edge carrying `I32` into
/// an `F64` point gets a conversion stencil.
///
/// `Obj(s)` is an object whose shape is `s` (the address of its `Shape`);
/// `Ext(s)` one whose shape is `s` or one of its descendants, so it has
/// `s`'s own properties where `s` has them (`Obj(s) < Ext(s) < Any`).
/// Loads from a field typed `Obj(s)` give `Ext(s)`: the object may have
/// gained properties since it was stored (see `object::FieldType`).
/// Values get it at entry, from the live values, and from a property
/// access's shape guard, which then needn't be repeated. A transitioning
/// store forgets every `Obj` fact but its receiver's. Between transitions
/// shapes stay exact; even a stale fact would still read and replace
/// correctly, because a transition only appends slots, but a prototype load
/// (which a new own property shadows) and a transition need the exact
/// shape.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum Ty {
    Bot,
    I32,
    F64,
    Obj(u64),
    Ext(u64),
    Any,
}

impl Ty {
    /// The exact type of a runtime value. All cells are objects so far.
    #[track_caller]
    pub(crate) fn of(v: Value) -> Ty {
        if v.is_int32() {
            Ty::I32
        } else if v.is_double() {
            Ty::F64
        } else if v.is_cell() {
            // (Its header is read: it must be a cell of this VM's heap. A
            // debug build names the caller that handed another word.)
            #[cfg(debug_assertions)]
            unsafe {
                let (vm, a) = (crate::interp::current_vm(), v.to_bits() as usize);
                if !vm.is_null() && (*vm).heap.cell_containing(a) != Some(a) {
                    let h = &(*vm).heap;
                    let meta = if h.contains(a) { *crate::heap::meta(a) } else { 0 };
                    panic!("Ty::of of {a:#x}, no cell's start: in heap {}, meta {meta:#x}", h.contains(a));
                }
            }
            let w = unsafe { *(v.to_bits() as *const u64) };
            if w & 1 == 0 && unsafe { (*(w as *const Shape)).dictionary } { Ty::Any } else { Ty::Obj(w) }
        } else {
            Ty::Any
        }
    }

    /// The least upper bound.
    pub fn join(self, other: Ty) -> Ty {
        use Ty::*;
        match (self, other) {
            (a, b) if a == b => a,
            (Bot, t) | (t, Bot) => t,
            (I32, F64) | (F64, I32) => F64,
            (Obj(a) | Ext(a), Obj(b) | Ext(b)) => Ty::join_shapes(a, b),
            _ => Any,
        }
    }

    /// The join of two object types, of shapes `a` and `b`: `Ext` of the
    /// one the other extends, if one does (an object of either has its
    /// properties where it has them). Out of line, to keep `join` small.
    #[inline(never)]
    fn join_shapes(a: u64, b: u64) -> Ty {
        let (sa, sb) = (a as *const Shape, b as *const Shape);
        if a == b || unsafe { extends(sa, sb) } {
            Ty::Ext(b)
        } else if unsafe { extends(sb, sa) } {
            Ty::Ext(a)
        } else {
            Ty::Any
        }
    }

    /// The shape an object type knows.
    fn shape(self) -> Option<u64> {
        match self {
            Ty::Obj(s) | Ty::Ext(s) => Some(s),
            _ => None,
        }
    }

    /// The prediction for the result of a call into code whose `Return`s
    /// give `ret`, or `Any` for none. A check after the call establishes
    /// it. For an object of shape `s` or a descendant, the check is for `s`
    /// exactly (descendants can't be told apart cheaply): mostly the shape
    /// hasn't changed, and if it has, the check fails and the call isn't
    /// predicted again.
    fn of_result(ret: Ty) -> Ty {
        match ret {
            Ty::I32 | Ty::F64 => ret,
            Ty::Obj(s) | Ty::Ext(s) => Ty::Obj(s),
            _ => Ty::Any,
        }
    }

    /// The type of values loaded from a field of type `ft`, and the piece
    /// that puts it in its representation (a number goes to `facc`).
    fn of_field(ft: FieldType) -> (Ty, Option<&'static str>) {
        match ft {
            FieldType::Int => (Ty::I32, None),
            FieldType::Num => (Ty::F64, Some("unbox_num_acc")),
            FieldType::Obj(s) => (Ty::Ext(s as u64), None),
            FieldType::None | FieldType::Any => (Ty::Any, None),
        }
    }
}

/// The types of `len` registers (at most 256), in chunks of
/// [`CHUNK_REGS`], each shared until written, with a mask of its
/// registers not `Bot` (none: no chunk). States are copied and joined per
/// instruction: copies share the chunks (most instructions change `acc`
/// or a register or two), and a join merges only the chunks that differ
/// (zlib's `a1` joined lists of 160 registers 16,000 times a compile,
/// rebuilding each for a register or two).
#[derive(Clone, Default)]
pub struct Regs {
    len: usize,
    chunks: Rc<[Slot; CHUNKS]>,
}

/// A chunk of [`Regs`]: its registers not `Bot`, and their types.
#[derive(Clone, Default)]
struct Slot {
    occ: u16,
    tys: Option<Rc<Chunk>>,
}

/// Registers per chunk of [`Regs`], and chunks.
const CHUNK_REGS: usize = 16;
const CHUNKS: usize = 256 / CHUNK_REGS;
type Chunk = [Ty; CHUNK_REGS];

/// The registers of `c` not `Bot`.
fn occupied(c: &Chunk) -> u16 {
    (c.iter().enumerate()).fold(0, |m, (j, &t)| m | (u16::from(t != Ty::Bot) << j))
}

/// The bits of each set bit of `m`, lowest first.
fn bits16(mut m: u16) -> impl Iterator<Item = usize> {
    std::iter::from_fn(move || {
        (m != 0).then(|| {
            let b = m.trailing_zeros() as usize;
            m &= m - 1;
            b
        })
    })
}

static BOT: Ty = Ty::Bot;

impl PartialEq for Regs {
    fn eq(&self, other: &Regs) -> bool {
        self.len == other.len && (Rc::ptr_eq(&self.chunks, &other.chunks) || self.iter().eq(other.iter()))
    }
}

impl Eq for Regs {}

impl std::hash::Hash for Regs {
    fn hash<H: std::hash::Hasher>(&self, h: &mut H) {
        self.len.hash(h);
        self.iter().for_each(|e| e.hash(h));
    }
}

impl std::fmt::Debug for Regs {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

impl Regs {
    fn filled(len: usize, t: Ty) -> Regs {
        Regs::from_dense((0..len).map(|_| t))
    }

    /// From every register's type.
    fn from_dense(tys: impl IntoIterator<Item = Ty>) -> Regs {
        let mut chunks: [Slot; CHUNKS] = Default::default();
        let mut len = 0;
        for t in tys {
            assert!(len < 256, "more than 256 registers");
            if t != Ty::Bot {
                let s = &mut chunks[len / CHUNK_REGS];
                let c = s.tys.get_or_insert_with(|| Rc::new([Ty::Bot; CHUNK_REGS]));
                Rc::get_mut(c).unwrap()[len % CHUNK_REGS] = t;
                s.occ |= 1 << (len % CHUNK_REGS);
            }
            len += 1;
        }
        Regs { len, chunks: Rc::new(chunks) }
    }

    fn len(&self) -> usize {
        self.len
    }

    /// Whether `other` is a copy of it (no register written since).
    fn shares(&self, other: &Regs) -> bool {
        Rc::ptr_eq(&self.chunks, &other.chunks)
    }

    /// Register `r`'s type, if it is one of them (as a slice's `get`).
    fn get(&self, r: usize) -> Option<&Ty> {
        (r < self.len).then(|| &self[r])
    }

    fn set(&mut self, r: usize, t: Ty) {
        if self[r] == t {
            return;
        }
        let s = &mut Rc::make_mut(&mut self.chunks)[r / CHUNK_REGS];
        let c = s.tys.get_or_insert_with(|| Rc::new([Ty::Bot; CHUNK_REGS]));
        Rc::make_mut(c)[r % CHUNK_REGS] = t;
        let bit = 1 << (r % CHUNK_REGS);
        if t == Ty::Bot {
            s.occ &= !bit;
            if s.occ == 0 {
                s.tys = None;
            }
        } else {
            s.occ |= bit;
        }
    }

    /// The registers not `Bot`, with their types, in order.
    fn iter(&self) -> impl Iterator<Item = (usize, Ty)> + '_ {
        (self.chunks.iter().enumerate()).filter(|(_, s)| s.occ != 0).flat_map(|(k, s)| {
            let c = s.tys.as_ref().unwrap();
            bits16(s.occ).map(move |j| (k * CHUNK_REGS + j, c[j]))
        })
    }

    /// Replace each type not `Bot` by `f` of it (`Bot` drops it); `f`
    /// must be a function of its arguments (it may be called twice).
    fn map(&mut self, mut f: impl FnMut(usize, Ty) -> Ty) {
        for k in 0..CHUNKS {
            let s = &self.chunks[k];
            let Some(c) = &s.tys else { continue };
            let base = k * CHUNK_REGS;
            if !bits16(s.occ).any(|j| f(base + j, c[j]) != c[j]) {
                continue;
            }
            let mut new: Chunk = **c;
            for j in bits16(s.occ) {
                new[j] = f(base + j, new[j]);
            }
            let occ = occupied(&new);
            Rc::make_mut(&mut self.chunks)[k] = Slot { occ, tys: (occ != 0).then(|| Rc::new(new)) };
        }
    }

    /// Only the registers in `live` (the others `Bot`).
    fn keep_live(&mut self, live: &RegSet) {
        let dead = |k: usize, occ: u16| occ & !((live[k / 4] >> (k % 4 * 16)) as u16) != 0;
        if (0..CHUNKS).any(|k| dead(k, self.chunks[k].occ)) {
            self.map(|r, t| if rs_has(live, r) { t } else { Ty::Bot });
        }
    }

    /// Join `other` in; whether anything changed.
    fn join(&mut self, other: &Regs) -> bool {
        if Rc::ptr_eq(&self.chunks, &other.chunks) {
            return false;
        }
        let mut changed = false;
        for k in 0..CHUNKS {
            let (a, b) = (&self.chunks[k], &other.chunks[k]);
            let new = match (&a.tys, &b.tys) {
                (_, None) => continue,
                (Some(x), Some(y)) if Rc::ptr_eq(x, y) => continue,
                // Shared with `other`, as it is.
                (None, Some(_)) => b.clone(),
                (Some(x), Some(y)) => {
                    if b.occ & !a.occ == 0 && bits16(b.occ).all(|j| x[j].join(y[j]) == x[j]) {
                        continue;
                    }
                    let mut c = **x;
                    for j in bits16(b.occ) {
                        c[j] = c[j].join(y[j]);
                    }
                    Slot { occ: a.occ | b.occ, tys: Some(Rc::new(c)) }
                }
            };
            Rc::make_mut(&mut self.chunks)[k] = new;
            changed = true;
        }
        changed
    }
}

impl std::ops::Index<usize> for Regs {
    type Output = Ty;
    fn index(&self, r: usize) -> &Ty {
        match self.chunks.get(r / CHUNK_REGS).and_then(|s| s.tys.as_ref()) {
            Some(c) => &c[r % CHUNK_REGS],
            None => &BOT,
        }
    }
}

/// A short list, inline up to `N` elements (then on the heap): inference
/// clones type states, and their copy lists (`TypeState::same`) are short,
/// so as `Vec`s they were most of compiling's allocations.
#[derive(Clone)]
pub struct Small<T: Copy + Default, const N: usize> {
    len: usize,
    inline: [T; N],
    heap: Vec<T>,
}

impl<T: Copy + Default, const N: usize> Small<T, N> {
    fn new() -> Self {
        Small { len: 0, inline: [T::default(); N], heap: Vec::new() }
    }

    fn spilled(&self) -> bool {
        self.len > N
    }

    fn as_slice(&self) -> &[T] {
        if self.spilled() { &self.heap } else { &self.inline[..self.len] }
    }

    fn as_mut_slice(&mut self) -> &mut [T] {
        if self.spilled() { &mut self.heap } else { &mut self.inline[..self.len] }
    }

    fn len(&self) -> usize {
        self.len
    }

    fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn iter(&self) -> std::slice::Iter<'_, T> {
        self.as_slice().iter()
    }

    fn push(&mut self, x: T) {
        if self.len < N {
            self.inline[self.len] = x;
        } else {
            if self.len == N {
                self.heap = self.inline.to_vec();
            }
            self.heap.push(x);
        }
        self.len += 1;
    }

    fn retain(&mut self, mut keep: impl FnMut(&T) -> bool) {
        if self.spilled() {
            self.heap.retain(|x| keep(x));
            self.len = self.heap.len();
            if self.len <= N {
                self.inline[..self.len].copy_from_slice(&self.heap);
                self.heap = Vec::new();
            }
        } else {
            let mut k = 0;
            for j in 0..self.len {
                let x = self.inline[j];
                if keep(&x) {
                    self.inline[k] = x;
                    k += 1;
                }
            }
            self.len = k;
        }
    }
}

impl<T: Copy + Default + Ord, const N: usize> Small<T, N> {
    fn sort_unstable(&mut self) {
        self.as_mut_slice().sort_unstable();
    }

    /// Drop consecutive repeats (as `Vec::dedup`).
    fn dedup(&mut self) {
        let mut last = None;
        self.retain(|&x| last.replace(x) != Some(x));
    }
}

impl<T: Copy + Default, const N: usize> std::ops::Deref for Small<T, N> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        self.as_slice()
    }
}

impl<T: Copy + Default, const N: usize> Default for Small<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Copy + Default, const N: usize> Extend<T> for Small<T, N> {
    fn extend<I: IntoIterator<Item = T>>(&mut self, it: I) {
        for x in it {
            self.push(x);
        }
    }
}

impl<T: Copy + Default, const N: usize> FromIterator<T> for Small<T, N> {
    fn from_iter<I: IntoIterator<Item = T>>(it: I) -> Self {
        let mut s = Self::new();
        s.extend(it);
        s
    }
}

impl<T: Copy + Default + PartialEq, const N: usize> PartialEq for Small<T, N> {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl<T: Copy + Default + Eq, const N: usize> Eq for Small<T, N> {}

impl<T: Copy + Default + std::hash::Hash, const N: usize> std::hash::Hash for Small<T, N> {
    fn hash<H: Hasher>(&self, h: &mut H) {
        self.as_slice().hash(h)
    }
}

impl<T: Copy + Default + std::fmt::Debug, const N: usize> std::fmt::Debug for Small<T, N> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.as_slice().fmt(f)
    }
}

/// Copy pairs (see [`TypeState::same`]).
pub type Copies = Small<(u8, u8), 12>;
/// Registers of a class.
type Members = Small<u8, 24>;

/// Types of the accumulator and of every register, at an instruction
/// boundary.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct TypeState {
    pub acc: Ty,
    pub regs: Regs,
    /// Copies: registers holding the same value (copied by `Ldar` and
    /// `Star`, neither rewritten since) form a class, named by its lowest
    /// register. Here each other register of a class, with that lowest
    /// (sorted by register); registers alone aren't. What an instruction
    /// proves about a register (a shape guard passed, a transition) holds
    /// for its copies (see [`copies`]).
    pub same: Copies,
    /// The class `acc` holds the value of, if any.
    pub acc_same: Option<u8>,
}

impl TypeState {
    fn any(nregs: usize) -> TypeState {
        TypeState { acc: Ty::Any, regs: Regs::filled(nregs, Ty::Any), same: Copies::new(), acc_same: None }
    }

    /// Join `other` into `self`; returns whether `self` changed. Copies
    /// stay copies only where both say so.
    fn join(&mut self, other: &TypeState) -> bool {
        let acc = self.acc.join(other.acc);
        let mut changed = acc != self.acc;
        self.acc = acc;
        changed |= self.regs.join(&other.regs);
        if !self.same.is_empty() {
            let before = self.same.len();
            self.same.retain(|&(r, c)| other.class(r as usize) == c);
            changed |= self.same.len() != before;
        }
        if self.acc_same.is_some() && self.acc_same != other.acc_same {
            self.acc_same = None;
            changed = true;
        }
        changed
    }

    /// The class of register `r` (its lowest copy).
    fn class(&self, r: usize) -> u8 {
        class_in(self.same.as_slice(), r)
    }
}

/// Dead registers (and a dead `acc`) leave their classes.
fn leave_dead(st: &mut TypeState, live: &RegSet, acc_live: bool) {
    let old = std::mem::take(&mut st.same);
    // Per class (its lowest register), its lowest live register.
    let mut low = Copies::new();
    for &(r, c) in old.iter() {
        if !low.iter().any(|e| e.0 == c) {
            let first = std::iter::once(c)
                .chain(old.iter().filter(|e| e.1 == c).map(|e| e.0))
                .find(|&q| rs_has(live, q as usize));
            if let Some(l) = first {
                low.push((c, l));
            }
        }
        if rs_has(live, r as usize)
            && let Some(&(_, l)) = low.iter().find(|e| e.0 == c)
            && l != r
        {
            st.same.push((r, l));
        }
    }
    st.same.sort_unstable();
    let acc = st.acc_same.and_then(|c| match low.iter().find(|e| e.0 == c) {
        Some(&(_, l)) => Some(l),
        None => rs_has(live, c as usize).then_some(c),
    });
    st.acc_same = if acc_live { acc } else { None };
}

/// The class of register `r` in copies `same` (see [`TypeState::same`]).
fn class_in(same: &[(u8, u8)], r: usize) -> u8 {
    match same.binary_search_by_key(&(r as u8), |e| e.0) {
        Ok(k) => same[k].1,
        Err(_) => r as u8,
    }
}

/// The registers of class `c` in copies `same`, lowest first.
fn members(same: &[(u8, u8)], c: u8) -> Members {
    std::iter::once(c).chain(same.iter().filter(|e| e.1 == c).map(|e| e.0)).collect()
}

/// Make the registers `regs` (sorted) one class in `same`, the others
/// keeping theirs.
fn set_class(same: &mut Copies, regs: &[u8]) {
    same.retain(|e| !regs.contains(&e.0));
    if let Some((&low, rest)) = regs.split_first() {
        same.extend(rest.iter().map(|&q| (q, low)));
    }
    same.sort_unstable();
}

/// After `insn` (the out-state `out`, from the in-state `st`): track copies
/// (`Ldar` makes `acc` a copy, `Star` a register; anything else writing
/// `acc` ends its copy), and give the copies of the register an instruction
/// learned something about (its operand, whose type changed and which it
/// doesn't write) that type too.
fn copies(insn: &Insn, st: &TypeState, out: &mut TypeState, fixed_from: usize) {
    let n = st.regs.len();
    let mut same = st.same.clone();
    out.acc_same = st.acc_same;
    if insn.bail {
        out.acc_same = None;
        out.same = same;
        return;
    }
    let r = insn.reg as usize;
    match insn.op {
        Op::Ldar if r < n => out.acc_same = Some(class_in(&same, r)),
        Op::Star if r < n => {
            // `r` leaves its class: the others' lowest may change.
            let old = class_in(&same, r);
            let rest: Members = members(&same, old).iter().copied().filter(|&q| q as usize != r).collect();
            same.retain(|e| e.0 as usize != r && e.1 != old);
            set_class(&mut same, &rest);
            match out.acc_same {
                // `acc` copies class `c`: `r` joins it.
                Some(c) => {
                    let c = if c as usize == r { rest.first().copied().unwrap_or(r as u8) } else { c };
                    let mut joined: Members = members(&same, c)
                        .iter()
                        .copied()
                        .filter(|&q| q as usize != r)
                        .chain(std::iter::once(r as u8))
                        .collect();
                    joined.sort_unstable();
                    joined.dedup();
                    set_class(&mut same, &joined);
                    out.acc_same = Some(joined[0]);
                }
                None => out.acc_same = Some(r as u8),
            }
        }
        _ => {
            // What the instruction learned about its operand holds for the
            // operand's copies.
            if insn.uses_reg_value() && r < n && out.regs[r] != st.regs[r] {
                let t = out.regs[r];
                let c = class_in(&same, r);
                for &q in members(&same, c).iter().filter(|&&q| (q as usize) < fixed_from) {
                    out.regs.set(q as usize, t);
                }
                if out.acc_same == Some(c) && writes_acc(insn).is_none() {
                    out.acc = t;
                }
            }
            if writes_acc(insn).is_some() {
                out.acc_same = None;
            }
        }
    }
    out.same = same;
}

/// Whether `insn` may leave compiled code: anything but moves and
/// constants (see `Lowering::inline_poly`).
fn may_exit_between(insn: &Insn) -> bool {
    insn.bail
        || insn.guard != 0
        || !matches!(
            insn.op,
            Op::Nop
                | Op::Ldar
                | Op::Star
                | Op::Mov
                | Op::LdaSmi
                | Op::LdaConstant
                | Op::LdaCallee
                | Op::LdaNewTarget
                | Op::LdaUndefined
                | Op::LdaNull
                | Op::LdaHole
                | Op::LdaTrue
                | Op::LdaFalse
        )
}

/// `Some(())` if `insn` may write `acc` (other than `Ldar`).
fn writes_acc(insn: &Insn) -> Option<()> {
    let keeps = insn.store_check
        || insn.alloc == 0
            && insn.native == 0
            && (insn.jumps()
                || matches!(
                    insn.op,
                    Op::Nop | Op::Jump | Op::Star | Op::SetNamed | Op::SetKeyed | Op::StaGlobal | Op::CheckHole
                ));
    (!keeps).then_some(())
}

/// Inputs to stencil selection that are fixed for a compilation.
#[derive(Clone, Copy)]
struct Spec<'a> {
    /// `None`: no specialization; every type is `Any`, every stencil generic.
    widened: Option<&'a HashSet<usize>>,
    /// Registers pinned as doubles (they live in FP slots).
    pinned: &'a [bool],
    /// Whether `acc` is live into each instruction, and which registers
    /// are. [`infer`] gives dead values the type `Bot`, so a value that is
    /// never read (a comparison's boolean after its jump, a temporary out
    /// of scope) doesn't widen a join or need conversions on its way there.
    acc_live: &'a [bool],
    reg_live: &'a [RegSet],
    /// Per instruction, its inline cache's contents (property instructions
    /// in VM frames); empty otherwise.
    props: &'a Props,
    /// The cases of polymorphic `props`.
    polys: &'a [Cases],
    /// Per instruction: an int32 add whose result only feeds the bitwise
    /// operation right after it, so it may wrap (`(a + b) | 0`).
    wraps: &'a [bool],
    /// Per instruction: `acc` is never a negative int32 there (see
    /// [`nonneg_acc`]).
    nonneg: &'a [bool],
    /// Per instruction: a `GetNamed` whose value only goes into the
    /// `SetNamed` right after it (`a.x = b.y`): a number stays boxed (see
    /// [`select_property`]).
    moved: &'a [bool],
    /// For VM functions: each frame's feedback (property names; see
    /// [`lower`] for frames).
    feedback: Option<&'a [Feedback]>,
    /// Per call instruction, the type its result is predicted to have
    /// (checked after the call; see [`Ty::of_result`]); `Any` for none.
    rets: &'a [Ty],
    /// An object of at least a stable shape has exactly it (see
    /// `Shape::is_stable`): the code has no store through the runtime,
    /// which could add a transition while the code runs (only calls check
    /// the code epoch after them).
    stable_ok: bool,
    /// A prototype's indices are protected (see `Vm::protect_indices`):
    /// element stores through the interpreter.
    indices_protected: bool,
    /// A fixed-length buffer has been detached, or one made immutable (see
    /// `Vm::views_detached`): typed array elements through the stencils
    /// checking the view's buffer (`tget_*_d*`, `tset_*_d*`),
    /// a typed array's `length` through the runtime.
    views_detached: bool,
    /// Some view tracks a growable shared buffer's length or is longer
    /// than `i32::MAX` (see `Vm::checked_length_views`): a known typed
    /// array's `length` checked.
    checked_length_views: bool,
    /// Registers from here keep their types: what an instruction learns
    /// about a copy of one isn't given to it (see [`copies`]). The values
    /// of loads moved out of loops (`hoist_loads`): a loop learning their
    /// shape (from a check on a copy) gave the loop's back edge another
    /// type than its entry, and inference went over the loop again (71's
    /// compiles 20-37% slower).
    fixed_from: usize,
    /// The compiled function's registers its closures capture (see
    /// [`captured_regs`]): never typed nor copies, as a closure may write
    /// them whenever code may run.
    captured: &'a [bool],
}

/// What [`select`] decided for one instruction: the stencil family, the
/// operand-type case (`"ii"`, `"f"`, … or `""` for generic) and the
/// out-state.
struct Sel {
    base: &'static str,
    case: &'static str,
    out: TypeState,
    /// The stencil's operands `(imm, imm64, imm64b)`, if `select` worked
    /// them out (property accesses on a known shape).
    ops: Option<(i32, u64, u64)>,
    /// A piece checking `acc` before the stencil, with its `imm64`: a
    /// store's value against the field's type. It exits before the
    /// instruction.
    check: Option<(&'static str, u64, u64)>,
    /// A piece checking a call's result against its predicted type, with
    /// its `imm64`. It exits after the call, with the result.
    result: Option<(&'static str, u64)>,
    /// A piece after the stencil (`unbox_num_acc`).
    post: Option<&'static str>,
    /// A soft load's miss path ([`Insn::soft`]).
    soft: Option<Soft>,
    /// A store of an int32 `acc` into a field typed `Num`: in the object's
    /// own memory, it goes in as a double (the `_d` stores; see
    /// `object::FieldType::Num`).
    dbl: bool,
    /// The register whose slot the stencil reads, if not the
    /// instruction's: a copy's, if in memory or a general register (see
    /// [`slot_reg`]).
    reg: Option<u8>,
}

impl Sel {
    fn new(base: &'static str, case: &'static str, out: TypeState) -> Sel {
        Sel { base, case, out, ops: None, check: None, result: None, post: None, soft: None, reg: None, dbl: false }
    }
}

/// A soft load's miss: the runtime's load (`get_named_rt`) of the name
/// `name` (an `Atom`), a check that the value fits the type a hit gives
/// (`check`, as a store's), and on to after the access.
#[derive(Clone, Copy, Debug)]
struct Soft {
    name: u64,
    check: Option<(&'static str, u64, u64)>,
}

/// The register whose slot the stencil for `insn` reads: `sel.reg` if its
/// home is memory or a general register, else the instruction's (`reg2`
/// for `push` and `pop`).
fn slot_reg(insn: &Insn, sel: &Sel, homes: &[Home]) -> u8 {
    let own = match insn.native {
        1 | 2 | 4 | 15 | 17 => insn.reg2,
        // `Math.pow`'s base, `Math.max`'s and `min`'s first.
        7..=9 | 14 | 16 => insn.reg2 + 1,
        _ => insn.reg,
    };
    match sel.reg.map(|r| (r, homes.get(r as usize).copied().unwrap_or(Home::Mem))) {
        Some((r, Home::Mem | Home::Gpr(_))) => r,
        _ => own,
    }
}

/// The type case of a one-operand number operation on `acc`.
fn num_case(acc: Ty) -> &'static str {
    match acc {
        Ty::I32 => "i",
        Ty::F64 => "f",
        _ => "",
    }
}

/// The type case of a two-operand number operation, acc first.
fn pair_case(acc: Ty, reg: Ty) -> &'static str {
    match (acc, reg) {
        (Ty::I32, Ty::I32) => "ii",
        (Ty::I32, Ty::F64) => "if",
        (Ty::F64, Ty::I32) => "fi",
        (Ty::F64, Ty::F64) => "ff",
        _ => "",
    }
}

/// Relations for the generic comparison stencils, between a register or
/// literal operand `x` and `acc` (`a`): masks of the orders (`x` less,
/// equal, greater than `a`, unordered: bits 0–3) they hold for (`holds` in
/// `stencils/stencils.rs`).
const REL_X_LT_A: i32 = 0b0001;
const REL_A_LT_X: i32 = 0b0100;
const REL_X_LE_A: i32 = 0b0011;
const REL_A_LE_X: i32 = 0b0110;

/// The relation code of a test `r OP acc`.
fn rel_code(op: Op) -> i32 {
    match op {
        Op::TestLessThan => REL_X_LT_A,
        // `r > acc` is `acc < r`, `r >= acc` is `acc <= r`.
        Op::TestGreaterThan => REL_A_LT_X,
        Op::TestLessThanOrEqual => REL_X_LE_A,
        Op::TestGreaterThanOrEqual => REL_A_LE_X,
        op => unreachable!("{op:?} is not relational"),
    }
}

/// Whether a value of type `t` is an object other than a string: two such
/// are equal (`==` or `===`) only if they are the same object.
fn identity_ty(t: Ty) -> bool {
    ty_class(t).is_some_and(|c| !matches!(c, Class::String | Class::BigInt))
}

/// The class of cells of type `t`, if its shape says.
fn ty_class(t: Ty) -> Option<Class> {
    t.shape().map(|s| unsafe { (*(s as *const Shape)).class })
}

/// Whether `a OP b` (`op` `===` or `==`) is the identity of its operands,
/// of types `a` and `b`: both of [`identity_ty`], and for `==` not a symbol
/// and an object, which converts to a primitive (IsLooselyEqual steps
/// 11-12: the symbol it may return is equal).
fn identity_test(op: Op, a: Ty, b: Ty) -> bool {
    let symbol = |t: Ty| ty_class(t) == Some(Class::Symbol);
    identity_ty(a) && identity_ty(b) && (op == Op::TestStrictEqual || symbol(a) == symbol(b))
}

/// Whether every typed array's `length` is %TypedArray%.prototype's builtin
/// getter's under this prototype epoch (which the compiled code is for),
/// its slot relied on, so that compiled code reads a typed array's from
/// its header on its class alone, as an array's: no typed array's shape
/// has a `length`, each has its kind's prototype, which has none (a kind's
/// prototype not one yet is checked when it gets its first typed array,
/// see `typed::note_proto`, and relied on from when it becomes one,
/// `Vm::make_prototype`), with %TypedArray%.prototype for prototype,
/// all of one realm (`Vm::typed_length_unusual`).
fn typed_lengths_standard() -> bool {
    use crate::object::{ACCESSOR, PROTOTYPE, as_object};
    let vm = unsafe { &mut *crate::interp::current_vm() };
    if vm.typed_length_unusual || !vm.realms.is_empty() {
        return false;
    }
    let name = vm.a_length;
    let sp = vm.typed_array_prototype;
    unsafe {
        if sp.is_null() || Obj::from_ptr(sp).flags() & PROTOTYPE == 0 || crate::proxy::is_proxy(vm, Obj::from_ptr(sp)) {
            return false;
        }
        let ss = Obj::from_ptr(sp).shape().live();
        let Some(k) = ss.lookup(name) else { return false };
        if ss.attrs()[k as usize] & ACCESSOR == 0 {
            return false;
        }
        let at = Object::slot(sp, ss.location(k));
        if !crate::typed::is_length_getter(*(*as_object(*at)).elems.get()) {
            return false;
        }
        for &p in &vm.typed_prototypes {
            if p.flags() & PROTOTYPE == 0 {
                continue;
            }
            let s = p.shape().live();
            if s.dictionary
                || s.lookup(name).is_some()
                || s.proto != crate::object::object_value(sp)
                || crate::proxy::is_proxy(vm, p)
            {
                return false;
            }
        }
        let protos: Vec<Value> = (vm.typed_prototypes.iter())
            .filter(|p| p.flags() & PROTOTYPE != 0)
            .map(|p| crate::object::object_value(p.ptr()))
            .collect();
        protos.into_iter().for_each(rely_on_protos);
        // (And those that become prototypes: `Vm::make_prototype`.)
        vm.typed_lengths_relied = vm.jit_proto_epoch().wrapping_add(1);
        rely_on_slot(at as u64);
    }
    true
}

/// Whether a value of type `t` is a typed array whose `length` is
/// %TypedArray%.prototype's builtin getter's under this prototype epoch
/// (which the compiled code is for), its slot relied on: its shape (or,
/// `Ty::Ext`, one made from it, while none has left it: its prototype
/// the same) has no `length`, no typed array's has ever had one
/// (`Vm::typed_length_unusual`), and the prototypes reach the getter with no
/// slotless `length` or proxy before it.
fn typed_length_known(t: Ty) -> bool {
    use crate::object::{ACCESSOR, Class, PROTOTYPE, as_object};
    let Some(s) = t.shape() else { return false };
    let vm = unsafe { &mut *crate::interp::current_vm() };
    let shape = unsafe { &*(s as *const Shape) };
    if shape.class != Class::TypedArray || vm.typed_length_unusual || shape.dictionary {
        return false;
    }
    let name = vm.a_length;
    if shape.lookup(name).is_some() {
        return false;
    }
    let mut p = shape.proto;
    let at = loop {
        if !p.is_cell() {
            return false;
        }
        let o = as_object(p);
        unsafe {
            if Obj::from_ptr(o).flags() & PROTOTYPE == 0
                || crate::proxy::is_proxy(vm, Obj::from_ptr(o))
                || vm.virtual_own(Obj::from_ptr(o), name).is_some()
            {
                return false;
            }
            let ps = Obj::from_ptr(o).shape().live();
            if let Some(k) = ps.lookup(name) {
                if ps.attrs()[k as usize] & ACCESSOR == 0 {
                    return false;
                }
                let at = Object::slot(o, ps.location(k));
                if !crate::typed::is_length_getter(*(*as_object(*at)).elems.get()) {
                    return false;
                }
                break at;
            }
            p = ps.proto;
        }
    };
    if let Ty::Ext(_) = t {
        if shape.left.get() {
            return false;
        }
        shape.lineage_relied.set(true);
    }
    rely_on_protos(shape.proto);
    rely_on_slot(at as u64);
    true
}

/// Whether a value of type `t` is never null or undefined.
fn never_nullish(t: Ty) -> bool {
    matches!(t, Ty::I32 | Ty::F64 | Ty::Obj(_) | Ty::Ext(_))
}

/// Choose the operation's type case from its in-state. Instructions in
/// `widened` overflowed int32 before, so they produce a double instead of
/// exiting. A store to a pinned register makes it `F64` (an int32 is
/// converted).
fn select(insn: &Insn, i: usize, st: &TypeState, spec: &Spec) -> Sel {
    let mut sel = select_types(insn, i, st, spec);
    // A load only checking its receiver (`emit_poly` handles `poly`), and
    // the store of its value, which nothing reads.
    // A load into `acc` that nothing reads (an inlined callee's `acc =
    // undefined` at its start, say) emits nothing.
    let dead = !insn.bail
        && matches!(
            insn.op,
            Op::Ldar
                | Op::LdaSmi
                | Op::LdaUndefined
                | Op::LdaNull
                | Op::LdaHole
                | Op::LdaTrue
                | Op::LdaFalse
                | Op::LdaConstant
                | Op::LdaCallee
        )
        && spec.acc_live.get(i + 1) == Some(&false);
    // The check before a typed array's `length` (`Prop::TypedLength`)
    // where the receiver's type shows what it would (`typed_length_known`).
    let reg = st.regs.get(insn.reg as usize).copied().unwrap_or(Ty::Any);
    if insn.check_only
        && insn.op == Op::GetNamed
        && spec.props.get(i + 1) == Some(&Prop::TypedLength)
        && (typed_length_known(reg) || typed_lengths_standard())
    {
        sel.base = "nop";
        sel.case = "";
        sel.post = None;
        sel.ops = None;
        sel.out.regs.set(insn.reg as usize, reg);
    } else if dead || insn.check_only && matches!(insn.op, Op::Star | Op::Ldar) {
        sel.base = "nop";
        sel.case = "";
    } else if insn.check_only && sel.base.starts_with("get_") {
        if matches!(sel.case, "nc" | "na" | "np") {
            sel.base = "nop";
        } else if let Some(c) = spec.props.get(i).and_then(|&p| Case::of(p)) {
            sel.base = "check_shape";
            sel.ops = Some((0, c.shape, 0));
        } else {
            unreachable!("a load proven to hold the callee has a case");
        }
        sel.case = "";
        sel.post = None;
    }
    if insn.store_check {
        sel.out.acc = st.acc;
    }
    copies(insn, st, &mut sel.out, spec.fixed_from);
    sel
}

/// Whether a push of a value of type `v` onto an array of shape `s` leaves
/// it that shape: its elements' type already takes any such value
/// (`Vm::store_element` joins it with `FieldType::of`; the stencils'
/// `fits_code` and `push_transition` agree). Not for `NO_ELEMENTS`, an
/// empty array's or a flagged one's. An object of at least a stable shape
/// has exactly it (relied on, as by `select_cached`).
fn push_keeps_shape(s: u64, v: Ty, spec: &Spec) -> bool {
    let s = (s as *const Shape).live();
    if s.class != crate::object::Class::Array || s.elems_code == crate::layout::NO_ELEMENTS {
        return false;
    }
    match (s.elems, v) {
        (FieldType::Any, _) => true,
        (FieldType::Int | FieldType::Num, Ty::I32) | (FieldType::Num, Ty::F64) => true,
        (FieldType::Obj(e), Ty::Obj(x)) => e as u64 == x,
        (FieldType::Obj(e), Ty::Ext(x)) if e as u64 == x => {
            let e = e.live();
            spec.stable_ok && e.is_stable() && {
                e.relied.set(true);
                true
            }
        }
        _ => false,
    }
}

/// [`select`], but for the copies.
fn select_types(insn: &Insn, i: usize, st: &TypeState, spec: &Spec) -> Sel {
    use Ty::{Any, F64, I32};
    // A check moved before a loop (see `hoist_guards`).
    if insn.op == Op::Nop
        && let Some(&Prop::Const { at, expect, .. }) = spec.props.get(i)
    {
        return Sel { ops: Some((0, at, expect)), ..Sel::new("guard_word", "", st.clone()) };
    }
    let Some(widened) = spec.widened else {
        let any = TypeState::any(st.regs.len());
        let no = Spec { widened: Some(&HashSet::default()), ..*spec };
        let mut sel = select_types(insn, i, &any, &no);
        // Generic code knows no shapes, and keeps `acc` boxed: no typed
        // array's element (a key checked to be an index gives it
        // unboxed), but the generic load, through the runtime.
        if sel.base == "tget" {
            let table = unsafe { (*crate::interp::current_vm()).single_chars_at() };
            return Sel { ops: Some((0, table, 0)), ..Sel::new("get_keyed_rt", "", any) };
        }
        if matches!(sel.case, "nc" | "na") {
            return Sel::new("bail", "", any);
        }
        let (base, case) = (sel.base, sel.case);
        if sel.ops.is_some() {
            sel.out = any;
            return sel;
        }
        // Generic code keeps `acc` boxed, so `lda_smi`, not `lda_smi_i`.
        let case = if base == "lda_smi" { "" } else { case };
        return Sel::new(base, case, any);
    };
    let mut out = st.clone();
    let reg = st.regs.get(insn.reg as usize).copied().unwrap_or(Any);
    // An int32 op: exits on overflow unless it overflowed before.
    let int_op = |exits: &'static str, widened_case: &'static str| {
        if widened.contains(&i) { (widened_case, F64) } else { (exits, I32) }
    };
    let wraps = spec.wraps.get(i).copied().unwrap_or(false);
    let (base, case) = match insn.op {
        _ if insn.bail => ("bail", ""),
        _ if insn.close => {
            out.acc = Any;
            ("close_upvalues", "")
        }
        // A number is never the function an inlined call expects.
        _ if insn.guard != 0 && matches!(reg, I32 | F64) => ("bail", ""),
        _ if insn.guard != 0 && insn.tail => {
            return Sel { ops: Some((interp::FLAGS as i32, insn.guard, 0)), ..Sel::new("check_tail_callee", "", out) };
        }
        // Its copies too (the dispatch guards a copy made for the call:
        // the inlined code reads the original).
        _ if insn.assume != 0 => {
            let r = insn.reg as usize;
            if r < st.regs.len() {
                for q in members(&st.same, class_in(&st.same, r)).iter() {
                    if (*q as usize) < spec.fixed_from {
                        out.regs.set(*q as usize, Ty::Obj(insn.assume));
                    }
                }
            }
            out.regs.set(r, Ty::Obj(insn.assume));
            return Sel::new("nop", "", out);
        }
        // An allocation scalar replacement removed: its check only.
        _ if insn.native == 3 => {
            let c = unsafe { (*(insn.alloc as *const CallSite)).ctor.as_deref().unwrap() };
            out.acc = Any;
            return Sel { ops: Some((0, c.proto_at as u64, c.proto)), ..Sel::new("ctor_check", "", out) };
        }
        // The receiver in `reg2` (read where its copies' lowest is), known
        // to be an array if its type has an array's shape; `push`'s
        // argument in `acc`.
        _ if insn.native == 1 || insn.native == 2 => {
            let a = insn.reg2 as usize;
            let array = st
                .regs
                .get(a)
                .and_then(|t| t.shape())
                .is_some_and(|s| unsafe { (*(s as *const Shape)).class == crate::object::Class::Array });
            // A push onto an array of numbers takes it to keep them numbers
            // (int32s, or any), and so its shape: `knc` exits rather than
            // widen them, and the push is then `widened` (as int32
            // arithmetic that overflowed). Not an array of objects of a
            // shape: one of another is common (a stack of a parser's
            // nodes), and the exact type it keeps made other sites check
            // for one shape, which univer's `_parse` failed at 250,000
            // times (+1.2%).
            let recv = st.regs.get(a).copied().unwrap_or(Any);
            let keep = insn.native == 1
                && !widened.contains(&i)
                && recv.shape().is_some_and(|x| {
                    let x = (x as *const Shape).live();
                    x.class == crate::object::Class::Array && matches!(x.elems, FieldType::Int | FieldType::Num)
                });
            let case = match (insn.native, st.acc == I32, array) {
                (1, true, true) if keep => "i_knc",
                (1, true, true) => "i_nc",
                (1, true, false) => "i",
                (1, false, true) if keep => "knc",
                (_, _, true) => "nc",
                _ => "",
            };
            let (base, acc) = if insn.native == 1 { ("array_push", I32) } else { ("array_pop", Any) };
            out.acc = acc;
            // Otherwise a push may widen the array's elements' type, which
            // changes its shape (`push_transition`, `Vm::store_element`): an
            // array's exact shape, in any register that may hold it, becomes
            // a lower bound, as after a keyed store that appended. Not a
            // shape whose elements take the value as it is: an array of it
            // keeps it, whichever the receiver is. And where the receiver's
            // shape is exact, only registers of that shape may hold it.
            if insn.native == 1 && !keep {
                out.regs.map(|_, t| match t {
                    Ty::Obj(x)
                        if (x as *const Shape).live().class == crate::object::Class::Array
                            && recv.shape().is_none_or(|r| r == x || recv != Ty::Obj(r))
                            && !push_keeps_shape(x, st.acc, spec) =>
                    {
                        Ty::Ext(x)
                    }
                    t => t,
                });
            }
            return Sel { reg: (a < st.regs.len()).then(|| st.class(a)), ..Sel::new(base, case, out) };
        }
        // `charCodeAt`: the receiver in `reg2` (as `push`'s), the index in
        // `acc`; a unit. `fromCharCode`: the unit in `acc`, the table of
        // single-unit strings an operand.
        _ if insn.native == 4 => {
            let a = insn.reg2 as usize;
            let case = if st.acc == I32 { "i" } else { "" };
            out.acc = I32;
            return Sel { reg: (a < st.regs.len()).then(|| st.class(a)), ..Sel::new("char_code_at", case, out) };
        }
        // `Math.sqrt`: its argument in `acc`; `Math.pow`: the exponent in
        // `acc`, the base in its window register (in memory). A double.
        _ if insn.native == 6 || insn.native == 7 => {
            let case = match st.acc {
                I32 if insn.native == 6 => "i",
                F64 => "f",
                _ => "",
            };
            out.acc = F64;
            let base = if insn.native == 6 { "math_sqrt" } else { "math_pow" };
            return Sel::new(base, case, out);
        }
        // `Math.abs`: its argument in `acc`; an int32 stays one (leaving at
        // -2**31), a double's in `facc`, a boxed one's boxed.
        _ if insn.native == 12 => {
            let case = num_case(st.acc);
            out.acc = match st.acc {
                I32 | F64 => st.acc,
                _ => Any,
            };
            return Sel::new("math_abs", case, out);
        }
        // A leaf native of one argument, boxed in `acc`: its function
        // called directly (`call_leaf`), not through `cloison_rt_call`.
        _ if insn.native == 13 => {
            out.acc = Any;
            let Some(&Prop::Leaf { func }) = spec.props.get(i) else { unreachable!("a leaf call without its native") };
            return Sel { ops: Some((0, func, 0)), ..Sel::new("call_leaf", "", out) };
        }
        // A leaf native of two arguments, or of a receiver and one: the
        // first (or the receiver) in memory, the other boxed in `acc`; the
        // function stored as the VM's callee (`call_leaf2`).
        // (Or of a receiver and at most one, allocating: `call_alloc_this`.)
        _ if matches!(insn.native, 14 | 15 | 17) => {
            out.acc = Any;
            let Some(&Prop::Leaf { func }) = spec.props.get(i) else { unreachable!("a leaf call without its native") };
            let callee = unsafe { &raw mut (*crate::interp::current_vm()).callee } as u64;
            let base = match insn.native {
                14 => "call_leaf2",
                15 => "call_leaf_this",
                _ => "call_alloc_this",
            };
            return Sel { ops: Some((0, func, callee)), ..Sel::new(base, "", out) };
        }
        // `Math.imul`: the first in memory, the second boxed in `acc`; an
        // int32.
        _ if insn.native == 16 => {
            out.acc = I32;
            return Sel::new("math_imul", "", out);
        }
        // `Math.max` and `Math.min`: the first in its window register (in
        // memory), the second boxed in `acc`; one of them, as it is (an
        // int32 stays one: a double would widen the fields it goes to).
        // Of two int32s, an int32; of two doubles, a double (`_ff`, in
        // `facc`: BeepBox's limiter's `Math.max` of two `Math.abs` typed
        // what followed it, all through the generic arithmetic).
        _ if insn.native == 8 || insn.native == 9 => {
            let first = st.regs.get(insn.reg2 as usize + 1).copied().unwrap_or(Any);
            let base = if insn.native == 8 { "math_max" } else { "math_min" };
            return match (first, st.acc) {
                (F64, F64) => {
                    out.acc = F64;
                    Sel::new(base, "ff", out)
                }
                (I32, I32) => {
                    out.acc = I32;
                    Sel::new(base, "", out)
                }
                _ => {
                    out.acc = Any;
                    Sel::new(base, "", out)
                }
            };
        }
        _ if insn.native == 5 => {
            let case = if st.acc == I32 { "i" } else { "" };
            out.acc = Any;
            let table = unsafe { (*crate::interp::current_vm()).single_chars_at() };
            return Sel { ops: Some((0, table, 0)), ..Sel::new("from_char_code", case, out) };
        }
        // An inlined `new`: `this` allocated as an object literal is, with
        // the shape the constructor's root has (whose capacity doesn't
        // change once settled), after a check that the constructor's
        // `prototype` didn't change.
        _ if insn.alloc != 0 => {
            let site = unsafe { &*(insn.alloc as *const CallSite) };
            let c = site.ctor.as_deref().unwrap();
            debug_assert_eq!(&c.header[1..], &[1 << 8 | c.slots << 16, 0, 0], "the header `create_object` writes");
            out.acc = Ty::Obj(site.this_shape);
            return Sel {
                ops: Some((c.slots as i32, site.this_shape, c.heap as u64)),
                check: Some(("guard_word", c.proto_at as u64, c.proto)),
                ..Sel::new("create_object", "", out)
            };
        }
        _ if insn.on_shape && insn.guard == 1 => return Sel::new("guard_cell", "", out),
        // A sloppy callee's `this`: nothing if known to be an object, an exit
        // if never one (a number, or no value: an unboxed register's).
        _ if insn.on_shape && insn.guard == THIS_GUARD => {
            return match reg {
                Ty::Obj(s) | Ty::Ext(s) if !primitive_cell(s) => Sel::new("nop", "", out),
                Ty::I32 | Ty::F64 | Ty::Bot => Sel::new("bail", "", out),
                _ => Sel { ops: Some((PRIMITIVE_CELLS, 0, 0)), ..Sel::new("guard_object", "", out) },
            };
        }
        _ if insn.on_shape => {
            let family = insn.guard & FAMILY != 0;
            return Sel {
                ops: Some((0, insn.guard & !FAMILY, 0)),
                ..Sel::new(
                    match (family, insn.next_case) {
                        (false, true) => "shape_jne",
                        (false, false) => "shape_guard",
                        (true, true) => "family_jne",
                        (true, false) => "family_guard",
                    },
                    "",
                    out,
                )
            };
        }
        // A number, or no value, never is the callee (a soft load's may be
        // a number; its register may then be an unboxed int32's).
        _ if insn.guard != 0
            && !insn.on_shape
            && matches!(st.regs.get(insn.reg as usize), Some(Ty::I32 | Ty::F64 | Ty::Bot)) =>
        {
            return Sel::new("bail", "", out);
        }
        _ if insn.guard & CALL_CODE_GUARD != 0 => {
            return Sel { ops: Some((0, insn.guard & !CALL_CODE_GUARD, 0)), ..Sel::new("callee_is_code_jne", "", out) };
        }
        _ if insn.guard & CODE_GUARD != 0 && !insn.next_case => {
            return Sel {
                ops: Some((insn.imm, insn.guard & !CODE_GUARD, 0)),
                ..Sel::new("check_callee_code", "", out)
            };
        }
        _ if insn.guard & CODE_GUARD != 0 => {
            return Sel { ops: Some((insn.imm, insn.guard & !CODE_GUARD, 0)), ..Sel::new("callee_code_jne", "", out) };
        }
        _ if insn.guard != 0 && insn.next_case => {
            return Sel { ops: Some((0, insn.guard, 0)), ..Sel::new("callee_jne", "", out) };
        }
        _ if insn.guard != 0 => {
            return Sel { ops: Some((0, insn.guard, 0)), ..Sel::new("check_callee", "", out) };
        }
        // Through the runtime, which may run any JS, as a call: exact
        // shapes become lower bounds, and `IteratorOpen`'s state is
        // anything (in memory: see `Insn::state_regs`).
        _ if insn.rt_intrinsic() => {
            let Some(Prop::Intrinsic { desc, iter, epoch, addr }) = spec.props.get(i).copied() else {
                return Sel::new("bail", "", out);
            };
            out.regs.map(|_, t| match t {
                Ty::Obj(x) => Ty::Ext(x),
                t => t,
            });
            if let Some(r) = insn.state_regs() {
                out.regs.set(r, Any);
                out.regs.set(r + 1, Any);
            }
            out.acc = Any;
            // (An array's open, step and close in compiled code, the rest
            // as `rt_intrinsic`; see `iter_desc`.)
            let base = match insn.ic {
                RT_ITERATOR_NEXT => "iter_next",
                RT_ITERATOR_OPEN if iter => "iter_open",
                k if iter && is_iterator_close(k) => "iter_close",
                _ => "rt_intrinsic",
            };
            return Sel { ops: Some((epoch as i32, desc, addr)), ..Sel::new(base, "", out) };
        }
        // The callee may add properties to any object: exact shapes become
        // lower bounds (see `Ty::Ext`).
        Op::Call | Op::CallUndefined | Op::Construct => {
            out.regs.map(|_, t| match t {
                Ty::Obj(x) => Ty::Ext(x),
                t => t,
            });
            let base = match spec.props.get(i) {
                Some(Prop::Call { direct: true, superc: true, .. }) => "super_direct",
                Some(Prop::Call { direct: true, derived: false, .. }) if insn.op == Op::Construct => "construct_direct",
                Some(Prop::Call { direct: true, .. }) => "call_direct",
                _ => "call",
            };
            let (acc, result, post) = match spec.rets.get(i).copied().unwrap_or(Any) {
                I32 => (I32, Some(("check_acc_int", 0)), None),
                F64 => (F64, Some(("check_acc_num", 0)), Some("unbox_num_acc")),
                Ty::Obj(s) => (Ty::Obj(s), Some(("check_acc_shape", s)), None),
                _ => (Any, None, None),
            };
            out.acc = acc;
            let proven = matches!(spec.props.get(i), Some(Prop::Call { proven: true, .. }));
            let case = if base == "call_direct" && proven { "nc" } else { "" };
            return Sel { result, post, ..Sel::new(base, case, out) };
        }
        // ToInt32(a + b) is the 32-bit wrapping add: no exit, no widening.
        Op::Add if wraps && st.acc == I32 && reg == I32 => {
            out.acc = I32;
            ("add", "wrap_ii")
        }
        Op::AddSmi | Op::Inc if wraps && st.acc == I32 => {
            out.acc = I32;
            ("add_smi", "wrap_i")
        }
        Op::Sub if wraps && st.acc == I32 && reg == I32 => {
            out.acc = I32;
            ("sub", "wrap_ii")
        }
        op if op.plain() != op => unreachable!("decoded as plain jumps"),
        Op::Sub | Op::Mul => {
            let (case, ty) = match (st.acc, reg) {
                (I32, I32) => int_op("ii", "iif"),
                (I32, F64) => ("if", F64),
                (F64, I32) => ("fi", F64),
                (F64, F64) => ("ff", F64),
                _ => ("", Any),
            };
            out.acc = ty;
            (if insn.op == Op::Sub { "sub" } else { "mul" }, case)
        }
        // `r & acc`, …: an int32 (`>>>` a uint32, as `Sub`'s overflow).
        Op::ShiftRightLogical if (st.acc, reg) == (I32, I32) => {
            let (case, ty) = int_op("ii", "iif");
            out.acc = ty;
            ("shr", case)
        }
        Op::BitAnd | Op::BitOr | Op::BitXor | Op::ShiftLeft | Op::ShiftRight | Op::ShiftRightLogical => {
            let base = match insn.op {
                Op::BitAnd => "bit_and",
                Op::BitOr => "bit_or",
                Op::BitXor => "bit_xor",
                Op::ShiftLeft => "shl",
                Op::ShiftRight => "sar",
                _ => "shr",
            };
            if (st.acc, reg) == (I32, I32) {
                out.acc = I32;
                (base, "ii")
            } else {
                // Two numbers: an int32 whatever they are (the generic
                // stencil's, boxed, which is an int32 `acc` too), but for
                // `>>>`'s uint32. Not a BigInt's, which needs a BigInt.
                // (PdfJS's `decrypt`: `(... * c1 + c2) & 0xffff` of a
                // product that overflowed left `r`, and the loop, untyped.)
                let num = |t: Ty| matches!(t, I32 | F64);
                out.acc = if num(st.acc) && num(reg) && insn.op != Op::ShiftRightLogical { I32 } else { Any };
                (base, "")
            }
        }
        // `r % acc` on int32s: an int32, but for a zero or negative
        // divisor or a -0 (`mod_ii` exits; once it has, `mod_iif`).
        Op::Mod => {
            let (case, ty) = match (st.acc, reg) {
                (I32, I32) => int_op("ii", "iif"),
                _ => ("", Any),
            };
            out.acc = ty;
            ("mod", case)
        }
        // A quotient is a double, even an exact one.
        Op::Div => {
            let case = pair_case(st.acc, reg);
            out.acc = if case.is_empty() { Any } else { F64 };
            ("div", case)
        }
        // By the sign of k: a positive one never makes -0, a negative one
        // does from 0, and 0 does from a negative (`mul_smi_*_i`).
        Op::MulSmi => {
            let (case, ty) = match st.acc {
                I32 if widened.contains(&i) => ("iif", F64),
                I32 if insn.imm > 0 => ("pos_i", I32),
                I32 if insn.imm < 0 => ("neg_i", I32),
                I32 => ("zero_i", I32),
                F64 => ("f", F64),
                _ => ("", Any),
            };
            out.acc = ty;
            ("mul_smi", case)
        }
        Op::DivSmi => {
            let case = num_case(st.acc);
            out.acc = if case.is_empty() { Any } else { F64 };
            ("div_smi", case)
        }
        // On an int32 the count is part of the stencil (`stencil_for`);
        // `<< 0` and `>> 0` leave it as it is, `>>> 0` exits when it is
        // negative (the result is above 2^31 - 1).
        Op::ShiftLeftSmi | Op::ShiftRightSmi | Op::ShiftRightLogicalSmi => {
            let base = match insn.op {
                Op::ShiftLeftSmi => "shl_smi",
                Op::ShiftRightSmi => "sar_smi",
                _ => "shr_smi",
            };
            let shr0 = insn.op == Op::ShiftRightLogicalSmi && insn.imm & 31 == 0;
            match st.acc {
                I32 if insn.imm & 31 == 0 && !shr0 => {
                    out.acc = I32;
                    ("nop", "")
                }
                I32 if shr0 && widened.contains(&i) => {
                    out.acc = Any;
                    (base, "")
                }
                I32 => {
                    out.acc = I32;
                    (base, "i")
                }
                F64 if !shr0 => {
                    out.acc = I32;
                    (base, "f")
                }
                // Not known to be a number: checked to be an int32 (and
                // compiled generic once that check has exited), then as one
                // (a count of 0 mod 32 leaves it as is).
                Any if !shr0 && !widened.contains(&i) => {
                    out.acc = I32;
                    let (base, case) = if insn.imm & 31 == 0 { ("nop", "") } else { (base, "i") };
                    return Sel { check: Some(("check_acc_int", 0, 0)), ..Sel::new(base, case, out) };
                }
                _ => {
                    out.acc = if shr0 { Any } else { I32 };
                    (base, "")
                }
            }
        }
        // `acc OP k`: on an int32, `acc <= k` is `acc < k + 1` and `acc > k`
        // is `acc >= k + 1`. Generic: `rel_int`'s code with `x` = k.
        Op::JumpIfLessEqualSmi | Op::JumpIfGreaterSmi | Op::JumpIfGreaterEqualSmi => {
            let k = insn.imm;
            let code = match insn.op {
                Op::JumpIfLessEqualSmi => REL_A_LE_X,
                Op::JumpIfGreaterSmi => REL_X_LT_A,
                _ => REL_X_LE_A,
            };
            let generic = Sel { ops: Some((k, code as u64, 0)), ..Sel::new("jrel_smi", "", out.clone()) };
            return match (st.acc, insn.op) {
                (I32, Op::JumpIfLessEqualSmi) if k < i32::MAX => {
                    Sel { ops: Some((k + 1, 0, 0)), ..Sel::new("jlt_smi", "i", out) }
                }
                (I32, Op::JumpIfGreaterSmi) if k < i32::MAX => {
                    Sel { ops: Some((k + 1, 0, 0)), ..Sel::new("jge_smi", "i", out) }
                }
                (I32, Op::JumpIfGreaterEqualSmi) => Sel::new("jge_smi", "i", out),
                (F64, Op::JumpIfLessEqualSmi) => Sel::new("jle_smi", "f", out),
                (F64, Op::JumpIfGreaterSmi) => Sel::new("jgt_smi", "f", out),
                (F64, Op::JumpIfGreaterEqualSmi) => Sel::new("jge_smi", "f", out),
                _ => generic,
            };
        }
        // A `switch` case: `acc === k`, `acc` unchanged.
        Op::JumpIfStrictEqualSmi => ("jseq_smi", num_case(st.acc)),
        // `acc OP r` on int32s as an existing `<` stencil (`tlt_*` test
        // `r < acc`); generic `jrel`.
        Op::JumpIfLessEqual | Op::JumpIfGreater | Op::JumpIfGreaterEqual => {
            if (st.acc, reg) == (I32, I32) {
                let base = match insn.op {
                    Op::JumpIfLessEqual => "tlt_jf",
                    Op::JumpIfGreater => "tlt_jt",
                    _ => "jge",
                };
                (base, "ii")
            } else {
                let code = match insn.op {
                    Op::JumpIfLessEqual => REL_A_LE_X,
                    Op::JumpIfGreater => REL_X_LT_A,
                    _ => REL_X_LE_A,
                };
                return Sel { ops: Some((code, 0, 0)), ..Sel::new("jrel", "", out) };
            }
        }
        Op::TestGreaterThan | Op::TestLessThanOrEqual | Op::TestGreaterThanOrEqual => {
            out.acc = Any;
            if (st.acc, reg) == (I32, I32) {
                let base = match insn.op {
                    Op::TestGreaterThan => "test_gt",
                    Op::TestLessThanOrEqual => "test_le",
                    _ => "test_ge",
                };
                (base, "ii")
            } else {
                return Sel { ops: Some((rel_code(insn.op), 0, 0)), ..Sel::new("test_rel", "", out) };
            }
        }
        Op::TestStrictEqual | Op::TestEqual if identity_test(insn.op, st.acc, reg) => {
            out.acc = Any;
            ("test_id", "")
        }
        Op::TestStrictEqual => {
            out.acc = Any;
            if (st.acc, reg) == (I32, I32) { ("test_eq", "ii") } else { ("test_seq", "") }
        }
        // The compiled function's own `arguments` (see `Lowering`'s
        // `CreateArguments`): an array.
        Op::CreateArguments => {
            out.acc = Any;
            if let Some(&Prop::ArgumentsOf { func, off }) = spec.props.get(i) {
                return Sel { ops: Some((0, func, off as i64 as u64)), ..Sel::new("arguments_of", "", out) };
            }
            return Sel::new("create_arguments", "", out);
        }
        // A closure, through the runtime (see `Prop::Closure`).
        Op::CreateClosure => {
            if let Some(Prop::ClosureLocal { callee }) = spec.props.get(i).copied() {
                out.acc = Any;
                return Sel { ops: Some((0, callee, 0)), ..Sel::new("create_closure_local", "", out) };
            }
            let Some(Prop::Closure { callee, func }) = spec.props.get(i).copied() else {
                return Sel::new("bail", "", out);
            };
            out.acc = Any;
            return Sel {
                ops: Some(((interp::FUNC_OFF / 8) as i32, callee, func)),
                ..Sel::new("create_closure", "", out)
            };
        }
        // `typeof acc`: a constant if `acc`'s type says which, else
        // through the runtime.
        Op::TypeOf => {
            let Some(vm) = spec.feedback.map(|f| f[insn.frame as usize].vm) else {
                return Sel::new("bail", "", out);
            };
            let class = |s: u64| unsafe { (*(s as *const Shape)).class };
            let name = match st.acc {
                I32 | F64 => Some("number"),
                // (A native function's shape doesn't tell one with the
                // [[IsHTMLDDA]] internal slot, "undefined": none exists
                // unless `js::set_html_dda`.)
                Ty::Obj(s) | Ty::Ext(s) if class(s) == crate::object::Class::Native && crate::js::html_dda() => None,
                Ty::Obj(s) | Ty::Ext(s) => Some(match class(s) {
                    crate::object::Class::String => "string",
                    crate::object::Class::Symbol => "symbol",
                    crate::object::Class::BigInt => "bigint",
                    crate::object::Class::Function | crate::object::Class::Native => "function",
                    _ => "object",
                }),
                _ => None,
            };
            if let Some(name) = name {
                return const_sel(vm, name, out);
            }
            out.acc = Any;
            return Sel::new("type_of", "", out);
        }
        // A regular expression literal's new object, through the runtime:
        // the pattern and the flags are the 64-bit immediates.
        Op::CreateRegExp => {
            let Some(fb) = spec.feedback.map(|f| &f[insn.frame as usize]) else {
                return Sel::new("bail", "", out);
            };
            let k = |at: usize| unsafe { *fb.constants.add(at) }.to_bits();
            out.acc = Any;
            return Sel {
                ops: Some((0, k(insn.imm as usize), k(insn.ic as usize))),
                ..Sel::new("create_regexp", "", out)
            };
        }
        // A new, empty array, allocated in the stencil as `create_object`
        // (the shape and the heap's bump pointer are its operands); typed
        // `Ext` of the empty array's shape, which says only that it is a
        // cell.
        Op::CreateArray => {
            let Some(vm) = spec.feedback.map(|f| f[insn.frame as usize].vm) else {
                return Sel::new("bail", "", out);
            };
            let shape = unsafe { (*vm).array_shape };
            debug_assert_eq!(
                &crate::object::object_header(shape.live())[1..],
                &[1 << 8 | crate::object::Class::Array as u64, 0, 0],
                "the header `create_array` writes"
            );
            out.acc = Ty::Ext(shape as u64);
            let heap = unsafe { (*vm).heap.bump() };
            // A literal's: with room for its elements (`create_array_n`).
            let n = insn.imm;
            return Sel {
                ops: Some((n, shape as u64, heap as u64)),
                ..Sel::new(if n > 0 { "create_array_n" } else { "create_array" }, "", out)
            };
        }
        // `for … in`'s keys, through the runtime (the VM is the 64-bit
        // immediate): an array.
        Op::ForInKeys => {
            let Some(vm) = spec.feedback.map(|f| f[insn.frame as usize].vm) else {
                return Sel::new("bail", "", out);
            };
            out.acc = Ty::Ext(unsafe { (*vm).array_shape } as u64);
            return Sel { ops: Some((0, vm as u64, 0)), ..Sel::new("for_in_keys", "", out) };
        }
        // A new plain object of the shape the inline cache holds (none
        // yet: the interpreter hasn't run it), allocated in the stencil:
        // the slot count, the shape and the heap's bump pointer are its
        // operands.
        Op::CreateObject => {
            let Some(fb) = spec.feedback.map(|f| &f[insn.frame as usize]) else {
                return Sel::new("bail", "", out);
            };
            let shape = unsafe { (*fb.ic(insn.ic as usize)).shape };
            // (A zombie's, no object may have: the interpreter makes it
            // again, see `Vm::create_object`.)
            if shape.is_null() || shape.live().is_zombie() {
                return Sel::new("bail", "", out);
            }
            debug_assert_eq!(
                &crate::object::object_header(shape.live())[1..],
                &[1 << 8 | (insn.imm as u64) << 16, 0, 0],
                "the header `create_object` writes"
            );
            out.acc = Ty::Obj(shape as u64);
            let heap = unsafe { (*fb.vm).heap.bump() };
            return Sel { ops: Some((insn.imm, shape as u64, heap as u64)), ..Sel::new("create_object", "", out) };
        }
        // A constant the lowering gives (see `Lowering::global_this`).
        Op::LdaConstant if let Some(&Prop::Const { value, .. }) = spec.props.get(i) => {
            out.acc = Any;
            return Sel { ops: Some((0, value, 0)), ..Sel::new("lda_constant", "", out) };
        }
        // The constant is the 64-bit immediate: a double goes to `facc`.
        Op::LdaConstant => {
            let Some(fb) = spec.feedback.map(|f| &f[insn.frame as usize]) else {
                return Sel::new("bail", "", out);
            };
            let v = unsafe { *fb.constants.add(insn.imm as usize) };
            out.acc = Ty::of(v);
            let (case, bits) = match v.as_number() {
                Some(d) if out.acc == F64 => ("f", d.to_bits()),
                _ => ("", v.to_bits()),
            };
            return Sel { ops: Some((0, bits, 0)), ..Sel::new("lda_constant", case, out) };
        }
        Op::TestUndefined | Op::TestNull | Op::TestNullish => {
            out.acc = Any;
            if never_nullish(st.acc) {
                ("lda_false", "")
            } else {
                let base = match insn.op {
                    Op::TestUndefined => "test_undefined",
                    Op::TestNull => "test_null",
                    _ => "test_nullish",
                };
                (base, "")
            }
        }
        Op::Nop => ("nop", ""),
        Op::Negate => {
            let (case, ty) = match st.acc {
                I32 => int_op("i", "iif"),
                F64 => ("f", F64),
                _ => ("", Any),
            };
            out.acc = ty;
            ("neg", case)
        }
        Op::BitNot => {
            out.acc = if st.acc == I32 { I32 } else { Any };
            ("bit_not", if st.acc == I32 { "i" } else { "" })
        }
        // The frame's function (`Lowering`'s `LdaCallee`: a constant if it
        // knows which, an `LdaConstant`): the root's in its header
        // (`lda_callee`), an inlined frame's where its guard wrote it,
        // `imm` bytes from the registers (`lda_callee_fr`).
        Op::LdaCallee => {
            out.acc = Any;
            let name = if insn.frame == 0 { "lda_callee" } else { "lda_callee_fr" };
            return Sel { ops: Some((insn.imm, 0, 0)), ..Sel::new(name, "", out) };
        }
        // The compiled function's own `new.target` (an inlined frame's is a
        // constant, or its function: see `Lowering`'s `LdaNewTarget`).
        Op::LdaNewTarget => {
            out.acc = Any;
            let Some(Prop::NewTarget { at }) = spec.props.get(i).copied() else {
                return Sel::new("bail", "", out);
            };
            return Sel { ops: Some((0, at, 0)), ..Sel::new("lda_new_target", "", out) };
        }
        // `lda_upvalue` finds the cell in the frame's function, at byte
        // `imm`: after the in-object slots every closure has
        // (`vm::UPVALUES_OFF`); `_c`
        // has the cell (`Prop::Upvalue`).
        // An upvalue folded to its value (`Lowering::constant_upvalue`): a
        // typed array keeps its kind (no `_chk` on its elements).
        Op::LdaUpvalue if let Some(Prop::Const { value, .. }) = spec.props.get(i).copied() => {
            out.acc = match Ty::of(Value::from_bits(value)) {
                Ty::Obj(s) => Ty::Ext(s),
                t => t,
            };
            return Sel { ops: Some((0, value, 0)), ..Sel::new("lda_constant", "", out) };
        }
        Op::LdaUpvalue | Op::StaUpvalue => {
            if insn.op == Op::LdaUpvalue {
                out.acc = Any;
            }
            let load = insn.op == Op::LdaUpvalue;
            let int = matches!(spec.props.get(i), Some(Prop::Upvalue { int: true, .. })) && load;
            if int {
                out.acc = I32;
            }
            let post = int.then_some("check_acc_int");
            // The cell's offset in the function object, an access's
            // immediate in the stencils but `_c` and `_far`: past
            // `MAX_SLOT_OFF`, `_far` (in a register), or in an inlined
            // frame whose function isn't known the interpreter's.
            let at = crate::vm::UPVALUES_OFF + 8 * insn.imm as usize;
            let far = at > MAX_SLOT_OFF as usize;
            return match spec.props.get(i).copied() {
                Some(Prop::Upvalue { cell, .. }) if cell != 0 => Sel {
                    ops: Some((0, cell, 0)),
                    post,
                    ..Sel::new(if load { "lda_upvalue_c" } else { "sta_upvalue_c" }, "", out)
                },
                Some(Prop::UpvalueAt { .. }) if far => {
                    if load {
                        out.acc = Any;
                    }
                    Sel::new("bail", "", out)
                }
                Some(Prop::UpvalueAt { off }) => Sel {
                    ops: Some((at as i32, off as i64 as u64, 0)),
                    ..Sel::new(if load { "lda_upvalue_fr" } else { "sta_upvalue_fr" }, "", out)
                },
                _ if far => Sel {
                    post,
                    ops: Some((at as i32, 0, 0)),
                    ..Sel::new(if load { "lda_upvalue_far" } else { "sta_upvalue_far" }, "", out)
                },
                _ => Sel {
                    post,
                    ops: Some((at as i32, 0, 0)),
                    ..Sel::new(if load { "lda_upvalue" } else { "sta_upvalue" }, "", out)
                },
            };
        }
        // `x++`'s old value: a number is itself; anything else exits, for
        // the interpreter to convert.
        Op::ToNumber if matches!(st.acc, I32 | F64) => ("nop", ""),
        Op::ToNumber if widened.contains(&i) => ("bail", ""),
        Op::ToNumber => ("check_acc_num", ""),
        Op::Jump => ("jump", ""),
        Op::Return => ("return", ""),
        Op::LdaSmi => {
            out.acc = I32;
            ("lda_smi", "i")
        }
        Op::Ldar => {
            out.acc = reg;
            ("ldar", if reg == F64 { "f" } else { "" })
        }
        Op::Star => {
            let r = insn.reg as usize;
            out.regs.set(r, if spec.pinned[r] && st.acc <= F64 { F64 } else { st.acc });
            let case = match st.acc {
                F64 => "f",
                I32 => "i",
                _ => "",
            };
            ("star", case)
        }
        Op::Add => {
            let (case, ty) = match (st.acc, reg) {
                (I32, I32) => int_op("ii", "iif"),
                (I32, F64) => ("if", F64),
                (F64, I32) => ("fi", F64),
                (F64, F64) => ("ff", F64),
                _ => ("", Any),
            };
            out.acc = ty;
            let vm = crate::interp::current_vm();
            if case.is_empty() && !vm.is_null() {
                // (The string shape and the young heap's hole, for two short
                // strings' concatenation: `concat_short` in the stencils.
                // Compiled with no VM, as tests do, there are no strings.)
                let vm = unsafe { &mut *vm };
                debug_assert_eq!(vm.string_shape.live().capacity.get(), 0);
                return Sel {
                    ops: Some((0, vm.string_shape as u64, vm.heap.bump() as u64)),
                    ..Sel::new("add", case, out)
                };
            }
            ("add", case)
        }
        // A double's `x - 0` is `x` (-0 too, which `x + 0` isn't).
        Op::AddSmi if insn.sub && insn.imm == 0 && st.acc == F64 => ("nop", ""),
        // Untyped, a `SubSmi` subtracts (`sub_smi`, with k).
        Op::AddSmi if insn.sub && !matches!(st.acc, I32 | F64) => {
            out.acc = Any;
            return Sel { ops: Some((-insn.imm, 0, 0)), ..Sel::new("sub_smi", "", out) };
        }
        Op::AddSmi | Op::Inc => {
            let base = if insn.op == Op::Inc { "inc" } else { "add_smi" };
            let (case, ty) = match st.acc {
                I32 => int_op("i", "iif"),
                F64 => ("f", F64),
                _ => ("", Any),
            };
            out.acc = ty;
            (base, case)
        }
        Op::JumpIfLess => {
            let case = match (st.acc, reg) {
                (I32, I32) => "ii",
                (I32, F64) => "if",
                (F64, I32) => "fi",
                (F64, F64) => "ff",
                _ => "",
            };
            ("jlt", case)
        }
        Op::JumpIfLessSmi => {
            let case = match st.acc {
                I32 => "i",
                F64 => "f",
                _ => "",
            };
            ("jlt_smi", case)
        }
        Op::LdaTrue | Op::LdaFalse | Op::LdaUndefined | Op::LdaNull | Op::LdaHole => {
            out.acc = Any;
            let base = match insn.op {
                Op::LdaTrue => "lda_true",
                Op::LdaFalse => "lda_false",
                Op::LdaUndefined => "lda_undefined",
                Op::LdaHole => "lda_hole",
                _ => "lda_null",
            };
            (base, "")
        }
        // A binding read in its temporal dead zone throws: the exit leaves
        // it to the interpreter. A number or an object is no hole.
        Op::CheckHole if st.acc != Any => ("nop", ""),
        Op::CheckHole => ("check_hole", ""),
        // `super(…)`'s parent constructor: the class's prototype.
        Op::SuperConstructor => {
            out.acc = Any;
            ("super_constructor", "")
        }
        // A power-of-two modulus needs no division (`mod_smi_pow2`, whose
        // immediate is the mask; see `stencil_for`).
        Op::ModSmi => {
            let k = insn.imm;
            let base = if k > 0 && k & (k - 1) == 0 { "mod_smi_pow2" } else { "mod_smi" };
            let (case, ty) = match st.acc {
                // Never -0: the `_u` forms (see `stencil_for`).
                I32 if k > 0 && spec.nonneg.get(i).copied().unwrap_or(false) => ("u", I32),
                I32 if k > 0 => int_op("i", "iif"),
                _ => ("", Any),
            };
            out.acc = ty;
            (if case.is_empty() { "mod_smi" } else { base }, case)
        }
        // ToInt32, then the operation: always an int32.
        Op::BitAndSmi | Op::BitOrSmi => {
            out.acc = I32;
            let identity = if insn.op == Op::BitAndSmi { -1 } else { 0 };
            let base = if insn.op == Op::BitAndSmi { "bit_and_smi" } else { "bit_or_smi" };
            // `x | 0` and `x & -1` leave an int32 as it is.
            if st.acc == I32 && insn.imm == identity { ("nop", "") } else { (base, num_case(st.acc)) }
        }
        Op::TestEqualSmi => {
            out.acc = Any;
            ("test_eq_smi", num_case(st.acc))
        }
        // Through the site's cache (`imm64`).
        Op::TestInstanceOf => {
            out.acc = Any;
            if let Some(Prop::InstanceOf { cache }) = spec.props.get(i).copied() {
                return Sel { ops: Some((0, cache, 0)), ..Sel::new("test_instanceof", "", out) };
            }
            ("test_instanceof", "")
        }
        // A delete changes an object's shape to one not extending the old:
        // no shape is known after it.
        Op::TestIn if insn.delete != 0 => {
            let Some(Prop::Delete { epoch, addr }) = spec.props.get(i).copied() else {
                return Sel::new("bail", "", out);
            };
            out.regs.map(|_, t| if matches!(t, Ty::Obj(_) | Ty::Ext(_)) { Any } else { t });
            out.acc = Any;
            let base = if insn.delete == 2 { "delete_global" } else { "delete" };
            return Sel { ops: Some((0, epoch as u64, addr)), ..Sel::new(base, "", out) };
        }
        Op::TestIn if insn.for_in => {
            out.acc = Any;
            ("for_in_has", "")
        }
        Op::TestIn => {
            out.acc = Any;
            ("test_in", "")
        }
        // `==` of values the types don't tell, with an [[IsHTMLDDA]] object
        // about (`js::set_html_dda`): to the interpreter, as the stencils'
        // `loose_eq_fast` takes `null` and an object for unequal (the check
        // would cost every program).
        Op::TestEqual if crate::js::html_dda() && pair_case(st.acc, reg).is_empty() => {
            out.acc = Any;
            return Sel::new("bail", "", out);
        }
        Op::TestLessThan | Op::TestEqual => {
            out.acc = Any;
            let base = if insn.op == Op::TestLessThan { "test_lt" } else { "test_eq" };
            (base, pair_case(st.acc, reg))
        }
        // Booleans are `Any`; a number never equals `true` or `false`, but it
        // takes no special case: `stencil_for` boxes it for the generic test.
        Op::JumpIfTrue => ("jtrue", ""),
        Op::JumpIfFalse => ("jfalse", ""),
        // With an [[IsHTMLDDA]] object about (`js::set_html_dda`), the
        // `_dda` stencils, which ask the runtime of a native function too
        // (the others take every one for true: bound functions are common).
        Op::JumpIfToBooleanTrue | Op::JumpIfToBooleanFalse => {
            let to_true = insn.op == Op::JumpIfToBooleanTrue;
            match num_case(st.acc) {
                "" if crate::js::html_dda() => (if to_true { "jtotrue_dda" } else { "jtofalse_dda" }, ""),
                case => (if to_true { "jtotrue" } else { "jtofalse" }, case),
            }
        }
        // Property accesses. A receiver known to be a number has no
        // properties the cache could describe, one no definition reaches
        // may share an int32's slot: leave them to the interpreter. But a
        // load given up on goes through the runtime, which reads a
        // number's prototype (TypeScript's `emit` exited at every entry
        // there, its receiver typed int32 at some call).
        Op::GetNamed
            if matches!(reg, I32 | F64)
                && spec.props.get(i) == Some(&Prop::Runtime)
                && let Some(fbs) = spec.feedback =>
        {
            out.acc = Any;
            let name = fbs[insn.ic_frame()].name(insn).0 as u64;
            return Sel { ops: Some((name as i32, name, megas_addr())), ..Sel::new("get_named_rt", "", out) };
        }
        Op::GetNamed | Op::SetNamed | Op::GetKeyed | Op::SetKeyed if matches!(reg, I32 | F64 | Ty::Bot) => ("bail", ""),
        // Element stores through the interpreter once a prototype may
        // have a setter or read-only element (see `Vm::protect_indices`).
        Op::SetKeyed if spec.indices_protected => ("bail", ""),
        // A store whose site gave up on the stencils: through the runtime,
        // which may change the receiver's elements' type (and so its
        // shape: exact shapes become lower bounds, as after a call).
        Op::SetKeyed if spec.props.get(i) == Some(&Prop::Runtime) => {
            out.regs.map(|_, t| match t {
                Ty::Obj(x) => Ty::Ext(x),
                t => t,
            });
            return Sel {
                ops: Some((8 * insn.reg2 as i32, 0, 0)),
                ..Sel::new("set_keyed_rt", if st.acc == I32 { "i" } else { "" }, out)
            };
        }
        // A store that appended: through the runtime where the stencil
        // can't (exact shapes become lower bounds, as there).
        Op::SetKeyed if spec.props.get(i) == Some(&Prop::Append) => {
            out.regs.map(|_, t| match t {
                Ty::Obj(x) => Ty::Ext(x),
                t => t,
            });
            // (An int32 value with an int32 key: `set_keyed_ap_i`.)
            let int = st.acc == I32 && st.regs.get(insn.reg2 as usize).copied() == Some(I32);
            return Sel {
                ops: Some((8 * insn.reg2 as i32, 0, 0)),
                ..Sel::new("set_keyed_ap", if int { "i" } else { "" }, out)
            };
        }
        // A number into a typed array of the kind the cache saw: stored as
        // the kind stores it (`tset_*`), the key in a scratch register (see
        // `stencil_for`); checked to be one unless the receiver's shape
        // says so (`_chk`, against `typed_class_kind`). A value of no
        // known type boxed (`_a`): an int32 or a double stored as such,
        // anything else exiting (past `MAX_PROPERTY_EXITS`, the site goes
        // through the runtime).
        Op::SetKeyed
            if let Some(Prop::Typed { kind }) = spec.props.get(i).copied()
                && let Some(case) = match st.acc {
                    I32 | F64 => typed_store(Some(kind), st.acc == I32),
                    Any => typed_store_any(kind),
                    _ => None,
                } =>
        {
            let known = reg.shape().and_then(typed_kind) == Some(kind);
            let case = match (known, spec.views_detached) {
                (true, false) => case,
                (false, false) => typed_checked(case),
                (true, true) => typed_detached(case, false),
                (false, true) => typed_detached(case, true),
            };
            // (A store past the end does nothing (TypedArraySetElement):
            // the stencil goes on where the view's length is its own (no
            // view's buffer detached or made immutable, none tracking a
            // growable shared one's), else exits: see `PAST_END`. Not a
            // value typed nothing (`_a`): converting it comes first, and
            // may run code.)
            let past_end =
                if st.acc != Any && !spec.views_detached && !spec.checked_length_views { PAST_END } else { 0 };
            return Sel { ops: Some((typed_class_kind(kind), past_end, 0)), ..Sel::new("tset", case, out) };
        }
        // `o[k] = acc` (see `set_keyed` in the stencils): no checks of a
        // receiver known to be an array (`nc`); an int32 (`i`) or an object
        // (`o`) checked against the elements' type as such; none of the
        // value where the array's exact shape says its elements take it
        // (`nc_ia`, `nc_a`), or just that it's a number (`nc_n`). Not a
        // shape no element store fits (`NO_ELEMENTS`: a frozen, sealed or
        // non-extensible array's, or one with elements that have
        // attributes), typed `Any` though its elements take no store: the
        // checking cases then, which exit on its code.
        Op::SetKeyed => {
            let array =
                reg.shape().is_some_and(|s| unsafe { (*(s as *const Shape)).class == crate::object::Class::Array });
            let elems = match reg {
                Ty::Obj(s) if unsafe { (*(s as *const Shape)).elems_code } != crate::layout::NO_ELEMENTS => {
                    Some(unsafe { (*(s as *const Shape)).elems })
                }
                _ => None,
            };
            let object = matches!(st.acc, Ty::Obj(_) | Ty::Ext(_));
            let case = match (array, st.acc, elems) {
                (true, I32, Some(FieldType::Int | FieldType::Num | FieldType::Any)) => "nc_ia",
                (true, I32, _) => "nc_i",
                (true, _, _) if object => "nc_o",
                (true, _, Some(FieldType::Any)) => "nc_a",
                (true, _, Some(FieldType::Num)) => "nc_n",
                (true, _, _) => "nc",
                (false, I32, _) => "i",
                (false, _, _) if object => "o",
                _ => "",
            };
            return Sel { ops: Some((8 * insn.reg2 as i32, 0, 0)), ..Sel::new("set_keyed", case, out) };
        }
        Op::GetNamed | Op::SetNamed | Op::LdaGlobal | Op::StaGlobal => {
            return select_property(insn, i, st, spec);
        }
        // An exact receiver shape, known or guarded against the cached one,
        // types the element; any known shape skips the cell check.
        // A string's elements are code units: `str_get`, its unit's
        // single-unit string from the VM's table.
        Op::GetKeyed
            if reg.shape().is_some_and(|s| unsafe { (*(s as *const Shape)).class == crate::object::Class::String }) =>
        {
            out.acc = Any;
            let table = unsafe { (*crate::interp::current_vm()).single_chars_at() };
            return Sel { ops: Some((0, table, 0)), ..Sel::new("str_get", if st.acc == I32 { "i" } else { "" }, out) };
        }
        Op::GetKeyed => {
            let prop = spec.props.get(i).copied().unwrap_or(Prop::None);
            // A typed array's element at a key not known to be a number:
            // the key checked to be an int32, or made one from a double
            // naming an index (`check_acc_key`: `ta[n / 2]`; anything else
            // exits before the instruction; past `MAX_PROPERTY_EXITS` exits
            // there the site goes through the runtime), then as at an int32
            // key. (BeepBox's limiter read its `Float32Array`s at a
            // loop-carried index the runtime gave, `Math.min`'s: through
            // `get_keyed_rt`, every element through the runtime.)
            let key_check = matches!(prop, Prop::Typed { .. }) && st.acc == Any && !widened.contains(&i);
            let ix = st.acc == I32 || key_check;
            let pick = |plain: &'static str, i: &'static str| if ix { i } else { plain };
            // A typed array's or buffer's elements are bytes: the generic
            // stencil, through the runtime.
            let bytes = reg.shape().is_some_and(|s| unsafe {
                let c = (*(s as *const Shape)).class;
                c == crate::object::Class::TypedArray || c.no_elements()
            });
            // A typed array's element, of the kind the cache saw: checked to
            // be one unless the receiver's shape says so.
            // (A double key, the same with `_fk`: an index summed with a
            // `Uint32Array`'s element, pdf.js's `output[index + xs[x]]`,
            // went through the runtime.)
            let fk = st.acc == F64;
            if let Prop::Typed { kind } = prop
                && (ix || fk)
            {
                use crate::object::TypedKind as K;
                let known = reg.shape().and_then(typed_kind) == Some(kind);
                let (w, ty) = match K::from_u8(kind) {
                    K::I8 => ("i8", I32),
                    K::U8 | K::U8Clamped => ("u8", I32),
                    K::I16 => ("i16", I32),
                    K::U16 => ("u16", I32),
                    K::I32 => ("i32", I32),
                    K::U32 => ("u32f", F64),
                    K::F32 => ("f32", F64),
                    K::F64 => ("f64", F64),
                    // (Not cached: see `vm::note_bytes`.)
                    K::I64 | K::U64 | K::F16 => return Sel::new("bail", "", out),
                };
                const CHECKED: [&str; 9] =
                    ["i8_chk", "u8_chk", "u8_chk", "i16_chk", "u16_chk", "i32_chk", "u32f_chk", "f32_chk", "f64_chk"];
                const KNOWN_FK: [&str; 9] =
                    ["i8_fk", "u8_fk", "u8_fk", "i16_fk", "u16_fk", "i32_fk", "u32f_fk", "f32_fk", "f64_fk"];
                const CHECKED_FK: [&str; 9] = [
                    "i8_fkchk",
                    "u8_fkchk",
                    "u8_fkchk",
                    "i16_fkchk",
                    "u16_fkchk",
                    "i32_fkchk",
                    "u32f_fkchk",
                    "f32_fkchk",
                    "f64_fkchk",
                ];
                const KNOWN_D: [&str; 9] =
                    ["i8_d", "u8_d", "u8_d", "i16_d", "u16_d", "i32_d", "u32f_d", "f32_d", "f64_d"];
                const CHECKED_D: [&str; 9] = [
                    "i8_dchk",
                    "u8_dchk",
                    "u8_dchk",
                    "i16_dchk",
                    "u16_dchk",
                    "i32_dchk",
                    "u32f_dchk",
                    "f32_dchk",
                    "f64_dchk",
                ];
                const KNOWN_FKD: [&str; 9] =
                    ["i8_fkd", "u8_fkd", "u8_fkd", "i16_fkd", "u16_fkd", "i32_fkd", "u32f_fkd", "f32_fkd", "f64_fkd"];
                const CHECKED_FKD: [&str; 9] = [
                    "i8_fkdchk",
                    "u8_fkdchk",
                    "u8_fkdchk",
                    "i16_fkdchk",
                    "u16_fkdchk",
                    "i32_fkdchk",
                    "u32f_fkdchk",
                    "f32_fkdchk",
                    "f64_fkdchk",
                ];
                let k = kind as usize;
                let case = match (fk, known, spec.views_detached) {
                    (false, true, false) => w,
                    (false, false, false) => CHECKED[k],
                    (true, true, false) => KNOWN_FK[k],
                    (true, false, false) => CHECKED_FK[k],
                    (false, true, true) => KNOWN_D[k],
                    (false, false, true) => CHECKED_D[k],
                    (true, true, true) => KNOWN_FKD[k],
                    (true, false, true) => CHECKED_FKD[k],
                };
                out.acc = ty;
                let check = key_check.then_some(("check_acc_key", 0, 0));
                return Sel { ops: Some((typed_class_kind(kind), 0, 0)), check, ..Sel::new("tget", case, out) };
            }
            // (A site that gave up on the stencils, but with an int32 key
            // into a receiver of known shape whose elements are values (not
            // a typed array's or buffer's bytes): `get_keyed_i_nc_rt`, whose
            // holes and indices past the end go through the runtime.
            // `get_keyed_i_nc` exited there: PdfJS's `this.widths[charcode]`,
            // 1,270 times a run.)
            let known = ix && matches!(reg, Ty::Obj(_) | Ty::Ext(_));
            // A plain object's elements may be a mapped `arguments`
            // object's, stale copies of its parameters while its frame
            // runs (`object::MAPPED`): such an object may pass for any
            // plain one (`extends`), so `np`, not `nc`, checks it isn't.
            let plain =
                reg.shape().is_some_and(|s| unsafe { (*(s as *const Shape)).class == crate::object::Class::Plain });
            if prop == Prop::Runtime && known && !bytes {
                out.acc = Any;
                return Sel::new("get_keyed", if plain { "i_np_rt" } else { "i_nc_rt" }, out);
            }
            let (nc, i_nc) = if plain { ("np", "i_np") } else { ("nc", "i_nc") };
            if bytes || matches!(prop, Prop::Typed { .. } | Prop::Runtime) {
                out.acc = Any;
                let table = unsafe { (*crate::interp::current_vm()).single_chars_at() };
                return Sel { ops: Some((0, table, 0)), ..Sel::new("get_keyed_rt", "", out) };
            }
            let (case, elems) = match (reg, prop) {
                (Ty::Obj(s), _) => (pick(nc, i_nc), unsafe { (*(s as *const Shape)).elems }),
                (_, Prop::Keyed { shape, elems }) if !matches!(elems, FieldType::None | FieldType::Any) => {
                    out.regs.set(insn.reg as usize, Ty::Obj(shape));
                    (pick("sh", "i_sh"), elems)
                }
                (Ty::Ext(_), _) => (pick(nc, i_nc), FieldType::Any),
                _ => (pick("", "i"), FieldType::Any),
            };
            if keyed_log() && matches!(elems, FieldType::Any) {
                eprintln!("anyload pc{} reg {:?} prop {:?}", insn.pc, reg, prop);
            }
            let (t, post) = Ty::of_field(elems);
            out.acc = t;
            return Sel { post, ..Sel::new("get_keyed", case, out) };
        }
        op => unreachable!("rejected by decode: {op:?}"),
    };
    Sel::new(base, case, out)
}

/// `lda_constant` of the string constant `name` (`typeof`'s result).
fn const_sel(vm: *mut crate::vm::Vm, name: &str, mut out: TypeState) -> Sel {
    let units: Vec<u16> = name.encode_utf16().collect();
    let v = unsafe { (*vm).string_constant(&units) };
    out.acc = Ty::of(v);
    Sel { ops: Some((0, v.to_bits(), 0)), ..Sel::new("lda_constant", "", out) }
}

/// While alive: the function whose code is being made, which the field
/// types read are recorded for (`object::COMPILING`); the one before after.
struct Compiling(usize);

impl Compiling {
    fn of(code: *const crate::vm::Code) -> Compiling {
        Compiling(crate::object::COMPILING.with(|c| c.replace(code as usize)))
    }
}

impl Drop for Compiling {
    fn drop(&mut self) {
        crate::object::COMPILING.with(|c| c.set(self.0));
    }
}

/// Compiled code takes the value in prototype slot `addr` as fixed: a
/// store of another drops it (`Vm::relied_slots`).
fn rely_on_slot(addr: u64) {
    unsafe { (*crate::interp::current_vm()).relied_slots.insert(addr as usize) };
}

/// Compiled code takes a lookup through the prototype chain from `p` (an
/// object, or null) to find what it finds now: a change to any prototype
/// on it drops the code (`Shape::proto_relied`). The whole chain, wherever
/// the lookup stopped: simpler, and the prototypes past it are those
/// every chain shares. A prototype marked already has its chain marked:
/// a change to the chain past it reshapes a marked prototype, which
/// drops all code and voids every mark. (`instanceof`'s misses mark at
/// run time, each.)
fn rely_on_protos(p: Value) {
    rely_on_protos_in(unsafe { &*crate::interp::current_vm() }, p)
}

/// [`rely_on_protos`], the current VM given.
pub(crate) fn rely_on_protos_in(vm: &crate::vm::Vm, mut p: Value) {
    let mark = vm.jit_proto_epoch().wrapping_add(1);
    while p.is_cell() {
        // (Only a prototype's mark is asked, and carried.)
        debug_assert!(Obj::of(p).flags() & crate::object::PROTOTYPE != 0, "a prototype not marked as one");
        let s = Obj::of(p).shape().live();
        if s.proto_relied.replace(mark) == mark {
            return;
        }
        p = s.proto;
    }
}

/// Whether compiled code may store straight into a slot of an object of
/// type `reg`, of shape `s` or one made from it, as it does into an
/// ordinary object's: exactly `s` (`Ty::Obj`), which no prototype has, or
/// at least `s` while no object of it or of one made from it became a
/// prototype (`Shape::proto_lineage`), which the code then relies on.
fn ext_store_ok(reg: Ty, s: &Shape) -> bool {
    reg == Ty::Obj(s as *const Shape as u64)
        || !s.proto_lineage.get() && {
            s.ext_store_relied.set(true);
            true
        }
}

/// Whether `p` (an object, or null) or an object on its prototype chain
/// is a proxy.
fn proxy_on_chain(vm: &crate::vm::Vm, mut p: Value) -> bool {
    while p.is_cell() {
        if crate::proxy::is_proxy(vm, Obj::of(p)) {
            return true;
        }
        p = Obj::of(p).shape().live().proto;
    }
    false
}

/// [`rely_on_protos`] from the prototype of objects of shape `s`.
fn rely_on_protos_of(s: u64) {
    rely_on_protos((s as *const Shape).live().proto)
}

/// In `imm64` of a typed array store's selection (`tset_*`, not `_d*`):
/// a store past the end goes on to the next instruction, doing nothing
/// (TypedArraySetElement), as the view's length is its own; else it exits
/// through a stub. The stencil's branch target says which. SheetJS's
/// inflate fills its small Huffman tables past their ends: the stores
/// exited, and the site, given up, took the runtime for all tables after,
/// 176 M stores a run.
const PAST_END: u64 = 1;

/// The classes of cells that are primitives (`props::is_object`): a mask,
/// what `guard_object` exits on.
const PRIMITIVE_CELLS: i32 = {
    use crate::object::Class;
    1 << Class::String as u32 | 1 << Class::Symbol as u32 | 1 << Class::BigInt as u32
};

/// `Insn::guard` of an `on_shape` guard on a sloppy callee's `this`
/// (`Lowering::guard_this`).
const THIS_GUARD: u64 = 2;

/// In `Insn::guard` of a callee guard (not `on_shape`): the rest is a
/// `Code`, and the guard checks the callee runs it, whichever closure of
/// it, and writes it to the inlined frame's header (`imm` bytes from the
/// registers): `check_callee_code` (see `inline_by_code`).
const CODE_GUARD: u64 = 1;
/// In a guard of a polymorphic call's dispatch (`Insn::next_case`): the
/// callee is any closure of the code (see `binds_by_code`); nothing is
/// written.
const CALL_CODE_GUARD: u64 = 2;

/// Whether code may assign the variable upvalue `k` of `code` is, once
/// the function declaring it has returned: whether a function nested in
/// that one has a `StaUpvalue` to it, or may (a nested function not
/// compiled yet that has it as an upvalue), or the declaring function makes
/// a mapped `arguments` (whose elements are its parameters). Assigned
/// unless shown otherwise; the answer "no" is kept, as it can't change.
fn variable_assigned(vm: *mut crate::vm::Vm, code: *const crate::vm::Code, k: usize) -> bool {
    let caches = unsafe { &mut (*vm).jit_caches };
    if let Some(&a) = caches.assigned.get(&(code, k)) {
        return a;
    }
    let a = variable_assigned_uncached(vm, code, k);
    unsafe { (*vm).jit_caches.assigned.insert((code, k), a) };
    a
}

fn variable_assigned_uncached(vm: *mut crate::vm::Vm, code: *const crate::vm::Code, k: usize) -> bool {
    use crate::vm::Code;
    // (The function `c` is nested in, among the VM's.)
    let parent = |c: *const Code| -> Option<*const Code> {
        unsafe { &(*vm).codes }.iter().find(|p| p.closures.contains(&c)).map(|p| &**p as *const Code)
    };
    // The declaring function and the variable's register there.
    let (mut c, mut idx) = (code, k);
    let (decl, reg) = loop {
        let Some(&(local, j)) = (unsafe { (&(*c).upvalues).get(idx) }) else { return true };
        let Some(p) = parent(c) else { return true };
        if local {
            break (p, j);
        }
        (c, idx) = (p, j as usize);
    };
    if bytecode_facts(vm, decl).0 {
        return true;
    }
    // Down from it: each nested function's upvalues that are the variable.
    // (A nested function freed is null: see `Vm::condemn_codes`.)
    let mut stack: Vec<(*const Code, Vec<usize>)> = unsafe { &(*decl).closures }
        .iter()
        .filter(|n| !n.is_null())
        .map(|&n| {
            let s = unsafe { &(*n).upvalues }.iter().enumerate();
            (n, s.filter(|&(_, &(l, j))| l && j == reg).map(|(m, _)| m).collect())
        })
        .collect();
    while let Some((n, these)) = stack.pop() {
        debug_assert!(unsafe { (*vm).code_set.contains(&(n as usize)) }, "a freed nested function");
        if !these.is_empty() {
            if n.live().lazy.is_some() {
                // (Not compiled yet: compiled here, not installed.)
                match lazy_writes(vm, n) {
                    Some(w) if !these.iter().any(|m| w.contains(m)) => continue,
                    _ => return true,
                }
            }
            if bytecode_facts(vm, n).1.iter().any(|m| these.contains(m)) {
                return true;
            }
        }
        for &m in unsafe { &(*n).closures }.iter().filter(|m| !m.is_null()) {
            let s = unsafe { &(*m).upvalues }.iter().enumerate();
            let theirs: Vec<usize> =
                s.filter(|&(_, &(l, j))| !l && these.contains(&(j as usize))).map(|(q, _)| q).collect();
            stack.push((m, theirs));
        }
    }
    false
}

/// What [`variable_assigned`] reads of `code`'s bytecode, decoded once:
/// whether it makes a mapped `arguments`, and the upvalues it assigns.
fn bytecode_facts(vm: *mut crate::vm::Vm, code: *const crate::vm::Code) -> Rc<(bool, Vec<usize>)> {
    let caches = unsafe { &mut (*vm).jit_caches };
    if let Some(f) = caches.facts.get(&code) {
        return f.clone();
    }
    let insns = decode(unsafe { &(*code).bytecode }, true);
    let mapped = insns.iter().any(|i| i.op == Op::CreateMappedArguments);
    let sta = insns.iter().filter(|i| i.op == Op::StaUpvalue).map(|i| i.imm as usize).collect();
    let f = Rc::new((mapped, sta));
    caches.facts.insert(code, f.clone());
    f
}

/// The upvalues stub `code` (a function not compiled yet) assigns, from
/// its source compiled here (not installed); `None` if a function nested
/// in it may assign one of them, or it doesn't compile.
fn lazy_writes(vm: *mut crate::vm::Vm, code: *const crate::vm::Code) -> Option<Rc<Vec<usize>>> {
    if let Some(w) = unsafe { (*vm).jit_caches.lazy_writes.get(&code) } {
        return w.clone();
    }
    let w = (|| {
        let module = crate::js::compile_lazy(code.live().lazy.as_ref()?).ok()?;
        let (f0, nested) = module.functions.split_first()?;
        let sta = |f: &crate::asm::FunctionDef| -> Vec<usize> {
            decode(&f.code, true).iter().filter(|i| i.op == Op::StaUpvalue).map(|i| i.imm as usize).collect()
        };
        // (A nested function's assignment to an upvalue of its parent's:
        // possibly the stub's.)
        if nested.iter().any(|g| sta(g).iter().any(|&m| g.upvalues.get(m).is_none_or(|&(local, _)| !local))) {
            return None;
        }
        Some(Rc::new(sta(f0)))
    })();
    unsafe { (*vm).jit_caches.lazy_writes.insert(code, w.clone()) };
    w
}

/// Per register of `code` (decoded as `insns`), the int32 it always holds
/// when read, if every write to it is a `Star` of that `LdaSmi` (none at a
/// jump target) and nothing else names it but instructions reading it: a
/// `var c1 = 52845` that is never assigned again (PdfJS's `decrypt`, whose
/// constants took a register slot and a load in its loop). Not `this`, a
/// parameter or a register closures capture, nor one the function may
/// read before writing it (`Caches::entry_live`: `undefined` there, in a
/// `var x; if (…) return x; x = 1;`, and what a self tail call compiled
/// as a jump stores), nor in a generator or an async function (whose
/// frames are restored as they were).
fn smi_registers(
    vm: *mut crate::vm::Vm,
    code: *const crate::vm::Code,
    insns: &[Insn],
    is_target: &[bool],
) -> Rc<Vec<Option<i32>>> {
    let caches = unsafe { &mut (*vm).jit_caches };
    if let Some(v) = caches.smis.get(&code) {
        return v.clone();
    }
    let c = code.live();
    let n = c.nregs as usize;
    // Per register: no (None), the value so far (Some(Some(v))), unknown.
    let mut val: Vec<Option<Option<i32>>> = vec![Some(None); n];
    for r in 0..=(c.nparams as usize).min(n.saturating_sub(1)) {
        val[r] = None;
    }
    for (r, cap) in captured_regs(code).into_iter().enumerate() {
        if cap && r < n {
            val[r] = None;
        }
    }
    let live = caches.entry_live(code);
    for (r, &l) in live.iter().enumerate().take(n) {
        if l {
            val[r] = None;
        }
    }
    let ok = matches!(c.kind, 0..=3);
    for (k, j) in insns.iter().enumerate() {
        let r = j.reg as usize;
        match j.op {
            Op::Star if r < n => {
                let lit = (k > 0 && !is_target[k] && !j.bail && insns[k - 1].op == Op::LdaSmi && !insns[k - 1].bail)
                    .then(|| insns[k - 1].imm);
                val[r] = match (val[r], lit) {
                    (Some(None), Some(v)) => Some(Some(v)),
                    (Some(Some(w)), Some(v)) if w == v => Some(Some(v)),
                    _ => None,
                };
            }
            Op::Mov => {
                if (j.reg2 as usize) < n {
                    val[j.reg2 as usize] = None;
                }
            }
            Op::Ldar => {}
            _ if j.bail && r < n => val[r] = None,
            _ if j.reads_reg() || j.is_call() => {}
            // (An instruction naming a register it may write.)
            Op::CreateArguments | Op::CreateMappedArguments => {
                if r < n {
                    val[r] = None;
                }
            }
            _ => {}
        }
    }
    let out: Vec<Option<i32>> = if ok { val.into_iter().map(Option::flatten).collect() } else { vec![None; n] };
    let out = Rc::new(out);
    caches.smis.insert(code, out.clone());
    out
}

/// Whether call `i` to `fo` is inlined for any closure of `fo`'s code, not
/// `fo` alone: its code made closures more than once (PdfJS's canvas
/// contexts each have their own `save`, `transform`, … : a guard on one
/// left at the next context's), it makes none itself (whose upvalues would
/// be the frame's function's), and it isn't `new`'s (whose `this` comes
/// from the closure's `prototype`).
fn inline_by_code(fo: *mut Object, i: &Insn) -> bool {
    // SAFETY: a live cell, never null here.
    let fo = unsafe { Obj::from_ptr(fo) };
    i.op != Op::Construct && unsafe { fo.code().live().closures_made.get() > 1 && (&(*fo.code()).closures).is_empty() }
}

/// Whether compiled code of `code` may read the function its frame runs
/// from the frame's header: for its upvalues, or its `LdaCallee`. A
/// direct call to it writes the function there (`set_frame_func`).
fn reads_func(code: *const crate::vm::Code) -> bool {
    let c = code.live();
    !c.upvalues.is_empty() || c.uses_callee
}

/// Whether a direct call (not `new`'s) to `fo` binds to its code, for any
/// closure of it (see `CallSite::by_code`).
fn binds_by_code(fo: *mut Object) -> bool {
    // SAFETY: a live cell, never null here.
    let fo = unsafe { Obj::from_ptr(fo) };
    unsafe { !(&(*fo.code()).upvalues).is_empty() || fo.code().live().closures_made.get() > 1 }
}

/// Whether a case of a polymorphic call `i`, for `fo`, which implies the
/// receiver's shape `shape` (or 0), is inlined for any closure of `fo`'s
/// code (see `inline_by_code`): if it implies none. (The TypeScript
/// checker's functions, closures of one scope made anew for each program,
/// call each other's callbacks so: a case guarding one closure kept its
/// checker's program, and its function was compiled again once that went,
/// 1,400 times a run.)
fn next_case_by_code(shape: u64, fo: *mut Object, i: &Insn) -> bool {
    shape == 0 && inline_by_code(fo, i)
}

/// Whether `inline_case` inlines call `i` to `fo` for any closure of its
/// code: `shape` is what a polymorphic call's case implies of its receiver
/// (`None` for a call of one callee), `alloc` the object a `new` made, and
/// `accessor` whether it is an accessor's call. (`inline_poly` asks it of
/// the cases before, to skip those one of them takes: one predicate, so
/// that the two can't disagree.)
fn case_by_code(shape: Option<u64>, alloc: u64, accessor: bool, fo: *mut Object, i: &Insn) -> bool {
    shape.is_none_or(|shape| next_case_by_code(shape, fo, i)) && alloc == 0 && !accessor && inline_by_code(fo, i)
}

/// Whether cells of shape `s` are primitives (strings, symbols, BigInts).
fn primitive_cell(s: u64) -> bool {
    PRIMITIVE_CELLS >> unsafe { (*(s as *const Shape)).class as u32 } & 1 != 0
}

/// What `tget_*_chk` / `tset_*_chk` compare an object's class and kind
/// with (`layout::class_kind`): class `TypedArray` and `kind`.
fn typed_class_kind(kind: u8) -> i32 {
    (Class::TypedArray as u32 | (kind as u32) << 16) as i32
}

/// The element kind (`object::TypedKind`) of typed arrays of shape `s`,
/// if they are: each kind has its own prototype, until a typed array has
/// had another's (`Vm::typed_protos_crossed`).
fn typed_kind(s: u64) -> Option<u8> {
    unsafe {
        let s = &*(s as *const Shape);
        let vm = &*crate::interp::current_vm();
        if s.class != crate::object::Class::TypedArray || vm.typed_protos_crossed {
            return None;
        }
        (vm.typed_prototypes.iter()).position(|&p| crate::object::object_value(p.ptr()) == s.proto).map(|k| k as u8)
    }
}

/// The `tset_*` stencil's case storing an int32 (`int`) or a double into a
/// typed array of kind `kind`, if there is one.
fn typed_store(kind: Option<u8>, int: bool) -> Option<&'static str> {
    use crate::object::TypedKind as K;
    Some(match (K::from_u8(kind?), int) {
        (K::I8 | K::U8, true) => "b8_i",
        (K::I8 | K::U8, false) => "b8_f",
        (K::U8Clamped, true) => "c8_i",
        (K::U8Clamped, false) => "c8_f",
        (K::I16 | K::U16, true) => "b16_i",
        (K::I16 | K::U16, false) => "b16_f",
        (K::I32 | K::U32, true) => "b32_i",
        (K::I32 | K::U32, false) => "b32_f",
        (K::F32, true) => "f32_i",
        (K::F32, false) => "f32_f",
        (K::F64, true) => "f64_i",
        (K::F64, false) => "f64_f",
        (K::I64 | K::U64 | K::F16, _) => return None,
    })
}

/// The `tset_*` case storing a boxed value of any type into a typed array
/// of kind `kind` (`_a`): an int32 or a double, else exiting.
fn typed_store_any(kind: u8) -> Option<&'static str> {
    use crate::object::TypedKind as K;
    Some(match K::from_u8(kind) {
        K::I8 | K::U8 => "b8_a",
        K::U8Clamped => "c8_a",
        K::I16 | K::U16 => "b16_a",
        K::I32 | K::U32 => "b32_a",
        K::F32 => "f32_a",
        K::F64 => "f64_a",
        K::I64 | K::U64 | K::F16 => return None,
    })
}

/// The checking variant (`_chk`) of a `tset_*` case.
fn typed_checked(case: &str) -> &'static str {
    match case {
        "b8_i" => "b8_i_chk",
        "b8_f" => "b8_f_chk",
        "c8_i" => "c8_i_chk",
        "c8_f" => "c8_f_chk",
        "b8_a" => "b8_a_chk",
        "c8_a" => "c8_a_chk",
        "b16_a" => "b16_a_chk",
        "b32_a" => "b32_a_chk",
        "f32_a" => "f32_a_chk",
        "f64_a" => "f64_a_chk",
        "b16_i" => "b16_i_chk",
        "b16_f" => "b16_f_chk",
        "b32_i" => "b32_i_chk",
        "b32_f" => "b32_f_chk",
        "f32_i" => "f32_i_chk",
        "f32_f" => "f32_f_chk",
        "f64_i" => "f64_i_chk",
        _ => "f64_f_chk",
    }
}

/// The variant of a `tset_*` case checking the view's buffer (`_d`), and
/// its class and kind too (`_dchk`): see `Spec::views_detached`.
fn typed_detached(case: &str, checked: bool) -> &'static str {
    const CASES: [&str; 18] = [
        "b8_i", "b8_f", "c8_i", "b16_i", "b16_f", "b32_i", "b32_f", "f32_i", "f32_f", "f64_i", "f64_f", "c8_f", "b8_a",
        "c8_a", "b16_a", "b32_a", "f32_a", "f64_a",
    ];
    const D: [&str; 18] = [
        "b8_i_d", "b8_f_d", "c8_i_d", "b16_i_d", "b16_f_d", "b32_i_d", "b32_f_d", "f32_i_d", "f32_f_d", "f64_i_d",
        "f64_f_d", "c8_f_d", "b8_a_d", "c8_a_d", "b16_a_d", "b32_a_d", "f32_a_d", "f64_a_d",
    ];
    const DCHK: [&str; 18] = [
        "b8_i_dchk",
        "b8_f_dchk",
        "c8_i_dchk",
        "b16_i_dchk",
        "b16_f_dchk",
        "b32_i_dchk",
        "b32_f_dchk",
        "f32_i_dchk",
        "f32_f_dchk",
        "f64_i_dchk",
        "f64_f_dchk",
        "c8_f_dchk",
        "b8_a_dchk",
        "c8_a_dchk",
        "b16_a_dchk",
        "b32_a_dchk",
        "f32_a_dchk",
        "f64_a_dchk",
    ];
    let k = CASES.iter().position(|&c| c == case).unwrap();
    if checked { DCHK[k] } else { D[k] }
}

/// Whether shape `s` extends shape `b`: same class, prototype and
/// capacity, and `b`'s properties first, where `b` has them, as a shape
/// reached from `b` by adding properties or generalizing its elements has.
/// An object of shape `s` passes for one of `b` (`Ty::Ext(b)`).
unsafe fn extends(s: *const Shape, b: *const Shape) -> bool {
    let (s, b) = (s.live(), b.live());
    s.class == b.class && s.proto == b.proto && s.capacity.get() == b.capacity.get() && s.slots.starts_with(&b.slots)
}

/// `select` for `GetNamed`, `SetNamed`, `LdaGlobal` and `StaGlobal`.
///
/// - A receiver whose shape is known (`Obj` or `Ext`) and has the property
///   needs no guard and no cache: the shape says where it is.
/// - Otherwise the inline cache does, with a guard unless the receiver's
///   exact shape is the cached one; a guard that passed makes it known.
///   A receiver known to have another exact shape would fail it: bail.
/// - A load is typed by the field's type. A store checks the value against
///   it, unless the value's type proves it fits (or proves it doesn't:
///   bail, and let the interpreter generalize the field).
/// - A transitioning store downgrades every `Obj` fact to `Ext`, as another
///   register may hold the same object.
fn select_property(insn: &Insn, i: usize, st: &TypeState, spec: &Spec) -> Sel {
    let sel = select_cached(insn, i, st, spec);
    if insn.soft { soften(insn, st, spec, sel) } else { sel }
}

/// The piece after a load from fields typed `Num` in objects' own memory,
/// at byte offset `off` of shape `shape` each, which takes a double: those
/// that went from `Int` to `Num` hold no int32s there from now on
/// (`Vm::int_fields_to_doubles`).
fn decode_num(at: impl IntoIterator<Item = (u64, i32)>) -> Option<&'static str> {
    let ints = at.into_iter().any(|(shape, off)| {
        let s = unsafe { &*(shape as *const Shape) };
        (0..s.keys().len() as u32).any(|i| s.location(i) == off && s.field_cell(i).holds_ints())
    });
    if ints {
        unsafe { (*crate::interp::current_vm()).int_fields_to_doubles() };
    }
    Some("decode_num_acc")
}

/// A soft load's selection ([`Insn::soft`]) from its cached one: where a
/// guard can miss, the miss goes through the runtime (see [`Soft`]), so
/// past it the receiver's shape is what it was before; the value from the
/// runtime gets the check its type needs.
fn soften(insn: &Insn, st: &TypeState, spec: &Spec, mut sel: Sel) -> Sel {
    let guarded = !matches!(sel.case, "nc" | "na")
        && matches!(sel.base, "get_own" | "get_oop" | "get_proto" | "get_length" | "poly");
    let Some(fbs) = spec.feedback else { return sel };
    if !guarded || insn.check_only {
        return sel;
    }
    let check = match sel.out.acc {
        Ty::I32 => Some(("check_acc_int", 0, 0)),
        // (The runtime's number may be an int32: `decode_num_acc` takes a
        // double.)
        Ty::F64 if sel.post == Some("decode_num_acc") => Some(("check_acc_dbl", 0, 0)),
        Ty::F64 => Some(("check_acc_num", 0, 0)),
        Ty::Obj(s) | Ty::Ext(s) => Some(("check_acc_shape", s, 0)),
        Ty::Any => None,
        Ty::Bot => return sel,
    };
    let reg = st.regs.get(insn.reg as usize).copied().unwrap_or(Ty::Any);
    sel.out.regs.set(insn.reg as usize, reg);
    sel.soft = Some(Soft { name: fbs[insn.ic_frame()].name(insn).0 as u64, check });
    sel
}

/// [`select_property`] as the cache says, whatever it held before.
/// `reg.name = acc` through the runtime (`set_named_rt`), `out` the state
/// before it. The store may change the receiver's shape (only: it leaves
/// where it would call a setter, or store to a prototype), so values that
/// may be the receiver, exact, become lower bounds; others stay exact
/// (TypeScript's scanner, stores to its tokens through the runtime made
/// its `this` lower bound, and calls to `innerScan` from there took a
/// version of their own it had no compilations left for: it ran
/// interpreted).
fn named_rt_store(mut out: TypeState, reg: Ty, acc: Ty, name: crate::object::Atom) -> Sel {
    let may_be_receiver = |x: u64| match reg {
        Ty::Obj(r) => r == x,
        Ty::Ext(r) => unsafe { extends(x as *const Shape, r as *const Shape) },
        _ => true,
    };
    let ext = |t: Ty| match t {
        Ty::Obj(x) if may_be_receiver(x) => Ty::Ext(x),
        t => t,
    };
    out.regs.map(|_, t| ext(t));
    out.acc = ext(out.acc);
    Sel {
        ops: Some((name.0 as i32, name.0 as u64, mega_stores_addr())),
        ..Sel::new("set_named_rt", if acc == Ty::I32 { "i" } else { "" }, out)
    }
}

fn select_cached(insn: &Insn, i: usize, st: &TypeState, spec: &Spec) -> Sel {
    use Ty::{Any, F64, I32};
    let mut out = st.clone();
    let bail = |out: TypeState| Sel::new("bail", "", out);
    let reg = st.regs.get(insn.reg as usize).copied().unwrap_or(Any);
    let prop = spec.props.get(i).copied().unwrap_or(Prop::None);
    let load = matches!(insn.op, Op::GetNamed | Op::LdaGlobal);
    if let Prop::Const { value, at, expect, ft, .. } = prop {
        // A typed array keeps its kind: its shape, or one extending it,
        // says which (no `_chk` on its elements).
        out.acc = match Ty::of(Value::from_bits(value)) {
            Ty::Obj(s) if typed_kind(s).is_some() => Ty::Ext(s),
            _ => Ty::of_field(ft).0,
        };
        return Sel {
            ops: Some((0, value, 0)),
            check: (at != 0).then_some(("guard_word", at, expect)),
            ..Sel::new("lda_constant", "", out)
        };
    }
    // The check a store of `acc` into a field of type `ft` needs; `Err` if
    // `acc` can't fit.
    let check = |ft: FieldType| -> Result<Option<(&'static str, u64, u64)>, ()> {
        match (ft, st.acc) {
            (FieldType::None | FieldType::Any, _) => Ok(None),
            (FieldType::Int, I32) | (FieldType::Num, I32 | F64) => Ok(None),
            (FieldType::Int, F64) => Err(()),
            (FieldType::Int, _) => Ok(Some(("check_acc_int", 0, 0))),
            (FieldType::Num, _) => Ok(Some(("check_acc_dbl", 0, 0))),
            (FieldType::Obj(s), acc) if acc == Ty::Obj(s as u64) => Ok(None),
            (FieldType::Obj(_), I32 | F64) => Err(()),
            (FieldType::Obj(s), _) => Ok(Some(("check_acc_shape", s as u64, 0))),
        }
    };
    // Finish a selection: a load's result type, or a store's check.
    // A number moved from a field into another stays boxed: no unboxing
    // into `facc` and boxing back (DeltaBlue's `EqualityConstraint`
    // `execute`, `this.output().value = this.input().value`); the store
    // checks it is a number instead.
    let moved = spec.moved.get(i).copied().unwrap_or(false);
    let finish = |mut sel: Sel, ft: FieldType| -> Sel {
        if load && moved && ft == FieldType::Num {
            sel.out.acc = Ty::Any;
            sel
        } else if load {
            let (t, post) = Ty::of_field(ft);
            sel.out.acc = t;
            sel.post = post;
            sel
        } else {
            match check(ft) {
                Ok(c) => {
                    sel.check = c;
                    sel.dbl = ft == FieldType::Num && st.acc == I32;
                    sel
                }
                Err(()) => bail(sel.out),
            }
        }
    };

    if matches!(insn.op, Op::GetNamed | Op::SetNamed) {
        if matches!(reg, I32 | F64) {
            return bail(out);
        }
        // A typed array's `length` by the getter, its shape checked (a
        // typed array's): its length's field, as `get_length` reads a
        // known typed array's; once a fixed-length buffer was detached
        // (`views_detached`), 0 where its buffer is detached (`td`).
        if prop == Prop::TypedLength {
            out.acc = I32;
            // (No check before it where every typed array's is the
            // getter's, as for `Prop::Length` below: the class checked
            // where the type isn't a typed array's.)
            let known = reg
                .shape()
                .is_some_and(|s| unsafe { (*(s as *const Shape)).class } == crate::object::Class::TypedArray);
            if !known && typed_lengths_standard() {
                return Sel::new("get_length", if spec.views_detached { "d" } else { "" }, out);
            }
            let case = if spec.views_detached {
                "td"
            } else if spec.checked_length_views {
                "na"
            } else {
                "nc"
            };
            return Sel::new("get_length", case, out);
        }
        // Only arrays' and strings' `length` is in the header whatever
        // their prototypes; a typed array's is %TypedArray%.prototype's
        // getter's, unless shadowed (`Prop::TypedLength`), so through the
        // runtime here.
        if prop == Prop::Length {
            use crate::object::Class;
            let class = reg.shape().map(|s| unsafe { (*(s as *const Shape)).class });
            // Every typed array's `length` the getter's: as an array's
            // (`typed_lengths_standard`), checked against its buffer's once
            // a fixed-length buffer was detached (`td` of a known one, `d`
            // of any). (The general check exits on a view's
            // `RUNTIME_LENGTH`, with the class.)
            let standard = !matches!(class, Some(Class::Array | Class::String)) && typed_lengths_standard();
            if class == Some(Class::TypedArray) && (standard || typed_length_known(reg)) {
                out.acc = I32;
                let case = if spec.views_detached {
                    "td"
                } else if spec.checked_length_views {
                    "na"
                } else {
                    "nc"
                };
                return Sel::new("get_length", case, out);
            }
            if class == Some(Class::TypedArray) {
                let name = unsafe { (*crate::interp::current_vm()).a_length.0 } as u64;
                out.acc = Any;
                return Sel { ops: Some((name as i32, name, megas_addr())), ..Sel::new("get_named_rt", "", out) };
            }
            out.acc = I32;
            return match class {
                // (A known array may have gone far in a call.)
                Some(Class::Array) => Sel::new("get_length", "na", out),
                Some(Class::String) => Sel::new("get_length", "nc", out),
                _ if standard => Sel::new("get_length", if spec.views_detached { "d" } else { "" }, out),
                // A typed array's (one whose `length` may be another's)
                // through the runtime.
                _ => {
                    let name = unsafe { (*crate::interp::current_vm()).a_length.0 } as u64;
                    Sel { ops: Some((name as i32, name, 0)), ..Sel::new("get_length", "rt", out) }
                }
            };
        }
        // A known shape with the property. Not for a load from a
        // prototype's slot as cached (all its cases, if several): lowering
        // may take its value to be the one there (`proven_callee`, the
        // function an inlined call needs no guard for), which an own
        // property found here would shadow. The cache's path checks the
        // shape, or bails.
        let from_proto = match prop {
            Prop::Proto { .. } => true,
            Prop::Poly { n, at } => poly_cases(spec.polys, n, at).iter().all(|c| matches!(c.loc, CaseLoc::Proto(_))),
            _ => false,
        };
        // An object typed as having at least the shape (`Ext`) has its slots
        // while no object has left it (`Shape::left`: one that lost a
        // property may have others); the code relies on that.
        let known = |s: u64| {
            reg == Ty::Obj(s) || {
                let shape = unsafe { &*(s as *const Shape) };
                !shape.left.get() && {
                    shape.lineage_relied.set(true);
                    true
                }
            }
        };
        if let (Some(s), Some(fbs)) = (reg.shape(), spec.feedback)
            && !(load && from_proto)
            && known(s)
        {
            let fb = &fbs[insn.ic_frame()];
            let shape = unsafe { &*(s as *const Shape) };
            // (Not an accessor's slot: the runtime calls its functions.)
            if let Some(slot) =
                shape.lookup(fb.name(insn)).filter(|&k| shape.attrs()[k as usize] & crate::object::ACCESSOR == 0)
            {
                // A store to a read-only property does nothing: left to
                // the interpreter. One to a prototype's (a unique shape's)
                // must bump the epoch, and one to a function's constant
                // field may have to make it mutable (see `Vm::store_field`):
                // through the runtime, which leaves where an epoch moves
                // (Box2D stored the `NaN` a function's field held at every
                // call, and exited there). (The global object isn't a
                // register's.) Other objects' fields stores make mutable, as
                // caching them does.
                let cell = shape.field_cell(slot);
                let function = shape.class == crate::object::Class::Function;
                if !load && shape.attrs()[slot as usize] & crate::object::READ_ONLY != 0 {
                    return bail(out);
                }
                if !load && (shape.unique || function && cell.is_constant() || !ext_store_ok(reg, shape)) {
                    return named_rt_store(out, reg, st.acc, fb.name(insn));
                }
                if !load && cell.is_constant() {
                    unsafe { (*crate::interp::current_vm()).field_made_mutable(cell) };
                }
                let (oop, off) = split_location(shape.location(slot));
                if off <= MAX_SLOT_OFF {
                    let base = match (load, oop) {
                        (true, false) => "get_own",
                        (true, true) => "get_oop",
                        (false, false) => "set_own",
                        (false, true) => "set_oop",
                    };
                    let sel = Sel { ops: Some((off, 0, 0)), ..Sel::new(base, "nc", out) };
                    let mut sel = finish(sel, shape.field_type_relied(slot));
                    // In the object's own memory, a double (see
                    // `FieldType::Num`).
                    if sel.base == "get_own" && sel.post == Some("unbox_num_acc") {
                        sel.post = decode_num([(s, off)]);
                    }
                    return sel;
                }
            }
        }
        // A store given up on (megamorphic) to an object whose shape is
        // known exactly, adding the property: the transition its shape
        // has, as its cache would have it (an inlined constructor's stores
        // to `this`, after its allocation or the previous transition), its
        // operands this one's. Not past a prototype's setter or read-only
        // property (the code's prototype epoch holds that).
        let (prop, derived) = match (prop, reg, spec.feedback) {
            (Prop::Runtime, Ty::Obj(s), Some(fbs)) if !load && insn.op == Op::SetNamed => {
                match exact_transition(s, fbs[insn.ic_frame()].name(insn)) {
                    Some(p) => (p, true),
                    None => (prop, false),
                }
            }
            _ => (prop, false),
        };
        // A site that gave up on the stencils: through the runtime, the name
        // an operand (a store: `named_rt_store`).
        if prop == Prop::Runtime
            && matches!(insn.op, Op::GetNamed | Op::SetNamed)
            && let Some(fbs) = spec.feedback
        {
            let name = fbs[insn.ic_frame()].name(insn);
            if !load {
                return named_rt_store(out, reg, st.acc, name);
            }
            let name = name.0 as u64;
            out.acc = Any;
            return Sel { ops: Some((name as i32, name, megas_addr())), ..Sel::new("get_named_rt", "", out) };
        }
        // Several shapes: one of them if the receiver's is known, else a
        // dispatch on the shape. A load's type is their fields' join; a
        // store's check, the same for all, goes before it.
        let collapsed = matches!((prop, reg), (Prop::Poly { .. }, Ty::Obj(_)));
        let prop = match (prop, reg) {
            (Prop::Poly { n, at }, Ty::Obj(s)) => poly_cases(spec.polys, n, at)
                .iter()
                .find(|c| c.admits(s))
                .map_or(Prop::None, |c| Case { shape: s, ..*c }.prop()),
            (Prop::Poly { n, at }, _) => {
                let cases = poly_cases(spec.polys, n, at);
                let ft = cases.iter().fold(FieldType::None, |a, c| a.join(c.ft));
                // Past the dispatch, the receiver has one of the shapes: if
                // they all extend one of them, it is known to extend that.
                if !matches!(reg, Ty::Ext(_))
                    && let Some(base) = cases.iter().map(|c| c.base()).find(|&b| {
                        cases.iter().all(|c| unsafe { extends(c.base() as *const Shape, b as *const Shape) })
                    })
                {
                    out.regs.set(insn.reg as usize, Ty::Ext(base));
                }
                if !load {
                    if cases.iter().any(|c| check(c.ft) != check(cases[0].ft)) {
                        return bail(out);
                    }
                    if cases.iter().any(|c| matches!(c.loc, CaseLoc::Transition { .. })) {
                        let ext = |t: Ty| match t {
                            Ty::Obj(x) => Ty::Ext(x),
                            t => t,
                        };
                        out.regs.map(|_, t| ext(t));
                        out.acc = ext(out.acc);
                    }
                    // An int32 goes into a `Num` field as a double, an
                    // `Int` one's as itself: not both.
                    let num = cases.iter().any(|c| c.ft == FieldType::Num);
                    if st.acc == I32 && num && cases.iter().any(|c| c.ft == FieldType::Int) {
                        return bail(out);
                    }
                    let mut sel = finish(Sel::new("poly", "", out), cases[0].ft);
                    sel.dbl = st.acc == I32 && num;
                    return sel;
                }
                let mut sel = finish(Sel::new("poly", "", out), ft);
                if sel.post == Some("unbox_num_acc")
                    && cases.iter().all(|c| c.ft == FieldType::Num && matches!(c.loc, CaseLoc::Own(_)))
                {
                    sel.post = decode_num(cases.iter().map(|c| match c.loc {
                        CaseLoc::Own(off) => (c.base(), off),
                        _ => unreachable!(),
                    }));
                }
                return sel;
            }
            (p, _) => p,
        };
        let shape = match prop {
            Prop::Own { shape, .. }
            | Prop::Oop { shape, .. }
            | Prop::Proto { shape, .. }
            | Prop::Transition { shape, .. } => shape,
            _ => return bail(out),
        };
        let stable = || {
            let s = unsafe { &*(shape as *const Shape) };
            spec.stable_ok && s.is_stable() && {
                s.relied.set(true);
                true
            }
        };
        let exact = reg == Ty::Obj(shape)
            || (reg == Ty::Ext(shape) && (load || ext_store_ok(reg, (shape as *const Shape).live())) && stable());
        if matches!(reg, Ty::Obj(_)) && !exact {
            return bail(out);
        }
        let r = insn.reg as usize;
        let case = if exact { "nc" } else { "" };
        out.regs.set(r, Ty::Obj(shape));
        let mut sel = match prop {
            Prop::Own { ft, off, .. } => {
                let mut sel = finish(Sel::new(if load { "get_own" } else { "set_own" }, case, out), ft);
                if sel.post == Some("unbox_num_acc") {
                    sel.post = decode_num([(shape, off)]);
                }
                sel
            }
            Prop::Oop { ft, .. } => finish(Sel::new(if load { "get_oop" } else { "set_oop" }, case, out), ft),
            Prop::Proto { ft, .. } if load => finish(Sel::new("get_proto", case, out), ft),
            Prop::Transition { new_shape, ft, oop, .. } if !load => {
                let ext = |t: Ty| match t {
                    Ty::Obj(x) => Ty::Ext(x),
                    t => t,
                };
                out.regs.map(|_, t| ext(t));
                out.acc = ext(out.acc);
                out.regs.set(r, Ty::Obj(new_shape));
                finish(Sel::new(if oop { "set_tro" } else { "set_tr" }, case, out), ft)
            }
            _ => bail(out),
        };
        // The instruction's cache holds the other cases too, or none (a
        // derived transition): the operands are this one's.
        if (collapsed || derived) && sel.base != "bail" {
            sel.ops = prop.operands();
        }
        sel
    } else {
        match prop {
            Prop::Global { oop, ft, .. } => {
                let base = match (load, oop) {
                    (true, false) => "lda_global",
                    (true, true) => "lda_global_oop",
                    (false, false) => "sta_global",
                    (false, true) => "sta_global_oop",
                };
                finish(Sel::new(base, "", out), ft)
            }
            _ => bail(out),
        }
    }
}

/// What the function's own `Return`s give (the join of `acc`'s types
/// there), from the in-states `ins`: `Bot` if none is reachable. With
/// `known`, `Return`s of `Any` are left out.
fn returned(insns: &[Insn], ins: &[Option<TypeState>], known: bool) -> Ty {
    (0..insns.len())
        .filter(|&i| insns[i].op == Op::Return && insns[i].frame == 0 && !insns[i].bail)
        .filter_map(|i| ins[i].as_ref())
        .map(|st| st.acc)
        .filter(|&t| !known || t != Ty::Any)
        .fold(Ty::Bot, Ty::join)
}

/// Forward dataflow from `entry` (instruction index) with `entry_state`.
/// Returns the joined in-state of every reachable instruction, and what
/// [`select`] picks there (each instruction's last visit had its final
/// in-state).
fn infer(
    insns: &[Insn],
    entry: usize,
    entry_state: TypeState,
    spec: &Spec,
) -> (Vec<Option<TypeState>>, Vec<Option<Sel>>) {
    let n = insns.len();
    INFERS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut ins: Vec<Option<TypeState>> = vec![None; n];
    let mut sels: Vec<Option<Sel>> = (0..n).map(|_| None).collect();
    // Instructions on `work`, which holds each once, taken lowest first:
    // bytecode is laid out in about reverse postorder, so an instruction
    // mostly waits until its predecessors in the loop are done. Taken last
    // pushed first, zlib's 9,600-instruction `a1` took 180,000 visits (430
    // ms a compile), now 25,000 (70 ms).
    let mut queued = vec![false; n];
    ins[entry] = Some(entry_state);
    let mut work = std::collections::BinaryHeap::from([std::cmp::Reverse(entry)]);
    queued[entry] = true;
    // The captured registers, if any (looked for at every edge, that was 3%
    // of inferring TypeScript).
    let captured = spec.captured.contains(&true).then(|| rs_of(spec.captured));
    while let Some(std::cmp::Reverse(i)) = work.pop() {
        queued[i] = false;
        let sel = select(&insns[i], i, ins[i].as_ref().unwrap(), spec);
        let succs = [insns[i].falls_through().then_some(i + 1), insns[i].jumps().then_some(insns[i].target)];
        for s in succs.into_iter().flatten() {
            assert!(s < n, "control falls off the end of the bytecode");
            let mut out = sel.out.clone();
            if !spec.acc_live[s] {
                out.acc = Ty::Bot;
            }
            out.regs.keep_live(&spec.reg_live[s]);
            if !out.same.is_empty() || out.acc_same.is_some() {
                leave_dead(&mut out, &spec.reg_live[s], spec.acc_live[s]);
            }
            // Captured registers: whatever a closure may have stored.
            if let Some(c) = &captured {
                let mut kept = spec.reg_live[s];
                for (k, c) in kept.iter_mut().zip(c) {
                    *k &= !c;
                }
                leave_dead(&mut out, &kept, spec.acc_live[s]);
                let captured = spec.captured;
                out.regs.map(|r, t| if captured.get(r) == Some(&true) { Ty::Any } else { t });
            }
            let changed = match &mut ins[s] {
                Some(st) => st.join(&out),
                slot @ None => {
                    *slot = Some(out);
                    true
                }
            };
            if changed && !queued[s] {
                queued[s] = true;
                work.push(std::cmp::Reverse(s));
            }
        }
        sels[i] = Some(sel);
    }
    (ins, sels)
}

// ---- Register homes (milestone 3) ----

/// GPR slots `g0…` (boxed values) and FP slots `f0…` (unboxed doubles) in
/// the stencil signature; see `stencils/stencils.rs`.
#[cfg(target_arch = "x86_64")]
pub const GPR_SLOTS: usize = 6;
#[cfg(target_arch = "aarch64")]
pub const GPR_SLOTS: usize = 12;
pub const FP_SLOTS: usize = 7;

/// Where a VM register lives during a compiled region.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Home {
    /// The register file in memory, boxed.
    Mem,
    /// GPR slot `k`, boxed.
    Gpr(u8),
    /// GPR slot `k`, an unboxed int32 (zero-extended). The register is only
    /// ever `I32` in the region.
    Int(u8),
    /// FP slot `k`, an unboxed double. The register is pinned as `F64`.
    Fpr(u8),
}

impl Home {
    fn loc(self) -> &'static str {
        const G: [&str; 16] =
            ["g0", "g1", "g2", "g3", "g4", "g5", "g6", "g7", "g8", "g9", "g10", "g11", "g12", "g13", "g14", "g15"];
        const U: [&str; 16] =
            ["u0", "u1", "u2", "u3", "u4", "u5", "u6", "u7", "u8", "u9", "u10", "u11", "u12", "u13", "u14", "u15"];
        const F: [&str; 16] =
            ["f0", "f1", "f2", "f3", "f4", "f5", "f6", "f7", "f8", "f9", "f10", "f11", "f12", "f13", "f14", "f15"];
        match self {
            Home::Mem => "m",
            Home::Gpr(k) => G[k as usize],
            Home::Int(k) => U[k as usize],
            Home::Fpr(k) => F[k as usize],
        }
    }
}

/// A set of registers (they are `u8`s).
type RegSet = [u64; 4];

fn rs_has(s: &RegSet, r: usize) -> bool {
    s[r / 64] >> (r % 64) & 1 != 0
}

/// Equality, without a call to `memcmp` (what `==` on arrays becomes).
fn rs_eq(a: &RegSet, b: &RegSet) -> bool {
    (a[0] ^ b[0]) | (a[1] ^ b[1]) | (a[2] ^ b[2]) | (a[3] ^ b[3]) == 0
}

fn rs_add(s: &mut RegSet, r: usize) {
    s[r / 64] |= 1 << (r % 64);
}

/// `s` with each register `r` moved to `r + n` (those past 255 dropped).
fn rs_shl(s: &RegSet, n: usize) -> RegSet {
    let (w, b) = (n / 64, n % 64);
    let mut out = [0; 4];
    for k in w..4 {
        out[k] = s[k - w] << b;
        if b > 0 && k > w {
            out[k] |= s[k - w - 1] >> (64 - b);
        }
    }
    out
}

fn rs_or(a: &mut RegSet, b: &RegSet) {
    a.iter_mut().zip(b).for_each(|(x, y)| *x |= y);
}

/// Register sets kept at rest, one per instruction: of each, only the
/// words up to the last any of them uses (most functions have under 64
/// registers; whole `RegSet`s per instruction took TypeScript 50 MB).
#[derive(Default)]
struct RegSets {
    words: usize,
    len: usize,
    bits: Box<[u64]>,
}

impl RegSets {
    fn pack(sets: &[RegSet]) -> RegSets {
        let words = (0..4).rev().find(|&w| sets.iter().any(|s| s[w] != 0)).map_or(0, |w| w + 1);
        let bits = sets.iter().flat_map(|s| s[..words].iter().copied()).collect();
        RegSets { words, len: sets.len(), bits }
    }

    fn get(&self, i: usize) -> Option<RegSet> {
        (i < self.len).then(|| {
            let mut s = [0; 4];
            s[..self.words].copy_from_slice(&self.bits[i * self.words..][..self.words]);
            s
        })
    }

    fn unpack(&self) -> Vec<RegSet> {
        (0..self.len).map(|i| self.get(i).unwrap()).collect()
    }

    fn bytes(&self) -> usize {
        std::mem::size_of_val(&*self.bits)
    }
}

fn rs_of(l: &[bool]) -> RegSet {
    let mut s = [0; 4];
    l.iter().enumerate().filter(|e| *e.1).for_each(|(r, _)| rs_add(&mut s, r));
    s
}

fn rs_iter(s: &RegSet) -> impl Iterator<Item = usize> + '_ {
    s.iter().enumerate().flat_map(|(k, &w)| {
        let mut w = w;
        std::iter::from_fn(move || {
            (w != 0).then(|| {
                let b = w.trailing_zeros() as usize;
                w &= w - 1;
                k * 64 + b
            })
        })
    })
}

/// Registers that can't share a slot (see [`assign_homes`]), from the
/// registers live into each instruction (exits included): both live into
/// one, or one written where the other is live after.
fn interference(insns: &[Insn], live: &[RegSet], nregs: usize) -> Vec<RegSet> {
    let mut m = vec![[0; 4]; nregs];
    // (Most instructions have the live set of the one before: its registers
    // interfere already.)
    let mut last: Option<&RegSet> = None;
    for (i, here) in live.iter().enumerate() {
        if last.is_none_or(|l| !rs_eq(l, here)) {
            for r in rs_iter(here).take_while(|&r| r < nregs) {
                rs_or(&mut m[r], here);
            }
            last = Some(here);
        }
        if insns[i].op == Op::Star {
            let mut after = [0; 4];
            for s in succs(insns, i).filter(|&s| s < live.len()) {
                rs_or(&mut after, &live[s]);
            }
            let w = insns[i].reg as usize;
            rs_or(&mut m[w], &after);
            for r in rs_iter(&after).take_while(|&r| r < nregs) {
                rs_add(&mut m[r], w);
            }
        }
    }
    m
}

/// Assign homes by static use count. Registers whose type is only ever
/// int32 or double (and at least once double) get FP slots; registers only
/// ever int32 get GPR slots unboxed (`Int`); other used registers get GPR
/// slots boxed; the rest stay in memory, as do registers from `mem_from`
/// (direct calls' frames). `no_fp` / `no_int` exclude registers from
/// pinning, as does `!pin_ok` (see [`pinnable`]).
///
/// With `interferes` ([`interference`]), registers share a slot unless they
/// interfere. Exits then write back only the registers live there.
#[allow(clippy::too_many_arguments)]
fn assign_homes(
    stats: &HomeStats,
    nregs: usize,
    no_fp: &[bool],
    no_int: &[bool],
    pin_ok: &[bool],
    mem_from: usize,
    interferes: Option<&[RegSet]>,
) -> Vec<Home> {
    let HomeStats { uses, join } = stats;
    let mut by_uses: Vec<usize> = (0..nregs.min(mem_from)).filter(|&r| uses[r] > 0).collect();
    by_uses.sort_by_key(|&r| (std::cmp::Reverse(uses[r]), r));
    let meets = |a: &RegSet, b: &RegSet| a.iter().zip(b).any(|(x, y)| x & y != 0);
    // Per slot, the registers in it.
    let mut fprs: Vec<RegSet> = vec![[0; 4]; FP_SLOTS];
    let mut gprs: Vec<RegSet> = vec![[0; 4]; GPR_SLOTS];
    let free = |slots: &[RegSet], r: usize| {
        slots.iter().position(|s| match interferes {
            Some(m) => !meets(s, &m[r]),
            None => rs_eq(s, &[0; 4]),
        })
    };
    let mut homes = vec![Home::Mem; nregs];
    for &r in &by_uses {
        if join[r] == 2
            && !no_fp[r]
            && pin_ok[r]
            && let Some(k) = free(&fprs, r)
        {
            homes[r] = Home::Fpr(k as u8);
            rs_add(&mut fprs[k], r);
        }
    }
    for &r in &by_uses {
        if homes[r] == Home::Mem
            && let Some(k) = free(&gprs, r)
        {
            homes[r] = if join[r] == 1 && !no_int[r] && pin_ok[r] { Home::Int(k as u8) } else { Home::Gpr(k as u8) };
            rs_add(&mut gprs[k], r);
        }
    }
    homes
}

/// What [`assign_homes`] chooses from: per register, its uses (weighted)
/// and the join of its types (`Bot` < `I32` < `F64` < anything else).
struct HomeStats {
    uses: Vec<usize>,
    join: Vec<u8>,
}

/// [`HomeStats`] for `insns` with the types `ins`. Uses inside loops count
/// 8 times per level (a loop is the code from a backward jump's target to
/// it).
fn home_stats(insns: &[Insn], ins: &[Option<TypeState>], nregs: usize) -> HomeStats {
    let mut depth = vec![0u32; insns.len() + 1];
    for (j, insn) in insns.iter().enumerate() {
        if insn.jumps() && insn.target <= j {
            depth[insn.target] = depth[insn.target].wrapping_add(1);
            depth[j + 1] = depth[j + 1].wrapping_sub(1);
        }
    }
    let mut d = 0u32;
    let weight: Vec<usize> = depth[..insns.len()]
        .iter()
        .map(|&x| {
            d = d.wrapping_add(x);
            8usize.pow(d.min(4))
        })
        .collect();
    let mut uses = vec![0usize; nregs];
    // As far as homes care: no shapes joined.
    let mut join = vec![0u8; nregs];
    // (States mostly share their registers' types with the one before,
    // and most of their chunks when not: each list and each chunk once.)
    let mut last: *const [Slot; CHUNKS] = std::ptr::null();
    let mut last_chunk: [*const Chunk; CHUNKS] = [std::ptr::null(); CHUNKS];
    for ((insn, st), w) in insns.iter().zip(ins).zip(&weight) {
        let Some(st) = st else { continue };
        if insn.reads_reg() {
            uses[insn.reg as usize] += w;
        }
        if Rc::as_ptr(&st.regs.chunks) == last {
            continue;
        }
        last = Rc::as_ptr(&st.regs.chunks);
        for (k, slot) in st.regs.chunks.iter().enumerate() {
            let Some(c) = &slot.tys else { continue };
            if Rc::as_ptr(c) == last_chunk[k] {
                continue;
            }
            last_chunk[k] = Rc::as_ptr(c);
            for b in bits16(slot.occ) {
                let j = &mut join[k * CHUNK_REGS + b];
                let kind = match c[b] {
                    Ty::Bot => 0,
                    Ty::I32 => 1,
                    Ty::F64 => 2,
                    _ => 3,
                };
                *j = (*j).max(kind);
            }
        }
    }
    HomeStats { uses, join }
}

/// The shift `s` and multiplier `m` with which `mod_smi_{u,i}_s<s>`
/// compute `a mod d` for 0 <= a < 2^31 and d >= 3 not a power of two: s =
/// 31 + ⌈log2 d⌉, m = ⌈2^s / d⌉ < 2^32, and q = ⌊a·m / 2^s⌋ = ⌊a / d⌋
/// (Granlund & Montgomery). With e = m·d - 2^s < d <= 2^(s-31), a·e <
/// 2^s, so a·m / 2^s exceeds a / d by less than 1/d, short of the next
/// integer.
fn mod_magic(d: i32) -> (u32, u64) {
    debug_assert!(d >= 3 && d & (d - 1) != 0);
    let s = 31 + (32 - (d as u32 - 1).leading_zeros());
    (s, (1u64 << s).div_ceil(d as u64))
}

/// Per instruction: an int32 `Add`, `Sub`, `AddSmi`, `Inc` or `Mul` whose
/// result is read only through ToInt32 (by a bitwise operation or a shift,
/// directly or through `Star r` … `Ldar r` and other such sums), within its
/// basic block. ToInt32 of a sum of int32s is their wrapping sum while the
/// exact sum stays below 2^53, as within a block, where nothing loops; so
/// such a sum is selected wrapping (`add_wrap_ii`), and a product without
/// its -0 test (`mul_trunc_ii`; a product, which may pass 2^53, reads its
/// operands exactly). What a block leaves live (`live`, `acc_live`: its
/// successors' live-in), a closure's register (`captured`), a register an
/// exit leaves to the interpreter that compiled code doesn't read
/// (`exit_live` past `live`: what a `catch` reads in its `try`, say), an
/// exit's allocated
/// object's fields (`mats`) and everything at a bail are read exactly.
/// Exits are safe: the interpreter resumes the same block, whose remaining
/// reads of a wrapped value are through ToInt32 by construction. None in a
/// function whose parameters `arguments` may alias, or a generator.
#[allow(clippy::too_many_arguments)]
fn truncated(
    insns: &[Insn],
    reach: &[bool],
    ins: &[Option<TypeState>],
    widened: &HashSet<usize>,
    live: &[RegSet],
    acc_live: &[bool],
    captured: &[bool],
    exit_live: Option<&[RegSet]>,
    mats: Option<&HashMap<usize, Vec<Rc<Mat>>>>,
) -> Vec<bool> {
    let n = insns.len();
    let mut trunc = vec![false; n];
    // (A VM function's without the interpreter's liveness: none. Code with
    // no VM has no handlers, no closures.)
    // (An inlined frame's `arguments`, made from an array, is unmapped.)
    if exit_live.is_some_and(|e| e.len() != n)
        || insns.iter().any(|i| {
            i.native != 10
                && matches!(
                    i.op,
                    Op::CreateArguments
                        | Op::CreateMappedArguments
                        | Op::CallApplyArguments
                        | Op::CreateRest
                        | Op::InitialYield
                        | Op::Yield
                        | Op::AsyncStart
                )
        })
    {
        return trunc;
    }
    let to_int32 = |op: Op| {
        matches!(
            op,
            Op::BitAnd
                | Op::BitOr
                | Op::BitXor
                | Op::ShiftLeft
                | Op::ShiftRight
                | Op::ShiftRightLogical
                | Op::BitAndSmi
                | Op::BitOrSmi
                | Op::ShiftLeftSmi
                | Op::ShiftRightSmi
                | Op::ShiftRightLogicalSmi
        )
    };
    // An int32 operation (selected `ii` or `i`, an int32 result).
    let int = |i: usize| {
        let insn = &insns[i];
        !insn.bail
            && !widened.contains(&i)
            && ins[i].as_ref().is_some_and(|st| {
                st.acc == Ty::I32
                    && match insn.op {
                        Op::AddSmi | Op::Inc => true,
                        Op::Add | Op::Sub | Op::Mul => st.regs[insn.reg as usize] == Ty::I32,
                        _ => false,
                    }
            })
    };
    let sum = |i: usize| matches!(insns[i].op, Op::Add | Op::Sub | Op::AddSmi | Op::Inc) && int(i);
    let always = rs_of(captured);
    let mut mat_reads: HashMap<usize, RegSet> = HashMap::default();
    for (&at, ms) in mats.into_iter().flatten() {
        let r = mat_reads.entry(at).or_insert([0; 4]);
        for &f in ms.iter().flat_map(|m| &m.fields) {
            rs_add(r, f as usize);
        }
    }
    let kill = |r: &mut RegSet, x: usize| r[x / 64] &= !(1 << (x % 64));
    let mut is_target = vec![false; n + 1];
    for insn in insns.iter().filter(|i| i.jumps()) {
        is_target[insn.target] = true;
    }
    // Per instruction, whether it ends its block; whether its block has a
    // bitwise operation, without which nothing in it is truncated (and,
    // since each block starts from its successors' liveness, nothing
    // elsewhere depends on it).
    let ends: Vec<bool> = (0..n).map(|i| !insns[i].falls_through() || insns[i].jumps() || is_target[i + 1]).collect();
    let mut bitwise = vec![false; n];
    let (mut start, mut any) = (0, false);
    for i in 0..n {
        any |= to_int32(insns[i].op);
        if ends[i] || i + 1 == n {
            bitwise[start..=i].iter_mut().for_each(|b| *b = any);
            (start, any) = (i + 1, false);
        }
    }
    // Backward over each block: whether `acc`, and which registers, are
    // read exactly after instruction `i + 1`'s start.
    let (mut acc, mut regs) = (true, [!0u64; 4]);
    for i in (0..n).rev() {
        if !reach[i] {
            (acc, regs) = (true, [!0; 4]);
            continue;
        }
        if !bitwise[i] {
            continue;
        }
        let insn = &insns[i];
        if ends[i] {
            (acc, regs) = (false, [0; 4]);
            for k in succs(insns, i).filter(|&k| k < n) {
                acc |= acc_live[k];
                rs_or(&mut regs, &live[k]);
            }
        }
        // `acc` after `i`, read exactly?
        let after = acc;
        rs_or(&mut regs, &always);
        // (What the interpreter reads but compiled code doesn't: its reads
        // of the rest of the block are the same as compiled code's.)
        if let Some(e) = exit_live {
            let only: RegSet = std::array::from_fn(|w| e[i][w] & !live[i][w]);
            rs_or(&mut regs, &only);
        }
        if !mat_reads.is_empty()
            && let Some(m) = mat_reads.get(&i)
        {
            rs_or(&mut regs, m);
        }
        let reg = insn.reg as usize;
        acc = match insn.op {
            _ if insn.bail => {
                regs = [!0; 4];
                true
            }
            Op::Star => {
                let x = rs_has(&regs, reg);
                kill(&mut regs, reg);
                after || x
            }
            Op::Ldar => {
                if after {
                    rs_add(&mut regs, reg);
                }
                false
            }
            op if to_int32(op) && insn.guard == 0 && insn.assume == 0 => false,
            _ if sum(i) => {
                trunc[i] = !after;
                if after && insn.reads_reg() {
                    rs_add(&mut regs, reg);
                }
                after
            }
            _ => {
                if insn.op == Op::Mul && int(i) {
                    trunc[i] = !after;
                }
                if insn.reads_reg() || insn.op == Op::Mov {
                    rs_add(&mut regs, reg);
                }
                if insn.is_call() {
                    insn.call_reads().for_each(|x| rs_add(&mut regs, x));
                }
                if insn.op == Op::SetKeyed {
                    rs_add(&mut regs, insn.reg2 as usize);
                }
                reads_acc(insn) || (writes_acc(insn).is_none() && after)
            }
        };
    }
    trunc
}

/// Per instruction, whether `acc` is never a negative int32 there: it
/// holds a non-negative int32, or no int32 at all. From registers that
/// never do (all their stores store such values), for registers whose
/// values don't come from outside (not live at the start: parameters,
/// `this`, or the caller's registers outside a VM): constants, `Inc` and
/// adds of a non-negative constant (an int32 overflow leaves int32, it
/// doesn't wrap, but for the wrapping adds `wraps` marks, which only feed
/// a bitwise operation), remainders of such, masks with a non-negative
/// constant, booleans and the other non-numbers. Within straight-line
/// code: unknown at jump targets. For `ModSmi`, whose `_u` forms need no
/// sign handling; empty work if there is none. Live at the start: also
/// what is live into a handler (`handlers`, its instruction, `None` for
/// one not lowered), which the paths from the start may reach through an
/// exception, not a jump (#141).
fn nonneg_acc(
    insns: &[Insn],
    is_target: &[bool],
    nregs: usize,
    frames: &[FrameRegs],
    live_at_start: Option<&RegSet>,
    handlers: &[Option<usize>],
) -> Vec<bool> {
    let n = insns.len();
    if !insns.iter().any(|i| i.op == Op::ModSmi && !i.bail) {
        return vec![false; n];
    }
    let mut start = match live_at_start {
        Some(l) => *l,
        None => reg_live_in(insns, &reachable(insns, 0), nregs, frames).swap_remove(0),
    };
    for &h in handlers {
        match h {
            Some(h) => rs_or(&mut start, &reg_live_in(insns, &reachable(insns, h), nregs, frames)[h]),
            None => start = [!0; 4],
        }
    }
    let mut ok: Vec<bool> = (0..nregs).map(|r| !rs_has(&start, r)).collect();
    loop {
        let mut acc = vec![false; n];
        for j in 1..n {
            let p = &insns[j - 1];
            if is_target[j] || !p.falls_through() {
                continue;
            }
            acc[j] = match p.op {
                Op::LdaSmi => p.imm >= 0,
                Op::LdaUndefined
                | Op::LdaNull
                | Op::LdaTrue
                | Op::LdaFalse
                | Op::TestLessThan
                | Op::TestEqual
                | Op::TestEqualSmi
                | Op::TestGreaterThan
                | Op::TestLessThanOrEqual
                | Op::TestGreaterThanOrEqual
                | Op::TestStrictEqual
                | Op::TestUndefined
                | Op::TestNull
                | Op::TestNullish => true,
                Op::Ldar => ok[p.reg as usize],
                Op::Inc => acc[j - 1],
                Op::AddSmi => p.imm >= 0 && acc[j - 1],
                Op::ModSmi => p.imm > 0 && acc[j - 1],
                Op::BitAndSmi => p.imm >= 0,
                // `acc` unchanged.
                Op::Star
                | Op::Nop
                | Op::Mov
                | Op::JumpIfTrue
                | Op::JumpIfFalse
                | Op::JumpIfToBooleanTrue
                | Op::JumpIfToBooleanFalse => acc[j - 1],
                op if is_compare_jump(op) => acc[j - 1],
                _ => false,
            };
        }
        let mut changed = false;
        for (j, insn) in insns.iter().enumerate() {
            let (dst, fine) = match insn.op {
                Op::Star => (insn.reg as usize, acc[j]),
                Op::Mov => (insn.reg2 as usize, ok[insn.reg as usize]),
                _ => continue,
            };
            if ok[dst] && !fine {
                ok[dst] = false;
                changed = true;
            }
        }
        if !changed {
            return acc;
        }
    }
}

/// `name`, a function's as the script wrote it, as a perf map's symbol
/// may hold it: its control characters `?` (a line break in a name made
/// lines of the map; perf reads the rest of a line as the symbol, so
/// spaces stay).
fn perf_symbol(name: &str) -> String {
    name.chars().map(|c| if c.is_control() { '?' } else { c }).collect()
}

/// `map`'s lines appended to `/tmp/perf-<pid>.map` (perf's path for a
/// JIT's symbols, `CLOISON_PERF_MAP`): not through a symbolic link there,
/// made readable by others but not writable, and dropped if that fails
/// (a directory there, say), profiling being no reason to end the run.
pub(crate) fn perf_map_append(map: &str) {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let path = format!("/tmp/perf-{}.map", std::process::id());
    let f = std::fs::OpenOptions::new().create(true).append(true).mode(0o644).custom_flags(libc::O_NOFOLLOW).open(path);
    if let Ok(mut f) = f {
        let _ = f.write_all(map.as_bytes());
    }
}

/// The instructions of the exception handlers of `root` (null: none), as
/// [`nonneg_acc`] takes them: `None` for a handler not lowered.
fn handler_insns(insns: &[Insn], root: *const crate::vm::Code) -> Vec<Option<usize>> {
    if root.is_null() {
        return Vec::new();
    }
    let handlers = unsafe { &(*root).handlers };
    handlers.iter().map(|&(_, _, h)| insns.iter().position(|i| i.frame == 0 && i.pc == h as usize)).collect()
}

/// Instructions reachable from `entry`.
fn reachable(insns: &[Insn], entry: usize) -> Vec<bool> {
    let mut seen = vec![false; insns.len()];
    let mut work = vec![entry];
    while let Some(i) = work.pop() {
        if i >= insns.len() || std::mem::replace(&mut seen[i], true) {
            continue;
        }
        if insns[i].falls_through() {
            work.push(i + 1);
        }
        if insns[i].jumps() {
            work.push(insns[i].target);
        }
    }
    seen
}

fn succs(insns: &[Insn], i: usize) -> impl Iterator<Item = usize> {
    let insn = &insns[i];
    [insn.falls_through().then_some(i + 1), insn.jumps().then_some(insn.target)].into_iter().flatten()
}

/// Registers live into each reachable instruction (backward dataflow):
/// instructions with a register operand read it, except `star`, which
/// writes it.
/// A frame's (first register, register count, parent frame).
type FrameRegs = (usize, usize, usize);

/// The registers the interpreter may read after an exit from `frame`: its
/// own and its callers' (`frames` empty: one frame with all of them).
/// Other frames' registers, and the headers between frames, aren't
/// registers at the exit (they may hold anything).
fn exit_live(frames: &[FrameRegs], frame: u8, nregs: usize) -> Vec<bool> {
    let mut live = vec![false; nregs];
    if frames.is_empty() {
        live.iter_mut().for_each(|l| *l = true);
        return live;
    }
    let mut f = frame as usize;
    loop {
        let (base, n, parent) = frames[f];
        for l in live.iter_mut().skip(base).take(n) {
            *l = true;
        }
        if f == 0 {
            return live;
        }
        f = parent;
    }
}

/// Backward liveness by basic block: per instruction, the registers live
/// into it, from what each instruction reads and writes (`effects`, live
/// in = live out without the writes, with the reads), over the reachable
/// instructions; the others keep their `init`. The fixpoint runs over the
/// blocks (their reads before any write and their writes, composed once),
/// then one walk back through each block gives its instructions' sets: a
/// pass per loop depth over every instruction was most of the cost.
fn live_in_blocks(insns: &[Insn], reach: &[bool], effects: &[(RegSet, RegSet)], init: Vec<RegSet>) -> Vec<RegSet> {
    let n = insns.len();
    let mut leader = vec![false; n + 1];
    leader[0] = true;
    leader[n] = true;
    for (i, insn) in insns.iter().enumerate() {
        if insn.jumps() {
            leader[insn.target.min(n)] = true;
        }
        if insn.jumps() || !insn.falls_through() || i + 1 < n && reach[i + 1] != reach[i] {
            leader[i + 1] = true;
        }
    }
    // Blocks `[start, end)`, the reachable ones' reads before a write
    // (`gen`) and writes (`kill`).
    let starts: Vec<usize> = (0..n).filter(|&i| leader[i]).collect();
    let mut block_of = vec![0u32; n];
    let mut blocks: Vec<(usize, usize, RegSet, RegSet)> = Vec::with_capacity(starts.len());
    for (b, &s) in starts.iter().enumerate() {
        let e = starts.get(b + 1).copied().unwrap_or(n);
        let (mut g, mut k) = ([0u64; 4], [0u64; 4]);
        for i in (s..e).rev() {
            block_of[i] = b as u32;
            let (r, w) = &effects[i];
            for j in 0..4 {
                g[j] = (g[j] & !w[j]) | r[j];
                k[j] |= w[j];
            }
        }
        blocks.push((s, e, g, k));
    }
    // Per block, what is live into it (the instructions' `init` for those
    // not reached).
    let mut block_in: Vec<RegSet> = blocks.iter().map(|b| init[b.0]).collect();
    let live_out = |block_in: &[RegSet], b: usize| {
        let mut out = [0; 4];
        for s in succs(insns, blocks[b].1 - 1).filter(|&s| s < n) {
            rs_or(&mut out, &block_in[block_of[s] as usize]);
        }
        out
    };
    let mut changed = true;
    while changed {
        changed = false;
        for b in (0..blocks.len()).rev().filter(|&b| reach[blocks[b].0]) {
            let out = live_out(&block_in, b);
            let (_, _, g, k) = &blocks[b];
            let mut l = [0; 4];
            for j in 0..4 {
                l[j] = (out[j] & !k[j]) | g[j];
            }
            if !rs_eq(&l, &block_in[b]) {
                block_in[b] = l;
                changed = true;
            }
        }
    }
    let mut live_in = init;
    for b in (0..blocks.len()).filter(|&b| reach[blocks[b].0]) {
        let mut l = live_out(&block_in, b);
        for i in (blocks[b].0..blocks[b].1).rev() {
            let (r, w) = &effects[i];
            for j in 0..4 {
                l[j] = (l[j] & !w[j]) | r[j];
            }
            live_in[i] = l;
        }
    }
    live_in
}

/// Per instruction, the registers live into it (backward dataflow, over
/// the reachable instructions): read before being written on some path,
/// by an instruction or by the interpreter after a bail.
fn reg_live_in(insns: &[Insn], reach: &[bool], nregs: usize, frames: &[FrameRegs]) -> Vec<RegSet> {
    reg_live_in_mats(insns, reach, nregs, frames, None, true)
}

/// [`reg_live_in`] without the registers only a bail keeps live (every
/// register of its frames, which the interpreter may or may not read): the
/// registers compiled code reads, which hold values. One a bail alone keeps
/// live may hold anything (a call-window temporary not yet written in this
/// frame holds whatever the stack held: a stale frame header, say).
fn reg_read_in(insns: &[Insn], reach: &[bool], nregs: usize) -> Vec<RegSet> {
    reg_live_in_mats(insns, reach, nregs, &[], None, false)
}

/// [`reg_live_in`], with the fields of the objects exits allocate (`mats`,
/// see [`scalar_replace`]) read where they are allocated; with
/// `bail_reads` false, a bail reads no register.
fn reg_live_in_mats(
    insns: &[Insn],
    reach: &[bool],
    nregs: usize,
    frames: &[FrameRegs],
    mats: Option<&HashMap<usize, Vec<Rc<Mat>>>>,
    bail_reads: bool,
) -> Vec<RegSet> {
    reg_live_in_reads(insns, reach, nregs, frames, mats, bail_reads, None)
}

/// [`reg_live_in_mats`], with `extra[i]` read by instruction `i` too (the
/// registers the handlers an exception there goes to read: see
/// [`caught_regs`]).
fn reg_live_in_reads(
    insns: &[Insn],
    reach: &[bool],
    nregs: usize,
    frames: &[FrameRegs],
    mats: Option<&HashMap<usize, Vec<Rc<Mat>>>>,
    bail_reads: bool,
    extra: Option<&[RegSet]>,
) -> Vec<RegSet> {
    let n = insns.len();
    // Per instruction, the registers it reads and those it writes, and
    // whether it bails (leaving every register of its frames live: see
    // below).
    let mut exit_sets: HashMap<u8, RegSet> = HashMap::default();
    let effects: Vec<(RegSet, RegSet)> = insns
        .iter()
        .map(|insn| {
            let (mut reads, mut writes) = ([0; 4], [0; 4]);
            if insn.op == Op::Star {
                rs_add(&mut writes, insn.reg as usize);
            } else if insn.op == Op::Mov {
                rs_add(&mut writes, insn.reg2 as usize);
                rs_add(&mut reads, insn.reg as usize);
            } else if insn.uses_reg_value() {
                rs_add(&mut reads, insn.reg as usize);
            }
            if insn.is_call() && !insn.bail {
                for r in insn.call_reads() {
                    rs_add(&mut reads, r);
                }
            }
            // `IteratorOpen` writes its state's second register.
            if let Some(r) = insn.state_regs().filter(|_| insn.ic == RT_ITERATOR_OPEN) {
                rs_add(&mut writes, r + 1);
            }
            if insn.op == Op::SetKeyed && !insn.bail {
                rs_add(&mut reads, insn.reg2 as usize);
            }
            // The compiled function's own `arguments` (not an inlined
            // frame's, made from its call's) reads its parameters'
            // registers: in a frame a tail call reused, they hold its
            // arguments (`interp::frame_args`), which must not be dropped
            // as dead (the entry's zeroing of dead registers made them
            // `EMPTY`, read as holes).
            if insn.op == Op::CreateArguments && insn.frame == 0 && insn.native != 10 && !insn.bail {
                for r in 1..=(insn.imm.clamp(0, 255) as usize) {
                    rs_add(&mut reads, r);
                }
            }
            // The interpreter runs a bailed instruction and the rest of the
            // function, which may read any register: each must hold its
            // value there, so a register with a store of a non-int32 isn't
            // pinned as an int32 (which would truncate it).
            if insn.bail && !bail_reads {
                writes = [!0; 4];
            } else if insn.bail {
                let e = *exit_sets.entry(insn.frame).or_insert_with(|| rs_of(&exit_live(frames, insn.frame, nregs)));
                // Live: all of them (the successors' don't matter).
                writes = [!0; 4];
                rs_or(&mut reads, &e);
            }
            (reads, writes)
        })
        .collect();
    let mut effects = effects;
    for (&at, ms) in mats.into_iter().flatten() {
        for &f in ms.iter().flat_map(|m| &m.fields) {
            rs_add(&mut effects[at].0, f as usize);
        }
    }
    for (e, x) in effects.iter_mut().zip(extra.into_iter().flatten()) {
        rs_or(&mut e.0, x);
    }
    live_in_blocks(insns, reach, &effects, vec![[0; 4]; n])
}

/// Per instruction, the registers definitely assigned on entry to it
/// (forward, must): live at entry (`live_at_entry`) or stored by a `Star`
/// on every path from `entry`. For [`pinnable`], once per compilation.
fn assigned_regs(insns: &[Insn], entry: usize, live_at_entry: &[bool]) -> Vec<Option<RegSet>> {
    let n = insns.len();
    let mut assigned: Vec<Option<RegSet>> = vec![None; n];
    let mut queued = vec![false; n];
    assigned[entry] = Some(rs_of(live_at_entry));
    // Lowest first, as `infer`: mostly after the predecessors.
    let mut work = std::collections::BinaryHeap::from([std::cmp::Reverse(entry)]);
    queued[entry] = true;
    while let Some(std::cmp::Reverse(i)) = work.pop() {
        queued[i] = false;
        let mut out = assigned[i].unwrap();
        if insns[i].op == Op::Star {
            rs_add(&mut out, insns[i].reg as usize);
        }
        for s in succs(insns, i).filter(|&s| s < n) {
            let changed = match &mut assigned[s] {
                Some(a) => {
                    let mut meet = *a;
                    for (x, o) in meet.iter_mut().zip(&out) {
                        *x &= o;
                    }
                    let changed = !rs_eq(&meet, a);
                    *a = meet;
                    changed
                }
                slot @ None => {
                    *slot = Some(out);
                    true
                }
            };
            if changed && !queued[s] {
                queued[s] = true;
                work.push(std::cmp::Reverse(s));
            }
        }
    }
    assigned
}

/// Registers that may be pinned (kept unboxed in a slot). A pinned register
/// can't hold an arbitrary value, so one that isn't live at entry (and so
/// isn't loaded) must be written on every path before any point where the
/// slots are spilled: a possible int32 overflow exit, or `return`.
/// Otherwise the spill would overwrite its untouched value in memory.
/// (`assigned`: see [`assigned_regs`].)
fn pinnable(
    insns: &[Insn],
    reach: &[bool],
    live_at_entry: &[bool],
    assigned: &[Option<RegSet>],
    ins: &[Option<TypeState>],
    widened: &HashSet<usize>,
) -> Vec<bool> {
    let n = insns.len();
    let nregs = live_at_entry.len();
    let may_spill = |i: usize| {
        let Some(st) = &ins[i] else { return false };
        let reg = st.regs.get(insns[i].reg as usize).copied();
        if insns[i].bail || insns[i].is_property() {
            return true;
        }
        match insns[i].op {
            Op::Return => true,
            Op::AddSmi | Op::Inc => st.acc == Ty::I32 && !widened.contains(&i),
            Op::ModSmi => st.acc == Ty::I32 && insns[i].imm > 0 && !widened.contains(&i),
            Op::Add => st.acc == Ty::I32 && reg == Some(Ty::I32) && !widened.contains(&i),
            _ => false,
        }
    };
    // Assigned at every spill point (an unreached one: nothing).
    let mut everywhere = [u64::MAX; 4];
    for i in (0..n).filter(|&i| reach[i] && may_spill(i)) {
        let a = assigned[i].unwrap_or([0; 4]);
        for (x, o) in everywhere.iter_mut().zip(&a) {
            *x &= o;
        }
    }
    (0..nregs).map(|r| live_at_entry[r] || rs_has(&everywhere, r)).collect()
}

// ---- Layout and patching ----

/// Where a stencil's `cloison_continue` / `cloison_jump_target` goes.
#[derive(Clone, Copy)]
enum Target {
    /// Whatever is laid out right after this piece (lets the jump be trimmed).
    Next,
    /// The first piece of instruction `i`.
    Label(u32),
    /// Edge stub `n` (conversions, then a jump to its target).
    Stub(u32),
    /// Hot piece `k`.
    Piece(u32),
    /// Whatever is laid out right after hot piece `k`.
    AfterPiece(u32),
}

/// One stencil instance to emit.
struct Piece {
    stencil: Instance,
    /// Its `__slow` helper, if any (copied into the cold area).
    slow: Option<Instance>,
    imm: i32,
    /// The 64-bit immediates, for stencils that have them.
    imm64: u64,
    imm64b: u64,
    reg: u8,
    cont: Target,
    jump: Target,
    /// Instruction whose exit stub `cloison_exit` goes to.
    exit: u32,
    /// Machine code of its own instead of the stencil's (`arch::direct_call`):
    /// 1 + its index in the region's list, or 0.
    raw: u32,
    raw_len: u32,
}

impl Piece {
    /// The stencil `name` with immediate `imm`. On arm64, use its `_k16`
    /// variant (one `movz` instead of `movz` + `movk`) when it has one and
    /// the immediate fits.
    fn with_imm(name: &str, imm: i32) -> Piece {
        if cfg!(target_arch = "aarch64") && (0..=0xFFFF).contains(&imm) {
            let k16 = format!("{name}_k16");
            if has_stencil(&k16) {
                return Piece { imm, ..Piece::new(&k16, 0) };
            }
        }
        Piece { imm, ..Piece::new(name, 0) }
    }

    fn new(name: &str, reg: u8) -> Piece {
        let k = named(name).unwrap_or_else(|| panic!("no stencil `{name}`"));
        let (stencil, slow) = Instance::at(k);
        let slow = (slow > 0).then(|| Instance::at(slow - 1).0);
        Piece { slow, ..Piece::of(stencil, reg) }
    }

    /// The instance `stencil`, without its `__slow` helper (spills have
    /// none). A family template's name isn't the instance's.
    fn of(stencil: Instance, reg: u8) -> Piece {
        Piece {
            stencil,
            slow: None,
            imm: 0,
            imm64: 0,
            imm64b: 0,
            reg,
            cont: Target::Next,
            jump: Target::Next,
            exit: u32::MAX,
            raw: 0,
            raw_len: 0,
        }
    }

    fn trims(&self) -> bool {
        if self.raw != 0 {
            return false;
        }
        let s = self.stencil.stencil();
        matches!(self.cont, Target::Next) && arch::ends_with_continue(s.code, s.relocs)
    }

    fn len(&self) -> usize {
        if self.raw != 0 {
            return self.raw_len as usize;
        }
        self.stencil.stencil().code.len() - if self.trims() { arch::TRAILING_JUMP } else { 0 }
    }

    fn uses(&self, symbol: Sym) -> bool {
        self.stencil.stencil().relocs.iter().any(|r| r.2 == symbol)
    }
}

/// Make the last piece of a sequence continue at `t` instead of falling
/// through.
fn ending_at(mut pieces: Vec<Piece>, t: Target) -> Vec<Piece> {
    if let Some(last) = pieces.last_mut() {
        last.cont = t;
    }
    pieces
}

/// Representation changes on an edge from `from` to `to` (types only
/// widen). The accumulator moves between `acc` (boxed) and `facc`
/// (unboxed double); a register in memory or a GPR slot converts its boxed
/// int32 to a boxed double. Pinned registers are always doubles.
fn edge_conversions(from: &TypeState, to: &TypeState, homes: &[Home]) -> Vec<Piece> {
    let mut out = Vec::new();
    match (from.acc, to.acc) {
        (Ty::I32, Ty::F64) => out.push(Piece::new("conv_acc_f", 0)),
        (Ty::F64, Ty::Any) => out.push(Piece::new("box_facc", 0)),
        (Ty::I32, Ty::Any) => out.push(Piece::new("box_iacc", 0)),
        _ => {}
    }
    if from.regs.shares(&to.regs) {
        return out;
    }
    for (r, b) in to.regs.iter() {
        let a = from.regs[r];
        if a == Ty::I32 && b == Ty::F64 && matches!(homes[r], Home::Mem | Home::Gpr(_)) {
            out.push(Piece::new(&format!("conv_{}_f", homes[r].loc()), r as u8));
        }
    }
    out
}

/// Entry: load cached registers from the register file (unboxing pinned
/// ones), then convert to the entry instruction's in-state. `actual` is the
/// exact entry state (`acc` arrives boxed); `actual_live` has dead
/// registers as `Bot`. Pinned registers that aren't live at entry aren't
/// loaded (see [`pinnable`]); boxed ones are if `exact`, so spills keep
/// the register file exact. In a VM frame that doesn't matter: a register
/// dead at entry is written before it is read, so it is dead wherever it
/// still holds what it held at entry, and spilling garbage there is
/// harmless.
fn entry_pieces(
    actual: &TypeState,
    actual_live: &TypeState,
    to: &TypeState,
    homes: &[Home],
    live_at_entry: &[bool],
    exact: bool,
) -> Vec<Piece> {
    let mut out = Vec::new();
    for (r, &h) in homes.iter().enumerate() {
        match h {
            Home::Mem => {}
            Home::Gpr(k) => {
                if exact || live_at_entry[r] {
                    out.push(Piece::new(&format!("enter_g{k}"), r as u8));
                }
            }
            _ if !live_at_entry[r] => {}
            Home::Int(k) => {
                assert_eq!(actual.regs[r], Ty::I32, "r{r} pinned as int32");
                out.push(Piece::new(&format!("enter_u{k}"), r as u8));
            }
            Home::Fpr(k) => {
                let kind = match actual.regs[r] {
                    Ty::I32 => "i",
                    Ty::F64 => "f",
                    t => panic!("register r{r} pinned as double but enters as {t:?}"),
                };
                out.push(Piece::new(&format!("enter_f{k}_{kind}"), r as u8));
            }
        }
    }
    match (actual.acc, to.acc) {
        (Ty::F64, Ty::F64) => out.push(Piece::new("unbox_facc", 0)),
        (Ty::I32, Ty::F64) => out.push(Piece::new("conv_acc_f", 0)),
        _ => {}
    }
    let mut regs_only = actual_live.clone();
    regs_only.acc = to.acc;
    out.extend(edge_conversions(&regs_only, to, homes));
    out
}

/// Write every cached register back to the register file, boxed.
fn spills(homes: &[Home], boxed: &[bool]) -> Vec<Piece> {
    homes.iter().enumerate().filter_map(|(r, &h)| spill_reg_piece(h, r as u8, boxed)).collect()
}

/// `spill_piece`, but for a register whose int32 slot may hold a value
/// compiled code doesn't read, boxed (`boxed`, see `star_u<k>_v`):
/// `spill_u<k>_v`.
fn spill_reg_piece(home: Home, r: u8, boxed: &[bool]) -> Option<Piece> {
    static SPILLS: std::sync::OnceLock<Vec<Instance>> = std::sync::OnceLock::new();
    match home {
        Home::Int(k) if boxed.get(r as usize).copied().unwrap_or(false) => {
            let table =
                SPILLS.get_or_init(|| (0..GPR_SLOTS).map(|k| Instance::get(&format!("spill_u{k}_v"))).collect());
            Some(Piece::of(table[k as usize], r))
        }
        _ => spill_piece(home, r),
    }
}

/// The stencil that writes a slot back to memory (`spill_g3`), if `home`
/// is one.
fn spill_name(home: Home) -> Option<String> {
    match home {
        Home::Mem => None,
        Home::Gpr(k) => Some(format!("spill_g{k}")),
        Home::Int(k) => Some(format!("spill_u{k}")),
        Home::Fpr(k) => Some(format!("spill_f{k}")),
    }
}

/// The piece that writes register `r`'s slot back to memory (`spill_g3`),
/// if it has one. (The stencils are looked up once: exits write back
/// every slot, many times a compilation.)
/// A [`stencil_for`] piece's exit before it's known: the instruction's.
const KEY_EXIT: u32 = u32::MAX - 1;

/// The pieces putting a keyed store's key, register `k`, into r11 / x15
/// (`key_*`, which exits if it isn't an int32), where the store reads it.
/// A double in an FP slot goes through memory (and exits there).
fn key_pieces(homes: &[Home], k: u8) -> Vec<Piece> {
    let mut v = Vec::new();
    let key = match homes[k as usize] {
        Home::Mem => Piece::new("key_m", k),
        Home::Gpr(j) => Piece::new(&format!("key_g{j}"), k),
        Home::Int(j) => Piece::new(&format!("key_u{j}"), k),
        h @ Home::Fpr(_) => {
            v.extend(spill_piece(h, k));
            Piece::new("key_m", k)
        }
    };
    v.push(Piece { exit: KEY_EXIT, ..key });
    v
}

fn spill_piece(home: Home, r: u8) -> Option<Piece> {
    static SPILLS: std::sync::OnceLock<Vec<Option<Instance>>> = std::sync::OnceLock::new();
    let table = SPILLS.get_or_init(|| {
        let at = |kind: &str, k: usize| Instance::find(&format!("spill_{kind}{k}"));
        let some = |n: usize, kind: &'static str| (0..16).map(move |k| if k < n { at(kind, k) } else { None });
        some(GPR_SLOTS, "g").chain(some(GPR_SLOTS, "u")).chain(some(FP_SLOTS, "f")).collect()
    });
    let at = match home {
        Home::Mem => return None,
        Home::Gpr(k) => k as usize,
        Home::Int(k) => 16 + k as usize,
        Home::Fpr(k) => 32 + k as usize,
    };
    let stencil = table[at].unwrap_or_else(|| panic!("no spill stencil for {home:?}"));
    Some(Piece::of(stencil, r))
}

/// The piece that boxes an accumulator of type `acc`, if it isn't boxed:
/// `box_facc` for a double in `facc`, `box_iacc` for an int32 (whose high
/// bits may be 0 instead of the tag).
fn box_acc_piece(acc: Ty) -> Option<Piece> {
    match acc {
        Ty::F64 => Some(Piece::new("box_facc", 0)),
        Ty::I32 => Some(Piece::new("box_iacc", 0)),
        _ => None,
    }
}

/// The strings concatenated (stencil names: cheaper than `format!`).
macro_rules! cat {
    ($($s:expr),+ $(,)?) => {{
        let mut s = String::with_capacity(32);
        $(s.push_str($s);)+
        s
    }};
}

/// The stencil name for instruction `insn`, and pieces to run before it.
/// With `vm`, the code runs in a VM frame, which is dead once it returns,
/// but for `this`: a constructor's result may be it (`construct_result`).
/// `return_spills`: how many registers, from `r0`, `return` writes back.
fn stencil_for(
    insn: &Insn,
    sel: &Sel,
    st: &TypeState,
    homes: &[Home],
    boxed: &[bool],
    return_spills: usize,
) -> (Vec<Piece>, String) {
    let mut pre = Vec::new();
    let home = homes.get(insn.reg as usize).copied().unwrap_or(Home::Mem);
    let loc = home.loc();
    // Generic stencils (and `return`) take a boxed acc.
    let box_acc = |pre: &mut Vec<Piece>| pre.extend(box_acc_piece(st.acc));
    let name = match (sel.base, home) {
        ("ldar", Home::Fpr(k)) => format!("ldar_f{k}"),
        ("ldar", _) if sel.case == "f" => cat!("ldar_", loc, "_f"),
        ("ldar", _) => cat!("ldar_", loc),
        ("star", Home::Fpr(k)) if sel.case == "f" => format!("star_f{k}"),
        ("star", Home::Fpr(k)) => {
            // (Never a boxed value, which it would read as an int32: no
            // register a `Star` writes one into, live after it, gets an FP
            // slot; see `non_number_star`.)
            debug_assert!(matches!(st.acc, Ty::I32 | Ty::Bot), "a Star of {:?} into an FP slot", st.acc);
            format!("star_i_f{k}")
        }
        // Into an int32 slot, a value compiled code never reads (it would
        // be int32 there) but the interpreter may, after an exit: kept
        // boxed, which `spill_u` writes back as it is. (A double too.)
        ("star", Home::Int(k)) if sel.case != "i" => {
            box_acc(&mut pre);
            format!("star_u{k}_v")
        }
        ("star", _) if sel.case == "f" => cat!("star_", loc, "_f"),
        ("star", Home::Mem | Home::Gpr(_)) if sel.case == "i" => cat!("star_", loc, "_i"),
        ("star", _) => cat!("star_", loc),
        ("check_callee", _) => cat!("check_callee_", loc),
        ("check_callee_code", _) => cat!("check_callee_code_", loc),
        ("callee_code_jne", _) => cat!("callee_code_jne_", loc),
        ("callee_is_code_jne", _) => cat!("callee_is_code_jne_", loc),
        ("callee_jne", _) => cat!("callee_jne_", loc),
        (
            "guard_cell" | "guard_object" | "shape_jne" | "shape_guard" | "family_jne" | "family_guard" | "check_shape",
            _,
        ) => {
            cat!(sel.base, "_", loc)
        }
        ("check_tail_callee", _) => cat!("check_tail_callee_", loc),
        // The callee reads its arguments from memory.
        // The receiver in its slot; a boxed argument unless `_i`.
        ("from_char_code", _) => {
            if sel.case.is_empty() {
                box_acc(&mut pre);
                "from_char_code".to_string()
            } else {
                "from_char_code_i".to_string()
            }
        }
        ("array_push" | "array_pop" | "char_code_at", _) => {
            if sel.base == "char_code_at" && sel.case.is_empty() {
                box_acc(&mut pre);
            }
            let r = slot_reg(insn, sel, homes);
            let home = homes.get(r as usize).copied().unwrap_or(Home::Mem);
            // (A receiver in an int32 or FP slot, no array then, comes from
            // memory, boxed: these stencils exist for general registers and
            // memory only, and take it to the runtime. A function lowered
            // again after a prototype changed got one: `no stencil
            // array_push_u0`.)
            let at = if matches!(home, Home::Int(_) | Home::Fpr(_)) {
                pre.extend(spill_piece(home, r));
                Home::Mem.loc()
            } else {
                home.loc()
            };
            if sel.base == "array_push" && !sel.case.starts_with('i') {
                box_acc(&mut pre);
            }
            if sel.case.is_empty() { cat!(sel.base, "_", at) } else { cat!(sel.base, "_", sel.case, "_", at) }
        }
        // The base, boxed, from memory.
        ("math_pow", _) => {
            let x = insn.reg2 + 1;
            pre.extend(spill_piece(homes.get(x as usize).copied().unwrap_or(Home::Mem), x));
            if sel.case.is_empty() {
                box_acc(&mut pre);
                "math_pow_m".into()
            } else {
                cat!("math_pow_", sel.case, "_m")
            }
        }
        // The first (or the receiver), from memory; the second boxed.
        ("call_leaf2" | "call_leaf_this" | "call_alloc_this" | "math_imul", _) => {
            let x = slot_reg(insn, sel, homes);
            pre.extend(spill_piece(homes.get(x as usize).copied().unwrap_or(Home::Mem), x));
            box_acc(&mut pre);
            cat!(sel.base, "_m")
        }
        // The first, from memory; the second boxed.
        ("math_max" | "math_min", _) => {
            let x = insn.reg2 + 1;
            pre.extend(spill_piece(homes.get(x as usize).copied().unwrap_or(Home::Mem), x));
            if sel.case == "ff" {
                return (pre, cat!(sel.base, "_ff_m"));
            }
            box_acc(&mut pre);
            cat!(sel.base, "_m")
        }
        ("rt_intrinsic" | "iter_next" | "iter_open" | "iter_close", _) => {
            for r in insn.call_reads() {
                pre.extend(spill_piece(homes[r], r as u8));
            }
            sel.base.into()
        }
        ("call" | "call_direct" | "construct_direct" | "super_direct", _) => {
            for r in insn.call_reads() {
                pre.extend(spill_piece(homes[r], r as u8));
            }
            if sel.case == "nc" { cat!(sel.base, "_nc") } else { sel.base.into() }
        }
        ("get_own" | "get_oop" | "get_proto" | "get_length", _) if sel.case == "nc" => {
            cat!(sel.base, "_nc_", loc)
        }
        ("get_length", _) if sel.case == "td" => cat!(sel.base, "_td_", loc),
        ("get_length", _) if sel.case == "d" => cat!(sel.base, "_d_", loc),
        ("get_length", _) if sel.case == "rt" => cat!(sel.base, "_rt_", loc),
        ("get_length", _) if sel.case == "na" => cat!(sel.base, "_na_", loc),
        ("get_own" | "get_oop" | "get_proto" | "get_length", _) => cat!(sel.base, "_", loc),
        // Stores take a boxed `acc`; a number's (`_n`) needs no barrier,
        // also one its check proved a number.
        ("set_own" | "set_oop" | "set_tr" | "set_tro", _) => {
            // An int32 into a `Num` field in the object: `acc` stays as it
            // is, the `_d` store boxes it as a double. (Out of line, a
            // `Num` field may hold int32s: no `_d`.)
            let d = sel.dbl && !matches!(sel.base, "set_oop" | "set_tro");
            if !d {
                box_acc(&mut pre);
            }
            let num_checked = matches!(sel.check, Some(("check_acc_num" | "check_acc_dbl" | "check_acc_int", ..)));
            let n = if d {
                "_d"
            } else if matches!(st.acc, Ty::I32 | Ty::F64) || num_checked {
                "_n"
            } else {
                ""
            };
            if sel.case == "nc" { cat!(sel.base, n, "_nc_", loc) } else { cat!(sel.base, n, "_", loc) }
        }
        ("sta_global" | "sta_global_oop", _) => {
            box_acc(&mut pre);
            sel.base.into()
        }
        ("set_keyed", _) => {
            if !sel.case.ends_with('i') {
                box_acc(&mut pre);
            }
            let k = insn.reg2;
            if sel.case.is_empty() {
                pre.extend(spill_piece(homes[k as usize], k));
            } else {
                pre.extend(key_pieces(homes, k));
            }
            if sel.case.is_empty() { cat!("set_keyed_", loc) } else { cat!("set_keyed_", sel.case, "_", loc) }
        }
        ("str_get", _) if sel.case.is_empty() => {
            box_acc(&mut pre);
            cat!("str_get_", loc)
        }
        ("str_get", _) => cat!("str_get_i_", loc),
        ("get_keyed_rt", _) => {
            box_acc(&mut pre);
            cat!("get_keyed_rt_", loc)
        }
        // A number's receiver in an int32 or FP slot: boxed into its
        // memory, which the interpreter would read as well.
        // (`_j`: jumping where it would leave, see `Lowering::via_call`.)
        ("get_named_rt", Home::Int(_) | Home::Fpr(_)) => {
            pre.extend(spill_piece(home, insn.reg));
            if insn.next_case { "get_named_rt_j_m".into() } else { "get_named_rt_m".into() }
        }
        ("get_named_rt", _) if insn.next_case => cat!("get_named_rt_j_", loc),
        ("get_named_rt", _) => cat!("get_named_rt_", loc),
        ("set_named_rt", _) => {
            if sel.case.is_empty() {
                box_acc(&mut pre);
                cat!("set_named_rt_", loc)
            } else {
                cat!("set_named_rt_", sel.case, "_", loc)
            }
        }
        ("tget", _) => cat!("tget_", sel.case, "_", loc),
        // The key into r11 / x15 (`key_*`), where `tset` reads it.
        ("tset", _) => {
            pre.extend(key_pieces(homes, insn.reg2));
            cat!("tset_", sel.case, "_", loc)
        }
        // The key in r11 / x15 for `_i`, and in memory for its helper.
        ("set_keyed_ap", _) if sel.case == "i" => {
            let k = insn.reg2;
            pre.extend(spill_piece(homes[k as usize], k));
            pre.extend(key_pieces(homes, k));
            cat!("set_keyed_ap_i_", loc)
        }
        ("set_keyed_ap", _) => {
            box_acc(&mut pre);
            let k = insn.reg2;
            pre.extend(spill_piece(homes[k as usize], k));
            cat!("set_keyed_ap_", loc)
        }
        ("set_keyed_rt", _) => {
            if sel.case.is_empty() {
                box_acc(&mut pre);
            }
            let k = insn.reg2;
            pre.extend(spill_piece(homes[k as usize], k));
            if sel.case.is_empty() { cat!("set_keyed_rt_", loc) } else { cat!("set_keyed_rt_", sel.case, "_", loc) }
        }
        ("get_keyed", _) if sel.case.starts_with('i') => cat!("get_keyed_", sel.case, "_", loc),
        ("get_keyed", _) => {
            box_acc(&mut pre);
            if sel.case.is_empty() { cat!("get_keyed_", loc) } else { cat!("get_keyed_", sel.case, "_", loc) }
        }
        // `mod`'s stencils only exist on memory, typed ones too (a
        // division costs more than the slot's write-back).
        ("mod", _) => {
            if sel.case.is_empty() {
                box_acc(&mut pre);
            }
            pre.extend(spill_piece(home, insn.reg));
            if sel.case.is_empty() { "mod_m".into() } else { cat!("mod_", sel.case, "_m") }
        }
        // Group 2's generic stencils only exist on memory: a slot is
        // written back first (they are the slow, untyped paths).
        (
            "sub" | "mul" | "div" | "jrel" | "test_rel" | "test_seq" | "test_instanceof" | "test_in" | "for_in_has"
            | "delete" | "delete_global" | "bit_and" | "bit_or" | "bit_xor" | "shl" | "sar" | "shr",
            _,
        ) if sel.case.is_empty() => {
            box_acc(&mut pre);
            pre.extend(spill_piece(home, insn.reg));
            cat!(sel.base, "_m")
        }
        ("add" | "jlt" | "test_lt" | "test_eq", _) if sel.case.is_empty() => {
            box_acc(&mut pre);
            cat!(sel.base, "_", loc)
        }
        (
            "add" | "sub" | "mul" | "div" | "jlt" | "test_lt" | "test_eq" | "tlt_jt" | "tlt_jf" | "jge" | "test_gt"
            | "test_le" | "test_ge" | "bit_and" | "bit_or" | "bit_xor" | "shl" | "sar" | "shr",
            _,
        ) => cat!(sel.base, "_", sel.case, "_", loc),
        ("test_id", _) => cat!("test_id_", loc),
        // Up to 8 slots, the count is part of the stencil.
        ("create_object", _) if sel.ops.unwrap().0 <= 8 => {
            format!("create_object_{}", sel.ops.unwrap().0)
        }
        // The count is part of the stencil: `sar_smi_i_3`.
        ("shl_smi" | "sar_smi" | "shr_smi", _) if sel.case == "i" => {
            format!("{}_i_{}", sel.base, insn.imm & 31)
        }
        ("return", _) => {
            box_acc(&mut pre);
            pre.extend(spills(&homes[..return_spills.min(homes.len())], boxed));
            "return".into()
        }
        // Generic stencils that read `acc` take it boxed.
        (base, _) if sel.case.is_empty() => {
            if !matches!(
                base,
                "nop"
                    | "jump"
                    | "lda_smi"
                    | "lda_true"
                    | "lda_false"
                    | "lda_undefined"
                    | "lda_null"
                    | "lda_hole"
                    | "lda_global"
                    | "lda_global_oop"
                    | "create_array"
                    | "create_array_n"
                    | "create_object"
                    | "create_regexp"
                    | "create_closure"
                    | "create_closure_local"
                    | "create_arguments"
                    | "arguments_of"
                    | "lda_constant"
                    | "lda_upvalue"
                    | "lda_upvalue_c"
                    | "lda_callee"
                    | "lda_callee_fr"
                    | "lda_new_target"
                    | "bail"
            ) {
                box_acc(&mut pre);
            }
            base.into()
        }
        // The shift of the divisor's magic number is part of the stencil.
        ("mod_smi", _) if matches!(sel.case, "u" | "i") => {
            format!("mod_smi_{}_s{}", sel.case, mod_magic(insn.imm).0)
        }
        (base, _) => cat!(base, "_", sel.case),
    };
    (pre, name)
}

// ---- Fused stencils ----

/// Whether the accumulator is live after each instruction (backward
/// dataflow over reachable instructions). An instruction reads `acc` unless
/// it is a load (`ldar`, `lda_smi`, `lda_true`, …), which overwrites it, or
/// `nop` / `jump` / `mov`, which pass it through.
fn acc_live_out(insns: &[Insn], ins: &[Option<TypeState>]) -> Vec<bool> {
    let reach: Vec<bool> = ins.iter().map(Option::is_some).collect();
    acc_liveness(insns, &reach).1
}

/// Accumulator liveness into and out of each reachable instruction.
fn acc_liveness(insns: &[Insn], reach: &[bool]) -> (Vec<bool>, Vec<bool>) {
    let n = insns.len();
    let kills = |op: Op| {
        matches!(
            op,
            Op::Ldar
                | Op::LdaCallee
                | Op::LdaNewTarget
                | Op::LdaSmi
                | Op::LdaTrue
                | Op::LdaFalse
                | Op::LdaUndefined
                | Op::LdaNull
                | Op::LdaHole
                | Op::GetNamed
                | Op::LdaGlobal
                | Op::LdaUpvalue
                | Op::Call
                | Op::CallUndefined
                | Op::Construct
                | Op::CreateArray
                | Op::CreateObject
                | Op::CreateRegExp
                | Op::CreateClosure
                | Op::CreateArguments
                | Op::LdaConstant
        )
    };
    let reads = |op: Op| !kills(op) && !matches!(op, Op::Nop | Op::Jump | Op::Mov);
    // A bail hands `acc` to the interpreter; an inlined `push` takes its
    // argument in it.
    // A code-less `Star` (`Insn::check_only`) reads nothing, a code-less
    // `Ldar` writes nothing.
    let (reads, kills) = (
        |insn: &Insn| insn.bail || (reads(insn.op) && !insn.check_only) || insn.takes_acc(),
        |insn: &Insn| !insn.bail && kills(insn.op) && !(insn.check_only && insn.op == Op::Ldar) && !insn.store_check,
    );
    let mut live_in = vec![false; n];
    let mut live_out = vec![false; n];
    let mut changed = true;
    while changed {
        changed = false;
        for i in (0..n).rev() {
            if !reach[i] {
                continue;
            }
            let insn = &insns[i];
            let succs = [insn.falls_through().then_some(i + 1), insn.jumps().then_some(insn.target)];
            let out = succs.into_iter().flatten().any(|s| live_in[s]);
            let inn = reads(insn) || (!kills(insn) && out);
            if out != live_out[i] || inn != live_in[i] {
                (live_out[i], live_in[i]) = (out, inn);
                changed = true;
            }
        }
    }
    (live_in, live_out)
}

/// One stencil of a fused group.
struct FusedStep {
    /// The slot holding `acc` at an exit from this step, if it isn't the
    /// group's `ldar` slot; empty if it's `acc` itself, which the step
    /// leaves as it was.
    exit_ldar: Option<String>,
    name: String,
    imm: i32,
    /// The register operand, for a stencil on a register in memory.
    reg: u8,
    /// The bytecode instruction an exit from this step happens before.
    insn: usize,
    /// For in-place ops on unboxed slots, which write the wrapped result
    /// before checking overflow: the stencil (and immediate) that undoes it
    /// in the exit stub.
    undo: Option<(String, i32)>,
}

/// A matched fused group: one or more stencils replacing `len` bytecode
/// instructions.
struct Fused {
    len: usize,
    steps: Vec<FusedStep>,
    /// `ldar` stencil for the slot holding the group's result, to
    /// rematerialize `acc` after the group or in an exit stub (where that
    /// slot holds the interpreter's `acc` at the exiting instruction).
    ldar: String,
    acc_live_after: bool,
}

impl Fused {
    fn single(
        len: usize,
        name: String,
        imm: i32,
        ldar: String,
        acc_live_after: bool,
        undo: Option<(String, i32)>,
        insn: usize,
    ) -> Fused {
        Fused { len, steps: vec![FusedStep { name, imm, reg: 0, insn, undo, exit_ldar: None }], ldar, acc_live_after }
    }
}

/// Matches fused-stencil patterns (see the fused section of
/// `stencils/stencils.rs`). A group needs its operands in slots with the
/// right types, no jump target (or the entry) inside it, and, for the loop
/// tail, a dead accumulator on both branches.
struct Fusion<'a> {
    insns: &'a [Insn],
    /// See [`truncated`]: sums that wrap, products without the -0 test.
    trunc: &'a [bool],
    ins: &'a [Option<TypeState>],
    homes: &'a [Home],
    /// `None` when not specializing: no fusion.
    widened: Option<&'a HashSet<usize>>,
    live_out: &'a [bool],
    is_target: &'a [bool],
}

impl Fusion<'_> {
    /// A fused group at instruction `i`, if any: not one whose
    /// instructions name two registers sharing a slot (see
    /// `assign_homes`), which its patterns tell apart by register.
    fn at(&self, i: usize) -> Option<Fused> {
        if let Some(f) = self.slot_from_acc(i) {
            return Some(f);
        }
        // Not over a code-less `Ldar` (see `Lowering::drop_setup`).
        let n = self.insns.len();
        if (i..(i + 4).min(n)).any(|j| self.insns[j].check_only && self.insns[j].op == Op::Ldar) {
            return None;
        }
        if let Some(f) = self.add_chain(i, self.widened?) {
            return Some(f);
        }
        let f = self.at_any(i)?;
        let mut seen: Vec<((bool, u8), u8)> = Vec::new();
        for insn in &self.insns[i..i + f.len] {
            if !insn.reads_reg() {
                continue;
            }
            let r = insn.reg;
            let slot = match self.homes[r as usize] {
                Home::Mem => continue,
                Home::Gpr(k) | Home::Int(k) => (false, k),
                Home::Fpr(k) => (true, k),
            };
            if seen.iter().any(|&(s, q)| s == slot && q != r) {
                return None;
            }
            seen.push((slot, r));
        }
        Some(f)
    }

    fn at_any(&self, i: usize) -> Option<Fused> {
        let widened = self.widened?;
        if let Some(f) = self.compare_jump(i) {
            return Some(f);
        }
        if let Some(f) = self.int_slot_ops(i) {
            return Some(f);
        }
        if let Some(f) = self.slot_tests_and_subs(i, widened) {
            return Some(f);
        }
        let insns = self.insns;
        let group = |len: usize| {
            i + len <= insns.len() && (i + 1..i + len).all(|j| !self.is_target[j] && self.ins[j].is_some())
        };
        if !group(3) || insns[i].op != Op::Ldar || insns[i + 2].op != Op::Star || insns[i + 2].reg != insns[i].reg {
            return None;
        }
        let r = insns[i].reg as usize;
        let st = self.ins[i].as_ref()?;
        let mid = &insns[i + 1];
        let int_ok = st.regs[r] == Ty::I32 && !widened.contains(&(i + 1));
        let dbl = st.regs[r] == Ty::F64;
        let home = self.homes[r];
        if home == Home::Mem {
            return None;
        }
        let ldar = format!("ldar_{}", home.loc());
        let fused = |len: usize, name: String, imm: i32| {
            let acc_live_after = self.live_out[i + len - 1];
            Some(Fused::single(len, name, imm, ldar.clone(), acc_live_after, None, i + 1))
        };
        let undone = |f: Option<Fused>, undo: String, imm: i32| {
            f.map(|mut f| {
                f.steps[0].undo = Some((undo, imm));
                f
            })
        };

        // Loop tail: ldar r; inc; star r; jlt_smi k | jlt r2.
        if mid.op == Op::Inc && int_ok && group(4) && !self.live_out[i + 3] {
            let tail = &insns[i + 3];
            let bound = match tail.op {
                Op::JumpIfLess => {
                    let r2 = tail.reg as usize;
                    (self.ins[i + 3].as_ref()?.regs[r2] == Ty::I32).then_some(self.homes[r2])
                }
                _ => None,
            };
            match (home, tail.op, bound) {
                (Home::Gpr(a), Op::JumpIfLessSmi, _) => {
                    return fused(4, format!("incjlt_g{a}"), tail.imm);
                }
                (Home::Gpr(a), Op::JumpIfLess, Some(Home::Gpr(b))) => {
                    return fused(4, format!("incjlt_g{a}_g{b}"), 0);
                }
                (Home::Int(a), Op::JumpIfLessSmi, _) => {
                    let f = fused(4, format!("incjlt_u{a}"), tail.imm);
                    return undone(f, format!("undo_addi_u{a}"), 1);
                }
                (Home::Int(a), Op::JumpIfLess, Some(Home::Int(b))) => {
                    let f = fused(4, format!("incjlt_u{a}_u{b}"), 0);
                    return undone(f, format!("undo_addi_u{a}"), 1);
                }
                _ => {}
            }
        }

        match (mid.op, home) {
            // ldar r; add_smi k | inc; star r
            (Op::AddSmi | Op::Inc, Home::Gpr(a)) if int_ok => fused(3, format!("addi_g{a}"), mid.imm),
            (Op::AddSmi | Op::Inc, Home::Int(a)) if int_ok => {
                undone(fused(3, format!("addi_u{a}"), mid.imm), format!("undo_addi_u{a}"), mid.imm)
            }
            // (Not a double's `x - 0`, which is `x`, not `x + 0`: see
            // `select`.)
            (Op::AddSmi | Op::Inc, Home::Fpr(a)) if dbl && !(mid.sub && mid.imm == 0) => {
                fused(3, format!("addi_f{a}"), mid.imm)
            }
            _ => None,
        }
    }
}

impl Fusion<'_> {
    /// Whether instructions `i + 1 .. i + len` exist, are reachable and
    /// aren't jump targets, so `i .. i + len` can be one group.
    fn group(&self, i: usize, len: usize) -> bool {
        i + len <= self.insns.len() && (i + 1..i + len).all(|j| !self.is_target[j] && self.ins[j].is_some())
    }

    /// `LdaSmi k; TestEqual t; JumpIf…` right after a `Star t` emitted on
    /// its own, on int32s (an inlined `this.direction ==
    /// Direction.FORWARD`): `acc` still holds `t`, so `acc == k`
    /// (`teq_smi_jf_i`: `cmp`, branch). Doesn't exit.
    fn star_smi_compare(&self, j: usize, i: usize) -> Option<Fused> {
        let insns = self.insns;
        self.widened?;
        let st = self.ins[i].as_ref()?;
        let t = &insns[j];
        if insns[i].op != Op::LdaSmi
            || t.op != Op::Star
            || !self.group(i, 3)
            || !matches!(insns[i + 1].op, Op::TestEqual | Op::TestStrictEqual)
            || insns[i + 1].reg != t.reg
            || self.ins[j].as_ref()?.acc != Ty::I32
            || st.regs[t.reg as usize] != Ty::I32
            || self.live_out[i + 2]
        {
            return None;
        }
        let pol = match insns[i + 2].op {
            Op::JumpIfTrue | Op::JumpIfToBooleanTrue => "jt",
            Op::JumpIfFalse | Op::JumpIfToBooleanFalse => "jf",
            _ => return None,
        };
        Some(Fused {
            len: 3,
            steps: vec![FusedStep {
                name: format!("teq_smi_{pol}_i"),
                imm: insns[i].imm,
                reg: 0,
                insn: i,
                undo: None,
                exit_ldar: None,
            }],
            ldar: String::new(),
            acc_live_after: false,
        })
    }

    /// A comparison and the `JumpIfTrue` / `JumpIfFalse` consuming its
    /// boolean, as one compare-and-branch stencil (`tlt_jf_ii_u0`, …),
    /// when the boolean is dead after the jump. Also `BitAndSmi k;
    /// TestEqualSmi 0; JumpIf…` on an int32, as `test` + branch
    /// (`tstz_jt_i`). None of these exits.
    fn compare_jump(&self, i: usize) -> Option<Fused> {
        let insns = self.insns;
        let st = self.ins[i].as_ref()?;
        // A comparison's result is a boolean, so a ToBoolean jump on it
        // is the plain one (an inlined function returning `a < b` feeds
        // `JumpIfToBooleanFalse`).
        let polarity = |op: Op| match op {
            Op::JumpIfTrue | Op::JumpIfToBooleanTrue => Some("jt"),
            Op::JumpIfFalse | Op::JumpIfToBooleanFalse => Some("jf"),
            _ => None,
        };
        let step = |name: String, imm: i32, reg: u8| FusedStep { name, imm, reg, insn: i, undo: None, exit_ldar: None };
        let fused =
            |len: usize, steps: Vec<FusedStep>| Fused { len, steps, ldar: String::new(), acc_live_after: false };
        if insns[i].op == Op::BitAndSmi
            && st.acc == Ty::I32
            && self.group(i, 3)
            && insns[i + 1].op == Op::TestEqualSmi
            && insns[i + 1].imm == 0
            && let Some(pol) = polarity(insns[i + 2].op)
            && !self.live_out[i + 2]
        {
            return Some(fused(3, vec![step(format!("tstz_{pol}_i"), insns[i].imm, 0)]));
        }
        if !self.group(i, 2) || self.live_out[i + 1] {
            return None;
        }
        let pol = polarity(insns[i + 1].op)?;
        let mut steps = Vec::new();
        let name = match insns[i].op {
            Op::TestEqual | Op::TestStrictEqual
                if identity_test(insns[i].op, st.acc, st.regs[insns[i].reg as usize]) =>
            {
                let loc = self.homes[insns[i].reg as usize].loc();
                format!("tid_{pol}_{loc}")
            }
            Op::TestLessThan | Op::TestEqual => {
                let base = if insns[i].op == Op::TestLessThan { "tlt" } else { "teq" };
                let r = insns[i].reg;
                let loc = self.homes[r as usize].loc();
                match pair_case(st.acc, st.regs[r as usize]) {
                    // (Left to `select`, which leaves it to the interpreter.)
                    "" if insns[i].op == Op::TestEqual && crate::js::html_dda() => return None,
                    "" => {
                        if let Some(b) = box_acc_piece(st.acc) {
                            steps.push(step(b.stencil.stencil().name.to_string(), 0, 0));
                        }
                        format!("{base}_{pol}_{loc}")
                    }
                    case => format!("{base}_{pol}_{case}_{loc}"),
                }
            }
            Op::TestEqualSmi => match num_case(st.acc) {
                "" => format!("teq_smi_{pol}"),
                case => format!("teq_smi_{pol}_{case}"),
            },
            // On int32s, as a `<` stencil with the operands either way
            // round (`jlt`: `acc < r`, `tlt`: `r < acc`) or its negation
            // (`jge`); otherwise the generic `jrel` / `jnrel`.
            Op::TestGreaterThan | Op::TestLessThanOrEqual | Op::TestGreaterThanOrEqual => {
                let r = insns[i].reg;
                let loc = self.homes[r as usize].loc();
                if pair_case(st.acc, st.regs[r as usize]) == "ii" {
                    let base = match (insns[i].op, pol) {
                        (Op::TestGreaterThan, "jt") | (Op::TestLessThanOrEqual, "jf") => "jlt",
                        (Op::TestGreaterThan, _) | (Op::TestLessThanOrEqual, _) => "jge",
                        (_, "jt") => "tlt_jf",
                        _ => "tlt_jt",
                    };
                    format!("{base}_ii_{loc}")
                } else if let case @ ("if" | "fi" | "ff") = pair_case(st.acc, st.regs[r as usize]) {
                    // Numbers, one a double: `r > acc` (`tgt`), … compared
                    // as doubles, a NaN false (so `jf` jumps).
                    let base = match insns[i].op {
                        Op::TestGreaterThan => "tgt",
                        Op::TestLessThanOrEqual => "tle",
                        _ => "tge",
                    };
                    format!("{base}_{pol}_{case}_{loc}")
                } else {
                    if let Some(b) = box_acc_piece(st.acc) {
                        steps.push(step(b.stencil.stencil().name.to_string(), 0, 0));
                    }
                    if let Some(name) = spill_name(self.homes[r as usize]) {
                        steps.push(step(name, 0, r));
                    }
                    let base = if pol == "jt" { "jrel" } else { "jnrel" };
                    steps.push(step(format!("{base}_m"), rel_code(insns[i].op), r));
                    return Some(fused(2, steps));
                }
            }
            Op::TestStrictEqual => {
                let r = insns[i].reg;
                let loc = self.homes[r as usize].loc();
                if pair_case(st.acc, st.regs[r as usize]) == "ii" {
                    format!("teq_{pol}_ii_{loc}")
                } else {
                    if let Some(b) = box_acc_piece(st.acc) {
                        steps.push(step(b.stencil.stencil().name.to_string(), 0, 0));
                    }
                    if let Some(name) = spill_name(self.homes[r as usize]) {
                        steps.push(step(name, 0, r));
                    }
                    "tseq_".to_string() + pol + "_m"
                }
            }
            // Never true of a number or an object: no test.
            Op::TestUndefined | Op::TestNull | Op::TestNullish => {
                let base = match insns[i].op {
                    Op::TestUndefined => "tund",
                    Op::TestNull => "tnull",
                    _ => "tnsh",
                };
                match (never_nullish(st.acc), pol) {
                    (true, "jt") => return Some(fused(2, steps)),
                    (true, _) => "jump".to_string(),
                    (false, _) => format!("{base}_{pol}"),
                }
            }
            _ => return None,
        };
        steps.push(step(name, insns[i].imm, insns[i].reg));
        Some(fused(2, steps))
    }

    /// Groups starting with `ldar a` where `a` is an unboxed int32 slot,
    /// which work on the slots and skip `acc`:
    ///
    /// - `ldar a; TestLessThan b | TestEqual b; JumpIf…` with `b` an int32
    ///   slot too: `tlt_jf_u<a>_u<b>`, … (`cmp`, branch).
    /// - `ldar a; TestEqualSmi k; JumpIf…`: `teq_smi_jf_u<a>`, ….
    /// - `ldar a; BitAndSmi k; TestEqualSmi 0; JumpIf…`: `tstz_jf_u<a>`, ….
    ///
    /// each when `acc` is dead after the jump; and
    ///
    /// - `ldar a; BitAndSmi k | BitOrSmi k; star b` with `b` an int32 slot:
    ///   `mov_u<b>_u<a>` (unless `a` is `b`), then `andi_u<b>` / `ori_u<b>`
    ///   (nothing for `& -1` and `| 0`), then `ldar_u<b>` if `acc` is live.
    ///
    /// None of these exits.
    fn int_slot_ops(&self, i: usize) -> Option<Fused> {
        let insns = self.insns;
        if insns[i].op != Op::Ldar {
            return None;
        }
        let a = insns[i].reg as usize;
        let Home::Int(sa) = self.homes[a] else {
            return None;
        };
        let polarity = |k: usize| match insns.get(k).map(|n| n.op) {
            Some(Op::JumpIfTrue | Op::JumpIfToBooleanTrue) => Some("jt"),
            Some(Op::JumpIfFalse | Op::JumpIfToBooleanFalse) => Some("jf"),
            _ => None,
        };
        let step = |name: String, imm: i32| FusedStep { name, imm, reg: 0, insn: i, undo: None, exit_ldar: None };
        let fused = |len: usize, steps: Vec<FusedStep>, ldar: String, live: bool| Fused {
            len,
            steps,
            ldar,
            acc_live_after: live,
        };
        let op1 = insns.get(i + 1).map(|n| n.op);
        let int_slot = |k: usize, r: usize| match self.homes[r] {
            Home::Int(sr) if self.ins[k].as_ref().is_some_and(|st| st.regs[r] == Ty::I32) => Some(sr),
            _ => None,
        };
        // A compare and branch, `acc` dead after.
        if self.group(i, 3)
            && let Some(pol) = polarity(i + 2)
            && !self.live_out[i + 2]
        {
            let name = match op1 {
                Some(Op::TestLessThan | Op::TestEqual | Op::TestStrictEqual) => {
                    let b = insns[i + 1].reg as usize;
                    let sb = int_slot(i + 1, b)?;
                    let base = if op1 == Some(Op::TestLessThan) { "tlt" } else { "teq" };
                    Some((format!("{base}_{pol}_u{sa}_u{sb}"), 0))
                }
                // `tlt_*_u<a>_u<b>` tests `b < a`; with `acc` = a and the
                // register operand b: `b > a` is `a < b` (operands
                // swapped), `b <= a` is `!(a < b)`, `b >= a` is `!(b < a)`.
                Some(Op::TestGreaterThan | Op::TestLessThanOrEqual | Op::TestGreaterThanOrEqual) => {
                    let b = insns[i + 1].reg as usize;
                    let sb = int_slot(i + 1, b)?;
                    let negate = op1 != Some(Op::TestGreaterThan);
                    let pol = match (pol, negate) {
                        ("jt", false) | ("jf", true) => "jt",
                        _ => "jf",
                    };
                    let (x, y) = if op1 == Some(Op::TestGreaterThanOrEqual) { (sa, sb) } else { (sb, sa) };
                    Some((format!("tlt_{pol}_u{x}_u{y}"), 0))
                }
                Some(Op::TestEqualSmi) => Some((format!("teq_smi_{pol}_u{sa}"), insns[i + 1].imm)),
                _ => None,
            };
            if let Some((name, imm)) = name {
                return Some(fused(3, vec![step(name, imm)], String::new(), false));
            }
        }
        if self.group(i, 4)
            && op1 == Some(Op::BitAndSmi)
            && insns[i + 2].op == Op::TestEqualSmi
            && insns[i + 2].imm == 0
            && let Some(pol) = polarity(i + 3)
            && !self.live_out[i + 3]
        {
            let name = format!("tstz_{pol}_u{sa}");
            return Some(fused(4, vec![step(name, insns[i + 1].imm)], String::new(), false));
        }
        // A bitwise operation from slot to slot.
        if self.group(i, 3) && matches!(op1, Some(Op::BitAndSmi | Op::BitOrSmi)) && insns[i + 2].op == Op::Star {
            let b = insns[i + 2].reg as usize;
            let Home::Int(sb) = self.homes[b] else {
                return None;
            };
            let k = insns[i + 1].imm;
            let mut steps = Vec::new();
            if sa != sb {
                steps.push(step(format!("mov_u{sb}_u{sa}"), 0));
            }
            match (op1, k) {
                (Some(Op::BitAndSmi), -1) | (Some(Op::BitOrSmi), 0) => {}
                (Some(Op::BitAndSmi), _) => steps.push(step(format!("andi_u{sb}"), k)),
                _ => steps.push(step(format!("ori_u{sb}"), k)),
            }
            return Some(fused(3, steps, format!("ldar_u{sb}"), self.live_out[i + 2]));
        }
        None
    }

    /// Two groups starting with `ldar a`:
    ///
    /// - `ldar a; TestUndefined | TestNull | TestNullish; JumpIf…` with `a` a
    ///   boxed slot and `acc` dead after the jump: the slot is compared
    ///   (`tund_jf_g<a>`, …).
    /// - `ldar y; Sub x; star x` (`x = x - y`) with `x`, `y` int32 slots:
    ///   `subr_ii_u<x>_u<y>`, in place. On overflow the exit stub undoes it
    ///   and loads `acc` from `y`, the interpreter's `acc` before the `Sub`.
    fn slot_tests_and_subs(&self, i: usize, widened: &HashSet<usize>) -> Option<Fused> {
        let insns = self.insns;
        if insns[i].op != Op::Ldar || !self.group(i, 3) {
            return None;
        }
        let a = insns[i].reg as usize;
        let (mid, last) = (&insns[i + 1], &insns[i + 2]);
        let pol = match last.op {
            Op::JumpIfTrue | Op::JumpIfToBooleanTrue => Some("jt"),
            Op::JumpIfFalse | Op::JumpIfToBooleanFalse => Some("jf"),
            _ => None,
        };
        if let (Home::Gpr(sa), Some(pol)) = (self.homes[a], pol)
            && !self.live_out[i + 2]
        {
            let base = match mid.op {
                Op::TestUndefined => "tund",
                Op::TestNull => "tnull",
                Op::TestNullish => "tnsh",
                _ => return None,
            };
            return Some(Fused {
                len: 3,
                steps: vec![FusedStep {
                    name: format!("{base}_{pol}_g{sa}"),
                    imm: 0,
                    reg: 0,
                    insn: i,
                    undo: None,
                    exit_ldar: None,
                }],
                ldar: String::new(),
                acc_live_after: false,
            });
        }
        if mid.op == Op::Sub && last.op == Op::Star && last.reg == mid.reg && mid.reg as usize != a {
            let x = mid.reg as usize;
            let st = self.ins[i + 1].as_ref()?;
            let (Home::Int(sx), Home::Int(sy)) = (self.homes[x], self.homes[a]) else {
                return None;
            };
            if st.acc != Ty::I32 || st.regs[x] != Ty::I32 || widened.contains(&(i + 1)) {
                return None;
            }
            return Some(Fused {
                len: 3,
                steps: vec![FusedStep {
                    name: format!("subr_ii_u{sx}_u{sy}"),
                    imm: 0,
                    reg: 0,
                    insn: i + 1,
                    undo: Some((format!("undo_subr_u{sx}_u{sy}"), 0)),
                    exit_ldar: Some(format!("ldar_u{sy}")),
                }],
                ldar: format!("ldar_u{sx}"),
                acc_live_after: self.live_out[i + 2],
            });
        }
        None
    }

    /// `Add r; Star r` (`r += acc`), `Sub r; Star r` (`r -= acc`) and
    /// `BitAnd | BitOr | BitXor r; Star r` with `r` an int32 slot and `acc`
    /// an int32: in place on the slot (`add_into_u<r>`, …), `acc` left as it
    /// was. On overflow the exit stub undoes the slot and exits with `acc`.
    /// The `Star` may name another register sharing `r`'s slot (`t = a * b;
    /// m = c * d + t`): the slot is read, then written, the same either way.
    fn slot_from_acc(&self, i: usize) -> Option<Fused> {
        let widened = self.widened?;
        let insns = self.insns;
        if !self.group(i, 2)
            || insns[i + 1].op != Op::Star
            || insns[i].bail
            || insns[i + 1].bail
            || insns[i + 1].check_only
        {
            return None;
        }
        let (base, undoes) = match insns[i].op {
            Op::Add => ("add", true),
            Op::Sub => ("sub", true),
            Op::BitAnd => ("and", false),
            Op::BitOr => ("or", false),
            Op::BitXor => ("xor", false),
            _ => return None,
        };
        let r = insns[i].reg as usize;
        let st = self.ins[i].as_ref()?;
        let Home::Int(k) = self.homes[r] else {
            return None;
        };
        if self.homes[insns[i + 1].reg as usize] != Home::Int(k)
            || st.acc != Ty::I32
            || st.regs[r] != Ty::I32
            || undoes && widened.contains(&i)
        {
            return None;
        }
        // A sum read only through ToInt32 wraps: no exit.
        let (name, undo) = if undoes && self.trunc[i] {
            (format!("{base}_wrap_into_u{k}"), None)
        } else {
            (format!("{base}_into_u{k}"), undoes.then(|| (format!("undo_{base}_into_u{k}"), 0)))
        };
        Some(Fused {
            len: 2,
            steps: vec![FusedStep { name, imm: 0, reg: 0, insn: i, undo, exit_ldar: Some(String::new()) }],
            ldar: format!("ldar_u{k}"),
            acc_live_after: self.live_out[i + 1],
        })
    }

    /// `ldar a; add b1; …; add bn; star c` (n ≥ 1) as `c = a` (a slot move,
    /// skipped when `c` is `a` or shares its slot) followed by in-place `c +=
    /// b_k` stencils. With `c` an int32 slot, any of the adds may be a `mul`
    /// (`c = c * b_k`, `mul_into_u<c>_u<b_k>`, or `_m` with `b_k` in memory).
    ///
    /// If add k overflows, its stencil exits with the wrapped sum in `c`; the
    /// exit stub undoes it, so `c` holds `a + b1 + … + b(k-1)`, the
    /// interpreter's `acc` before add k, and rematerializes `acc` from it. A
    /// `mul` writes `c` only with its product, so it needs no undo.
    /// `c` itself is dead there (the pending `star c` overwrites it), which
    /// requires that no `b_k` is `c`: that add would read `c`'s original
    /// value. With `c` in an FP slot the chain is computed in double from the
    /// start, which is exact for int32 operands too; the result must then be
    /// typed double, so a live `acc` stays consistent.
    fn add_chain(&self, i: usize, widened: &HashSet<usize>) -> Option<Fused> {
        let insns = self.insns;
        if insns[i].op != Op::Ldar {
            return None;
        }
        let mut j = i + 1;
        while j < insns.len() && matches!(insns[j].op, Op::Add | Op::Mul) && !self.is_target[j] && self.ins[j].is_some()
        {
            j += 1;
        }
        let n = j - i - 1;
        if n == 0 || j >= insns.len() || insns[j].op != Op::Star || self.is_target[j] || self.ins[j].is_none() {
            return None;
        }
        let (a, c) = (insns[i].reg as usize, insns[j].reg as usize);
        let adds = i + 1..j;
        // Matched by slot (before `Fusion::at`'s check of registers sharing
        // one): `a` may share `c`'s, read before `c` is written, but no
        // `b_k` may.
        if adds.clone().any(|k| self.homes[insns[k].reg as usize] == self.homes[c]) {
            return None;
        }
        let reg_ty = |k: usize, r: usize| self.ins[k].as_ref().map(|st| st.regs[r]);
        let mut steps = Vec::new();
        let step = |name: String, insn: usize, undo: Option<(String, i32)>| FusedStep {
            name,
            imm: 0,
            reg: 0,
            insn,
            undo,
            exit_ldar: None,
        };
        match self.homes[c] {
            Home::Int(cs) => {
                if self.homes[a] != self.homes[c] {
                    let Home::Int(as_) = self.homes[a] else {
                        return None;
                    };
                    steps.push(step(format!("mov_u{cs}_u{as_}"), i + 1, None));
                }
                for k in adds {
                    let b = insns[k].reg as usize;
                    let st = self.ins[k].as_ref()?;
                    if st.acc != Ty::I32 || st.regs[b] != Ty::I32 || widened.contains(&k) {
                        return None;
                    }
                    // (Wrapping, or without the -0 test, where `truncated`
                    // says the result is read only through ToInt32.)
                    let t = if self.trunc[k] { "_trunc" } else { "" };
                    match (insns[k].op, self.homes[b]) {
                        (Op::Add, Home::Int(bs)) if self.trunc[k] => {
                            steps.push(step(format!("addr_wrap_ii_u{cs}_u{bs}"), k, None));
                        }
                        (Op::Add, Home::Int(bs)) => {
                            let undo = (format!("undo_addr_u{cs}_u{bs}"), 0);
                            steps.push(step(format!("addr_ii_u{cs}_u{bs}"), k, Some(undo)));
                        }
                        (Op::Mul, Home::Int(bs)) => {
                            steps.push(step(format!("mul{t}_into_u{cs}_u{bs}"), k, None));
                        }
                        (Op::Mul, Home::Mem) => {
                            steps.push(FusedStep { reg: b as u8, ..step(format!("mul{t}_into_u{cs}_m"), k, None) })
                        }
                        _ => return None,
                    }
                }
            }
            Home::Fpr(cs) => {
                if self.ins[j].as_ref()?.acc != Ty::F64 || adds.clone().any(|k| insns[k].op != Op::Add) {
                    return None;
                }
                if self.homes[a] != self.homes[c] {
                    let name = match (self.homes[a], reg_ty(i, a)?) {
                        (Home::Fpr(as_), Ty::F64) => format!("mov_f{cs}_f{as_}"),
                        (Home::Int(as_), Ty::I32) => format!("mov_f{cs}_u{as_}"),
                        _ => return None,
                    };
                    steps.push(step(name, i + 1, None));
                }
                for k in adds {
                    let b = insns[k].reg as usize;
                    let name = match (self.homes[b], reg_ty(k, b)?) {
                        (Home::Fpr(bs), Ty::F64) => format!("addr_ff_f{cs}_f{bs}"),
                        (Home::Int(bs), Ty::I32) => format!("addr_fi_f{cs}_u{bs}"),
                        (Home::Gpr(bs), Ty::I32) => format!("addr_fi_f{cs}_g{bs}"),
                        _ => return None,
                    };
                    steps.push(step(name, k, None));
                }
            }
            _ => return None,
        }
        Some(Fused {
            len: n + 2,
            steps,
            ldar: format!("ldar_{}", self.homes[c].loc()),
            acc_live_after: self.live_out[j],
        })
    }
}

/// Set in an exit record by a call's exit, which happens after the call, at
/// the next instruction: it says nothing about that instruction.
const AFTER_CALL: i32 = 1 << 23;

/// The instruction an exit after call `i` resumes at: the next one, but
/// past what the call's lowering put at its own offset, the jump of a
/// polymorphic call's case to the code after the call. (Resumed at the
/// call's offset, the interpreter made the call again: TypeScript's AST
/// walker called its `pre` callback twice for a node, its result not of
/// the shape predicted.)
fn after_call(insns: &[Insn], i: usize) -> usize {
    let call = &insns[i];
    let mut j = i + 1;
    while let Some(n) = insns.get(j)
        && n.frame == call.frame
        && n.pc == call.pc
    {
        j = if n.op == Op::Jump { n.target } else { j + 1 };
    }
    j
}

/// Set in an after-call exit record by the check of the call's result
/// against its prediction (see [`Ty::of_result`]): the call shouldn't be
/// predicted anymore.
const BAD_RESULT: i32 = 1 << 22;

/// The same bit without [`AFTER_CALL`]: the exit is a check moved before a
/// loop (see [`hoist_guards`]).
const HOISTED: i32 = BAD_RESULT;

/// Set in an exit record by warm code's loop header when the function's
/// heat ran out: compile it hot and continue there (see [`Tier`]).
const TIER_UP: i32 = 1 << 21;

/// The key of the exit stub every exit ends in, which writes the code's
/// address to the frame (`exit_tail`; see `layout::EXIT_CODE_OFF`).
const EXIT_TAIL: usize = u32::MAX as usize;

/// Rounds of type inference that predict direct calls' results (see
/// [`JitCode::compile`]).
const MAX_RESULT_ROUNDS: u32 = 3;

/// Value of `ctx` while running: no exit taken.
const NO_EXIT: u32 = u32::MAX;

/// Call the generated code at `f` with the machine state: slots start empty
/// (`enter_*` stencils load them).
#[cfg(target_arch = "x86_64")]
unsafe fn call_entry(f: *const u8, acc: Value, regs: *mut Value, ctx: *mut u32) -> Value {
    type Entry = extern "rust-preserve-none" fn(
        Value,
        *mut Value,
        NumberTag,
        *mut u32,
        Value,
        Value,
        Value,
        Value,
        Value,
        Value,
        f64,
        f64,
        f64,
        f64,
        f64,
        f64,
        f64,
        f64,
    ) -> Value;
    let entry: Entry = unsafe { std::mem::transmute(f) };
    let u = Value::UNDEFINED;
    entry(acc, regs, NumberTag::new(), ctx, u, u, u, u, u, u, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0)
}

#[cfg(target_arch = "aarch64")]
unsafe fn call_entry(f: *const u8, acc: Value, regs: *mut Value, ctx: *mut u32) -> Value {
    type Entry = extern "rust-preserve-none" fn(
        Value,
        *mut Value,
        NumberTag,
        *mut u32,
        Value,
        Value,
        Value,
        Value,
        Value,
        Value,
        Value,
        Value,
        Value,
        Value,
        Value,
        Value,
        f64,
        f64,
        f64,
        f64,
        f64,
        f64,
        f64,
        f64,
    ) -> Value;
    let entry: Entry = unsafe { std::mem::transmute(f) };
    let u = Value::UNDEFINED;
    entry(acc, regs, NumberTag::new(), ctx, u, u, u, u, u, u, u, u, u, u, u, u, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0)
}

/// The most bytes of code one compilation may lay out: [`arch::MAX_CODE`],
/// the reach of its unconditional branches (shorter ones go through
/// [`Islands`]). Larger code isn't compiled, nor code where a branch still
/// can't reach its target (`arch::patch`, `arch::link_raw` tell): the
/// function runs in the interpreter (see [`JitFunction::too_large`]).
/// Tests lower it per thread ([`CODE_LIMIT`]).
fn code_limit() -> usize {
    #[cfg(test)]
    if let Some(n) = CODE_LIMIT.get() {
        return n;
    }
    arch::MAX_CODE
}

#[cfg(test)]
thread_local! {
    /// A lower [`code_limit`] for this thread's compilations, for tests.
    static CODE_LIMIT: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    /// A lower [`short_reach`] for this thread's compilations, for tests:
    /// islands in small code.
    static SHORT_REACH: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    /// The veneers this thread's compilations made, for tests.
    static VENEERS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The reach of the shortest branches pieces have to other pieces:
/// [`arch::SHORT_REACH`] (arm64's `b.cond` and `cbz`, ±1 MiB; none on
/// x86-64). Code larger than that gets [`Islands`].
fn short_reach() -> usize {
    #[cfg(test)]
    if let Some(n) = SHORT_REACH.get() {
        return n;
    }
    arch::SHORT_REACH
}

/// Veneer islands, for code larger than its short branches reach
/// ([`short_reach`]): on arm64 the hot code's `b.cond` and `cbz` go to its
/// exits, edge stubs and helpers, in the cold part after all of it, and a
/// compiled pattern's pieces to its failure piece at the end. An island, at
/// a piece's start every eighth of the reach, holds a `b` (±128 MiB) to
/// each far target of the short branches before it, which branch to that
/// veneer instead; it starts with a `b` over itself, for the code falling
/// into it. Positions are laid out without islands, then moved past the
/// islands before them ([`Islands::map`]): code within the reach has none,
/// and its layout is what it was without them.
///
/// Within the reach every short branch fits: a branch with a veneer is
/// about two eighths from it at most (an eighth of code, and an island of
/// at most one veneer per instruction of it); one without, less than a
/// quarter from its target in the layout without islands, has in between
/// at most the islands of that quarter and two eighths more of code, half
/// the reach. (`arch::patch` checks every one anyway.)
#[derive(Default)]
struct Islands {
    /// Each island's place in the layout without islands (a piece's
    /// start), and the bytes of the islands up to it and its own.
    at: Vec<usize>,
    upto: Vec<usize>,
    /// Each island's veneers' targets, in the layout without islands.
    targets: Vec<Vec<usize>>,
    /// A short branch's field, in the layout without islands: its island
    /// and veneer there.
    veneer: HashMap<usize, (u32, u32)>,
}

impl Islands {
    /// Islands for code of `len` bytes (laid out without islands) whose
    /// pieces start at `starts` (in order), with short branches `branches`
    /// (field, target).
    fn plan(len: usize, starts: &[usize], branches: &[(usize, usize)]) -> Islands {
        let reach = short_reach();
        if len <= reach {
            return Islands::default();
        }
        let spacing = reach / 8;
        let mut places = Vec::new();
        let mut last = 0;
        for &s in starts {
            if s >= last + spacing {
                places.push(s);
                last = s;
            }
        }
        let Some(end) = places.len().checked_sub(1) else {
            return Islands::default();
        };
        // Each far branch's veneer, in the first island after it (or the
        // last), once per target there.
        let mut targets: Vec<Vec<usize>> = vec![Vec::new(); places.len()];
        let mut slot: HashMap<(usize, usize), u32> = HashMap::default();
        let mut veneer = HashMap::default();
        for &(f, t) in branches {
            if f.abs_diff(t) < reach / 4 {
                continue;
            }
            let i = places.partition_point(|&p| p <= f).min(end);
            let k = *slot.entry((i, t)).or_insert_with(|| {
                targets[i].push(t);
                targets[i].len() as u32 - 1
            });
            veneer.insert(f, (i as u32, k));
        }
        // The islands with veneers.
        let mut renumber = vec![0u32; places.len()];
        let mut isl = Islands { veneer, ..Islands::default() };
        let mut total = 0;
        for (i, ts) in targets.into_iter().enumerate() {
            if ts.is_empty() {
                continue;
            }
            renumber[i] = isl.at.len() as u32;
            total += Islands::size(ts.len());
            isl.at.push(places[i]);
            isl.upto.push(total);
            isl.targets.push(ts);
        }
        for v in isl.veneer.values_mut() {
            v.0 = renumber[v.0 as usize];
        }
        isl
    }

    /// The bytes of an island of `n` veneers: a jump over it, then theirs,
    /// aligned (so is what follows).
    fn size(n: usize) -> usize {
        (arch::JUMP_LEN * (1 + n)).next_multiple_of(arch::CODE_ALIGN)
    }

    /// Where offset `pre` of the layout without islands is: past the
    /// islands at or before it (one at a piece's start comes before it).
    fn map(&self, pre: usize) -> usize {
        if self.at.is_empty() {
            return pre;
        }
        let i = self.at.partition_point(|&a| a <= pre);
        pre + if i == 0 { 0 } else { self.upto[i - 1] }
    }

    /// The bytes all islands add.
    fn extra(&self) -> usize {
        self.upto.last().copied().unwrap_or(0)
    }

    /// Where island `i` starts.
    fn start(&self, i: usize) -> usize {
        self.at[i] + if i == 0 { 0 } else { self.upto[i - 1] }
    }

    /// The veneer the short branch with its field at `pre` (in the layout
    /// without islands) goes through, if any: where it is.
    fn veneer(&self, pre: usize) -> Option<usize> {
        if self.veneer.is_empty() {
            return None;
        }
        let &(i, k) = self.veneer.get(&pre)?;
        Some(self.start(i as usize) + arch::JUMP_LEN * (1 + k as usize))
    }

    /// The veneers there are.
    #[cfg(test)]
    fn veneers(&self) -> usize {
        self.veneer.len()
    }

    /// Write the islands into `buf`, the code: false if a jump doesn't
    /// reach.
    #[must_use]
    fn write(&self, buf: &mut [u8]) -> bool {
        let mut reach = true;
        for (i, ts) in self.targets.iter().enumerate() {
            let at = self.start(i);
            reach &= arch::write_jump(buf, at, at + Islands::size(ts.len()));
            for (k, &t) in ts.iter().enumerate() {
                reach &= arch::write_jump(buf, at + arch::JUMP_LEN * (1 + k), self.map(t));
            }
        }
        reach
    }
}

/// The `Star` before instruction `i`, if emitted on its own with no code
/// since (instructions with no code don't change the `acc` register): of
/// `JitCode::compile_region`, where each instruction's pieces end
/// (`plain_end`, for instructions emitted plainly), which instructions
/// are jump targets, and the hot pieces so far. A scan back over
/// straight-line code, quadratic in it: out of line, over the slices
/// zipped (no bounds checks), the next instruction's register read once.
/// (Inline in `compile_region`, its loop took 7% more instructions as the
/// function grew around it; this one takes a third fewer: tier-1
/// compiling a constructor of 50,000 statements, 77 billion
/// instructions, now 57.)
#[inline(never)]
fn star_before(
    insns: &[Insn],
    plain_end: &[Option<usize>],
    is_target: &[bool],
    hot: &[Piece],
    i: usize,
) -> Option<usize> {
    let reg = insns.get(i + 1)?.reg;
    let back = plain_end[..i].iter().zip(&is_target[1..=i]).zip(&insns[..i]).enumerate().rev();
    for (j, ((end, &target), insn)) in back {
        let end = (*end)?;
        if target {
            return None;
        }
        if insn.op == Op::Star && insn.reg == reg {
            return hot[end..].iter().all(|p| p.len() == 0).then_some(j);
        }
    }
    None
}

/// A stencil piece to copy (see `JitCode::compile_region`): the stencil,
/// its bytes, where, its piece, continuation, branch target, and the hot
/// piece whose helper it calls.
type Job<'a> = (Instance, usize, usize, &'a Piece, usize, usize, Option<usize>);

/// The short branches of `jobs`' stencils to places in the code, in the
/// layout without islands (`place_of` gives a relocation's): (field,
/// target). (Out of line: only code larger than their reach needs them.)
#[inline(never)]
fn short_branches<'a>(
    jobs: impl Iterator<Item = Job<'a>>,
    place_of: impl Fn(Instance, Sym, &Piece, usize, usize, Option<usize>) -> Option<usize>,
) -> Vec<(usize, usize)> {
    let mut branches = Vec::new();
    for (s, n, at, p, cont, jump, key) in jobs {
        for r in s.stencil().relocs.iter().filter(|r| (r.0 as usize) < n && arch::short_branch(r.1 as u32)) {
            if let Some(t) = place_of(s, r.2, p, cont, jump, key) {
                branches.push((at + r.0 as usize, t.wrapping_add_signed(r.3 as isize)));
            }
        }
    }
    branches
}

/// Machine code for one entry into a bytecode function.
pub struct JitCode {
    mem: ExecMem,
    entry: usize,
    /// Bytes of hot code (excluding cold code, and veneers: see
    /// [`Islands`]).
    main_len: usize,
    /// Where the hot code ends: `main_len`, past the islands among it.
    main_end: usize,
    /// Bytes of out-of-line code off the hot path that isn't an exit:
    /// edge stubs, `__slow` helpers, runtime-call wrappers (what Maglev
    /// calls deferred code) and veneers.
    ool_len: usize,
    /// Bytes of exit stubs (spills, then the exit to the interpreter).
    exit_len: usize,
    /// Bytes of code: hot, cold (stubs, helpers) and runtime-call wrappers.
    len: usize,
    /// The stencils selected, in instruction order (but for instructions
    /// unreachable from the entry, or covered by the fused stencil of an
    /// earlier one), separated by spaces, for inspection and tests (see
    /// [`JitCode::stencils`]). (One string: a `String` per instruction
    /// took TypeScript 12 MB.)
    stencils: Box<str>,
    /// Where each VM register lived.
    pub homes: Vec<Home>,
    /// What its `Return`s give (the join of `acc`'s types there), `Bot` if
    /// it never returns: a fact for every value the code returns itself.
    pub ret: Ty,
    /// Call sites (indices into the snapshot's) bound to this code itself:
    /// [`JitCode::into_rc`] gives them its address.
    self_sites: Vec<usize>,
    /// Copies of the snapshot's direct-call sites another version claimed
    /// with other types: this version's calls there go straight into a
    /// callee version for its own types, not through the runtime. Owned
    /// here: the code points to them.
    #[allow(clippy::vec_box, dead_code)]
    forks: Vec<Box<std::cell::UnsafeCell<CallSite>>>,
    /// For a VM function: the lowering compiled, which exits refer to and
    /// the code's call sites live in. Running code keeps it alive.
    snap: Option<Rc<Snapshot>>,
    /// The cells the code embeds (its relocations'), kept while it lives
    /// (see `gc::KeptCells`).
    #[allow(dead_code)]
    kept: crate::gc::KeptCells,
    /// A repeat, not charged against its function's budget (see
    /// `JitFunction::note_repeat`).
    repeat: std::cell::Cell<bool>,
}

/// How a run of [`JitCode`] ended.
pub enum Outcome {
    Return(Value),
    /// Side exit before the instruction at bytecode offset `pc`, with `acc`;
    /// the register file is up to date.
    Exit {
        pc: usize,
        acc: Value,
    },
}

/// What compiling a VM function's lowered instructions needs besides them
/// (see [`lower`]); for other code, no properties or feedback, and no
/// inlined frames (`inline_base` is the register count).
struct VmCompile<'a> {
    props: &'a Props,
    polys: &'a [Cases],
    feedback: Option<&'a [Feedback]>,
    inline_base: usize,
    /// Where direct calls' frames start (see [`Lowered::direct_base`]):
    /// registers from there stay in memory.
    direct_base: usize,
    /// The lowering's call sites (`Prop::Call` names them by index).
    sites: &'a [Box<std::cell::UnsafeCell<CallSite>>],
    /// The frames' registers (empty: one frame, all registers).
    frames: &'a [FrameRegs],
    /// The function compiled (null for other code): its `ret_hint` follows
    /// the predictions for its own results.
    root: *const crate::vm::Code,
    /// Objects to allocate at exits (see [`Lowered::mats`]).
    mats: Option<&'a HashMap<usize, Vec<Rc<Mat>>>>,
    /// See [`Lowered::exit_live`].
    exit_live: Option<&'a [RegSet]>,
    /// See [`Lowered::split`].
    split: &'a [(u8, u8)],
    /// Warm code: the function's heat, which its loop headers count down
    /// (see [`Tier`]); 0 for hot code.
    heat: u64,
}

/// Compilation options.
#[derive(Clone, Copy)]
struct Options {
    specialize: bool,
    register_homes: bool,
    fusion: bool,
    unboxed_ints: bool,
}

impl JitCode {
    /// The stencils selected, in instruction order (see `stencils`).
    pub fn stencils(&self) -> impl Iterator<Item = &str> {
        self.stencils.split(' ').filter(|s| !s.is_empty())
    }

    /// Compile `insns` for entry at instruction `entry` with the exact types
    /// `actual` of the live values; `None` if the code would take more than
    /// [`code_limit`] bytes, or a branch in it couldn't reach its target.
    fn compile(
        insns: &[Insn],
        entry: usize,
        live: &EntryLive,
        actual: TypeState,
        widened: &HashSet<usize>,
        opts: Options,
        vm: VmCompile,
    ) -> Option<JitCode> {
        timed(&COMPILE_NS, || Self::compile_region(insns, entry, live, actual, widened, opts, vm))
    }

    fn compile_region(
        insns: &[Insn],
        entry: usize,
        live: &EntryLive,
        actual: TypeState,
        widened: &HashSet<usize>,
        opts: Options,
        vm: VmCompile,
    ) -> Option<JitCode> {
        let VmCompile {
            props,
            polys,
            feedback,
            inline_base,
            direct_base,
            sites: vm_sites,
            frames,
            root,
            mats,
            exit_live,
            split,
            heat,
        } = vm;
        let n = insns.len();
        COMPILED_INSNS.fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
        let nregs = actual.regs.len();
        // The collector scans the VM stack that far past a frame.
        let cur = crate::interp::current_vm();
        let kept_from = if cur.is_null() { 0 } else { unsafe { (*cur).heap.kept_mark() } };
        if !cur.is_null() {
            unsafe { (*cur).max_frame = (*cur).max_frame.max(nregs + interp::HEADER) };
        }
        let actual = if opts.specialize { actual } else { TypeState::any(nregs) };
        let widened = opts.specialize.then_some(widened);

        // Registers not live at entry are `Bot` there: their entry values
        // (typically `undefined`) are never read, so they shouldn't widen the
        // types the region's own stores give them.
        let (reach, live_sets) = (&live.reach, &live.regs.unpack());
        // Not inlined frames' registers: none has started at an entry (see
        // `JitFunction::entry_types`).
        let live_at_entry: Vec<bool> =
            (0..nregs).map(|r| rs_has(&live_sets[entry], r) && (feedback.is_none() || r < inline_base)).collect();
        // In a VM frame, registers whose live ranges don't overlap share
        // slots (see `assign_homes`): live here also where an exit leaves
        // them to the interpreter (`exit_live`, which compiled code may not
        // read: a callee whose check it dropped, say), into an exit that
        // allocates an object scalar replacement left unallocated (its
        // fields), and `this` into the frame's `Return`s (it writes `this`
        // back).
        let share_live: Option<Vec<RegSet>> =
            exit_live.filter(|e| feedback.is_some() && opts.register_homes && e.len() == n && nregs <= 256).map(|e| {
                let mut l = live_sets.clone();
                // Where an exit may leave: an instruction that can exit, and
                // the one after a call (it exits there).
                let quiet = |i: &Insn| {
                    !i.bail
                        && match i.op {
                            Op::Ldar
                            | Op::Star
                            | Op::LdaSmi
                            | Op::LdaUndefined
                            | Op::LdaNull
                            | Op::LdaHole
                            | Op::LdaTrue
                            | Op::LdaFalse
                            | Op::LdaConstant
                            | Op::LdaCallee
                            | Op::Jump => true,
                            Op::Nop => {
                                i.guard == 0
                                    && i.alloc == 0
                                    && i.native == 0
                                    && i.hoisted.get().is_none()
                                    && !i.on_shape
                            }
                            _ => false,
                        }
                };
                for (k, (l, e)) in l.iter_mut().zip(e).enumerate() {
                    if !quiet(&insns[k]) || k > 0 && insns[k - 1].is_call() {
                        rs_or(l, e);
                    }
                }
                for (&at, ms) in mats.into_iter().flatten() {
                    for m in ms {
                        for &f in &m.fields {
                            rs_add(&mut l[at], f as usize);
                        }
                    }
                }
                for (i, insn) in insns.iter().enumerate() {
                    if insn.op == Op::Return && insn.frame == 0 && nregs > 0 {
                        rs_add(&mut l[i], 0);
                    }
                }
                // Those are uses: live back to where they were written.
                let effects: Vec<(RegSet, RegSet)> = (l.iter().zip(insns))
                    .map(|(u, i)| {
                        let mut w = [0; 4];
                        if i.op == Op::Star {
                            rs_add(&mut w, i.reg as usize);
                        }
                        (*u, w)
                    })
                    .collect();
                live_in_blocks(insns, reach, &effects, l)
            });
        let interferes = share_live.as_ref().map(|l| interference(insns, l, nregs));
        // The homes an exit before instruction `i` writes back; for an exit
        // after a call, `i` is the instruction after it, and those live
        // into the call too: the interpreter may make the call again (see
        // `Vm::redo_call`).
        let exit_homes = |homes: &[Home], i: usize| -> Vec<Home> {
            match &share_live {
                Some(l) => homes
                    .iter()
                    .enumerate()
                    .map(|(r, &h)| {
                        let call = i > 0 && insns[i - 1].is_call() && rs_has(&l[i - 1], r);
                        if rs_has(&l[i.min(n - 1)], r) || call { h } else { Home::Mem }
                    })
                    .collect(),
                None => homes.to_vec(),
            }
        };
        // The spills of an exit before instruction `i` (`exit_homes`'
        // slots), from the registers with slots.
        let exit_spills = |homes: &[Home], i: usize, boxed: &[bool]| -> Vec<Piece> {
            let live = |r: usize| match &share_live {
                Some(l) => rs_has(&l[i.min(n - 1)], r) || (i > 0 && insns[i - 1].is_call() && rs_has(&l[i - 1], r)),
                None => true,
            };
            homes
                .iter()
                .enumerate()
                .filter(|&(r, &h)| h != Home::Mem && live(r))
                .filter_map(|(r, &h)| spill_reg_piece(h, r as u8, boxed))
                .collect()
        };
        // What entry loads into slots: the live registers, and in a VM frame
        // those an exit may leave to the interpreter (shared slots write
        // back only those, so they must hold their values).
        let load_at_entry: Vec<bool> = match &share_live {
            Some(l) => (0..nregs).map(|r| rs_has(&l[entry], r) && r < inline_base).collect(),
            None => live_at_entry.clone(),
        };
        let mut actual_live = actual.clone();
        for (r, &live) in live_at_entry.iter().enumerate() {
            if !live {
                actual_live.regs.set(r, Ty::Bot);
            }
        }

        // Pass 1: types without pinning; choose homes. Pass 2: types with
        // the FP-homed registers pinned as doubles. Pinning only widens
        // int32 to double, so it can't make an FP-pinned register `Any`, but
        // it can turn an int-pinned one double; then unpin it and retry.
        let unpinned = vec![false; nregs];
        let acc_live = &live.acc;
        // An add right before a bitwise operation, with no jump target in
        // between: the add's result is `acc`, which the bitwise operation
        // overwrites, so that is its only use.
        let is_target = {
            let mut t = vec![false; n];
            for insn in insns.iter().filter(|insn| insn.jumps()) {
                t[insn.target] = true;
            }
            t
        };
        let moved: Vec<bool> = (0..n)
            .map(|i| {
                insns[i].op == Op::GetNamed
                    && !insns[i].bail
                    && !insns[i].check_only
                    && i + 1 < n
                    && !is_target[i + 1]
                    && !insns[i + 1].bail
                    && insns[i + 1].op == Op::SetNamed
            })
            .collect();
        let wraps: Vec<bool> = (0..n)
            .map(|i| {
                matches!(insns[i].op, Op::Add | Op::AddSmi | Op::Inc | Op::Sub)
                    && !insns[i].bail
                    && i + 1 < n
                    && !is_target[i + 1]
                    && !insns[i + 1].bail
                    && matches!(
                        insns[i + 1].op,
                        Op::BitAndSmi | Op::BitOrSmi | Op::ShiftLeftSmi | Op::ShiftRightSmi | Op::ShiftRightLogicalSmi
                    )
            })
            .collect();
        let nonneg = nonneg_acc(
            insns,
            &is_target,
            nregs,
            frames,
            (entry == 0).then(|| &live_sets[0]),
            &handler_insns(insns, root),
        );
        // `this` and the arguments' types at call `i`, in state `st`.
        let call_types = |i: usize, st: &TypeState| {
            let insn = &insns[i];
            let ty = |r: usize| st.regs.get(r).copied().unwrap_or(Ty::Any);
            let w = insn.reg2 as usize;
            let (this, first) = match (insn.op, props.get(i)) {
                (Op::Call, _) => (ty(w), w + 1),
                // `new`: an object of the shape the site allocates.
                (Op::Construct, Some(Prop::Call { site, .. })) => {
                    let s = unsafe { (*vm_sites[*site as usize].get()).this_shape };
                    (if s == 0 { Ty::Any } else { Ty::Obj(s) }, w)
                }
                _ => (Ty::Any, w),
            };
            let args: Vec<Ty> = (first..first + insn.imm as usize).map(ty).collect();
            (this, args)
        };
        // A direct call's result is predicted from the callee version it
        // will bind to (see `Ty::of_result`), which depends on the
        // arguments' types, which may depend on earlier calls' results: run
        // the passes again until the predictions settle. They are checked
        // after the calls, so stopping before is safe. Calls whose check
        // failed before are in `widened`: no prediction.
        let mut rets = vec![Ty::Any; n];
        let mut round = 0;
        // No store through the runtime (see `Spec::stable_ok`): every named
        // store a cached one, no keyed store.
        let stable_ok = !props.is_empty()
            && insns.iter().enumerate().all(|(k, i)| {
                i.bail
                    || match i.op {
                        Op::SetKeyed => false,
                        Op::SetNamed => matches!(
                            props.get(k),
                            Some(Prop::Own { .. } | Prop::Oop { .. } | Prop::Transition { .. } | Prop::Poly { .. })
                        ),
                        _ => true,
                    }
            });
        // (With the registers of `IteratorOpen`'s states the runtime
        // writes: see `Insn::state_regs`.)
        let mut captured = if feedback.is_some() { captured_regs(root) } else { Vec::new() };
        for r in insns.iter().filter_map(|i| i.state_regs()) {
            if captured.len() < r + 2 {
                captured.resize(r + 2, false);
            }
            (captured[r], captured[r + 1]) = (true, true);
        }
        let assigned = assigned_regs(insns, entry, &live_at_entry);
        // The register a `Star` at `k` in state `st` writes other than a
        // number into, if it is live after it, to compiled code or an exit
        // (`share_live`; any register without it).
        let non_number_star = |k: usize, i: &Insn, st: Option<&TypeState>| {
            let r = i.reg as usize;
            (i.op == Op::Star
                && st.is_some_and(|st| !matches!(st.acc, Ty::Bot | Ty::I32 | Ty::F64))
                && r < nregs
                && share_live.as_ref().is_none_or(|l| l.get(k + 1).is_some_and(|l| rs_has(l, r))))
            .then_some(r)
        };
        let (homes, mut ins, mut sel) = loop {
            let spec1 = Spec {
                widened,
                pinned: &unpinned,
                acc_live,
                reg_live: live_sets,
                props,
                polys,
                wraps: &wraps,
                nonneg: &nonneg,
                moved: &moved,
                feedback,
                rets: &rets,
                stable_ok,
                indices_protected: !cur.is_null() && unsafe { (*cur).indices_protected },
                views_detached: !cur.is_null() && unsafe { (*cur).views_detached },
                checked_length_views: !cur.is_null() && unsafe { (*cur).checked_length_views },
                fixed_from: direct_base,
                captured: &captured,
            };
            let (ins1, sels1) = infer(insns, entry, actual_live.clone(), &spec1);
            let no_widening = HashSet::default();
            // Registers of inlined frames (from `inline_base`) are assigned
            // when their frame starts, before anything there can exit, and mean
            // nothing outside it: they may always be pinned.
            let pin_ok: Vec<bool> =
                pinnable(insns, reach, &live_at_entry, &assigned, &ins1, widened.unwrap_or(&no_widening))
                    .into_iter()
                    .enumerate()
                    .map(|(r, ok)| ok || r >= inline_base)
                    // Not one entry loads only for the interpreter (see `entry_pieces`).
                    .zip(&load_at_entry)
                    .enumerate()
                    .map(|(r, (ok, &load))| ok && (!load || live_at_entry[r]))
                    .collect();
            let (mut no_fp, mut no_int) = (vec![false; nregs], vec![!opts.unboxed_ints; nregs]);
            // A register live at entry is pinned only if it enters as the
            // slot holds it (see `entry_pieces`): one that enters `Bot`, a
            // direct call's argument never observed, may be anything (types
            // ignore `Bot`, so it looked int32 only).
            for r in (0..nregs).filter(|&r| live_at_entry[r]) {
                let t = actual_live.regs[r];
                no_int[r] |= t != Ty::I32;
                no_fp[r] |= !matches!(t, Ty::I32 | Ty::F64);
            }
            // Nor one a `Star` writes other than a number into that an exit
            // leaves to the interpreter, though compiled code doesn't read
            // it (its types, of the registers compiled code reads, don't
            // show it): an FP slot would write it back a double. (The
            // `Function.prototype.call` of an `f.call(…)` whose guard was
            // proven, at an exit in its arguments.) The `Star` is the
            // only instruction compiled code writes a register with (`Mov`
            // and `CreateArguments` lower to `Ldar` and `Star`, the others
            // exit before), and `star_i_f<k>` the only stencil writing an FP
            // slot from what may not be a number (the fused ones' operands
            // are typed numbers, entry's checked: see `entry_pieces`). The
            // pinned run's types are checked too, below.
            for (k, (i, st)) in insns.iter().zip(&ins1).enumerate() {
                if let Some(r) = non_number_star(k, i, st.as_ref()) {
                    no_fp[r] = true;
                }
            }
            let mut stats = home_stats(insns, &ins1, nregs);
            // Captured registers stay in memory, where closures' upvalues
            // point.
            for (r, _) in captured.iter().enumerate().filter(|c| *c.1) {
                if r < stats.uses.len() {
                    stats.uses[r] = 0;
                }
            }
            // On arm64, a temporary split off a register (see `split_temps`)
            // ranks as the register and all its temporaries did together:
            // they never overlap, so they share a slot as the one register
            // did, each with its own type (a double one its own FP slot).
            // Not with x86-64's 6 slots: there those families took slots
            // from loops' int32s (Navier-Stokes +12%, against zlib −3%).
            if !split.is_empty() && GPR_SLOTS > 6 {
                let mut family = stats.uses.clone();
                for &(w, r) in split {
                    if (w as usize) < nregs && (r as usize) < nregs {
                        family[r as usize] += stats.uses[w as usize];
                    }
                }
                for &(w, r) in split {
                    if (w as usize) < nregs && (r as usize) < nregs && stats.uses[w as usize] > 0 {
                        stats.uses[w as usize] = family[r as usize];
                    }
                }
                for &(_, r) in split {
                    if (r as usize) < nregs && stats.uses[r as usize] > 0 {
                        stats.uses[r as usize] = family[r as usize];
                    }
                }
            }
            // The types and stencils with registers pinned, if any is.
            let (homes, pinned_run) = loop {
                let homes = if opts.register_homes {
                    assign_homes(&stats, nregs, &no_fp, &no_int, &pin_ok, direct_base, interferes.as_deref())
                } else {
                    vec![Home::Mem; nregs]
                };
                let pinned: Vec<bool> = homes.iter().map(|h| matches!(h, Home::Fpr(_))).collect();
                let mut entry_state = actual_live.clone();
                for (r, &p) in pinned.iter().enumerate() {
                    if p && live_at_entry[r] {
                        entry_state.regs.set(r, Ty::F64);
                    }
                }
                // Pinning changes a type only where a register pinned enters
                // other than a double or a `Star` into one stores an int32
                // (or nothing yet, `Bot`; see `select_types`): where every
                // one of them already is a double in the first run, that
                // run's fixpoint is the pinned one's too. (The pinned run was
                // 37% of Box2D's passes of `infer`; two thirds of those
                // changed nothing.)
                let changes = |pinned: &[bool]| {
                    (0..nregs).any(|r| pinned[r] && live_at_entry[r] && actual_live.regs[r] != Ty::F64)
                        || insns.iter().zip(&ins1).any(|(i, st)| {
                            i.op == Op::Star && pinned[i.reg as usize] && st.as_ref().is_some_and(|st| st.acc < Ty::F64)
                        })
                };
                // Nothing pinned: the types are those already inferred.
                let run = (pinned.contains(&true) && changes(&pinned))
                    .then(|| infer(insns, entry, entry_state, &Spec { pinned: &pinned, ..spec1 }));
                let ins = run.as_ref().map_or(&ins1, |r| &r.0);
                let strays =
                    |r: usize, ok: Ty| ins.iter().flatten().any(|st| st.regs[r] != ok && st.regs[r] != Ty::Bot);
                let mut retry = false;
                for (r, h) in homes.iter().enumerate() {
                    match h {
                        Home::Fpr(_) if strays(r, Ty::F64) => (no_fp[r], retry) = (true, true),
                        Home::Int(_) if strays(r, Ty::I32) => (no_int[r], retry) = (true, true),
                        _ => {}
                    }
                }
                // A register pinned double makes some of what reads it
                // untyped (`x % 3` of a double is generic, though a number):
                // a `Star` of that into an FP slot only an exit reads, which
                // `strays` doesn't see, would write back its bits as an
                // int32's.
                if run.is_some() {
                    for (k, (i, st)) in insns.iter().zip(ins).enumerate() {
                        if let Some(r) = non_number_star(k, i, st.as_ref())
                            && matches!(homes[r], Home::Fpr(_))
                        {
                            (no_fp[r], retry) = (true, true);
                        }
                    }
                }
                if !retry {
                    break (homes, run);
                }
            };
            let (ins, mut sel) = pinned_run.unwrap_or((ins1, sels1));
            // Calls to this function are predicted to give what its own
            // `Return`s do, which depends on the prediction. The first round
            // assumes they give what the other `Return`s do (ignoring those
            // that are `Any`, as those of a self call's result are then);
            // later rounds check that.
            let own = Ty::of_result(returned(insns, &ins, round == 0));
            // Callees compiled for this round's direct calls predict calls
            // back to this function (mutual recursion) from it.
            if !root.is_null() {
                root.live().ret_hint.set(own);
            }
            let predict = |ins: &[Option<TypeState>], own: Ty| -> Vec<Ty> {
                (0..n)
                    .map(|i| match (&ins[i], props.get(i), widened) {
                        (Some(st), Some(Prop::Call { site, direct: true, .. }), Some(w)) if !w.contains(&i) => {
                            let site = vm_sites[*site as usize].get();
                            if unsafe { (*site).self_call } {
                                return own;
                            }
                            // `new` gives `this`, mostly: what the
                            // constructor's objects have been. (Not
                            // `super()`'s, of `new.target`'s prototype.)
                            if insns[i].superc {
                                return Ty::Any;
                            }
                            if insns[i].op == Op::Construct {
                                return unsafe { runtime_result((*site).cached, Op::Construct) };
                            }
                            let (this, args) = call_types(i, st);
                            match unsafe { direct_version(site, this, &args) } {
                                Version::Ready(code, _) => Ty::of_result(code.ret),
                                // Being compiled, further up: what its current
                                // round predicts.
                                Version::Busy => unsafe { (*(*site).callee).ret_hint.get() },
                                Version::None => Ty::Any,
                            }
                        }
                        (Some(_), Some(Prop::Call { site, direct: false, .. }), Some(w))
                            if !w.contains(&i) && !insns[i].superc =>
                        {
                            let site = vm_sites[*site as usize].get();
                            unsafe { runtime_result((*site).cached, insns[i].op) }
                        }
                        _ => Ty::Any,
                    })
                    .collect()
            };
            let mut want = predict(&ins, own);
            round += 1;
            if want == rets || round == MAX_RESULT_ROUNDS {
                break (homes, ins, sel);
            }
            // Predictions that changed only for results nothing reads (`acc`
            // dead after the call) change no state: the next round would
            // infer the same states and homes, select those calls again with
            // their new predictions (their result checks), and predict from
            // the same states. So it does only that. (A sixth of
            // TypeScript's rounds, two fifths of PdfJS's.)
            let dead = |i: usize| insns[i].is_call() && i + 1 < n && !acc_live[i + 1];
            let others = Spec { rets: &[], ..spec1 };
            let mut prev = rets.clone();
            while (0..n).all(|i| want[i] == prev[i] || dead(i)) {
                let spec = Spec { rets: &want, ..others };
                for i in (0..n).filter(|&i| want[i] != prev[i]) {
                    if let Some(st) = &ins[i] {
                        sel[i] = Some(select(&insns[i], i, st, &spec));
                    }
                }
                let own = Ty::of_result(returned(insns, &ins, false));
                if !root.is_null() {
                    root.live().ret_hint.set(own);
                }
                prev = std::mem::replace(&mut want, predict(&ins, own));
                round += 1;
                if want == prev || round == MAX_RESULT_ROUNDS {
                    break;
                }
            }
            if want == prev || round == MAX_RESULT_ROUNDS {
                break (homes, ins, sel);
            }
            rets = want;
        };
        // A `Star` into a register nothing reads after, compiled code or
        // the interpreter after an exit, writes nothing (but into a direct
        // call's frame, which the callee reads).
        // Sums whose results are read only through ToInt32 wrap, products
        // so read drop their -0 test (see `truncated`). Their types are an
        // int32's either way.
        let trunc = match widened {
            Some(w) => truncated(insns, reach, &ins, w, live_sets, acc_live, &captured, exit_live, mats),
            None => vec![false; n],
        };
        for (s, _) in sel.iter_mut().zip(&trunc).filter(|(_, t)| **t) {
            if let Some(s) = s {
                match (s.base, s.case) {
                    ("add" | "sub", "ii") => s.case = "wrap_ii",
                    ("add_smi" | "inc", "i") => (s.base, s.case) = ("add_smi", "wrap_i"),
                    ("mul", "ii") => s.case = "trunc_ii",
                    _ => {}
                }
            }
        }
        let mut dead_star = vec![false; n];
        if let Some(l) = &share_live {
            for (i, s) in sel.iter_mut().enumerate() {
                if let Some(s) = s
                    && insns[i].op == Op::Star
                    && s.base == "star"
                    && (insns[i].reg as usize) < direct_base
                    && i + 1 < n
                    && !rs_has(&l[i + 1], insns[i].reg as usize)
                    // (A closure may read a captured one any time.)
                    && captured.get(insns[i].reg as usize) != Some(&true)
                {
                    s.base = "nop";
                    s.case = "";
                    dead_star[i] = true;
                }
            }
            // The load into `acc` such a `Star` stored, if nothing else
            // reads it.
            for i in 1..n {
                let pure = matches!(
                    sel[i - 1].as_ref().map(|s| s.base),
                    Some("ldar" | "lda_smi" | "lda_undefined" | "lda_null" | "lda_true")
                        | Some("lda_false" | "lda_hole" | "lda_constant")
                ) && sel[i - 1].as_ref().is_some_and(|s| s.check.is_none());
                if dead_star[i] && pure && !acc_live.get(i + 1).copied().unwrap_or(true) {
                    let s = sel[i - 1].as_mut().unwrap();
                    s.base = "nop";
                    s.case = "";
                }
            }
        }
        // Tests of captured registers, which `fold_constant_tests` leaves:
        // folded here, where the stencils chosen show what runs between.
        let folded_insns;
        let insns = match fold_captured_tests(insns, &sel, &captured) {
            Some(f) => {
                for (k, insn) in f.iter().enumerate().filter(|(k, insn)| insn.op != insns[*k].op) {
                    let jump = insn.op == Op::Jump;
                    if let Some(s) = sel[k].as_mut() {
                        (s.base, s.case) = if jump { ("jump", "") } else { ("nop", "") };
                    }
                    // The load the test read, if nothing reads it after (as
                    // `select` drops a load into a dead `acc`).
                    let after = if jump { insn.target } else { k + 1 };
                    if k > 0
                        && f[k - 1].op == Op::Ldar
                        && !acc_live.get(after).copied().unwrap_or(true)
                        && let Some(s) = sel[k - 1].as_mut()
                        && s.base == "ldar"
                        && s.check.is_none()
                    {
                        (s.base, s.case) = ("nop", "");
                    }
                }
                // What only a folded test's other edge reached (an arm never
                // taken): no code, as for what `infer` found unreachable.
                let (was, now) = (reachable(insns, entry), reachable(&f, entry));
                for j in (0..n).filter(|&j| was[j] && !now[j]) {
                    (sel[j], ins[j]) = (None, None);
                }
                folded_insns = f;
                &folded_insns[..]
            }
            None => insns,
        };
        // Registers whose int32 slot a `Star` gives a boxed value
        // (`star_u<k>_v`): exits write them back with `spill_u<k>_v`.
        let mut boxed = vec![false; nregs];
        for (insn, s) in insns.iter().zip(&sel) {
            if let Some(s) = s
                && insn.op == Op::Star
                && s.base == "star"
                && s.case != "i"
                && matches!(homes.get(insn.reg as usize), Some(Home::Int(_)))
            {
                boxed[insn.reg as usize] = true;
            }
        }
        // Direct calls: bind each to the callee version for the arguments'
        // types here, or call through the runtime. A call to this function
        // binds to this code, if it is entered at the start and the
        // arguments fit its entry types (its entry pieces trust those);
        // this code's address is only known at the end.
        let at_start = insns[entry].frame == 0 && insns[entry].pc == 0;
        let fits_entry = |this: Ty, args: &[Ty], nparams: usize| {
            let fits = |a: Ty, v: Ty| {
                a == v
                    || v == Ty::Any
                    || v == Ty::Bot
                    || matches!((a, v), (Ty::Obj(x) | Ty::Ext(x), Ty::Ext(y))
                        if unsafe { extends(x as *const Shape, y as *const Shape) })
            };
            actual_live.acc == Ty::Bot
                && actual_live.regs.iter().all(|(r, v)| {
                    let a = match r {
                        0 => this,
                        r if r <= nparams => args.get(r - 1).copied().unwrap_or(Ty::Any),
                        _ => Ty::Any,
                    };
                    fits(a, v)
                })
        };
        let mut self_sites = Vec::new();
        #[allow(clippy::vec_box)]
        let mut forks: Vec<Box<std::cell::UnsafeCell<CallSite>>> = Vec::new();
        // Per instruction, the site its stencil uses if not the snapshot's.
        let mut forked: HashMap<usize, u64> = HashMap::default();
        for (i, s) in sel.iter_mut().enumerate() {
            if let (Some(s), Some(st), Some(Prop::Call { site: k, direct: true, .. })) =
                (s.as_mut(), &ins[i], props.get(i))
            {
                let (this, mut args) = call_types(i, st);
                let site = vm_sites[*k as usize].get();
                let bound = unsafe {
                    // The arguments past the callee's parameters don't type
                    // its entry: callers differing only in them share the
                    // site.
                    args.truncate((*site).nparams as usize);
                    if (*site).self_call
                        && at_start
                        && !(*site).bound
                        && fits_entry(this, &args, (*site).nparams as usize)
                    {
                        (*site).bound = true;
                        (*site).end_off = 8 * ((*site).frame + nregs + interp::HEADER) as u64;
                        self_sites.push(*k as usize);
                        true
                    } else if (*site).self_call {
                        // A call to this function its entry doesn't take
                        // (Earley-Boyer's `one_way_unify1_nboyer(lst1.car,
                        // …)`, its parameters typed at entry, the cars
                        // `Any`: 43M calls through the runtime): a copy of
                        // the site, bound at its first call to a version for
                        // these types (this function is being compiled
                        // now: `pending`), as mutual recursion is.
                        let f = Box::new(std::cell::UnsafeCell::new((*site).fork()));
                        let ok = bind_direct(f.get(), this, &args);
                        if ok {
                            forked.insert(i, f.get() as u64);
                            forks.push(f);
                        }
                        ok
                    } else if bind_direct(site, this, &args) {
                        true
                    } else if (*site).claim.as_ref().is_some_and(|c| *c != (this, args.clone())) {
                        // Claimed by another version with other types: a
                        // copy of its own.
                        let f = Box::new(std::cell::UnsafeCell::new((*site).fork()));
                        let ok = bind_direct(f.get(), this, &args);
                        if ok {
                            forked.insert(i, f.get() as u64);
                            forks.push(f);
                        }
                        ok
                    } else {
                        false
                    }
                };
                if !bound {
                    (s.base, s.case) = ("call", "");
                }
            }
        }

        // Hot code: entry pieces, then each reachable instruction in bytecode
        // order: its fall-through edge conversions, then (at its label) any
        // pieces it needs first, then its stencil. Jump edges needing
        // conversions get cold stubs; exits get cold spill-and-exit stubs.
        let mut hot: Vec<Piece> = Vec::with_capacity(2 * n);
        // Machine code of pieces of their own (`Piece::raw`), and per
        // direct call made so, (hot piece, stub, rel32 fields to patch; see
        // `RawCall`).
        let mut raws: Vec<Vec<u8>> = Vec::new();
        #[allow(clippy::type_complexity)]
        let mut raw_links: Vec<(usize, usize, Vec<(usize, usize)>, Vec<(usize, usize)>)> = Vec::new();
        let mut stubs: Vec<Vec<Piece>> = Vec::new();
        let mut exits: Vec<(usize, Vec<Piece>)> = Vec::new();
        let mut label_piece = vec![usize::MAX; n];
        let mut names: Vec<Option<String>> = vec![None; n];

        let entry_seq = entry_pieces(
            &actual,
            &actual_live,
            ins[entry].as_ref().unwrap(),
            &homes,
            &load_at_entry,
            // Without the interpreter's liveness at exits, an exit writes
            // back every slot (`exit_spills`): each must hold the frame's
            // value until compiled code writes it, not what the machine
            // register held before entry.
            feedback.is_none() || share_live.is_none(),
        );
        // In a VM frame, the registers dead at entry are zeroed: their words
        // hold what an earlier frame there left (an inlined frame's, one
        // the code keeps in a machine register), which the collector would
        // take for references; one left for long can keep growing garbage
        // alive (Splay's removed nodes, each pointing at the next). Only
        // once per collection (a cold stub, run when the collection count
        // differs from the one the code last zeroed at): a word stale for
        // one collection keeps garbage alive for one cycle, and code that
        // is entered constantly (Richards' tasks) would otherwise pay at
        // every entry. Not without the interpreter's liveness at exits
        // (`share_live`; the warm tier doesn't compute it): dead to
        // compiled code isn't dead to the interpreter after an exit. (Warm
        // code entered at a loop header zeroed a local whose reads it had
        // folded to an int32 constant; the interpreter read the hole there
        // after an exit.)
        let mut entry_seq = entry_seq;
        let mut clear = Vec::new();
        let cur = crate::interp::current_vm();
        if feedback.is_some() && share_live.is_some() && !cur.is_null() {
            // (Not `this`, which the caller of a `new` frame reads after;
            // nor a captured register, which a closure may read.)
            let kept = |r: usize| live_at_entry[r] || load_at_entry[r] || captured.get(r) == Some(&true);
            let mut r = 1;
            while r < nregs {
                if kept(r) {
                    r += 1;
                    continue;
                }
                let start = r;
                while r < nregs && !kept(r) {
                    r += 1;
                }
                if r - start <= 4 {
                    clear.extend((start..r).map(|k| Piece::new("zero_m", k as u8)));
                } else {
                    clear.push(Piece { imm: (r - start) as i32, imm64: 8 * start as u64, ..Piece::new("clear_m", 0) });
                }
            }
        }
        if !clear.is_empty() {
            let count = unsafe { &raw const (*cur).heap.gc.count } as u64;
            let last = Box::leak(Box::new(u64::MAX)) as *mut u64 as u64;
            // The stub continues where `words_jne` does: the next entry
            // piece, or the entry instruction when there is none (what is
            // laid out after it then is the region's first instruction,
            // which the entry may be past: a loop nested in the region's).
            let cont =
                if entry_seq.is_empty() { Target::Label(entry as u32) } else { Target::AfterPiece(hot.len() as u32) };
            clear.push(Piece { imm64: count, imm64b: last, cont, ..Piece::new("copy_word", 0) });
            stubs.push(clear);
            entry_seq.insert(
                0,
                Piece {
                    imm64: count,
                    imm64b: last,
                    jump: Target::Stub(stubs.len() as u32 - 1),
                    ..Piece::new("words_jne", 0)
                },
            );
        }
        let has_entry_seq = !entry_seq.is_empty();
        hot.extend(ending_at(entry_seq, Target::Label(entry as u32)));
        let entry_len = hot.len();
        // What `return` writes back: in a VM frame only `this`, which the
        // caller of a `new` frame reads, and only if the code changes it
        // (`Star r0`, a self tail call's moves); otherwise everything.
        let return_spills = if feedback.is_none() {
            homes.len()
        } else {
            let writes_this =
                |i: &Insn| i.frame == 0 && ((i.op == Op::Star && i.reg == 0) || (i.op == Op::Mov && i.reg2 == 0));
            usize::from(insns.iter().zip(&ins).any(|(i, st)| st.is_some() && writes_this(i)))
        };

        let live_out = acc_live_out(insns, &ins);
        let mut is_target = vec![false; n];
        is_target[entry] = true;
        for (insn, st) in insns.iter().zip(&ins) {
            if st.is_some() && insn.jumps() {
                is_target[insn.target] = true;
            }
        }
        let fusion = Fusion {
            insns,
            trunc: &trunc,
            ins: &ins,
            homes: &homes,
            widened: widened.filter(|_| opts.fusion),
            live_out: &live_out,
            is_target: &is_target,
        };

        // Transitions whose new shape only the next transition on the same
        // object sees: it adds a property to that shape (exactly, and
        // unchecked), and nothing between them can exit: only loads into
        // `acc`. Such a transition stores just the slot (`set_own_nc`), the
        // next one the final shape. (A jump into the run is fine: the next
        // transition's shape is exact there too.)
        // Instruction `i`'s transition, if a `set_tr_nc`: shape and new
        // shape (a polymorphic cache's case, if `select` picked one).
        let transition = |i: usize| -> Option<(u64, u64)> {
            let s = sel[i].as_ref()?;
            if (s.base, s.case) != ("set_tr", "nc") {
                return None;
            }
            match (s.ops, props.get(i).copied()) {
                (Some((_, shape, new_shape)), _) | (None, Some(Prop::Transition { shape, new_shape, .. })) => {
                    Some((shape, new_shape))
                }
                _ => None,
            }
        };
        let defer_shape: Vec<bool> = (0..n)
            .map(|i| {
                let Some((_, new_shape)) = transition(i) else {
                    return false;
                };
                let (frame, obj) = (insns[i].frame, insns[i].reg);
                for (j, insn) in insns.iter().enumerate().skip(i + 1) {
                    let Some(s) = &sel[j] else { return false };
                    if insn.frame != frame {
                        return false;
                    }
                    match insn.op {
                        Op::Ldar
                        | Op::LdaSmi
                        | Op::LdaUndefined
                        | Op::LdaNull
                        | Op::LdaHole
                        | Op::LdaTrue
                        | Op::LdaFalse => {}
                        Op::SetNamed => {
                            return insn.reg == obj
                                && s.check.is_none()
                                && transition(j).is_some_and(|(shape, _)| shape == new_shape);
                        }
                        _ => return false,
                    }
                }
                false
            })
            .collect();

        // The jump target of instruction `i` (with its out-state), going
        // through a conversion stub if the edge needs one.
        let jump_to = |i: usize, out: &TypeState, stubs: &mut Vec<Vec<Piece>>| {
            let target = insns[i].target;
            let cs = edge_conversions(out, ins[target].as_ref().unwrap(), &homes);
            if cs.is_empty() {
                Target::Label(target as u32)
            } else {
                stubs.push(ending_at(cs, Target::Label(target as u32)));
                Target::Stub(stubs.len() as u32 - 1)
            }
        };

        // Warm code: the function's start and loop headers count down its
        // heat.
        let mut loop_head = vec![false; n];
        if heat != 0 {
            for (j, insn) in insns.iter().enumerate() {
                if insn.jumps() && insn.target <= j && insns[insn.target].frame == 0 {
                    loop_head[insn.target] = true;
                }
            }
            if n > 0 && insns[0].pc == 0 {
                loop_head[0] = true;
            }
        }
        // Per instruction emitted on its own (not in a fused group): where
        // its code ends in `hot`.
        let mut plain_end: Vec<Option<usize>> = vec![None; n];
        let mut plain_from: Option<usize> = None;
        let mut plain_start: Vec<usize> = vec![0; n];
        let mut i = 0;
        while i < n {
            if let Some(k) = plain_from.take() {
                plain_end[k] = Some(hot.len());
            }
            let (Some(s), Some(st)) = (&sel[i], &ins[i]) else {
                i += 1;
                continue;
            };
            let insn = &insns[i];
            if i > 0
                && let Some(prev) = &sel[i - 1]
                && insns[i - 1].falls_through()
            {
                hot.extend(edge_conversions(&prev.out, st, &homes));
            }
            label_piece[i] = hot.len();
            if loop_head[i] {
                // Run out: leave at the header, to continue in hot code.
                let mut seq: Vec<Piece> = box_acc_piece(st.acc).into_iter().collect();
                seq.extend(exit_spills(&homes, i, &boxed));
                seq.push(Piece { imm: insn.exit_record() | TIER_UP, ..Piece::new("exit", 0) });
                exits.push((2 * n + i, seq));
                hot.push(Piece { imm64: heat, exit: (2 * n + i) as u32, ..Piece::new("tier_count", 0) });
            }

            if s.base == "poly" {
                let at = exit_homes(&homes, i);
                emit_poly(i, 3 * n + i, insn, s, st, props, polys, &at, &boxed, &mut hot, &mut exits);
                names[i] = Some(format!(
                    "poly{}_{}",
                    if insn.op == Op::GetNamed { "get" } else { "set" },
                    hot[label_piece[i]..].iter().map(|p| p.stencil.stencil().name).collect::<Vec<_>>().join("+")
                ));
                i += 1;
                continue;
            }

            // The `Star` before, if emitted on its own with no code since.
            // (Instructions with no code don't change the `acc` register.)
            let star_before = star_before(insns, &plain_end, &is_target, &hot, i);
            let fused = match star_before.and_then(|j| Some((j, fusion.star_smi_compare(j, i)?))) {
                Some((j, f)) => {
                    // The `Star` is dead too if nothing reads its register
                    // after the jump: its code goes.
                    let t = insns[j].reg as usize;
                    if let Some(l) = &share_live
                        && t < direct_base
                        && captured.get(t) != Some(&true)
                        && succs(insns, i + 2).all(|k| k >= n || !rs_has(&l[k], t))
                    {
                        for p in &mut hot[plain_start[j]..plain_end[j].unwrap()] {
                            *p = Piece::new("nop", 0);
                        }
                        names[j] = Some("-".into());
                    }
                    Some(f)
                }
                None => fusion.at(i),
            };
            if let Some(f) = fused {
                let last = i + f.len - 1;
                let jump = if insns[last].jumps() {
                    jump_to(last, &sel[last].as_ref().unwrap().out, &mut stubs)
                } else {
                    Target::Next
                };
                let n_steps = f.steps.len();
                for (k, step) in f.steps.iter().enumerate() {
                    let piece = Piece {
                        jump: if k + 1 == n_steps { jump } else { Target::Next },
                        exit: step.insn as u32,
                        reg: step.reg,
                        ..Piece::with_imm(&step.name, step.imm)
                    };
                    // (A compare-and-jump's helper exits where a conversion
                    // needs a bytecode `valueOf`: see `jit::RT_REDO`.)
                    let helper_exits =
                        (piece.slow).is_some_and(|h| h.stencil().relocs.iter().any(|r| r.2 == Sym::Exit));
                    if (piece.uses(Sym::Exit) || helper_exits) && f.ldar.is_empty() && step.exit_ldar.is_none() {
                        // Exit before the step's instruction, `acc` as it was.
                        let mut seq = Vec::new();
                        if let Some(st) = &ins[step.insn] {
                            seq.extend(box_acc_piece(st.acc));
                        }
                        seq.extend(exit_spills(&homes, step.insn, &boxed));
                        seq.push(Piece { imm: insns[step.insn].exit_record(), ..Piece::new("exit", 0) });
                        exits.push((step.insn, seq));
                    } else if piece.uses(Sym::Exit) || helper_exits {
                        // Exit before the step's instruction: undo the
                        // in-place op, then `acc` is the result slot.
                        let mut seq = Vec::new();
                        if let Some((undo, imm)) = &step.undo {
                            seq.push(Piece { imm: *imm, ..Piece::new(undo, 0) });
                        }
                        match step.exit_ldar.as_ref().unwrap_or(&f.ldar) {
                            ldar if ldar.is_empty() => {
                                seq.extend(ins[step.insn].as_ref().and_then(|st| box_acc_piece(st.acc)))
                            }
                            ldar => {
                                seq.push(Piece::new(ldar, 0));
                                seq.push(Piece::new("box_iacc", 0));
                            }
                        }
                        seq.extend(exit_spills(&homes, step.insn, &boxed));
                        seq.push(Piece { imm: insns[step.insn].exit_record(), ..Piece::new("exit", 0) });
                        exits.push((step.insn, seq));
                    }
                    hot.push(piece);
                }
                if f.acc_live_after {
                    hot.push(Piece::new(&f.ldar, 0));
                }
                names[i] = Some(if f.steps.is_empty() {
                    "-".into()
                } else {
                    f.steps.iter().map(|s| s.name.as_str()).collect::<Vec<_>>().join("+")
                });
                i += f.len;
                continue;
            }

            plain_from = Some(i);
            plain_start[i] = hot.len();
            // `Ldar r` right after `Star r` with no code between: `acc` holds
            // `r` already.
            if insn.op == Op::Ldar
                && s.base == "ldar"
                && s.case != "f"
                && s.check.is_none()
                && s.post.is_none()
                && !insn.check_only
                && !is_target[i]
                && let Some(j) = (0..i)
                    .rev()
                    .take_while(|&j| plain_end[j].is_some() && !is_target[j + 1])
                    .find(|&j| insns[j].op != Op::Nop)
                && insns[j].op == Op::Star
                && insns[j].reg == insn.reg
                && hot[plain_end[j].unwrap()..].iter().all(|p| p.len() == 0)
                && let Some(sj) = &ins[j]
                && !matches!(sj.acc, Ty::F64 | Ty::Bot)
                && sj.acc == st.regs[insn.reg as usize]
            {
                names[i] = Some("-".into());
                i += 1;
                continue;
            }
            // `Star b` into a GPR slot right after a load into `acc` with a
            // variant loading into the slot (`get_own_nc_g0_to_g3`), `acc`
            // dead after: that variant, and no `Star`.
            if insn.op == Op::Star
                && !is_target[i]
                && !live_out[i]
                && s.check.is_none()
                && s.post.is_none()
                && i > 0
                && plain_end[i - 1] == Some(hot.len())
                && plain_start[i - 1] + 1 == hot.len()
                && let (pre, name) = stencil_for(insn, s, st, &homes, &boxed, return_spills)
                && pre.is_empty()
                // (A field holds a boxed value: no boxing for `star_g<d>_i`.)
                && let Some(d) = name
                    .strip_prefix("star_g")
                    .map(|k| k.strip_suffix("_i").unwrap_or(k))
                    .and_then(|k| k.parse::<u8>().ok())
                && let Some(last) = hot.last()
                && last.slow.is_none()
                // The load's own name: on arm64 the piece's stencil may be
                // its family's template (`get_own_nc_g{}`).
                && let (Some(ps), Some(pst)) = (&sel[i - 1], &ins[i - 1])
                && let (_, load) = stencil_for(&insns[i - 1], ps, pst, &homes, &boxed, return_spills)
                && load.starts_with("get_own_nc_")
                && let Some(to) = Instance::find(&format!("{load}_to_g{d}"))
            {
                let last = hot.last_mut().unwrap();
                last.stencil = to;
                names[i - 1] = Some(to.stencil().name.to_string());
                names[i] = Some("-".into());
                // (`acc` doesn't hold the slot's value: not a `Star` on its
                // own for the patterns above.)
                plain_from = None;
                i += 1;
                continue;
            }
            // `Ldar a; Star b` with `acc` dead after: one move between the
            // slots or the frame (`enter_*` loads a slot from the frame,
            // `spill_*` stores one, `mov_u<b>_u<a>` copies a GPR).
            if insn.op == Op::Ldar
                && !insn.check_only
                && i + 1 < n
                && !is_target[i + 1]
                && insns[i + 1].op == Op::Star
                && !live_out[i + 1]
                && s.check.is_none()
                && s.post.is_none()
                && let (Some(s2), Some(st2)) = (&sel[i + 1], &ins[i + 1])
                && s2.check.is_none()
                && s2.post.is_none()
                && let (pre1, n1) = stencil_for(insn, s, st, &homes, &boxed, return_spills)
                && let (pre2, n2) = stencil_for(&insns[i + 1], s2, st2, &homes, &boxed, return_spills)
                && pre1.is_empty()
                && pre2.is_empty()
            {
                let a = slot_reg(insn, s, &homes);
                let b = slot_reg(&insns[i + 1], s2, &homes);
                let slot = |name: &str, kind: &str| -> Option<u8> {
                    let rest = name.strip_prefix(kind)?;
                    let rest = rest.strip_suffix("_i").unwrap_or(rest);
                    rest.parse().ok()
                };
                let piece = if n1 == "ldar_m" {
                    match (slot(&n2, "star_g"), n2.strip_prefix("star_u").and_then(|k| k.parse::<u8>().ok())) {
                        (Some(k), _) => Some(Piece::new(&format!("enter_g{k}"), a)),
                        (_, Some(k)) => Some(Piece::new(&format!("enter_u{k}"), a)),
                        _ => None,
                    }
                } else if let Some(x) = n1.strip_prefix("ldar_g").and_then(|k| k.parse::<u8>().ok()) {
                    match (n2.as_str(), slot(&n2, "star_g")) {
                        ("star_m" | "star_m_i", _) => Some(Piece::new(&format!("spill_g{x}"), b)),
                        (_, Some(y)) if x != y => Some(Piece::new(&format!("mov_u{y}_u{x}"), 0)),
                        _ => None,
                    }
                } else if let Some(x) = n1.strip_prefix("ldar_u").and_then(|k| k.parse::<u8>().ok()) {
                    match n2.strip_prefix("star_u").and_then(|k| k.parse::<u8>().ok()) {
                        Some(y) if x != y => Some(Piece::new(&format!("mov_u{y}_u{x}"), 0)),
                        _ if n2 == "star_m_i" => Some(Piece::new(&format!("spill_u{x}"), b)),
                        _ => None,
                    }
                } else {
                    None
                };
                if let Some(piece) = piece {
                    names[i] = Some(piece.stencil.stencil().name.to_string());
                    names[i + 1] = Some("-".into());
                    hot.push(piece);
                    i += 2;
                    continue;
                }
            }
            let (pre, name) = stencil_for(insn, s, st, &homes, &boxed, return_spills);
            // A site bound to the callee's code (`CallSite::by_code`).
            let by_code = |p: Option<&Prop>| match p {
                Some(Prop::Call { site, .. }) => unsafe { (*vm_sites[*site as usize].get()).by_code },
                _ => false,
            };
            let name =
                if name == "call_direct" && by_code(props.get(i)) { "call_direct_code".to_string() } else { name };
            let name = if defer_shape[i] {
                name.replacen("set_tr_nc_", "set_own_nc_", 1).replacen("set_tr_n_nc_", "set_own_n_nc_", 1).replacen(
                    "set_tr_d_nc_",
                    "set_own_d_nc_",
                    1,
                )
            } else {
                name
            };
            let jump = if insn.jumps() { jump_to(i, &s.out, &mut stubs) } else { Target::Next };
            // (A `key_*` piece leaves through the instruction's exit.)
            hot.extend(pre.into_iter().map(|p| match p.exit {
                KEY_EXIT => Piece { exit: i as u32, ..p },
                _ => p,
            }));
            // A direct call to a function reading its frame's (`reads_func`):
            // its frame's header gets the function (`set_frame_func`), which
            // the runtime's calls write themselves.
            if matches!(
                name.as_str(),
                "call_direct" | "call_direct_nc" | "call_direct_code" | "construct_direct" | "super_direct"
            ) && let Some(Prop::Call { site, .. }) = props.get(i)
            {
                let site = unsafe { &*vm_sites[*site as usize].get() };
                if site.by_code {
                    hot.push(Piece {
                        imm64: site.f_off,
                        ..Piece::with_imm("set_frame_func_r", (8 * site.frame) as i32 - interp::FUNC_OFF as i32)
                    });
                } else if !site.callee.is_null() && reads_func(site.callee) {
                    hot.push(Piece {
                        imm64: site.closure,
                        ..Piece::with_imm("set_frame_func", (8 * site.frame) as i32 - interp::FUNC_OFF as i32)
                    });
                }
                // `new` of one reading `new.target`: the function, left in
                // the VM for its `lda_new_target` (the frame isn't marked
                // as a `new` one; a call through the runtime clears it).
                if insn.op == Op::Construct
                    && !insn.superc
                    && !site.callee.is_null()
                    && site.callee.live().uses_new_target
                {
                    hot.push(Piece {
                        imm64: unsafe { &raw mut (*site.vm).new_target } as u64,
                        imm64b: site.closure,
                        ..Piece::new("set_new_target", 0)
                    });
                }
            }
            // `mod_smi_pow2` takes the mask, k - 1; `mod_smi_{u,i}_s<s>` k
            // and its magic number (`mod_magic`); `mod_smi_iif` k and
            // ⌈2^64 / k⌉.
            let (imm, imm64, imm64b) = match (name.as_str(), props.get(i).copied()) {
                _ if s.ops.is_some() => s.ops.unwrap(),
                (n, _) if n.starts_with("mod_smi_pow2") => (insn.imm - 1, 0, 0),
                (n, _) if n.starts_with("mod_smi_u_s") || n.starts_with("mod_smi_i_s") => {
                    (insn.imm, mod_magic(insn.imm).1, 0)
                }
                ("mod_smi_iif", _) => (insn.imm, u64::MAX / insn.imm as u64 + 1, 0),
                ("bail", _) => (0, 0, 0),
                // `push` allocates an empty array's first elements from
                // the heap's free space.
                (n, _) if n.starts_with("array_push") => {
                    (0, feedback.map_or(0, |f| unsafe { (*f[0].vm).heap.bump() } as u64), 0)
                }
                (_, Some(p)) if p.operands().is_some() => p.operands().unwrap(),
                (_, Some(Prop::Global { shape, global, off, .. })) => (off, shape, global),
                (_, Some(Prop::Keyed { shape, .. })) => (0, shape, 0),
                (_, Some(Prop::Call { site, epoch, epoch_addr, .. })) => (
                    epoch as i32,
                    (forked.get(&i).copied()).unwrap_or(vm_sites[site as usize].get() as u64),
                    epoch_addr,
                ),
                _ => (insn.imm, 0, 0),
            };
            // A typed store past the end (`tset_*` but `_d*`, which exit
            // there themselves): on to the next instruction where it does
            // nothing (`PAST_END`), else to a stub that exits.
            let jump = if s.base == "tset" && !s.case.contains("_d") {
                if imm64 == PAST_END {
                    Target::Next
                } else {
                    stubs.push(vec![Piece { exit: i as u32, ..Piece::new("bail", 0) }]);
                    Target::Stub(stubs.len() as u32 - 1)
                }
            } else {
                jump
            };
            let main = Piece {
                // `push` and `pop` read the receiver's slot.
                reg: slot_reg(insn, s, &homes),
                jump,
                exit: i as u32,
                imm64,
                imm64b,
                ..Piece::with_imm(&name, imm)
            };
            // A store's check of the value against the field's type exits
            // before the instruction, like the stencil's own guard.
            let check =
                s.check.map(|(name, imm64, imm64b)| Piece { imm64, imm64b, exit: i as u32, ..Piece::new(name, 0) });
            let is_call = matches!(
                name.as_str(),
                "call"
                    | "call_direct"
                    | "call_direct_nc"
                    | "call_direct_code"
                    | "construct_direct"
                    | "super_direct"
                    | "rt_intrinsic"
                    | "iter_next"
                    | "iter_open"
                    | "iter_close"
            );
            // The check of a call's result exits after the call too, through
            // a stub of its own, whose record says the check failed.
            let after = after_call(insns, i);
            let result = s.result.map(|(name, imm64)| {
                let mut seq = exit_spills(&homes, after, &boxed);
                seq.push(Piece { imm: insns[after].exit_record() | AFTER_CALL | BAD_RESULT, ..Piece::new("exit", 0) });
                exits.push((n + i, seq));
                Piece { imm64, exit: (n + i) as u32, ..Piece::new(name, 0) }
            });
            // (An exit in the stencil's `__slow` helper uses the stub too.)
            let helper_exits = main.slow.is_some_and(|h| h.stencil().relocs.iter().any(|r| r.2 == Sym::Exit));
            // (A check after the stencil exits before the instruction too:
            // `lda_upvalue`'s, which only loads.)
            let post_exits = s.post.is_some_and(|p| Piece::new(p, 0).uses(Sym::Exit));
            // (A typed store's: its key's piece exits, and its stub past the
            // end, see `PAST_END`.)
            let stub_exits = s.base == "tset";
            if main.uses(Sym::Exit) || helper_exits || check.is_some() || post_exits || stub_exits {
                // `add_smi_i` adds in place; undo it before anything else.
                let mut seq: Vec<Piece> = Vec::new();
                if name == "add_smi_i" {
                    seq.push(Piece { imm: insn.imm, ..Piece::new("undo_add_smi_i", 0) });
                }
                // A call exits after it (on an error, or when the callee
                // changed the code epoch), with its result, boxed, in `acc`.
                let record = if is_call {
                    insns[after].exit_record() | AFTER_CALL
                } else {
                    seq.extend(box_acc_piece(st.acc));
                    insn.exit_record() | if insn.hoisted.get().is_some() { HOISTED } else { 0 }
                };
                seq.extend(exit_spills(&homes, if is_call { after } else { i }, &boxed));
                if insn.exit_const != 0 {
                    seq.push(Piece { imm64: insn.exit_const, ..Piece::new("store_const_m", insn.reg) });
                }
                seq.push(Piece { imm: record, ..Piece::new("exit", 0) });
                exits.push((i, seq));
            }
            hot.extend(check);
            // A direct call (in a VM frame, where exits' liveness is known)
            // without the `cloison_rt_enter` wrapper: `arch::direct_call`, then
            // `call_done`'s checks.
            let main = match exit_live.filter(|e| e.len() == n) {
                Some(e) if matches!(name.as_str(), "call_direct" | "call_direct_nc") => {
                    let site = unsafe { &*(main.imm64 as *const CallSite) };
                    let (g, f) = live_slots(e, mats, live_sets, share_live.as_deref(), &homes, i, n);
                    let call = arch::direct_call(
                        &g,
                        &f,
                        main.imm64,
                        (name == "call_direct").then_some(site.f_off as u32),
                        (8 * site.frame) as u32,
                        &DirectConsts::new(),
                    );
                    let raw = |code: Vec<u8>, raws: &mut Vec<Vec<u8>>| {
                        raws.push(code);
                        Piece {
                            raw: raws.len() as u32,
                            raw_len: raws.last().unwrap().len() as u32,
                            exit: i as u32,
                            ..Piece::new("nop", 0)
                        }
                    };
                    raw_links.push((hot.len(), stubs.len(), call.hot_to_cold, call.cold_to_hot));
                    let cold = raw(call.cold, &mut raws);
                    stubs.push(vec![cold]);
                    let hot_part = raw(call.hot, &mut raws);
                    hot.push(hot_part);
                    Piece { stencil: Instance::get("call_done"), slow: None, ..main }
                }
                _ => main,
            };
            // A soft load's guard misses into its runtime path.
            let main = match s.soft {
                Some(soft) => {
                    exits.push((3 * n + i, soft_path(i, insn, soft, &homes, hot.len())));
                    Piece { exit: (3 * n + i) as u32, ..main }
                }
                None => main,
            };
            hot.push(main);
            hot.extend(result);
            if let Some(post) = s.post {
                hot.push(Piece { exit: i as u32, ..Piece::new(post, 0) });
            }
            let mut full = match s.check {
                Some((c, ..)) => format!("{c}+{name}"),
                None => name,
            };
            for p in s.result.map(|r| r.0).into_iter().chain(s.post) {
                full = format!("{full}+{p}");
            }
            names[i] = Some(full);
            i += 1;
        }

        // The entry sequence falls through into the entry instruction when
        // that comes right after it.
        if has_entry_seq && label_piece[entry] == entry_len {
            hot[entry_len - 1].cont = Target::Next;
        }

        // Exits where objects scalar replacement didn't allocate are live
        // allocate them first, after the spills (an exit after a call: as
        // they are after it).
        if let Some(mats) = mats {
            for (k, seq) in exits.iter_mut() {
                let at = if *k >= n { *k - n + 1 } else { *k };
                let Some(ms) = mats.get(&at) else { continue };
                let pieces = ms.iter().map(|m| Piece { imm64: Rc::as_ptr(m) as u64, ..Piece::new("materialize", 0) });
                let last = seq.len() - 1;
                seq.splice(last..last, pieces);
            }
        }

        exits.push((EXIT_TAIL, vec![Piece::new("exit_tail", 0)]));

        // Positions. Hot pieces back to back; then cold code: edge stubs,
        // exit stubs, helpers; then runtime-call wrappers.
        let mut pos = 0;
        let place = |pieces: &[Piece], pos: &mut usize| -> Vec<usize> {
            pieces
                .iter()
                .map(|p| {
                    let at = *pos;
                    *pos += p.len();
                    at
                })
                .collect()
        };
        // Counting (`CLOISON_COUNT`): each hot piece behind a counter of its
        // stencil's executions, where jumps to it and falls into it land.
        let prefix = count_prefix();
        let hot_at: Vec<usize> = hot
            .iter()
            .map(|p| {
                let at = pos;
                pos += prefix + p.len();
                at
            })
            .collect();
        let code_at: Vec<usize> = hot_at.iter().map(|&at| at + prefix).collect();
        let main_len = pos;
        let label = |i: usize| hot_at[label_piece[i]];
        let entry_at = if has_entry_seq { 0 } else { label(entry) };

        pos = pos.next_multiple_of(arch::CODE_ALIGN);
        let stubs_at = pos;
        let stub_ats: Vec<Vec<usize>> = stubs.iter().map(|s| place(s, &mut pos)).collect();
        let exits_at = pos;
        let exit_ats: Vec<Vec<usize>> = exits.iter().map(|(_, s)| place(s, &mut pos)).collect();
        let (stubs_len, exit_len) = (exits_at - stubs_at, pos - exits_at);
        let helpers_at = pos;
        let exit_at: HashMap<usize, usize> = exits.iter().zip(&exit_ats).map(|((i, _), ats)| (*i, ats[0])).collect();
        // `__slow` helpers, per hot piece: piece index -> offset.
        let mut helper_at: HashMap<usize, usize> = HashMap::default();
        let mut helper_list = Vec::new();
        for (k, p) in hot.iter().enumerate() {
            if let Some(h) = p.slow {
                helper_at.insert(k, pos);
                helper_list.push((k, h, pos));
                pos += h.stencil().code.len();
            }
        }
        // Runtime-call wrappers, saving the slot registers this region uses
        // (see `rt_call!` in the stencils). The FP accumulator counts if the
        // region ever holds a double in it.
        let uses_facc =
            ins.iter().flatten().any(|st| st.acc == Ty::F64) || sel.iter().flatten().any(|s| s.out.acc == Ty::F64);
        // Once per slot (registers may share one).
        let mut saved_gprs: Vec<u8> = homes
            .iter()
            .filter_map(|h| match h {
                Home::Gpr(k) | Home::Int(k) => arch::caller_saved_gpr_slot(*k),
                _ => None,
            })
            .collect();
        saved_gprs.sort_unstable();
        saved_gprs.dedup();
        let mut saved_fprs: Vec<u8> = uses_facc
            .then_some(0)
            .into_iter()
            .chain(homes.iter().filter_map(|h| match h {
                Home::Fpr(k) => Some(k + 1),
                _ => None,
            }))
            .collect();
        saved_fprs.sort_unstable();
        saved_fprs.dedup();
        let helpers_len = pos - helpers_at;
        pos = pos.next_multiple_of(arch::CODE_ALIGN);
        let wrappers_at = pos;
        let mut tramp_at: HashMap<u8, usize> = HashMap::default();
        let mut wrappers: Vec<(usize, Vec<u8>, &str)> = Vec::new();
        let all_stencils = hot
            .iter()
            .chain(stubs.iter().flatten())
            .chain(exits.iter().flat_map(|(_, s)| s))
            .map(|p| p.stencil)
            .chain(helper_list.iter().map(|&(_, h, _)| h));
        for s in all_stencils {
            for r in s.stencil().relocs {
                let Sym::Rt(rt) = r.2 else { continue };
                tramp_at.entry(rt).or_insert_with(|| {
                    let name = RT_NAMES[rt as usize];
                    let code = if name == "cloison_rt_enter" {
                        arch::enter_wrapper(&saved_gprs, &saved_fprs, &EnterConsts::new())
                    } else {
                        let target = runtime_function(name) as u64;
                        arch::runtime_wrapper(target, takes_frame(name), &saved_gprs, &saved_fprs)
                    };
                    let at = pos;
                    pos += code.len().next_multiple_of(8);
                    wrappers.push((at, code, name));
                    at
                });
            }
        }

        let len = pos;
        // Too large for its branches to reach across (`arch::MAX_CODE`):
        // not compiled, left to the interpreter; as code where a branch
        // doesn't reach its target (`reach` below). The cells kept for it
        // are given back: no code embeds them.
        let give_back = || {
            if !cur.is_null() {
                drop(unsafe { (*cur).heap.kept_since(kept_from) });
            }
        };
        if len > code_limit() {
            give_back();
            return None;
        }

        let resolve = |t: Target, next: usize| match t {
            Target::Next => next,
            Target::Label(i) => label(i as usize),
            Target::Stub(s) => stub_ats[s as usize][0],
            Target::Piece(k) => hot_at[k as usize],
            Target::AfterPiece(k) => code_at[k as usize] + hot[k as usize].len(),
        };
        // Resolved continuation and branch target of each hot piece; its
        // helpers share them.
        let hot_targets: Vec<(usize, usize)> = hot
            .iter()
            .zip(&code_at)
            .map(|(p, &at)| (resolve(p.cont, at + p.len()), resolve(p.jump, at + p.len())))
            .collect();
        // The stencils to copy, hot pieces, helpers, then cold pieces (see
        // `Job`), for planning islands, when there are any: the copy goes
        // through them in loops of its own, below.
        let jobs = || {
            let hot_jobs = hot.iter().enumerate().filter(|(_, p)| p.raw == 0).map(|(k, p)| {
                let (cont, jump) = hot_targets[k];
                (p.stencil, p.len(), code_at[k], p, cont, jump, Some(k))
            });
            let helper_jobs = helper_list.iter().map(|&(k, h, at)| {
                let (cont, jump) = hot_targets[k];
                (h, h.stencil().code.len(), at, &hot[k], cont, jump, Some(k))
            });
            let cold = stubs.iter().zip(&stub_ats).chain(exits.iter().map(|(_, s)| s).zip(&exit_ats));
            let cold_jobs = cold.flat_map(|(seq, ats)| {
                seq.iter()
                    .zip(ats)
                    .filter(|(p, _)| p.raw == 0)
                    .map(|(p, &at)| (p.stencil, p.len(), at, p, resolve(p.cont, at + p.len()), 0, None))
            });
            hot_jobs.chain(helper_jobs).chain(cold_jobs)
        };
        // Where a relocation to a place in the code goes, in the layout
        // without islands.
        let place_of = |s: Instance, sym: Sym, p: &Piece, cont: usize, jump: usize, key: Option<usize>| match sym {
            Sym::Continue => Some(cont),
            Sym::JumpTarget => Some(jump),
            Sym::Exit => {
                let exit = if s.stencil().name == "exit" { EXIT_TAIL } else { p.exit as usize };
                Some(*exit_at.get(&exit).unwrap_or_else(|| panic!("no exit {} for {}", p.exit, s.stencil().name)))
            }
            Sym::Rt(rt) => Some(tramp_at[&rt]),
            Sym::Slow => Some(helper_at[&key.expect("helper reference outside a hot piece")]),
            _ => None,
        };
        // Code larger than its short branches reach: islands of veneers.
        let islands = if len > short_reach() {
            let starts: Vec<usize> = hot_at
                .iter()
                .chain(stub_ats.iter().flatten())
                .chain(exit_ats.iter().flatten())
                .chain(helper_list.iter().map(|(_, _, at)| at))
                .chain(wrappers.iter().map(|(at, ..)| at))
                .copied()
                .collect();
            let mut branches = short_branches(jobs(), place_of);
            for (k, s, to_cold, to_hot) in &raw_links {
                let (h, c) = (code_at[*k], stub_ats[*s][0]);
                let (hot_code, cold_code) = (&raws[hot[*k].raw as usize - 1], &raws[stubs[*s][0].raw as usize - 1]);
                branches.extend(
                    to_cold.iter().filter(|&&(f, _)| arch::short_link(&hot_code[f..])).map(|&(f, t)| (h + f, c + t)),
                );
                branches.extend(
                    to_hot.iter().filter(|&&(f, _)| arch::short_link(&cold_code[f..])).map(|&(f, t)| (c + f, h + t)),
                );
            }
            Islands::plan(len, &starts, &branches)
        } else {
            Islands::default()
        };
        #[cfg(test)]
        VENEERS.set(VENEERS.get() + islands.veneers());
        // (Veneers count as out-of-line code, wherever their islands are,
        // as in `CLOISON_JIT_LOG=pieces`.)
        let ool_len = stubs_len + helpers_len + (len - wrappers_at) + islands.extra();
        let len = len + islands.extra();
        if len > code_limit() {
            give_back();
            return None;
        }
        let mut reach = true;
        let mut mem = ExecMem::new(len);
        let base = mem.ptr as u64;
        let buf = mem.bytes();
        for (at, code, _) in &wrappers {
            let at = islands.map(*at);
            buf[at..at + code.len()].copy_from_slice(code);
        }
        // Profiling: with `CLOISON_PERF_MAP` set, name every piece in
        // `/tmp/perf-<pid>.map`, so `perf report` shows time per stencil.
        // `CLOISON_PERF_MAP=fn`: each named after its function too
        // (`jit:<function>:<piece>`), for time per function.
        if let Some(how) = std::env::var_os("CLOISON_PERF_MAP") {
            let mut map = String::new();
            let prefix = if how == "fn" && !root.is_null() {
                format!("{}:", perf_symbol(unsafe { &(*root).name }))
            } else {
                String::new()
            };
            // Empty pieces (`nop`) get no symbol: perf would give them the
            // samples of the piece at the same address.
            let mut sym = |at: usize, len: usize, name: &str| {
                if len > 0 {
                    map.push_str(&format!("{:x} {len:x} jit:{prefix}{name}\n", base as usize + islands.map(at)));
                }
            };
            for (p, &at) in hot.iter().zip(&code_at) {
                let name = if p.raw != 0 { "direct_call" } else { p.stencil.stencil().name };
                sym(at, p.len(), name);
            }
            // Cold pieces: `stub:` edge stubs (out-of-line code, with the
            // helpers and wrappers; see `JitCode::ool_len`), `exit:` exits.
            let edge = stubs.iter().zip(&stub_ats).map(|s| ("stub", s));
            let exit = exits.iter().map(|(_, s)| s).zip(&exit_ats).map(|s| ("exit", s));
            for (kind, (pieces, ats)) in edge.chain(exit) {
                for (p, &at) in pieces.iter().zip(ats) {
                    let name = if p.raw != 0 { "direct_call" } else { p.stencil.stencil().name };
                    sym(at, p.len(), &format!("{kind}:{name}"));
                }
            }
            for &(_, h, at) in &helper_list {
                sym(at, h.stencil().code.len(), h.stencil().name);
            }
            for (at, code, name) in &wrappers {
                sym(*at, code.len(), &format!("wrapper:{name}"));
            }
            perf_map_append(&map);
        }
        // Sizes: with `CLOISON_JIT_LOG=pieces`, the bytes and pieces of each
        // stencil in this code, hot, out-of-line and exits apart, on a line
        // before the compile's `jit` line (`scripts/vs-maglev.sh --pieces`).
        if std::env::var_os("CLOISON_JIT_LOG").is_some_and(|v| v == "pieces") {
            let mut sizes: std::collections::BTreeMap<(&str, String), (usize, usize)> = Default::default();
            let mut add = |kind: &'static str, name: String, len: usize| {
                if len > 0 {
                    let e = sizes.entry((kind, name)).or_default();
                    *e = (e.0 + len, e.1 + 1);
                }
            };
            let name = |p: &Piece| if p.raw != 0 { "direct_call" } else { p.stencil.stencil().name };
            for p in &hot {
                add("hot", name(p).to_string(), p.len());
            }
            for p in stubs.iter().flatten() {
                add("ool", name(p).to_string(), p.len());
            }
            for &(_, h, _) in &helper_list {
                add("ool", h.stencil().name.to_string(), h.stencil().code.len());
            }
            for (_, code, n) in &wrappers {
                add("ool", format!("wrapper:{n}"), code.len());
            }
            for p in exits.iter().flat_map(|(_, s)| s) {
                add("exit", name(p).to_string(), p.len());
            }
            add("ool", "veneers".to_string(), islands.extra());
            let list: Vec<String> = sizes.iter().map(|((kind, n), (len, k))| format!("{kind}:{n}={len}/{k}")).collect();
            eprintln!("pieces {}", list.join(" "));
        }

        // Copy the raw pieces (direct calls) and link them, through veneers
        // where short branches need them.
        let raw_pieces =
            hot.iter().zip(&code_at).chain(stubs.iter().zip(&stub_ats).flat_map(|(s, ats)| s.iter().zip(ats)));
        for (p, &at) in raw_pieces.filter(|(p, _)| p.raw != 0) {
            let code = &raws[p.raw as usize - 1];
            let at = islands.map(at);
            buf[at..at + code.len()].copy_from_slice(code);
        }
        for (k, s, to_cold, to_hot) in &raw_links {
            let (h, c) = (code_at[*k], stub_ats[*s][0]);
            let links = to_cold.iter().map(|&(f, t)| (h + f, c + t)).chain(to_hot.iter().map(|&(f, t)| (c + f, h + t)));
            for (f, t) in links {
                let to = islands.veneer(f).unwrap_or_else(|| islands.map(t));
                reach &= arch::link_raw(buf, islands.map(f), to);
            }
        }
        // Copy the first `len` bytes of `s` to `at` (in the layout without
        // islands) and patch it: register fields of a family template,
        // operands from `p`, continuation and branch target at the given
        // offsets, and the helper of hot piece `key`.
        let mut emit = |s: Instance, len: usize, at: usize, p: &Piece, cont: usize, jump: usize, key: Option<usize>| {
            s.copy_to(&mut buf[islands.map(at)..], len);
            for r in s.stencil().relocs.iter().filter(|r| (r.0 as usize) < len) {
                let value = match r.2 {
                    Sym::HoleImm => p.imm as u32 as u64,
                    // The exits' tail's: the code's own address (see
                    // `direct_exit`).
                    Sym::HoleImm64 if s.stencil().name == "exit_tail" => base,
                    // A cell, or an address in one, that the code embeds
                    // (a folded constant, a callee it checks for, a
                    // prototype's slot): kept alive while the code lives
                    // (see `gc::KeptCells`). Not a number: a modulo's
                    // magic multiplier (`mod_smi_iif`'s ⌈2^64 / k⌉ is
                    // 0x7FFF_C000_7FFF for k = 131,073, where a heap may
                    // well be).
                    // A shape it gives objects is pinned (see `Shape::pinned`),
                    // as a zombie it compares with is (never freed: see
                    // `Vm::free_zombies`).
                    Sym::HoleImm64 | Sym::HoleImm64b => {
                        let v = if r.2 == Sym::HoleImm64 { p.imm64 } else { p.imm64b };
                        let vm = crate::interp::current_vm();
                        if !vm.is_null() {
                            unsafe {
                                if !s.stencil().name.starts_with("mod_smi") {
                                    (*vm).heap.keep(v as usize);
                                }
                                if crate::object::is_shape_address(v as usize) {
                                    crate::object::pin_shape(v as *const Shape);
                                }
                            }
                        }
                        v
                    }
                    Sym::HoleReg => p.reg as u64 * size_of::<Value>() as u64,
                    sym => {
                        let t = place_of(s, sym, p, cont, jump, key).expect("a place in the code");
                        base + islands.map(t) as u64
                    }
                };
                let field = at + r.0 as usize;
                // arm64: a 64-bit hole without a fourth part (`imm64_of!`)
                // holds an address, 48 bits; `imm64_full_of!` has the part.
                if cfg!(target_arch = "aarch64") && r.1 == 268 {
                    let relocs = s.stencil().relocs;
                    let has_g3 = relocs.iter().any(|q| q.0 == r.0 + 4 && q.1 == 269 && q.2 == r.2);
                    assert!(has_g3 || value >> 48 == 0, "64-bit hole {value:#x} past 48 bits");
                }
                // A short branch to a veneer: there, with no addend.
                let (value, addend) = match islands.veneer(field) {
                    Some(v) => (base + v as u64, 0),
                    None => (value, r.3 as i64),
                };
                let at = islands.map(field);
                reach &= arch::patch(&mut buf[at..], r.1 as u32, value, addend, base + at as u64);
            }
        };
        // (In plain loops, as `jobs` gives them: its chain costs.)
        for (k, p) in hot.iter().enumerate() {
            if p.raw != 0 {
                continue;
            }
            let (cont, jump) = hot_targets[k];
            emit(p.stencil, p.len(), code_at[k], p, cont, jump, Some(k));
        }
        for &(k, h, at) in &helper_list {
            let (cont, jump) = hot_targets[k];
            emit(h, h.stencil().code.len(), at, &hot[k], cont, jump, Some(k));
        }
        let cold = stubs.iter().zip(&stub_ats).chain(exits.iter().map(|(_, s)| s).zip(&exit_ats));
        for (seq, ats) in cold {
            for (p, &at) in seq.iter().zip(ats).filter(|(p, _)| p.raw == 0) {
                emit(p.stencil, p.len(), at, p, resolve(p.cont, at + p.len()), 0, None);
            }
        }
        reach &= islands.write(buf);
        // A branch out of reach: the code is dropped. (The shapes it gives
        // objects stay pinned, as code compiled and dropped leaves them.)
        if !reach {
            give_back();
            return None;
        }
        if prefix > 0 {
            for (p, &at) in hot.iter().zip(&hot_at) {
                let name = if p.raw != 0 { "direct_call" } else { p.stencil.stencil().name };
                let at = islands.map(at);
                arch::count_prefix(&mut buf[at..at + prefix], piece_counter(name, p.len()));
            }
        }
        let entry_at = islands.map(entry_at);
        mem.seal();
        JIT_HOT_BYTES.fetch_add(main_len as u64, std::sync::atomic::Ordering::Relaxed);
        JIT_OOL_BYTES.fetch_add(ool_len as u64, std::sync::atomic::Ordering::Relaxed);
        JIT_EXIT_BYTES.fetch_add(exit_len as u64, std::sync::atomic::Ordering::Relaxed);
        JIT_BYTES.fetch_add(len as u64, std::sync::atomic::Ordering::Relaxed);
        let ret = returned(insns, &ins, false);
        if !root.is_null() {
            root.live().ret_hint.set(Ty::of_result(ret));
        }
        let code = JitCode {
            mem,
            entry: entry_at,
            main_len,
            main_end: islands.map(main_len),
            ool_len,
            exit_len,
            len,
            stencils: names.into_iter().flatten().collect::<Vec<_>>().join(" ").into(),
            homes,
            ret,
            self_sites,
            forks,
            snap: None,
            kept: if cur.is_null() { Default::default() } else { unsafe { (*cur).heap.kept_since(kept_from) } },
            repeat: std::cell::Cell::new(false),
        };
        for &k in &code.self_sites {
            unsafe { (*vm_sites[k].get()).entry = code.entry_addr() };
        }
        Some(code)
    }

    /// Run from the entry point over `regs`, starting with `acc`.
    ///
    /// # Safety
    /// `regs` must cover every register operand, and the code must have been
    /// compiled for the current types of `acc` and `regs`.
    unsafe fn enter(&self, acc: Value, regs: &mut [Value]) -> Outcome {
        let mut exit = NO_EXIT;
        let acc =
            RunMark::run(|| unsafe { call_entry(self.mem.ptr.add(self.entry), acc, regs.as_mut_ptr(), &mut exit) });
        match exit {
            NO_EXIT => Outcome::Return(acc),
            pc => Outcome::Exit { pc: pc as usize, acc },
        }
    }

    /// Debugging: with `CLOISON_JIT_LOG` set, print the stencils of a VM
    /// function's code, entered at bytecode offset `pc`, and its size in
    /// bytes: hot code, out-of-line code, exits, and all of it, alignment
    /// included (`scripts/sizes.sh` and `scripts/vs-maglev.sh` read these).
    /// The function is named `name:line:col` where its source position is
    /// known (see `asm::FunctionDef::line`).
    fn log(&self, function: *const crate::vm::Code, pc: usize) {
        if std::env::var_os("CLOISON_JIT_LOG").is_some() {
            let names: Vec<&str> = self.stencils().collect();
            let f = function.live();
            let name = if f.line == 0 { f.name.clone() } else { format!("{}:{}:{}", f.name, f.line, f.col) };
            eprintln!(
                "jit {} @{pc} ({} hot, {} out-of-line, {} exits, {} bytes): {}",
                name,
                self.main_len,
                self.ool_len,
                self.exit_len,
                self.len,
                names.join(" ")
            );
        }
    }

    /// Share the code, telling the call sites bound to it where it is.
    fn into_rc(self) -> Rc<JitCode> {
        let code = Rc::new(self);
        ALIVE.with(|a| a.borrow_mut().1.insert(Rc::as_ptr(&code)));
        if let Some(snap) = &code.snap {
            for &k in &code.self_sites {
                unsafe { (*snap.sites[k].get()).self_code = Rc::as_ptr(&code) };
            }
        }
        code
    }

    /// The address to call the code at (see `call_direct`).
    fn entry_addr(&self) -> u64 {
        self.mem.ptr as u64 + self.entry as u64
    }

    /// The hot machine code, for inspection.
    pub fn main_code(&self) -> &[u8] {
        &self.code()[..self.main_end]
    }

    /// All its machine code: hot, cold and wrappers.
    fn code(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.mem.ptr, self.len) }
    }
}

// ---- Driver ----

/// Counters, for tests and benchmarks.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct JitStats {
    pub compiles: u32,
    pub exits: u32,
    /// Interpreter runs that tiered up into JIT code at a loop header (in
    /// a VM: entries into compiled code at one, for tests).
    pub osr_entries: u32,
    /// Runs (or parts of runs) spent in the interpreter.
    pub interp_runs: u32,
    /// Times an entry point became megamorphic and its versions were
    /// replaced by one generalized version.
    pub generalizations: u32,
    /// Times the function was lowered again (`refresh`).
    pub lowers: u32,
    /// Times its compiled code was retired at a collection: idle, or
    /// referring to a cell nothing else reached (`retire_functions`).
    pub retirements: u32,
    /// Compilations that repeated an earlier one, not counted in
    /// `compiles` (see `JitFunction::note_repeat`).
    pub repeats: u32,
    /// Every compilation of a VM function, repeats and retired ones
    /// included: what tells a call site its callee compiled again.
    pub compilations: u32,
    /// Entries (in a VM) that found no compiled code to run
    /// (`VmRun::NotCompiled`), left to the interpreter: refused, out of
    /// compilations with no version that fits, or short of native stack.
    pub refused: u32,
}

/// When to tier up from the interpreter. The default: 1000 loop back edges
/// or 10 calls. At the interpreter's ~16 cycles per loop iteration, 1000
/// iterations cost a few µs, less than compiling a small function.
#[derive(Clone, Copy, Debug)]
pub struct Tiering {
    /// Loop back edges run in the interpreter, over the function's lifetime,
    /// before compiling at the loop header.
    pub back_edges: i64,
    /// Calls run in the interpreter before compiling at entry.
    pub calls: u32,
}

impl Default for Tiering {
    fn default() -> Tiering {
        Tiering { back_edges: 1000, calls: 10 }
    }
}

/// Whether value `v` fits a version's entry type `t` (see [`Fit`]).
#[inline(always)]
fn fits_value(t: Ty, v: Value) -> bool {
    match t {
        Ty::Bot => false,
        Ty::Any => true,
        Ty::I32 => v.is_int32(),
        Ty::F64 => v.is_double(),
        Ty::Obj(s) => v.is_cell() && unsafe { *(v.to_bits() as *const u64) } == s,
        // A shape extending it fits too, as in `version` (an object of
        // a subclass, say); missing it sent each call of EarleyBoyer's
        // `one_way_unify1_nboyer` through `version`.
        Ty::Ext(s) => {
            v.is_cell() && {
                let shape = unsafe { *(v.to_bits() as *const u64) };
                shape == s || unsafe { extends(shape as *const Shape, s as *const Shape) }
            }
        }
    }
}

/// A version and what live values entering it must fit (see
/// `JitFunction::fitting_version`): the accumulator's type if checked, and
/// the checked registers' types but `Any`.
struct Fit {
    code: Rc<JitCode>,
    acc: Option<Ty>,
    regs: Box<[(u8, Ty)]>,
}

/// Debugging: with `CLOISON_KEYED` set, keyed loads print their feedback
/// and the cases selection gives them (read once: at every selection, the
/// environment's lock and search were 0.2% of compiling Box2D).
fn keyed_log() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("CLOISON_KEYED").is_some())
}

/// Versions an entry of a function lowered to `n` instructions keeps
/// before going wide: fewer for large functions, each compilation of which
/// costs about their size (see [`max_compiles`]).
fn max_versions(n: usize) -> usize {
    let b = budget();
    if n >= 4 * b.size {
        1
    } else if n >= b.size {
        2.min(b.versions)
    } else {
        b.versions
    }
}

/// How much compiling a function gets: its compilations
/// ([`max_compiles`]), the size past which it gets fewer, the versions an
/// entry keeps ([`max_versions`]), and the calls a spent function's start
/// waits for its reserved compilation ([`JitFunction::spent`]). Read once:
/// from `CLOISON_JIT_COMPILES`, `CLOISON_JIT_COMPILE_SIZE`,
/// `CLOISON_JIT_VERSIONS` and `CLOISON_JIT_RESERVE_CALLS` at run time,
/// else as they were set when building, else the defaults.
#[derive(Clone, Copy, Debug)]
struct Budget {
    compiles: u32,
    size: usize,
    versions: usize,
    reserve: u32,
    /// A function out of compilations still hot gets `regrants` more, one
    /// after `regrant_calls` calls interpreted (or loop entries refused,
    /// or exits), twice as many before each next (`CLOISON_JIT_REGRANTS`,
    /// `CLOISON_JIT_REGRANT_CALLS`; see [`JitFunction::regrant`]).
    regrants: u32,
    regrant_calls: u32,
}

fn budget() -> &'static Budget {
    static B: std::sync::OnceLock<Budget> = std::sync::OnceLock::new();
    B.get_or_init(|| {
        let var = |name: &str, built: Option<&'static str>, default: u32| {
            std::env::var(name)
                .ok()
                .or(built.map(str::to_string))
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(default)
        };
        Budget {
            compiles: var("CLOISON_JIT_COMPILES", option_env!("CLOISON_JIT_COMPILES"), 32).max(1),
            size: var("CLOISON_JIT_COMPILE_SIZE", option_env!("CLOISON_JIT_COMPILE_SIZE"), 400).max(1) as usize,
            versions: var("CLOISON_JIT_VERSIONS", option_env!("CLOISON_JIT_VERSIONS"), 4).max(1) as usize,
            reserve: var("CLOISON_JIT_RESERVE_CALLS", option_env!("CLOISON_JIT_RESERVE_CALLS"), 1000),
            regrants: var("CLOISON_JIT_REGRANTS", option_env!("CLOISON_JIT_REGRANTS"), 8),
            regrant_calls: var("CLOISON_JIT_REGRANT_CALLS", option_env!("CLOISON_JIT_REGRANT_CALLS"), 10_000)
                .clamp(1, i32::MAX as u32),
        }
    })
}

/// A bytecode function run through the JIT.
///
/// Code is compiled for an entry point (an instruction) and the types of the
/// values live there. Entry types are facts, not speculation: inside the
/// region types only widen, and edges get conversions. The only speculation
/// is that int32 arithmetic doesn't overflow. When it does, the stencil
/// side-exits before the instruction; the driver records the instruction as
/// widened (it will produce a double), invalidates all versions, recompiles
/// for entry at that instruction with the current types, and resumes there.
///
/// **Versions** (milestone 4). Compiled code is cached per entry point,
/// keyed by its entry types with dead registers ignored. A version fits a
/// later entry if every live value's type is the same or narrower (an int32
/// where it expects a double is converted, in the register file, before
/// entering; JS numbers are just numbers). This check in the driver replaces
/// entry guards. After [`Budget::versions`] (4) versions at one entry point (fewer
/// in large functions: [`max_versions`]), it is megamorphic: one version
/// for the join of all types seen replaces them.
///
/// **Tiering** (the default; see [`Tiering`]). The function starts in the
/// interpreter. Loop opcodes count back edges; when the budget runs out, the
/// interpreter leaves at the loop header (on-stack replacement) and the run
/// continues in code compiled there. After enough calls, later calls start
/// in JIT code. [`JitFunction::eager`] compiles on entry instead.
/// The instructions reachable from an entry instruction `entry`, which
/// registers are live into each and whether `acc` is; and which registers
/// and whether `acc` are live at `entry` itself.
struct EntryLive {
    reach: Vec<bool>,
    regs: RegSets,
    acc: Vec<bool>,
    acc_at_entry: bool,
    at_entry: Vec<bool>,
    /// The registers of `at_entry`, in order (an entry checks only these).
    live_list: Vec<u8>,
    /// Of `at_entry`, those compiled code reads (see [`reg_read_in`]).
    read_at_entry: Vec<bool>,
}

impl EntryLive {
    fn new(insns: &[Insn], entry: usize, nregs: usize, frames: &[FrameRegs]) -> EntryLive {
        let reach = reachable(insns, entry);
        let regs = reg_live_in(insns, &reach, nregs, frames);
        let acc = acc_liveness(insns, &reach).0;
        let at_entry: Vec<bool> = (0..nregs).map(|r| rs_has(&regs[entry], r)).collect();
        let live_list = (0..nregs).filter(|&r| at_entry[r]).map(|r| r as u8).collect();
        let read = reg_read_in(insns, &reach, nregs);
        let read_at_entry = (0..nregs).map(|r| rs_has(&read[entry], r)).collect();
        let regs = RegSets::pack(&regs);
        EntryLive { read_at_entry, acc_at_entry: acc[entry], at_entry, live_list, reach, regs, acc }
    }
}

pub struct JitFunction {
    code: Vec<u8>,
    /// The lowered instructions (shared with the [`Snapshot`]).
    insns: Rc<[Insn]>,
    nregs: usize,
    opts: Options,
    widened: HashSet<usize>,
    /// Compiled versions per entry instruction, with their entry types.
    versions: HashMap<usize, Vec<(TypeState, Rc<JitCode>)>>,
    /// Per entry (its bytecode offset, kept across lowerings): the join of
    /// the types its versions took when it went megamorphic, which its
    /// versions since take (see `version`).
    wide: HashMap<usize, TypeState>,
    /// Liveness for entering at an instruction, which compiling there
    /// uses too.
    live_at: HashMap<usize, Rc<EntryLive>>,
    /// The most recently used version: (entry instruction, index).
    last: Option<(usize, usize)>,
    /// Per entry's bytecode offset, its versions' checks for
    /// `fitting_version` (built there; emptied when versions change). A
    /// list: a few entries, searched at every entry into compiled code,
    /// which a hash costs more for.
    fits: std::cell::RefCell<Vec<(usize, Rc<[Fit]>)>>,
    /// Its compilations counted after its first retirement by a
    /// collection ([`JitFunction::retire`]): each later one goes back to
    /// it.
    retired_base: Option<u32>,
    /// Entered through the runtime, or a call site bound to it, since the
    /// last full collection; the full collections since it last was; and
    /// those after which the calls into it are unbound, if not the
    /// default (see [`age_functions`]).
    used: std::cell::Cell<bool>,
    idle: u8,
    patience: u8,
    tiering: Option<Tiering>,
    /// Back edges left before tiering up, and calls so far.
    back_edges_left: i64,
    calls: u32,
    pub stats: JitStats,
    /// A compilation of it took more than [`code_limit`] bytes, or had a
    /// branch out of reach: it runs in the interpreter from then on.
    too_large: bool,
    /// For a function of a VM program (see [`JitFunction::for_vm`]).
    vm: Option<Box<VmState>>,
}

/// The decoded instructions the JIT caches before it ages them (see
/// [`Caches::age`]): about 5 MB.
const DECODED_AGED: usize = 1 << 16;

/// After this many compilations in one run, finish in the interpreter.
const MAX_COMPILES: u32 = 16;

/// A function's decoded instructions, with accumulator liveness after each
/// and whether each is in a loop (between a backward jump and its target).
type Decoded = Rc<(Vec<Insn>, Vec<bool>, Vec<bool>)>;

/// What the JIT keeps for a function in VM frames.
// The call sites are boxed: compiled code holds their addresses.
#[allow(clippy::vec_box)]
/// What lowering works out about functions' bytecode (which doesn't
/// change), kept by the VM for every function's lowerings (see
/// `Vm::jit_caches`).
#[derive(Default)]
pub(crate) struct Caches {
    /// Code call sites were bound to before, kept alive (see
    /// `CallSite::bind`).
    // gc: kept jit_words; pruned free_retired, drop_retired_of
    retired: Vec<Rc<JitCode>>,
    /// Direct calls' exits that left one of them (for tests).
    retired_exits: std::cell::Cell<u32>,
    /// Decoded code of functions inlined, with accumulator liveness after
    /// each instruction.
    // gc: pruned forget
    decoded: HashMap<*const crate::vm::Code, Decoded>,
    /// Those not asked for since the last full collection, which the next
    /// one drops (see [`Caches::age`]).
    // gc: pruned forget
    decoded_old: HashMap<*const crate::vm::Code, Decoded>,
    /// Per callee of a direct call, its registers live at entry (see
    /// [`Lowering::entry_live`]).
    // gc: pruned forget
    entry_live: HashMap<*const crate::vm::Code, Rc<Vec<bool>>>,
    /// Per function inlined, its registers live into each instruction as
    /// the interpreter runs it, by bytecode offset (see [`interp_live`]).
    // gc: pruned forget
    pc_live: HashMap<*const crate::vm::Code, Rc<PcLive>>,
    /// Per function, the registers live into each of its instructions, in
    /// its own frame, its handlers' reads included (see
    /// [`Lowering::dead_after`]).
    // gc: pruned forget
    reg_live: HashMap<*const crate::vm::Code, Rc<RegSets>>,
    /// Per (function, upvalue), whether code may assign the variable (see
    /// [`variable_assigned`]); per function, what that reads of its
    /// bytecode ([`bytecode_facts`]), and of a stub's
    /// ([`lazy_writes`]); per function, its registers only ever set to one
    /// int32 ([`smi_registers`]). (Here, the functions pinned: a freed
    /// one's address may be another's.)
    // gc: pruned forget
    assigned: HashMap<(*const crate::vm::Code, usize), bool>,
    // gc: pruned forget
    facts: HashMap<*const crate::vm::Code, Rc<(bool, Vec<usize>)>>,
    // gc: pruned forget
    lazy_writes: HashMap<*const crate::vm::Code, Option<Rc<Vec<usize>>>>,
    // gc: pruned forget
    smis: HashMap<*const crate::vm::Code, Rc<Vec<Option<i32>>>>,
}

impl Caches {
    /// Direct calls' exits that left a version retired meanwhile.
    pub(crate) fn retired_exits(&self) -> u32 {
        self.retired_exits.get()
    }

    /// Forget what was found of the codes `gone`, freed (their addresses
    /// then others').
    pub(crate) fn forget(&mut self, gone: &HashSet<*const crate::vm::Code>) {
        self.decoded.retain(|c, _| !gone.contains(c));
        self.decoded_old.retain(|c, _| !gone.contains(c));
        self.entry_live.retain(|c, _| !gone.contains(c));
        self.pc_live.retain(|c, _| !gone.contains(c));
        self.reg_live.retain(|c, _| !gone.contains(c));
        self.assigned.retain(|(c, _), _| !gone.contains(c));
        self.facts.retain(|c, _| !gone.contains(c));
        self.lazy_writes.retain(|c, _| !gone.contains(c));
        self.smis.retain(|c, _| !gone.contains(c));
    }

    /// The versions retired of the functions `gone`, freed: none runs (a
    /// frame running one keeps its function, see `mark_referenced_codes`),
    /// but versions calling each other, or one its own snapshot's call site
    /// is bound to, would hold each other for good (see `free_retired`;
    /// the review of #39). Their call sites unbound, they go.
    pub(crate) fn drop_retired_of(&mut self, gone: &HashSet<*const crate::vm::Code>) {
        let of =
            |c: &Rc<JitCode>| c.snap.as_ref().is_some_and(|s| s.frames.first().is_some_and(|f| gone.contains(&f.code)));
        for c in self.retired.iter().filter(|c| of(c)) {
            c.drop_targets();
        }
        self.retired.retain(|c| !of(c));
    }

    /// Every version retired, its call sites unbound (the VM dropped: see
    /// `Vm::drop`).
    pub(crate) fn drop_all_retired(&mut self) {
        for c in &self.retired {
            c.drop_targets();
        }
        self.retired.clear();
    }

    /// The JIT found something of `code` (decoded it): during a lowering,
    /// one it may have taken (see [`compiling`]).
    pub(crate) fn has(&self, code: *const crate::vm::Code) -> bool {
        self.decoded.contains_key(&code) || self.decoded_old.contains_key(&code)
    }

    /// At a full collection: the decodings no lowering asked for since the
    /// one before are dropped (TypeScript kept 25 MB of them, most for
    /// functions inlined once), once they are many: a small program
    /// collecting often would decode the same few again and again
    /// (EarleyBoyer, 2% slower). Not during a lowering, which may be
    /// inlining a code only its decoding keeps (see [`Caches::has`]).
    pub(crate) fn age(&mut self) {
        let insns = |m: &HashMap<_, Decoded>| m.values().map(|d| d.0.len()).sum::<usize>();
        if !compiling() && insns(&self.decoded) + insns(&self.decoded_old) >= DECODED_AGED {
            self.decoded_old = std::mem::take(&mut self.decoded);
        }
    }

    /// Function `code`'s registers live into each instruction as the
    /// interpreter runs it, by bytecode offset (see [`bytecode_live`]).
    fn pc_live(&mut self, code: *const crate::vm::Code) -> Rc<PcLive> {
        if let Some(l) = self.pc_live.get(&code) {
            return l.clone();
        }
        let d = self.decoded(code);
        let live = unsafe {
            bytecode_live(&(*code).bytecode, &d.0, &(*code).closures, &(*code).handlers, (*code).nparams as usize)
        };
        let pcs: Box<[u32]> = d.0.iter().map(|i| i.pc as u32).collect();
        debug_assert!(pcs.is_sorted());
        let l = Rc::new(PcLive { pcs, sets: RegSets::pack(&live) });
        self.pc_live.insert(code, l.clone());
        l
    }

    /// The registers function `code` may read before writing them, when
    /// called: those a direct call must set (`this`, the parameters, and
    /// locals read as `undefined`).
    fn entry_live(&mut self, code: *const crate::vm::Code) -> Rc<Vec<bool>> {
        if let Some(l) = self.entry_live.get(&code) {
            return l.clone();
        }
        let first = self.pc_live(code).get(0).unwrap_or([0; 4]);
        let nregs = code.live().nregs as usize;
        let l: Rc<Vec<bool>> = Rc::new((0..nregs).map(|r| rs_has(&first, r)).collect());
        self.entry_live.insert(code, l.clone());
        l
    }

    /// Function `code` decoded, with accumulator liveness after each
    /// instruction.
    fn decoded(&mut self, code: *const crate::vm::Code) -> Decoded {
        if let Some(d) = self.decoded_old.remove(&code) {
            self.decoded.insert(code, d);
        }
        self.decoded
            .entry(code)
            .or_insert_with(|| {
                let mut insns = decode(unsafe { &(*code).bytecode }, true);
                // (`arguments` reads the parameters' registers in a frame
                // a tail call reused: see `reg_live_in_reads`.)
                for i in insns.iter_mut().filter(|i| i.op == Op::CreateArguments) {
                    i.imm = code.live().nparams as i32;
                }
                let live = acc_liveness(&insns, &vec![true; insns.len()]).1;
                // Each backward jump's range, by differences.
                let mut d = vec![0i32; insns.len() + 1];
                for (b, j) in insns.iter().enumerate() {
                    if j.jumps() && j.target <= b {
                        d[j.target] += 1;
                        d[b + 1] -= 1;
                    }
                }
                let mut depth = 0;
                let in_loop = d[..insns.len()]
                    .iter()
                    .map(|&x| {
                        depth += x;
                        depth > 0
                    })
                    .collect();
                Rc::new((insns, live, in_loop))
            })
            .clone()
    }
}

struct VmState {
    /// The function's code, and the VM.
    root: *const crate::vm::Code,
    vm: *mut crate::vm::Vm,
    /// How many instructions the function decodes to (`JitFunction::insns`
    /// holds the lowered ones).
    root_len: usize,
    /// The current lowering (see [`lower`]): per instruction its inline
    /// cache's contents, the frames, their feedback, the runtime call
    /// sites, and where inlined frames' registers start.
    props: Props,
    polys: Vec<Cases>,
    fbs: Vec<Feedback>,
    snap: Rc<Snapshot>,
    inline_base: usize,
    direct_base: usize,
    /// The lowering needs redoing: compiled code exited (its caches may
    /// have changed since), or it was never done. Entries otherwise skip
    /// it, which matters for functions entered at every call.
    dirty: bool,
    /// The prototype epoch the versions were compiled under
    /// (`Vm::jit_proto_epoch`): the prototypes their lookups went through
    /// keep their shapes, so slot addresses, while it holds.
    epoch: u32,
    /// The field epoch they were compiled under: the field types they
    /// assume hold until it changes.
    field_epoch: u32,
    /// Per instruction origin (code, bytecode offset), as the interpreter
    /// sees it: int32 operations that overflowed, exits at property
    /// accesses (past [`MAX_PROPERTY_EXITS`] given up), and exits at the
    /// guard of an inlined call (past it, the call isn't inlined). In
    /// `widened` too: calls whose result failed its predicted type's check
    /// (no prediction since).
    widened: HashSet<(usize, usize)>,
    property_exits: HashMap<(usize, usize), u32>,
    callee_exits: HashMap<(usize, usize), u32>,
    /// Those of `callee_exits` at a call whose only guards leaving there
    /// check its receiver is an object (see [`Lowering::guard_this`]).
    this_exits: HashMap<(usize, usize), u32>,
    /// Exits through a bail per entry; past [`MAX_BAIL_EXITS`] the entry is
    /// left to the interpreter. Those in an inlined frame count instead
    /// per call site (its parent's code and the call's offset) and
    /// instruction of the callee (code, bytecode offset), with the
    /// `entries` at the last: [`MAX_INLINE_BAILS`] of them, each within
    /// [`INLINE_BAIL_WINDOW`] entries of the one before, and the site goes
    /// into `no_inline`, not inlined anymore.
    bail_exits: HashMap<usize, u32>,
    inline_bails: HashMap<(usize, usize, usize, usize), (u32, u32)>,
    no_inline: HashSet<(usize, usize)>,
    /// Entries into compiled code (`vm_prepare_fast`, `vm_prepare`),
    /// wrapping.
    entries: u32,
    /// Out of compilations (`spent`): call entries since, and those that
    /// failed, exiting or fitting no version (see `JitFunction::late_miss`).
    spent: bool,
    /// The loads made calls, by (code, offset) (see [`Lowering::via_call`]).
    via_calls: HashSet<(usize, usize)>,
    late: (u32, u32),
    /// Compilations granted to a function out of them (see
    /// [`JitFunction::regrant`]), the budget's cap raised so, and the loop
    /// entries refused and exits since the last one (see
    /// [`JitFunction::refused`]).
    regrants: u32,
    extra: u32,
    refused: u32,
    /// The calls the interpreter counts down for a regrant now (see
    /// [`JitFunction::regrant_calls_left`]).
    calls_waited: u32,
    /// What each compilation so far compiled (see
    /// [`JitFunction::note_repeat`]), those not charged as repeats, and
    /// whether the current lowering was made after the epochs moved (not
    /// after an exit only).
    compiled: HashSet<u64>,
    repeats: u32,
    epoch_moved: bool,
    /// Exits at instructions compiled code doesn't run, other than calls
    /// (see `vm_finish`).
    bails: u32,
    /// Exits after a call that threw or moved the code's epoch (see
    /// `vm_finish`).
    call_exits: u32,
    no_entry: HashSet<usize>,
    /// Calls whose result their prediction missed (see `vm_finish`).
    bad_results: u32,
    /// Call entries left to the interpreter after a property or callee
    /// exit ([`COOL_ENTRIES`]), letting inline caches settle before the
    /// function is lowered again.
    cool: u32,
    /// The function's inline-cache misses (`Code::ic_misses`) when the
    /// cooling window began, and how many times it was extended: a window
    /// in which the caches missed again is followed by another, longer
    /// one (up to [`MAX_SETTLE`] times), so code is compiled again once
    /// its feedback settles.
    settle_mark: u32,
    settles: u32,
    /// Coolings so far: each one is longer ([`cooling`]).
    coolings: u32,
    /// Warm or hot, and for warm, what is left before hot (its heat):
    /// calls and loop back edges, counted down by warm code at its start
    /// and its loop headers (`tier_count`), at a stable address.
    tier: Tier,
    heat: Box<i64>,
    /// Whether the first compile chose the tier (see `inlining_pays`).
    classified: bool,
    /// Per upvalue of the function, whether it held an int32 when a frame
    /// first entered compiled code (its loads are speculated to give
    /// one); empty till then.
    int_upvalues: Vec<bool>,
    /// The function object that frame ran (its upvalues' cells), recorded
    /// then too: the only one there is if its code made one closure (see
    /// [`Lowering::constant_upvalue`]).
    root_func: *mut Object,
}

impl VmState {
    /// The compilations it gets: [`max_compiles`], and any granted after.
    fn max_compiles(&self) -> u32 {
        max_compiles(self.root_len) + self.extra
    }

    /// Whether the call at `pc` of `code` is no longer inlined: its
    /// callee's inlined frame bailed there too often (see `vm_finish`).
    fn uninlined(&self, code: *const crate::vm::Code, pc: usize) -> bool {
        self.no_inline.contains(&(code as usize, pc))
    }

    /// For compiling warm code, its heat's address; 0 when hot.
    fn heat_addr(&self) -> u64 {
        match self.tier {
            Tier::Warm => &raw const *self.heat as u64,
            Tier::Hot => 0,
        }
    }
}

/// Whether the function `code` calls or constructs, as its inline caches
/// recorded, a function small enough to inline and without loops: what
/// hot code does better than warm code (a method or constructor call costs
/// tens of times what its inlined body does). Calls to functions that loop
/// gain little from being inlined: warm code calls their code directly.
unsafe fn inlining_pays(code: *const crate::vm::Code) -> bool {
    let c = code.live();
    let ics: *const crate::vm::Ic = c.ics().as_ptr().cast();
    decode(&c.bytecode, true).iter().any(|i| {
        // (Not a `PushLiteral`'s call, which has no cache: `Insn::native`.)
        if i.bail || i.native != 0 || !matches!(i.op, Op::Call | Op::CallUndefined | Op::Construct) {
            return false;
        }
        let fo = unsafe { (*ics.add(i.ic as usize * crate::vm::IC_WAYS)).holder };
        if fo.is_null() || unsafe { Obj::from_ptr(fo) }.class() != crate::object::Class::Function {
            return false;
        }
        let callee = decode(unsafe { &(*Obj::from_ptr(fo).code()).bytecode }, true);
        let loops = callee.iter().enumerate().any(|(k, j)| j.jumps() && j.target <= k);
        callee.len() <= MAX_INLINE_INSNS && !loops
    })
}

/// How a function in VM frames is compiled, with the warm tier on
/// (`Vm::set_warm_tier`, `CLOISON_WARM`; off by default). **Warm**: the
/// function alone (no inlining; direct calls only into code compiled
/// already), its start and loop headers counting down its heat
/// ([`HOT_HEAT`], `tier_count`). **Hot**: everything (inlining, direct
/// calls, constant folding and checks moved out of loops, scalar
/// replacement, registers sharing slots). A function starts hot if
/// inlining is what hot code would bring ([`inlining_pays`]), else warm;
/// warm code running out of heat leaves at its start or a loop header, and
/// the run continues there in hot code (`vm_run`).
///
/// Off by default: on the microbenchmarks every function ends hot, so a
/// warm stage adds a compile and slower code before it (83 +6%, 30 +6%,
/// 68 +4%; 91 -5%). It is for code that is called often enough to compile
/// but never gets hot.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tier {
    Warm,
    Hot,
}

const HOT_HEAT: i64 = 1_000;

const MAX_PROPERTY_EXITS: u32 = 4;
/// Exits at a named or keyed access after which it is given up, through
/// the runtime's megamorphic table (`Prop::Runtime`). Sooner than a global
/// load or store, which given up bails at each run (it has no runtime
/// path): at [`MAX_PROPERTY_EXITS`] there, Snap!'s `copy` left 427,000
/// times at a `LdaGlobal` given up at two. Each exit costs a lowering, a
/// compilation and a cooling (see `cooling`); a function whose receivers
/// come in many shapes (TiddlyWiki's parsers, MathJax's base class
/// constructors, one shape for each subclass) left four times at each of
/// its accesses, out of compilations before its feedback had settled.
/// Measured (instructions, against four): TiddlyWiki -3.4%, Sass -1.2%,
/// Excalidraw -0.9%, MathJax -0.7%, 15 web apps -0.5% geomean; Octane
/// TypeScript -3.3%, PdfJS -1.2%.
const RUNTIME_ACCESS_EXITS: u32 = 2;
/// Exits at a named load given up on (through the runtime, which leaves
/// at a bytecode getter), counted with those before, after which it is a
/// call (see `Lowering::via_call`).
const VIA_CALL_EXITS: u32 = MAX_PROPERTY_EXITS + 16;
/// Exits at a named load after which its misses go through the runtime
/// and compiled code goes on (`Insn::soft`), short of giving it up.
const SOFT_EXITS: u32 = 1;
const MAX_BAIL_EXITS: u32 = 3;
/// Bails at one instruction of a callee's inlined frame after which the
/// call site it was inlined at isn't inlined anymore, if each came within
/// [`INLINE_BAIL_WINDOW`] entries of the one before (see `vm_finish`).
const MAX_INLINE_BAILS: u32 = 3;
const INLINE_BAIL_WINDOW: u32 = 64;
/// See `vm_finish`.
const MAX_LATE_EXITS: u32 = 16;
/// A loop entry refused counts as this many calls towards a regrant (see
/// [`JitFunction::regrant`]): it follows 1,000 back edges interpreted
/// (`TIER_BACK_EDGES`).
const LOOP_REGRANT_WEIGHT: u32 = 10;

/// The compilations a function lowered to `n` instructions gets, in VM
/// frames over the program's run: up to [`Budget::compiles`] (32), fewer
/// past [`Budget::size`] (400) instructions, as each
/// costs about its size (at least 4). A large function whose feedback
/// keeps changing (TypeScript's scanner and emitter, which compiling
/// functions with upvalues made eligible) otherwise compiles 32 times.
/// Measured (scores against no limit): TypeScript +7%, zlib +9%, Box2D
/// +21%, Mandreel +15%, DeltaBlue and GameBoy unchanged; with 200, zlib
/// and GameBoy lost half.
fn max_compiles(n: usize) -> u32 {
    let b = budget();
    (b.compiles as usize * b.size / n.max(1)).clamp(4.min(b.compiles as usize), b.compiles as usize) as u32
}
/// Inlining limits: nesting, and the callee's size in instructions.
const MAX_INLINE_DEPTH: usize = 2;
/// Registers past a frame's own for a getter or setter called, not
/// inlined (see [`Lowering::accessor`]): the function, `this`, the value.
const ACCESSOR_EXTRA: usize = 3;
const MAX_INLINE_INSNS: usize = 64;
/// Bytecode instructions a lowering inlines at call sites outside loops
/// (small leaves aside): past it, those calls stay calls (direct ones,
/// cheap now). Inlined chains of polymorphic methods outside loops were
/// most of DeltaBlue's compiled code (833 KB, 5.4 KB per compile; 66 of
/// its 74 ms for 10 runs went to compiling). Measured (perf.sh --ab):
/// 87 -48%, 85 -27%, 71 -8%; 91 +4%, 80 and 82 +2%. Without exempting
/// calls in loops, 80 lost 80%; 60 cost 91 17%.
const INLINE_BUDGET: usize = 80;
/// Functions inlined at any depth: at most this long, with the small
/// leaves they call (see `Lowering::small_leaf`).
const MAX_LEAF_INSNS: usize = 16;

/// A frame of compiled code: frame 0 is the function itself, the others
/// functions inlined into it (see [`lower`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct InlineFrame {
    /// Inlined for `new`: the interpreter's frame for it, if it exits
    /// there, is a `new` one (its `Return` gives `this`).
    construct: bool,
    code: *const crate::vm::Code,
    /// The function object it runs, if known (an inlined frame's callee,
    /// checked): an exit writes it into the frame's header, for its
    /// upvalues.
    func: *mut Object,
    /// Where its registers start, in registers from the compiled frame's.
    base: usize,
    parent: usize,
    /// The call (or accessor's access) in the parent that it was inlined
    /// for, and where the parent resumes after it, in its bytecode.
    call_pc: usize,
    ret_pc: usize,
    /// The call's arguments: the first one's register (renamed into the
    /// compiled frame) and their count, for the callee's `arguments`.
    args: (u8, u8),
    /// Registers past its own: for a function passing its arguments on,
    /// the window of that call, made an ordinary one (see `emit_frame`).
    extra: u8,
    /// The last pc where it finds its arguments through its header, if
    /// any ([`frame_args_upto`]).
    frame_args: Option<usize>,
    /// Its `arguments` kept the array of its call's arguments: the
    /// registers holding it (see [`Lowering::array_arguments`]).
    array_args: Option<ArgsRegs>,
}

/// The registers of an inlined frame (its own numbering) that hold its
/// `arguments`, kept an array: an exit makes it an arguments object in
/// those the interpreter reads ([`materialize`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct ArgsRegs {
    regs: [u8; 4],
    n: u8,
}

impl ArgsRegs {
    fn has(&self, r: usize) -> bool {
        self.regs[..self.n as usize].iter().any(|&x| x as usize == r)
    }
}

/// Where the registers of frames inlined into `f` start: past its own
/// (and their `extra`) and a header.
fn frame_end(f: &InlineFrame) -> usize {
    f.base + f.code.live().nregs as usize + f.extra as usize + interp::HEADER
}

/// A call compiled code makes (`call` and `call_direct` stencils): `op`'s
/// operands, renamed into the compiled frame, and where a callee's frame
/// goes. A direct call's goes past every register the compiled code uses
/// (`place_direct_frames`); a call through the runtime's past the calling
/// frame's registers only (`frame_end`), over registers the compiled code
/// uses beyond them that no value lives in across a call: split
/// temporaries, the scratch register, accessor windows, spare hoisted
/// loads (`hoist_loads` keeps none in a loop with a runtime call) and
/// direct calls' frames. For a direct call,
/// the callee's compiled entry and what `call_direct` checks before calling
/// it: the first fields, which it reads (`layout::DirectSite`, checked
/// against them below).
#[repr(C)]
pub(crate) struct CallSite {
    /// Entry address of the callee's compiled code; 0: always call through
    /// the runtime.
    entry: u64,
    /// The function compiled: the callee register must hold it.
    closure: u64,
    /// The callee register's offset in bytes.
    f_off: u64,
    /// Where the callee's compiled frame (registers of its inlined frames
    /// included) ends, in bytes from the caller's registers: it must end
    /// before `stack_end`.
    end_off: u64,
    stack_end: u64,
    /// The VM's native stack limit (see `interp::native_stack_low`).
    native_limit: *const usize,
    /// For `new`: the shape `this` is allocated with, which the callee's
    /// version is bound for (0 if none is known).
    this_shape: u64,
    /// For a direct `new`: what `construct_direct` allocates `this` with.
    ctor: Option<Box<CtorSite>>,
    /// The table of [`Dispatch`] (`dispatch`), which a direct call reads
    /// where its callee isn't the one bound; null without one.
    table: *mut u64,
    vm: *mut crate::vm::Vm,
    op: Op,
    f: usize,
    w: usize,
    argc: usize,
    frame: usize,
    nparams: u32,
    /// Exits of the callee's code at this site: past [`MAX_DIRECT_EXITS`],
    /// calls go through the runtime (`entry` = 0) until the callee is
    /// compiled again (`retry`).
    exits: u32,
    /// When calls went through the runtime for exits: the callee's compile
    /// count then. Once it has compiled since (with the feedback the exits
    /// gave it), the site is bound again (see [`cloison_rt_call`]).
    retry: u32,
    /// The callee's code and compiled version, for a direct call.
    callee: *const crate::vm::Code,
    /// The function making the call (the compiled one, its code inlined
    /// the call's frame): binding relies on what the callee's code took
    /// (`Vm::rely_through`).
    caller: *const crate::vm::Code,
    /// The function the call's inline cache names (bytecode or native), if
    /// any: a call through the runtime predicts its result from it.
    cached: *const crate::vm::Code,
    target: Option<Rc<JitCode>>,
    /// The callee is the function compiled: bound (if at all) to the code
    /// making the call, `self_code`, which `target` can't own.
    self_call: bool,
    self_code: *const JitCode,
    /// Bound to a version (`target` or `self_code`), for good.
    bound: bool,
    /// Unbound as the callee's code went stale (`unbind_calls`): bound
    /// again at the next call, not after the callee's cooling.
    rebind: bool,
    /// For a call to another function: the types of `this` and the
    /// arguments the site was claimed with, by the first caller version
    /// compiled to call directly. Only versions passing the same types may
    /// call directly, as the callee's version is bound for those.
    claim: Option<(Ty, Vec<Ty>)>,
    /// Claimed, but the callee was being compiled (mutual recursion): bind
    /// at a call ([`cloison_rt_call`]).
    pending: bool,
    /// Bound to the callee's code, not one closure of it (`closure` is
    /// the `Code`): a function with upvalues, made anew at each call of
    /// the one making it (`call_direct_code`).
    by_code: bool,
    /// Calls through the runtime of a closure other than the one bound
    /// (see [`Dispatch`]).
    misses: u32,
    /// Calls through the runtime since the site stopped calling directly
    /// (see [`REBIND_WAIT`]).
    waits: u32,
    dispatch: Option<Box<Dispatch>>,
    /// The callee's registers are captured and its call countdown hasn't
    /// run out (see [`Lowering::direct_target`]): binding waits till it
    /// has (calls meanwhile go through the runtime, counting it down).
    wait_hot: bool,
    /// The callee frame's registers the call's setup writes: `this`, the
    /// arguments, and the locals its callee reads before writing them,
    /// `undefined` (see [`Lowering::direct_setup`]). Another callee is
    /// entered from it only if it reads no other at entry (see
    /// [`CallSite::dispatched`]).
    sets: RegSet,
    /// The call's receiver is an object at the call: proven, or guarded
    /// for the callee bound (see [`Lowering::guard_this`]). Another callee
    /// that would box it is entered only then (see
    /// [`CallSite::dispatched`]).
    this_object: bool,
    /// `super(…)` (see [`Insn::superc`]): `new.target` and `this` in the
    /// registers after the callee's (`f`), made through `rt_super`, also
    /// through the runtime.
    superc: bool,
    /// Why the lowering made the call through the runtime, if it did
    /// (`CLOISON_EXITS`' report of calls through the runtime says it).
    why: &'static str,
    /// A `Call` or `CallUndefined` whose cache saw a native (`cached`)
    /// other than `Function.prototype.call` and `apply`: a call of a
    /// function of that code is made directly (`interp::call_native_from_jit`),
    /// without `call_from_jit`'s cases for other callees.
    native: bool,
}

/// A direct call site whose callee varies (gbemu's `OPCODE[op](this)`,
/// 8.3M calls a run through the runtime): sites for the other callees,
/// each bound as the site is (to a version of its callee entered with the
/// types the site was claimed with), found by the callee's address in a
/// table of [`DISPATCH`] (bits 4 and up: see `direct_call`), one per slot.
/// A direct call missing its closure looks there before calling through
/// the runtime, which makes the site for a callee after
/// [`DISPATCH_AFTER`] misses.
struct Dispatch {
    table: [u64; DISPATCH],
    /// The sites, by callee (one each: a slot two callees share points to
    /// the latest's).
    sites: HashMap<u64, Box<std::cell::UnsafeCell<CallSite>>>,
    /// The closures the sites check for, kept while it lives.
    kept: crate::gc::KeptCells,
}

// A dispatch table's slots (`dispatched` in the stencils too).
use crate::layout::{DISPATCH, dispatch_slot};
crate::layout::same_layout!(CallSite, crate::layout::DirectSite:
    entry, closure, f_off, end_off, stack_end, native_limit, this_shape, ctor, table);
const DISPATCH_AFTER: u32 = 8;
/// The callees a dispatching call site binds at most (see
/// `CallSite::dispatched`).
const MAX_DISPATCH_SITES: usize = DISPATCH / 4;

use crate::layout::CtorSite;

/// Whether two lowerings' property operands are the same. An
/// `instanceof`'s cache (`Prop::InstanceOf`) is boxed afresh by each
/// lowering: any two are alike. (Compared by address, every function with
/// an `instanceof` dropped its versions at each lowering: PdfJS's 122 of
/// 313.)
fn same_props(a: &[Prop], b: &Props) -> bool {
    a.len() == b.at.len()
        && (a.iter().enumerate())
            .all(|(k, x)| *x == b[k] || matches!((x, b[k]), (Prop::InstanceOf { .. }, Prop::InstanceOf { .. })))
}

/// Whether two lowerings' instructions are the same. An inlined `new`'s
/// allocation site (`Insn::alloc`) is boxed afresh by each lowering: it is
/// compared by what it allocates.
fn same_insns(a: &[Insn], b: &[Insn]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(x, y)| {
            if x.alloc == y.alloc || x.alloc == 0 || y.alloc == 0 {
                return x == y;
            }
            let (s, t) = unsafe {
                (
                    &*(*(x.alloc as *const std::cell::UnsafeCell<CallSite>)).get(),
                    &*(*(y.alloc as *const std::cell::UnsafeCell<CallSite>)).get(),
                )
            };
            Insn { alloc: 0, ..*x } == Insn { alloc: 0, ..*y }
                && (s.closure, s.this_shape, s.callee) == (t.closure, t.this_shape, t.callee)
                && s.ctor.is_some()
                && s.ctor == t.ctor
        })
}

/// Call entries a function leaves to the interpreter after a property or
/// callee exit (see `VmState::cool`). Measured on DeltaBlue (10 runs): no
/// cooling 101 ms, 50 entries 77, 100 entries 72; doubling it at each new
/// lowering changed little.
const COOL_ENTRIES: u32 = 100;
/// Cooling windows added while a function's caches keep missing (see
/// `VmState::settle_mark`), for functions of at least [`SETTLE_SIZE`]
/// instructions. Measured (scores, against none): pdfjs +8%, TypeScript
/// +1%; for every function, DeltaBlue -2.5% (its methods are small).
const MAX_SETTLE: u32 = 4;
const SETTLE_SIZE: usize = 200;
/// Measured on 87-constraint-solver, whose phases change its types (compile
/// ms; 0: 26.6, 2: 24.5, 4 and 6: 25.5).
const MAX_COOL_SHIFT: u32 = 2;

/// The call entries of a function's next cooling, given how many it has
/// had (`coolings`, counted here): [`COOL_ENTRIES`], doubled at each
/// cooling up to [`MAX_COOL_SHIFT`] times, so a function whose code keeps
/// exiting is compiled again less often. Loop entries don't cool: a loop
/// left to the interpreter costs more than compiling it (87 +27% with
/// them cooling too). None once the function is out of compilations: no
/// new lowering will come to wait for (TypeScript's `innerScan` ran
/// 889,000 calls in the interpreter cooling, 1,600 compiled).
fn cooling(coolings: &mut u32, out_of_compiles: bool) -> u32 {
    if out_of_compiles {
        return 0;
    }
    let n = *coolings;
    *coolings += 1;
    COOL_ENTRIES << n.min(MAX_COOL_SHIFT)
}

/// How many times `callee` has been compiled (0 if it is being compiled
/// now: its state is borrowed), repeats included (`JitStats::compilations`).
fn callee_compiles(callee: *const crate::vm::Code) -> u32 {
    callee.live().jit.try_borrow().ok().and_then(|f| f.as_ref().map(|f| f.stats.compilations)).unwrap_or(0)
}

/// Exits of a direct callee before its call site stops calling directly.
const MAX_DIRECT_EXITS: u32 = 4;

/// Calls a site that stopped calling directly makes through the runtime
/// before it binds again, if its callee hasn't compiled since.
const REBIND_WAIT: u32 = 256;

/// Claim direct-call candidate `site` for a caller version passing `this`
/// and arguments of the types `this` and `args` (the caller's types when
/// compiling: facts, like entry types), and bind it to a version of its
/// callee entered with them; the callee's other live registers hold
/// `undefined`. True if the caller version may call directly:
///
/// - the site is unclaimed, and there is such a version, or the callee is
///   being compiled (mutual recursion: its state is borrowed), so that
///   binding waits for a call (`pending`);
/// - or the site was claimed with the same types.
///
/// False if it was claimed with other types (by another version of the
/// caller), or the callee won't compile: the call then goes through the
/// runtime.
///
/// # Safety
/// `site` must be a live call site of a VM function.
unsafe fn bind_direct(site: *mut CallSite, this: Ty, args: &[Ty]) -> bool {
    let site = unsafe { &mut *site };
    if let Some((t, a)) = &site.claim {
        return *t == this && a == args;
    }
    match unsafe { direct_version(site, this, args) } {
        Version::Ready(code, nregs) => {
            site.bind(code, nregs);
            site.claim = Some((this, args.to_vec()));
            true
        }
        Version::Busy => {
            site.claim = Some((this, args.to_vec()));
            site.pending = true;
            true
        }
        // No version fits now (the callee out of compilations, say), but
        // one may later: claimed, given up as after exits (see
        // `CallSite::give_up`). Through the runtime, a call from this
        // version would never bind: jsnes's `emulate`, 47 million calls
        // so, the site bound for the caller's other versions.
        Version::None if may_bind_later(site.callee) => {
            site.claim = Some((this, args.to_vec()));
            site.give_up();
            true
        }
        Version::None => false,
    }
}

/// Whether `callee`, which no direct call binds to now, may be bound to
/// later: its code isn't too large to compile.
fn may_bind_later(callee: *const crate::vm::Code) -> bool {
    callee.live().jit.try_borrow().ok().is_some_and(|f| f.as_ref().is_some_and(|f| !f.too_large))
}

impl CallSite {
    /// Drop the versions the site and its dispatch table's sites are bound
    /// to (see `JitFunction::unbind_targets`).
    fn drop_targets(&mut self) {
        self.target = None;
        if let Some(d) = &mut self.dispatch {
            for s in d.sites.values_mut() {
                s.get_mut().drop_targets();
            }
        }
    }

    /// The codes the site names: its callee, its caller and the function
    /// its inline cache names, and its dispatch table's sites' (see
    /// [`mark_referenced_codes`]).
    fn each_code(&self, f: &mut dyn FnMut(*const crate::vm::Code)) {
        for c in [self.callee, self.caller, self.cached] {
            if !c.is_null() {
                f(c);
            }
        }
        if let Some(d) = &self.dispatch {
            for s in d.sites.values() {
                unsafe { (*s.get()).each_code(f) };
            }
        }
    }

    /// The site unbound and unclaimed, for a caller version passing other
    /// types than the one that claimed it (see `JitCode::forks`).
    fn fork(&self) -> CallSite {
        CallSite {
            entry: 0,
            ctor: self.ctor.clone(),
            exits: 0,
            target: None,
            self_code: std::ptr::null(),
            bound: false,
            rebind: false,
            claim: None,
            pending: false,
            retry: 0,
            misses: 0,
            waits: 0,
            table: std::ptr::null_mut(),
            dispatch: None,
            ..*self
        }
    }

    /// The site for callee `fv` (a bytecode function other than the one
    /// bound) in its [`Dispatch`], made (pending: bound at once, or once
    /// its callee isn't being compiled) if its slot holds another's.
    ///
    /// # Safety
    /// `fv` must be a live bytecode function; the site bound and claimed.
    unsafe fn dispatched(&mut self, fv: Value) -> &mut CallSite {
        if self.dispatch.is_none() {
            let mut d =
                Box::new(Dispatch { table: [0; DISPATCH], sites: HashMap::default(), kept: Default::default() });
            self.table = d.table.as_mut_ptr();
            self.dispatch = Some(d);
        }
        let fo = crate::object::as_object(fv);
        let callee = unsafe { Obj::from_ptr(fo) }.code();
        // Its frame set up for the callee bound: not for one reading
        // another register at entry (a parameter past the arguments, a
        // local read as `undefined`), which its compiled code would read
        // as an earlier frame left it. (sass's async `call$0`s, one per
        // closure class: their closures captured such locals, a frame
        // header's word, and closing them crashed.) The runtime sets every
        // register.
        // (A stub isn't compiled yet: its registers aren't known. Nor
        // `undefined` in a local an argument past its parameters lands
        // in, nor the other `this` of a callee of other strictness.)
        // Nor one `Lowering::direct_target` would not call directly: one
        // that must run interpreted for more than its handlers (its
        // compiled code exits at once), or that finds its arguments
        // through its frame's header (a rest parameter, `arguments`,
        // passing them on), which a direct call's frame doesn't have: its
        // exit, made into an interpreter frame with no caller, read some
        // other call's.
        if callee.live().lazy.is_some()
            || callee.live().interpreted && !callee.live().catches_only
            || callee.live().frame_args
        {
            return self;
        }
        let live = unsafe { (*self.vm).jit_caches.entry_live(callee) };
        let nparams = callee.live().nparams as usize;
        let strict = |c: *const crate::vm::Code| c.live().strict;
        // (Nor a sloppy callee reading `this` that would get a primitive
        // receiver unboxed: the site's receiver was only guarded to be an
        // object if the callee bound boxed it.)
        let reads_this = live.first() == Some(&true);
        if live.iter().enumerate().any(|(r, &l)| l && (!rs_has(&self.sets, r) || (r > nparams && r <= self.argc)))
            || (self.op == Op::CallUndefined && reads_this && strict(callee) != strict(self.callee))
            || (self.op == Op::Call && reads_this && !strict(callee) && !self.this_object)
        {
            return self;
        }
        // (By code, as the site is, or by closure.)
        let key = if self.by_code { callee as u64 } else { fv.to_bits() };
        let k = dispatch_slot(key);
        let at = unsafe { *self.table.add(k) } as *mut CallSite;
        if !at.is_null() && unsafe { (*at).closure } == key {
            return unsafe { &mut *at };
        }
        // Past as many callees, the others go through the runtime: each
        // one's site keeps it, its closure and its versions, for good (a
        // call of a function made at run time each time kept them all:
        // #35).
        let d = self.dispatch.as_ref().unwrap();
        if d.sites.len() >= MAX_DISPATCH_SITES && !d.sites.contains_key(&key) {
            return self;
        }
        let fork = self.fork();
        let claim = self.claim.clone();
        let (vm, by_code) = (self.vm, self.by_code);
        let d = self.dispatch.as_mut().unwrap();
        let site = d.sites.entry(key).or_insert_with(|| {
            if !by_code {
                unsafe { (*vm).heap.keep_in(&mut d.kept, fo as usize) };
            }
            Box::new(std::cell::UnsafeCell::new(CallSite {
                closure: key,
                callee,
                cached: callee,
                nparams: callee.live().nparams,
                claim,
                pending: true,
                ..fork
            }))
        });
        let at = site.get();
        d.table[k] = at as u64;
        unsafe { &mut *at }
    }

    fn bind(&mut self, code: Rc<JitCode>, nregs: usize) {
        unsafe { (*self.vm).rely_through(self.caller as usize, self.callee as usize) };
        self.entry = code.entry_addr();
        // (The version's own frame: it zeroes its dead registers at entry.)
        let nregs = nregs.max(code.homes.len());
        self.end_off = 8 * (self.frame + nregs + interp::HEADER) as u64;
        // The code bound before may be running: a direct call into it is
        // on the native stack below this rebinding (a pending site bound
        // by `cloison_rt_call` from inside its callee, say). It stays alive
        // with the VM, as dropping it would free code returned into.
        // (Bound again to the same code, after an exit of a callee out
        // of compilations: nothing retired.)
        if let Some(old) = self.target.replace(code)
            && !self.target.as_ref().is_some_and(|c| Rc::ptr_eq(c, &old))
        {
            unsafe { (*self.vm).jit_caches.retired.push(old) };
        }
        self.bound = true;
        self.rebind = false;
    }

    /// A pending site (see [`bind_direct`]): bind it if its callee isn't
    /// being compiled anymore.
    unsafe fn bind_pending(&mut self) {
        let (this, args) = self.claim.clone().expect("a claimed site");
        match unsafe { direct_version(self, this, &args) } {
            Version::Ready(code, nregs) => {
                self.bind(code, nregs);
                self.pending = false;
            }
            Version::Busy => {}
            // (Given up as after exits: tried again once the callee
            // compiled, or after `REBIND_WAIT` calls.)
            Version::None => self.give_up(),
        }
    }

    /// Stop calling directly (see `MAX_DIRECT_EXITS`): calls go through
    /// the runtime until the callee compiles again, or for
    /// [`REBIND_WAIT`] calls.
    fn give_up(&mut self) {
        self.pending = false;
        self.exits = self.exits.max(MAX_DIRECT_EXITS);
        self.retry = callee_compiles(self.callee);
        self.waits = 0;
    }
}

/// Unbind `caller`'s direct calls into `callee`, whose code relied on a
/// field type that generalized (see `Vm::rely_through`): their next call
/// goes through the runtime, which binds them again to the code `callee`
/// compiles next for the types they claimed (`bind_pending`), not waiting
/// for the callee's cooling after exits (calls through the runtime enter
/// versions for the types they pass, which cost Box2D's `Initialize`,
/// short of compilations, its loop's). The sites are those of `caller`'s current lowering
/// and its versions' (code dropped before runs no more, or notices an
/// epoch at its next call). If `caller`'s state is in use, its code
/// recompiles instead.
///
/// # Safety
/// `caller` and `callee` must be live functions' code.
pub(crate) unsafe fn unbind_calls(caller: *const crate::vm::Code, callee: *const crate::vm::Code) {
    let c = caller.live();
    let Ok(slot) = c.jit.try_borrow() else {
        c.field_deps.set(c.field_deps.get().wrapping_add(1));
        return;
    };
    let Some(f) = slot.as_ref() else {
        return;
    };
    fn unbind(s: &std::cell::UnsafeCell<CallSite>, callee: *const crate::vm::Code) {
        let s = unsafe { &mut *s.get() };
        if s.callee == callee && !s.self_call && s.entry != 0 {
            s.entry = 0;
            s.pending = s.claim.is_some();
            s.rebind = true;
        }
        if let Some(d) = &s.dispatch {
            for s in d.sites.values() {
                unbind(s, callee);
            }
        }
    }
    let snaps = f.vm.iter().map(|v| &v.snap);
    let codes = f.versions.values().flatten().map(|(_, c)| c);
    for snap in snaps.chain(codes.clone().filter_map(|c| c.snap.as_ref())) {
        for s in snap.sites.iter() {
            unbind(s, callee);
        }
    }
    for c in codes {
        for s in c.forks.iter() {
            unbind(s, callee);
        }
    }
}

/// The prediction for the result of a call through the runtime to the
/// function `cached` (null: unknown) with `op`: for `new`, an object of the
/// shape the constructor's objects have had (`Code::ctor_result`); for a
/// call, the latest prediction of a bytecode function for its results, or
/// a native's declared type (`Code::ret_hint`). Checked after the call.
///
/// # Safety
/// `cached` must be null or a live function's code.
unsafe fn runtime_result(cached: *const crate::vm::Code, op: Op) -> Ty {
    if cached.is_null() {
        return Ty::Any;
    }
    let code = cached.live();
    if op == Op::Construct {
        let shape = code.ctor_result.get();
        if shape.is_null() || shape == crate::vm::MANY_SHAPES { Ty::Any } else { Ty::Obj(shape as u64) }
    } else {
        code.ret_hint.get()
    }
}

/// What [`direct_version`] found.
enum Version {
    Ready(Rc<JitCode>, usize),
    /// The callee's state is borrowed: it is being compiled.
    Busy,
    /// The callee won't compile.
    None,
}

/// The version of direct-call candidate `site`'s callee that [`bind_direct`]
/// would bind it to, with the register count of its frame; compiled if
/// needed.
///
/// # Safety
/// As [`bind_direct`].
unsafe fn direct_version(site: *const CallSite, this: Ty, args: &[Ty]) -> Version {
    let site = unsafe { &*site };
    let (callee, vm) = (site.callee, site.vm);
    // Compiling the callee compiles its own direct callees: a chain of
    // distinct hot functions, each calling the next, nests a compile a
    // function. Near the thread's stack end (as the front end checks:
    // not the run's budget for compiled calls, which deep but ordinary
    // recursion reaches), the callee waits, as one being compiled does,
    // rather than overflow the stack.
    if crate::stack::low() {
        return Version::Busy;
    }
    let Ok(mut slot) = callee.live().jit.try_borrow_mut() else {
        return Version::Busy;
    };
    if site.wait_hot && callee.live().calls_left.get() > 0 {
        return Version::Busy;
    }
    let f = slot.get_or_insert_with(|| Box::new(JitFunction::for_vm(callee, vm)));
    f.used.set(true);
    // Cooling after an exit: binding waits (calls meanwhile go through the
    // interpreter, which counts the cooling down).
    if let Some(v) = &f.vm
        && v.dirty
        && v.cool > 0
        && !site.rebind
    {
        return Version::Busy;
    }
    let nparams = site.nparams as usize;
    let make_state = |live: &[bool], acc_live: bool| {
        let ty = |r: usize| match r {
            0 => this,
            r if r <= nparams => args.get(r - 1).copied().unwrap_or(Ty::Any),
            _ => Ty::Any,
        };
        TypeState {
            acc: if acc_live { Ty::Any } else { Ty::Bot },
            regs: Regs::from_dense((live.iter().enumerate()).map(|(r, &l)| if l { ty(r) } else { Ty::Bot })),
            same: Copies::new(),
            acc_same: None,
        }
    };
    let field_epoch = unsafe { (*vm).field_epoch.wrapping_add((*site.callee).field_deps.get()) };
    match unsafe { f.entry_version((*vm).jit_proto_epoch(), field_epoch, make_state) } {
        Some((code, nregs)) => Version::Ready(code, nregs),
        None => Version::None,
    }
}

impl Snapshot {
    /// The instruction an exit at bytecode offset `pc` of frame `frame`
    /// leaves at.
    fn exit_at(&self, frame: usize, pc: usize) -> Option<usize> {
        let place = |k: &u32| (self.insns[*k as usize].frame as usize, self.insns[*k as usize].pc);
        let at = self.exit_at.binary_search_by_key(&(frame, pc), place).ok()?;
        Some(self.exit_at[at] as usize)
    }
}

/// A lowering as compiled (see [`JitCode::snap`]).
#[allow(clippy::vec_box)]
pub(crate) struct Snapshot {
    insns: Rc<[Insn]>,
    /// The instruction an exit at (frame, bytecode offset) leaves at: the
    /// first there (an inlined native rather than its argument's load
    /// before it), not a hoisted check (looked up at every exit, it took
    /// a scan of thousands of instructions in TypeScript's inlining
    /// functions). Those instructions, ordered by frame and offset (see
    /// [`Snapshot::exit_at`]; a map keyed by both took TypeScript 14 MB).
    exit_at: Box<[u32]>,
    /// See [`Lowered::mats`].
    mats: HashMap<usize, Vec<Rc<Mat>>>,
    frames: Vec<InlineFrame>,
    /// Per frame, (first register, register count, parent frame): the
    /// registers an exit from it leaves to the interpreter (see
    /// [`reg_live_in`]).
    frame_regs: Vec<FrameRegs>,
    /// See [`Lowered::aliases`]: an exit copies each argument into its
    /// parameter, for the interpreter.
    aliases: Vec<(u8, u8, u8)>,
    restores: Vec<Restore>,
    /// See [`Lowered::split`].
    split: Vec<(u8, u8)>,
    exit_live: RegSets,
    /// Owned here so they live as long as code pointing to them.
    sites: Vec<Box<std::cell::UnsafeCell<CallSite>>>,
    #[allow(dead_code)]
    caches: Vec<Box<InstanceOfCache>>,
    /// The cells the lowering took (constants, callees, prototypes its
    /// call sites check), kept while it lives (see `gc::KeptCells`).
    #[allow(dead_code)]
    kept: crate::gc::KeptCells,
}

/// Emit polymorphic access `i` ([`Prop::Poly`]): a store's boxing and
/// check, the receiver's cell check, one compare per shape, branching to
/// that shape's access (the last one's exits on a mismatch and falls
/// through to its own), the accesses, and the load's `post`. The accesses
/// but the last laid out jump past it.
#[allow(clippy::too_many_arguments)]
fn emit_poly(
    i: usize,
    soft_key: usize,
    insn: &Insn,
    s: &Sel,
    st: &TypeState,
    props: &Props,
    polys: &[Cases],
    homes: &[Home],
    boxed: &[bool],
    hot: &mut Vec<Piece>,
    exits: &mut Vec<(usize, Vec<Piece>)>,
) {
    let Some(Prop::Poly { n, at }) = props.get(i).copied() else {
        unreachable!("a polymorphic selection without its cases")
    };
    let cases = poly_cases(polys, n, at);
    let m = cases.len();
    let load = insn.op == Op::GetNamed;
    let loc = homes.get(insn.reg as usize).copied().unwrap_or(Home::Mem).loc();
    let at = |name: &str| Piece { reg: insn.reg, exit: i as u32, ..Piece::new(&format!("{name}_{loc}"), 0) };
    if !load {
        hot.extend(box_acc_piece(st.acc));
    }
    if let Some((c, imm64, imm64b)) = s.check {
        hot.push(Piece { imm64, imm64b, exit: i as u32, ..Piece::new(c, 0) });
    }
    // A soft load's misses (not a cell, no shape matching) go through the
    // runtime, then on past the accesses.
    let miss = if s.soft.is_some() { soft_key } else { i } as u32;
    hot.push(Piece { exit: miss, ..at("guard_cell") });
    // Only the dispatch for a load whose value is unused: a match jumps
    // past the last compare.
    if insn.check_only {
        let last = hot.len() + m - 1;
        for (c, case) in cases.iter().enumerate() {
            let is_last = c + 1 == m;
            hot.push(Piece {
                imm64: case.base(),
                jump: if is_last { Target::Next } else { Target::AfterPiece(last as u32) },
                ..at(&case.guard(if is_last { "guard" } else { "jeq" }))
            });
        }
    } else {
        // The distinct accesses, the last case's first (it falls through to
        // it), and each case's.
        let mut bodies = vec![cases[m - 1].access(load)];
        let group: Vec<usize> = cases
            .iter()
            .map(|c| {
                let a = c.access(load);
                bodies.iter().position(|&b| b == a).unwrap_or_else(|| {
                    bodies.push(a);
                    bodies.len() - 1
                })
            })
            .collect();
        let first = hot.len() + m;
        let end = first + bodies.len() - 1;
        for (c, case) in cases.iter().enumerate() {
            let last = c + 1 == m;
            hot.push(Piece {
                imm64: case.base(),
                exit: miss,
                jump: if last { Target::Next } else { Target::Piece((first + group[c]) as u32) },
                ..at(&case.guard(if last { "guard" } else { "jeq" }))
            });
        }
        for (base, imm, imm64b) in bodies {
            let k = hot.len();
            // (`_d` boxes the int32 as a double into a `Num` field.)
            let d = if s.dbl && !matches!(base, "set_oop" | "set_tro") { "_d" } else { "" };
            hot.push(Piece {
                imm64b,
                reg: insn.reg,
                exit: i as u32,
                cont: if k == end { Target::Next } else { Target::AfterPiece(end as u32) },
                ..Piece::with_imm(&format!("{base}{d}_nc_{loc}"), imm)
            });
        }
        if let Some(soft) = s.soft {
            exits.push((soft_key, soft_path(i, insn, soft, homes, end)));
        }
        if let Some(post) = s.post {
            hot.push(Piece::new(post, 0));
        }
    }
    let mut seq: Vec<Piece> = box_acc_piece(st.acc).into_iter().collect();
    seq.extend(spills(homes, boxed));
    seq.push(Piece { imm: insn.exit_record(), ..Piece::new("exit", 0) });
    exits.push((i, seq));
}

/// The `set_named_rt` stencils' table (`Vm::mega_stores`), the current
/// VM's.
fn mega_stores_addr() -> u64 {
    let vm = crate::interp::current_vm();
    if vm.is_null() { 0 } else { unsafe { (*vm).mega_stores_addr() } }
}

/// The `get_named_rt` stencils' table (`Vm::megas`), the current VM's.
fn megas_addr() -> u64 {
    let vm = crate::interp::current_vm();
    if vm.is_null() { 0 } else { unsafe { (*vm).megas_addr() } }
}

/// Soft load `i`'s miss path (see [`Soft`]), cold, on to after hot piece
/// `after`: it exits, through the instruction's exit, where the runtime
/// would throw or run code, or the value doesn't fit.
fn soft_path(i: usize, insn: &Insn, soft: Soft, homes: &[Home], after: usize) -> Vec<Piece> {
    let loc = homes.get(insn.reg as usize).copied().unwrap_or(Home::Mem).loc();
    let mut seq = vec![Piece {
        reg: insn.reg,
        imm: soft.name as i32,
        imm64: soft.name,
        imm64b: megas_addr(),
        exit: i as u32,
        ..Piece::new(&format!("get_named_rt_cold_{loc}"), 0)
    }];
    seq.extend(soft.check.map(|(c, imm64, imm64b)| Piece { imm64, imm64b, exit: i as u32, ..Piece::new(c, 0) }));
    seq.last_mut().unwrap().cont = Target::AfterPiece(after as u32);
    seq
}

/// The result of [`lower`].
#[allow(clippy::vec_box)]
struct Lowered {
    insns: Vec<Insn>,
    props: Vec<Prop>,
    /// The cases of the polymorphic accesses in `props`.
    polys: Vec<Cases>,
    /// Per instruction, the objects scalar replacement left unallocated
    /// that are live there: an exit before it allocates them (see
    /// [`scalar_replace`]).
    mats: HashMap<usize, Vec<Rc<Mat>>>,
    frames: Vec<InlineFrame>,
    fbs: Vec<Feedback>,
    sites: Vec<Box<std::cell::UnsafeCell<CallSite>>>,
    /// The `instanceof` caches ([`Prop::InstanceOf`]).
    caches: Vec<Box<InstanceOfCache>>,
    nregs: usize,
    /// Where direct calls' frames start: registers from there are set up
    /// for callees, which read them from memory (see [`lower`]). Or where
    /// the registers of loads moved out of loops start, just below them,
    /// which stay in memory too (see [`hoist_loads`]).
    direct_base: usize,
    /// Parameters of inlined frames read straight from the caller's
    /// argument registers: `(frame, parameter, argument)`, registers
    /// renamed (see [`Lowering::arg_moves`]).
    aliases: Vec<(u8, u8, u8)>,
    /// Registers a call's setup no longer writes, which an exit resuming
    /// in its frame within its setup sets for the interpreter (see
    /// [`Lowering::drop_setup`]).
    restores: Vec<Restore>,
    /// Temporaries split off registers (see [`split_temps`]): (the
    /// temporary's register, the one it was split off).
    split: Vec<(u8, u8)>,
    /// Per instruction, the registers an exit before it leaves the
    /// interpreter to read (see [`interp_live`]).
    exit_live: Vec<RegSet>,
    /// The cells it took (see [`Snapshot::kept`]).
    kept: crate::gc::KeptCells,
}

/// Register `reg` (renamed) of frame `frame` holds `value` for the
/// interpreter at bytecode offsets `after < pc <= upto` of that frame.
#[derive(Clone, Copy, Debug)]
struct Restore {
    frame: u8,
    after: usize,
    upto: usize,
    reg: u8,
    value: Restored,
}

#[derive(Clone, Copy, Debug)]
enum Restored {
    /// What register (renamed) holds.
    Reg(u8),
    Const(u64),
}

/// A direct call as first lowered, its frame setup's registers relative to
/// the callee's frame: the call (`reg2` is its window), the stores into the
/// frame (`Star`s), and the original window.
struct DirectSetup {
    site: usize,
    call: usize,
    stores: Vec<usize>,
    window: u8,
}

/// An instruction made by [`lower`], at bytecode offset `pc` of `frame`.
fn synth(op: Op, reg: u8, frame: usize, pc: usize) -> Insn {
    Insn {
        pc,
        op,
        imm: 0,
        reg,
        reg2: 0,
        target: 0,
        bail: false,
        frame: frame as u8,
        ic: 0,
        guard: 0,
        tail: false,
        next_case: false,
        assume: 0,
        on_shape: false,
        alloc: 0,
        native: 0,
        own_push: false,
        check_only: false,
        store_check: false,
        exit_const: 0,
        sub: false,
        hoisted: Hoisted::NONE,
        nullable_this: false,
        this_object: false,
        forward: false,
        delete: 0,
        for_in: false,
        close: false,
        soft: false,
        superc: false,
    }
}

/// For the call at `insns[k]`, the registers of its window (`this` and the
/// arguments) that hold a copy of another register `x` until the call: set
/// by `Mov x, w` or `Ldar x; Star w`, with no jump into the code from there
/// to the call and nothing there writing `x` or calling. An inlined callee
/// may read `x` for such a `w` (see [`Lowering::arg_moves`]); `w` is still
/// set, for the interpreter. As `(w, x)`.
fn window_sources(insns: &[Insn], is_target: &[bool], k: usize) -> Vec<(u8, u8)> {
    let call = &insns[k];
    let n = call.imm as usize + usize::from(call.op == Op::Call);
    let writes = |j: &Insn| match j.op {
        Op::Star => Some(j.reg),
        Op::Mov => Some(j.reg2),
        _ => None,
    };
    let mut out = Vec::new();
    for w in (call.reg2 as usize..call.reg2 as usize + n).map(|w| w as u8) {
        // (Back to the write, or to what rules out any write before: a
        // jump target, a call or an exit. Searched back to the start,
        // lowering Univer's module function, 330,000 instructions, spent
        // 0.2 s here: #125.)
        let found = (0..k).rev().find(|&s| {
            let j = &insns[s];
            writes(j) == Some(w) || is_target[s] || j.bail || j.is_call()
        });
        let Some(s) = found.filter(|&s| writes(&insns[s]) == Some(w)) else {
            continue;
        };
        let x = match insns[s].op {
            Op::Mov if !insns[s].bail => insns[s].reg,
            Op::Star if s > 0 && !is_target[s] && insns[s - 1].op == Op::Ldar && !insns[s - 1].bail => insns[s - 1].reg,
            _ => continue,
        };
        let clear = (s + 1..k).all(|j| {
            let j = &insns[j];
            !j.bail && !j.is_call() && writes(j) != Some(x)
        });
        if clear && (s + 1..=k).all(|j| !is_target[j]) {
            out.push((w, x));
        }
    }
    out
}

/// What [`lower`] reads and builds.
struct Lowering<'a> {
    state: &'a mut VmState,
    epoch: u32,
    out: Lowered,
    direct: Vec<DirectSetup>,
    /// For the call being lowered, registers of its window that are
    /// copies of another register, with that register, both renamed (see
    /// [`window_sources`]).
    fwd: Vec<(u8, u8)>,
    /// Bytecode instructions inlined so far, small leaves aside (see
    /// [`INLINE_BUDGET`]).
    inlined: usize,
    /// The call being considered for inlining is in a loop of its frame:
    /// not limited by [`INLINE_BUDGET`].
    call_in_loop: bool,
    /// The `Star`s and `Ldar`s that keep `acc` in a scratch register
    /// around a `Mov` (see `emit_frame`): the register is given once the
    /// frames are laid out.
    mov_scratch: Vec<usize>,
    /// Parameters of the call being inlined already in the callee's
    /// registers (a setter's value, see [`Lowering::accessor`]): for that
    /// call's moves only (`arg_moves` takes it).
    preset_args: usize,
    /// The call being inlined is an accessor's, whose function the
    /// receiver's shape proves (see [`Lowering::accessor`]).
    accessor_call: bool,
}

/// The function's instructions as compiled, from its code and inline caches:
///
/// - `Mov a, b` becomes `Ldar a; Star b` when `acc` is dead after it
///   (compilers emit it to set up calls), else a bail.
/// - A `Call` or `CallUndefined` whose cache names a small bytecode function
///   (not inlined twice in one chain, within [`MAX_INLINE_DEPTH`] and
///   [`MAX_INLINE_INSNS`]) is inlined: a guard that the callee register
///   holds that function (`check_callee`), moves of `this` and the
///   arguments into the callee's registers (missing ones and locals
///   `undefined`), then the callee's instructions, its registers renamed and
///   each `Return` a jump past it. Its registers go exactly where its VM
///   frame would be, just past the caller's registers and a frame header,
///   so an exit inside it only has to write that header for the
///   interpreter to resume there (see [`vm_osr`]).
/// - Other calls go through the runtime (`call`), with a [`CallSite`].
///
/// Every instruction keeps its frame and bytecode offset, which exits
/// record.
/// Time spent lowering and compiling, in nanoseconds, over the process
/// (`cloison` prints it with `CLOISON_JIT_TIME` set).
pub static LOWER_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static COMPILE_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

thread_local! {
    /// Lowerings and compilations running (a call binding compiles its
    /// callee within its caller's): only the outermost is timed.
    static TIMING: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Run `f`, adding its time to `total` unless it runs within another timed
/// call.
pub static LOWERS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Profiling: with `CLOISON_COUNT` set, hot code counts each stencil's
/// executions (exactly, unlike sampling, whose skid moves samples to the
/// next piece), reported by [`count_report`]. x86-64 only.
fn count_prefix() -> usize {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *ON.get_or_init(|| std::env::var_os("CLOISON_COUNT").is_some()) { arch::COUNT_PREFIX } else { 0 }
}

/// Per stencil name: executions (boxed: compiled code increments it in
/// place) and code bytes.
type Counts = HashMap<&'static str, (Box<u64>, usize)>;
static COUNTS: std::sync::Mutex<Option<Counts>> = std::sync::Mutex::new(None);

fn piece_counter(name: &'static str, len: usize) -> *mut u64 {
    let mut counts = COUNTS.lock().unwrap();
    let (n, bytes) = counts.get_or_insert_with(HashMap::default).entry(name).or_insert_with(|| (Box::new(0), len));
    *bytes = (*bytes).max(len);
    &mut **n
}

/// The counts `CLOISON_COUNT` collected, most executed bytes first: stencil,
/// executions, bytes, executions times bytes.
pub fn count_report() -> String {
    let counts = COUNTS.lock().unwrap();
    let mut rows: Vec<_> =
        counts.iter().flatten().map(|(name, (n, bytes))| (**n * *bytes as u64, **n, *bytes, *name)).collect();
    rows.sort_unstable_by(|a, b| b.cmp(a));
    let total: u64 = rows.iter().map(|r| r.0).sum::<u64>().max(1);
    rows.iter()
        .map(|(w, n, bytes, name)| {
            format!("{:6.2}% {n:>12} x {bytes:>4} B  {name}\n", 100.0 * *w as f64 / total as f64)
        })
        .collect()
}

pub static COMPILES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Compilations of VM functions that repeated an earlier one (see
/// `JitFunction::note_repeat`), over the process (`CLOISON_JIT_TIME`).
pub static REPEATS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Lowered instructions compiled (inlined frames' included), and passes of
/// [`infer`] over them, over the process (`CLOISON_JIT_TIME`).
pub static COMPILED_INSNS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static INFERS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Machine code compiled over the process: hot paths, out-of-line code
/// (see `JitCode::ool_len`), exits, and all of it; freed code included
/// (`cloison` prints them with `CLOISON_SIZES` set).
pub static JIT_HOT_BYTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static JIT_OOL_BYTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static JIT_EXIT_BYTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static JIT_BYTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn timed<T>(total: &std::sync::atomic::AtomicU64, f: impl FnOnce() -> T) -> T {
    if std::ptr::eq(total, &LOWER_NS) {
        LOWERS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    } else {
        COMPILES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    let depth = TIMING.with(|d| d.replace(d.get() + 1));
    let t = std::time::Instant::now();
    let r = f();
    if depth == 0 {
        total.fetch_add(t.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
    }
    TIMING.with(|d| d.set(depth));
    r
}

fn lower(state: &mut VmState, epoch: u32) -> Lowered {
    LOWERING.with(|l| l.set(l.get() + 1));
    /// The lowering's end: its count, and the handles it took back.
    struct Done(*mut crate::vm::Vm, usize);
    impl Drop for Done {
        fn drop(&mut self) {
            LOWERING.with(|l| l.set(l.get() - 1));
            unsafe { (*self.0).handles.truncate(self.1) };
        }
    }
    let vm = state.vm;
    // The root closure, whose upvalues the lowering folds
    // (`constant_upvalue`), is a root while it runs: a full collection
    // under it can't forget a borrowed state's (`forget_dead_root_funcs`).
    // (Not moved meanwhile: no collection evacuates while a state is
    // borrowed, see `shape_words`.)
    let _done = Done(vm, unsafe { (*vm).handles.len() });
    if !state.root_func.is_null() {
        unsafe { (*vm).handles.push(crate::object::object_value(state.root_func)) };
    }
    let from = unsafe { (*vm).heap.kept_mark() };
    let mut low = timed(&LOWER_NS, || lower_frames(state, epoch));
    low.kept = unsafe { (*vm).heap.kept_since(from) };
    low
}

fn lower_frames(state: &mut VmState, epoch: u32) -> Lowered {
    let root = state.root;
    let root_len = state.root_len;
    let mut cx = Lowering {
        state,
        epoch,
        out: Lowered {
            // (Inlined calls make it longer.)
            insns: Vec::with_capacity(4 * root_len),
            props: Vec::with_capacity(4 * root_len),
            polys: Vec::new(),
            mats: HashMap::default(),
            frames: vec![InlineFrame {
                construct: false,
                code: root,
                // (The root's is in its frame's header already.)
                func: std::ptr::null_mut(),
                base: 0,
                parent: 0,
                call_pc: 0,
                ret_pc: 0,
                args: (0, 0),
                extra: 0,
                frame_args: None,
                array_args: None,
            }],
            fbs: Vec::new(),
            sites: Vec::new(),
            caches: Vec::new(),
            nregs: root.live().nregs as usize,
            direct_base: usize::MAX,
            aliases: Vec::new(),
            restores: Vec::new(),
            split: Vec::new(),
            exit_live: Vec::new(),
            kept: Default::default(),
        },
        direct: Vec::new(),
        fwd: Vec::new(),
        inlined: 0,
        call_in_loop: false,
        mov_scratch: Vec::new(),
        preset_args: 0,
        accessor_call: false,
    };
    cx.out.fbs.push(cx.feedback(root));
    // (Not past the registers instructions can name: its accessors are
    // then inlined or left to the interpreter, see `Lowering::accessor`,
    // and its load sites given up on keep leaving.)
    if (cx.accessor_sites(root) || cx.via_call_sites()) && cx.out.nregs + ACCESSOR_EXTRA <= 256 {
        cx.out.frames[0].extra = ACCESSOR_EXTRA as u8;
        cx.out.nregs += ACCESSOR_EXTRA;
    }
    let rets = cx.emit_frame(0, 0);
    debug_assert!(rets.is_empty());
    if !cx.mov_scratch.is_empty() {
        // (`inlinable` left room for it past inlined frames; a move takes
        // it only with registers to spare.)
        let t = u8::try_from(cx.out.nregs).expect("the scratch register is past the 256 registers");
        cx.out.nregs += 1;
        for k in std::mem::take(&mut cx.mov_scratch) {
            cx.out.insns[k].reg = t;
        }
    }
    // Registers for the temporaries `split_temps` splits off theirs, as
    // many as fit with the hoisted loads' and the direct calls' frames.
    let temps_base = cx.out.nregs;
    let direct_extent =
        (cx.direct.iter()).flat_map(|d| d.stores.iter().map(|&k| cx.out.insns[k].reg as usize + 1)).max().unwrap_or(0);
    let room = 255usize.saturating_sub(temps_base + interp::HEADER + direct_extent + hoist_candidates(&cx.out));
    // (As many as stores into frames' registers followed by straight-line
    // code: an upper bound, cheaper than finding them twice.)
    let temps = {
        let insns = &cx.out.insns;
        let mut target = vec![false; insns.len() + 1];
        for i in insns.iter().filter(|i| i.jumps()) {
            target[i.target.min(insns.len())] = true;
        }
        (0..insns.len().saturating_sub(1))
            .filter(|&k| {
                let i = &insns[k];
                let f = &cx.out.frames[i.frame as usize];
                i.op == Op::Star
                    && !i.bail
                    && !target[k + 1]
                    && (f.base..f.base + f.code.live().nregs as usize).contains(&(i.reg as usize))
            })
            .count()
            .min(room)
    };
    cx.out.nregs += temps;
    // Registers for the loads `hoist_loads` moves out of loops, below the
    // direct calls' frames.
    let spare_base = cx.out.nregs;
    // A function whose registers closures capture: nothing moved or reused
    // across code that may run one (a load hoisted out of a loop, a global
    // load reused, an allocation replaced), which may write them.
    let captures = cx.captures(root);
    let spare =
        if captures { 0 } else { hoist_candidates(&cx.out).min(255usize.saturating_sub(spare_base + interp::HEADER)) };
    cx.out.nregs += spare;
    cx.place_direct_frames();
    // They stay in memory (`Lowered::direct_base` on): a slot each for the
    // whole loop took slots from what the loop computes (71, 82, 87 3-8%
    // slower), while a load from the frame is one load, not a chain.
    if spare > 0 {
        cx.out.direct_base = cx.out.direct_base.min(spare_base);
    }
    fold_constant_tests(&mut cx.out.insns, &captured_regs(root));
    thread_constant_jumps(&mut cx.out.insns);
    if !captures {
        reuse_global_loads(&mut cx.out);
        reuse_field_loads(&mut cx.out);
    }
    fold_constant_loads(&mut cx.out, &cx.state.property_exits);
    if !captures {
        hoist_guards(&mut cx.out);
    }
    // An int32 constant needing no check is an `LdaSmi`, which typed code
    // and fused groups handle as an immediate.
    for (i, p) in cx.out.insns.iter_mut().zip(cx.out.props.iter_mut()) {
        if let Prop::Const { value, at: 0, .. } = *p
            && i.op != Op::Nop
            && Value::from_bits(value).is_int32()
        {
            let k = Value::from_bits(value).as_i32_unchecked();
            (i.op, i.imm, *p) = (Op::LdaSmi, k, Prop::None);
        }
    }
    for k in 0..cx.out.frames.len() {
        cx.pc_live(cx.out.frames[k].code);
    }
    let pc_live = unsafe { &(*cx.state.vm).jit_caches.pc_live };
    if !captures {
        scalar_replace(&mut cx.out, pc_live);
    }
    // After scalar replacement: loads from objects it removed are no loads.
    // Innermost loops first, then out of the loops around them (`0`: no
    // round to go).
    for _ in 0..if spare > 0 { 4 } else { 0 } {
        if hoist_loads(&mut cx.out, &cx.state.property_exits, (spare_base, spare)) == 0 {
            break;
        }
    }
    split_temps(&mut cx.out, temps_base, temps, pc_live);
    if cx.state.tier == Tier::Warm {
        return cx.out;
    }
    cx.out.exit_live = interp_live(&cx.out, pc_live);
    cx.out
}

/// Temporaries split off their registers: a `Star` of a frame's register
/// whose reads all follow it in straight-line code of that frame (no jump,
/// jump target, call or other write in between), after which it is dead,
/// gets a register of its own (from `base`, `limit` of them; with `limit`
/// 0, they are only counted). A register's home is chosen for all it holds
/// in the region: the bytecode's temporaries, reused for an array, an index
/// and a double in turn, joined to `Any` and stayed boxed, each partial sum
/// of Navier-Stokes's `lin_solve` boxed and unboxed again. An exit within
/// one's reads restores the original register from it for the
/// interpreter (`Restore`); not one the interpreter reads after its last
/// read here (`pc_live`: a read the lowering dropped, such as an inlined
/// `f.call`'s of `f`), which an exit past that read would leave unwritten.
/// Returns how many were found.
fn split_temps(
    out: &mut Lowered,
    base: usize,
    limit: usize,
    pc_live: &HashMap<*const crate::vm::Code, Rc<PcLive>>,
) -> usize {
    let n = out.insns.len();
    let mut target = vec![false; n + 1];
    for i in out.insns.iter().filter(|i| i.jumps()) {
        target[i.target.min(n)] = true;
    }
    let frame_regs: Vec<FrameRegs> =
        (out.frames.iter()).map(|f| (f.base, f.code.live().nregs as usize, f.parent)).collect();
    let captured: Vec<Vec<bool>> = out.frames.iter().map(|f| captured_regs(f.code)).collect();
    // Per frame, its bytecode's offsets in order and the registers live
    // into each.
    let bytecode: Vec<(Vec<usize>, Option<Rc<PcLive>>)> = (out.frames.iter())
        .map(|f| {
            let l = pc_live.get(&f.code).cloned();
            let pcs: Vec<usize> = l.iter().flat_map(|l| l.pcs()).collect();
            (pcs, l)
        })
        .collect();
    // Whether the interpreter reads frame `g`'s register `r` (renamed)
    // after the instruction at `pc` before writing it.
    let read_after = |g: usize, pc: usize, r: usize| {
        let (pcs, l) = &bytecode[g];
        let Some(l) = l else { return true };
        let next = pcs[pcs.partition_point(|&p| p <= pc)..].first();
        next.is_some_and(|p| l.get(*p).is_some_and(|set| rs_has(&set, r - frame_regs[g].0)))
    };
    let reach = reachable(&out.insns, 0);
    let live = reg_live_in_mats(&out.insns, &reach, out.nregs, &frame_regs, Some(&out.mats), true);
    // Registers some restore or alias involves already.
    let mut involved = [0u64; 4];
    for r in &out.restores {
        rs_add(&mut involved, r.reg as usize);
        if let Restored::Reg(x) = r.value {
            rs_add(&mut involved, x as usize);
        }
    }
    for &(_, p, a) in &out.aliases {
        rs_add(&mut involved, p as usize);
        rs_add(&mut involved, a as usize);
    }
    let mut found = 0;
    for s in 0..n {
        let i = out.insns[s];
        if i.op != Op::Star || i.bail || i.hoisted.get().is_some() || !reach[s] {
            continue;
        }
        // Not a variable's value loaded for its uses here (asm.js's heap
        // views: `HEAP32[…]`): never a double, and whole, the register
        // ranks by all its uses for a slot (split, zlib +1.3%).
        if s > 0 && !target[s] && matches!(out.insns[s - 1].op, Op::LdaUpvalue | Op::LdaGlobal) {
            continue;
        }
        let (g, r) = (i.frame as usize, i.reg as usize);
        let (fbase, fregs, _) = frame_regs[g];
        if r < fbase || r >= fbase + fregs || captured[g].get(r - fbase) == Some(&true) || rs_has(&involved, r) {
            continue;
        }
        // Its reads, up to the one after which it is dead (on every
        // successor: a compare-and-jump may read it).
        let live_out = |k: usize| {
            let mut l = [0u64; 4];
            for t in succs(&out.insns, k).filter(|&t| t < n) {
                rs_or(&mut l, &live[t]);
            }
            l
        };
        let mut reads = Vec::new();
        let mut end = None;
        for k in s + 1..n {
            let j = &out.insns[k];
            if target[k] || j.frame as usize != g || j.hoisted.get().is_some() || out.mats.contains_key(&k) {
                break;
            }
            if j.reg2 as usize == r || j.is_call() && j.call_reads().any(|c| c == r) {
                break;
            }
            if j.reg as usize == r && j.op != Op::Star {
                if !j.reads_reg() || matches!(j.op, Op::Mov | Op::CreateArguments) {
                    break;
                }
                reads.push(k);
                if !rs_has(&live_out(k), r) {
                    end = Some(k);
                    break;
                }
            }
            if j.op == Op::Star && j.reg as usize == r || j.jumps() || !j.falls_through() || j.is_call() {
                break;
            }
        }
        let Some(last) = end else { continue };
        if read_after(g, out.insns[last].pc, r) {
            continue;
        }
        if found < limit {
            let w = (base + found) as u8;
            out.insns[s].reg = w;
            for &k in &reads {
                out.insns[k].reg = w;
            }
            out.split.push((w, r as u8));
            out.restores.push(Restore {
                frame: g as u8,
                after: i.pc,
                upto: out.insns[last].pc,
                reg: r as u8,
                value: Restored::Reg(w),
            });
        }
        found += 1;
    }
    found
}

/// A function's registers live into each instruction, by bytecode offset.
/// Per bytecode offset of a function's instructions (in order), the
/// registers live into it.
struct PcLive {
    pcs: Box<[u32]>,
    sets: RegSets,
}

impl PcLive {
    fn get(&self, pc: usize) -> Option<RegSet> {
        let k = self.pcs.binary_search(&u32::try_from(pc).ok()?).ok()?;
        self.sets.get(k)
    }

    fn pcs(&self) -> impl Iterator<Item = usize> + '_ {
        self.pcs.iter().map(|&pc| pc as usize)
    }
}

/// Per instruction of `out`, the registers the interpreter may read after
/// an exit before it: each frame's live registers where it resumes (the
/// exit's frame at the instruction, its callers past their calls), as its
/// bytecode reads them, renamed; for a parameter read from an argument's
/// register, that register, and for a register a call's setup no longer
/// writes, the register it is restored from (see `materialize`).
fn interp_live(out: &Lowered, pc_live: &HashMap<*const crate::vm::Code, Rc<PcLive>>) -> Vec<RegSet> {
    if out.nregs > 256 {
        return Vec::new();
    }
    // Per frame, its registers read from others.
    let mut aliases: Vec<Vec<(usize, usize)>> = vec![Vec::new(); out.frames.len()];
    for &(g, p, a) in &out.aliases {
        aliases[g as usize].push((p as usize, a as usize));
    }
    // Per frame, its restores from registers. A frame with many gets the
    // registers restored at each pc asked about, from a sweep over them
    // sorted, each restore marking the range it covers; the others are
    // searched. (Searching all restores at every instruction was 43% of
    // lowering Mandreel.)
    let mut restores: Vec<Vec<(usize, usize, u8)>> = vec![Vec::new(); out.frames.len()];
    for r in &out.restores {
        if let Restored::Reg(x) = r.value {
            restores[r.frame as usize].push((r.after, r.upto, x));
        }
    }
    const SWEPT: usize = 16;
    let mut pcs: Vec<Vec<usize>> = vec![Vec::new(); out.frames.len()];
    let mut restored: Vec<Vec<RegSet>> = vec![Vec::new(); out.frames.len()];
    if restores.iter().any(|r| r.len() > SWEPT) {
        for insn in out.insns.iter().filter(|i| restores[i.frame as usize].len() > SWEPT) {
            pcs[insn.frame as usize].push(insn.pc);
        }
        for f in out.frames.iter().skip(1).filter(|f| restores[f.parent].len() > SWEPT) {
            pcs[f.parent].push(f.ret_pc);
        }
    }
    for (g, p) in pcs.iter_mut().enumerate().filter(|(g, _)| restores[*g].len() > SWEPT) {
        p.sort_unstable();
        p.dedup();
        let mut ev: Vec<(usize, u8, bool)> = Vec::with_capacity(2 * restores[g].len());
        for &(after, upto, x) in &restores[g] {
            let (lo, hi) = (p.partition_point(|&q| q <= after), p.partition_point(|&q| q <= upto));
            if lo < hi {
                ev.push((lo, x, true));
                ev.push((hi, x, false));
            }
        }
        ev.sort_unstable_by_key(|e| e.0);
        let mut count = [0u32; 256];
        let mut set = [0; 4];
        let mut sets = Vec::with_capacity(p.len());
        let mut e = 0;
        for k in 0..p.len() {
            while e < ev.len() && ev[e].0 == k {
                let (_, x, start) = ev[e];
                let c = &mut count[x as usize];
                if start {
                    *c += 1;
                } else {
                    *c -= 1;
                }
                if *c == 0 {
                    set[x as usize / 64] &= !(1 << (x % 64));
                } else {
                    rs_add(&mut set, x as usize);
                }
                e += 1;
            }
            sets.push(set);
        }
        restored[g] = sets;
    }
    // What frame `g` reads at `pc` (as its bytecode does, renamed), and
    // registers restored for it there.
    let local = |g: usize, pc: usize| {
        let f = out.frames[g];
        let mut set = [0; 4];
        // (Past the end of the bytecode: nothing.)
        if let Some(live) = pc_live[&f.code].get(pc) {
            set = rs_shl(&live, f.base);
        }
        // A restored register's source, then a parameter's argument (the
        // source may be a parameter: see `materialize`).
        if restores[g].len() > SWEPT {
            rs_or(&mut set, &restored[g][pcs[g].binary_search(&pc).unwrap()]);
        } else {
            for &(after, upto, x) in &restores[g] {
                if after < pc && pc <= upto {
                    rs_add(&mut set, x as usize);
                }
            }
        }
        for &(p, a) in &aliases[g] {
            if rs_has(&set, p) {
                rs_add(&mut set, a);
            }
        }
        set
    };
    // Per frame, what its callers read past their calls (a frame's parent
    // comes before it); and for one that finds its arguments through its
    // header (`interp::frame_args`: an exit before its last `arguments` or
    // the like leaves that to the interpreter), what its parent reads into
    // the call, which that reads in the parent's frame: the callee, the
    // receiver and the arguments, restored too (see `materialize`). (Sass's
    // `Function.prototype.call$2`, `this(a, b)`, whose `b` a `Mov` renamed
    // away, called a function making `arguments` that exited at once: it
    // found what the stack held there before.)
    let mut callers: Vec<RegSet> = Vec::with_capacity(out.frames.len());
    let mut call_regs: Vec<RegSet> = Vec::with_capacity(out.frames.len());
    for (g, f) in out.frames.iter().enumerate() {
        let (mut set, mut call) = ([0; 4], [0; 4]);
        if g != 0 {
            set = local(f.parent, f.ret_pc);
            // And an exception in the call goes to the handler around it,
            // which `ret_pc` may be past (a call ending a `try`).
            if let Some(h) = handler_live(out, pc_live, f.parent, f.ret_pc - 1) {
                rs_or(&mut set, &h);
            }
            rs_or(&mut set, &callers[f.parent]);
            if f.frame_args.is_some() {
                call = local(f.parent, f.ret_pc - Op::Call.size());
            }
        }
        callers.push(set);
        call_regs.push(call);
    }
    let mut memo: HashMap<(u8, usize), RegSet> = HashMap::default();
    memo.reserve(out.insns.len());
    out.insns
        .iter()
        .map(|insn| {
            *memo.entry((insn.frame, insn.pc)).or_insert_with(|| {
                let g = insn.frame as usize;
                let mut set = local(g, insn.pc);
                rs_or(&mut set, &callers[g]);
                // The frames on the way out that may still find their
                // arguments through their header, resuming where they are.
                let (mut k, mut pc) = (g, insn.pc);
                while k != 0 {
                    let f = out.frames[k];
                    if f.frame_args.is_some_and(|upto| pc <= upto) {
                        rs_or(&mut set, &call_regs[k]);
                    }
                    (k, pc) = (f.parent, f.ret_pc);
                }
                set
            })
        })
        .collect()
}

/// The last pc where `code` reads its arguments through its frame's
/// header (`interp::frame_args`): it makes `arguments` or a rest
/// parameter, or passes its arguments on.
fn frame_args_upto(code: *const crate::vm::Code) -> Option<usize> {
    let b = unsafe { &(*code).bytecode };
    let (mut k, mut last) = (0, None);
    while k < b.len() {
        let Some(op) = Op::from_u8(b[k]) else { return Some(b.len()) };
        if matches!(
            op.plain(),
            Op::CreateArguments | Op::CreateMappedArguments | Op::CreateRest | Op::CallApplyArguments
        ) {
            last = Some(k);
        }
        k += op.size();
    }
    last
}

/// An object [`scalar_replace`] didn't allocate, as an exit allocates it:
/// of shape `shape`, slot `k` holding register `fields[k]`, and put in the
/// registers `regs` (those holding it there).
pub(crate) struct Mat {
    shape: *const Shape,
    fields: Vec<u8>,
    regs: Vec<u8>,
}

/// Scalar replacement of inlined `new`s whose object never escapes: no
/// call, store, comparison or return sees it, only loads and stores of
/// its own properties, on every path from the allocation while a register
/// holding it is live (not into a loop's header, where code may be entered
/// with a real object). The allocation becomes `ctor_check` (what the
/// object's shape depends on unchanged, else leave before), each property a
/// register: a store `Star`s it, a load `Ldar`s it. Where it is live, an
/// exit allocates it first (`Lowered::mats`, `materialize`), with the shape
/// it has there, storing its fields through `Vm::store_field`, so their
/// types stay right. What a `catch` or `finally` may read counts as read
/// where an exception goes there (`pc_live`: see [`caught_regs`]), the
/// lowered code having no edges to them: an exit there allocates it too.
fn scalar_replace(out: &mut Lowered, pc_live: &HashMap<*const crate::vm::Code, Rc<PcLive>>) {
    let allocs: Vec<usize> = (0..out.insns.len()).filter(|&a| out.insns[a].alloc != 0 && !out.insns[a].bail).collect();
    if allocs.is_empty() {
        return;
    }
    let caught = caught_regs(out, pc_live);
    let mut live = None;
    for a in allocs {
        let l = live.get_or_insert_with(|| {
            let frames: Vec<FrameRegs> =
                out.frames.iter().map(|f| (f.base, f.code.live().nregs as usize, f.parent)).collect();
            // An object replaced already is a use of the registers of
            // its fields where an exit allocates it: one of them may hold
            // the object this allocation makes. And what a handler may
            // read is read where an exception goes there: an exit there
            // (or before, the interpreter running into the `try`)
            // allocates the object for it.
            reg_live_in_reads(
                &out.insns,
                &reachable(&out.insns, 0),
                out.nregs,
                &frames,
                Some(&out.mats),
                true,
                Some(&caught),
            )
        });
        if let Some(plan) = replacement(out, a, l) {
            apply_replacement(out, a, plan);
            live = None;
        }
    }
}

/// What [`replacement`] found: the rewrites (instruction, slot, load or
/// store), the slot count, and per instruction where the object is live,
/// its shape and the live registers holding it.
struct Replacement {
    rewrites: Vec<(usize, usize, bool)>,
    slots: usize,
    live: Vec<(usize, *const Shape, Vec<u8>)>,
}

/// The registers live into the handler an exception at `pc` in frame `g`
/// of `out` goes to, if any (the innermost `try` around it), renamed.
fn handler_live(
    out: &Lowered,
    pc_live: &HashMap<*const crate::vm::Code, Rc<PcLive>>,
    g: usize,
    pc: usize,
) -> Option<RegSet> {
    let f = &out.frames[g];
    let h = handler_at(unsafe { &(*f.code).handlers }, pc)?;
    Some(rs_shl(&pc_live[&f.code].get(h)?, f.base))
}

/// Where an exception at bytecode offset `pc` goes, of `handlers` (as
/// `Code::handlers`): the first covering it, inner `try`s coming first, as
/// the interpreter unwinds.
fn handler_at(handlers: &[(u32, u32, u32)], pc: usize) -> Option<usize> {
    let pc = pc as u32;
    let &(_, _, h) = handlers.iter().find(|&&(start, end, _)| start <= pc && pc < end)?;
    Some(h as usize)
}

/// Per instruction of `out`, the registers the handlers an exception there
/// goes to may read (its frame's, and its callers' around their calls), as
/// the interpreter runs them (`pc_live`), renamed. The lowered code has no
/// edges to them: they run after an exit.
fn caught_regs(out: &Lowered, pc_live: &HashMap<*const crate::vm::Code, Rc<PcLive>>) -> Vec<RegSet> {
    out.insns
        .iter()
        .map(|insn| {
            let mut set = [0; 4];
            // (In a caller: at its call's last byte, `ret_pc` being past it.)
            let (mut g, mut pc) = (insn.frame as usize, insn.pc);
            loop {
                if let Some(c) = handler_live(out, pc_live, g, pc) {
                    rs_or(&mut set, &c);
                }
                if g == 0 {
                    break set;
                }
                (g, pc) = (out.frames[g].parent, out.frames[g].ret_pc - 1);
            }
        })
        .collect()
}

fn replacement(out: &Lowered, a: usize, live: &[RegSet]) -> Option<Replacement> {
    const NO: u8 = 0;
    const YES: u8 = 1;
    const MAYBE: u8 = 2;
    /// Which registers hold the object for sure (`yes`), or on some
    /// paths only (`maybe`).
    #[derive(Clone, PartialEq)]
    struct St {
        yes: RegSet,
        maybe: RegSet,
        acc: u8,
        shape: *const Shape,
    }
    let get = |st: &St, r: usize| {
        if rs_has(&st.maybe, r) {
            MAYBE
        } else if rs_has(&st.yes, r) {
            YES
        } else {
            NO
        }
    };
    let set = |st: &mut St, r: usize, v: u8| {
        let bit = 1u64 << (r % 64);
        st.yes[r / 64] &= !bit;
        st.maybe[r / 64] &= !bit;
        match v {
            YES => st.yes[r / 64] |= bit,
            MAYBE => st.maybe[r / 64] |= bit,
            _ => {}
        }
    };
    let meets = |a: &RegSet, b: &RegSet| a.iter().zip(b).any(|(x, y)| x & y != 0);
    let insns = &out.insns;
    let n = insns.len();
    let nregs = out.nregs;
    let mut header = vec![false; n];
    for (j, i) in insns.iter().enumerate() {
        if i.jumps() && i.target <= j {
            header[i.target] = true;
        }
    }
    let site = unsafe { &*(insns[a].alloc as *const CallSite) };
    let root = site.this_shape as *const Shape;
    // Forward over the whole function, from its start, so that a path
    // that doesn't come from the allocation counts where paths join.
    let start = St { yes: [0; 4], maybe: [0; 4], acc: NO, shape: root };
    let mut ins: Vec<Option<St>> = vec![None; n];
    let mut rewrites: HashMap<usize, (usize, bool)> = HashMap::default();
    let mut slots = 0usize;
    let mut work = vec![(0, start)];
    let held = |st: &St, live: &RegSet| st.acc != NO || meets(&st.yes, live) || meets(&st.maybe, live);
    while let Some((i, st)) = work.pop() {
        if i >= n {
            return None;
        }
        let st = match &ins[i] {
            Some(old) => {
                let mut j = old.clone();
                for k in 0..4 {
                    let maybe = j.maybe[k] | st.maybe[k] | (j.yes[k] ^ st.yes[k]);
                    j.yes[k] &= st.yes[k] & !maybe;
                    j.maybe[k] = maybe;
                }
                if j.acc != st.acc {
                    j.acc = MAYBE;
                }
                if j.shape != st.shape {
                    // Paths disagree on its shape: fine if nothing holds it.
                    if held(&j, &live[i]) || held(&st, &live[i]) {
                        return None;
                    }
                    j.shape = root;
                }
                if &j == old {
                    continue;
                }
                j
            }
            None => st,
        };
        ins[i] = Some(st.clone());
        let insn = insns[i];
        let is_held = held(&st, &live[i]);
        if is_held && (i == a || header[i] || insn.bail && st.acc != NO) {
            return None;
        }
        // Its fields' registers come past the frames, where a call that
        // isn't inlined puts its callee's (as `hoist_loads`'s do): none
        // while it is held, or the call overwrites them and an exit after
        // it materializes it from what the callee left there.
        if is_held && insn.is_call() {
            return None;
        }
        // Registers holding it that the interpreter would read after an
        // exit here must hold it for sure.
        if meets(&st.maybe, &live[i]) {
            return None;
        }
        let r = insn.reg as usize;
        let reg_held = r < nregs && get(&st, r) != NO;
        let mut next = st.clone();
        let fb = &out.fbs[insn.ic_frame()];
        match insn.op {
            // The allocation: `acc` holds a new object (nothing holds the
            // previous one any more, checked above).
            _ if i == a => {
                (next.yes, next.maybe) = ([0; 4], [0; 4]);
                next.acc = YES;
                next.shape = root;
            }
            Op::Ldar => next.acc = if r < nregs { get(&st, r) } else { NO },
            Op::Star => set(&mut next, r, st.acc),
            Op::GetNamed if reg_held => {
                if get(&st, r) != YES {
                    return None;
                }
                let shape = st.shape.live();
                let slot = shape.lookup(fb.name(&insn))? as usize;
                if shape.attrs()[slot] & crate::object::ACCESSOR != 0 {
                    return None;
                }
                if shape.location(slot as u32) < 0 {
                    return None;
                }
                rewrites.insert(i, (slot, true));
                next.acc = NO;
            }
            Op::SetNamed if reg_held => {
                if get(&st, r) != YES || st.acc != NO {
                    return None;
                }
                let shape = st.shape.live();
                let name = fb.name(&insn);
                let slot = match shape.lookup(name) {
                    Some(k) if shape.attrs()[k as usize] & crate::object::ACCESSOR != 0 => {
                        return None;
                    }
                    Some(k) => k as usize,
                    None => {
                        let Prop::Transition { shape: from, new_shape, .. } = out.props[i] else {
                            return None;
                        };
                        if from != st.shape as u64 {
                            return None;
                        }
                        next.shape = new_shape as *const Shape;
                        next.shape.live().lookup(name)? as usize
                    }
                };
                if (next.shape.live().location(slot as u32)) < 0 {
                    return None;
                }
                slots = slots.max(slot + 1);
                rewrites.insert(i, (slot, false));
            }
            _ => {
                // Any other use of it is an escape.
                let reads_held = (insn.reads_reg() && reg_held)
                    || (insn.is_call() && insn.call_reads().any(|q| q < nregs && get(&st, q) != NO))
                    || (insn.op == Op::SetKeyed && get(&st, insn.reg2 as usize) != NO)
                    || (st.acc != NO && reads_acc(&insn));
                if reads_held || insn.assume != 0 && reg_held {
                    return None;
                }
                if writes_acc(&insn).is_some() {
                    next.acc = NO;
                }
            }
        }
        if insn.falls_through() {
            work.push((i + 1, next.clone()));
        }
        if insn.jumps() {
            work.push((insn.target, next));
        }
    }
    let live = (0..n)
        .filter_map(|i| {
            let st = ins[i].as_ref()?;
            let regs: Vec<u8> =
                rs_iter(&st.yes).filter(|&q| q < nregs && rs_has(&live[i], q)).map(|q| q as u8).collect();
            (!regs.is_empty()).then_some((i, st.shape, regs))
        })
        .collect();
    let rewrites = rewrites.into_iter().map(|(i, (k, load))| (i, k, load)).collect::<Vec<_>>();
    (!rewrites.is_empty() && ins[a].is_some() && out.nregs + slots <= 256).then_some(Replacement {
        rewrites,
        slots,
        live,
    })
}

/// Whether `insn` reads `acc` (conservatively: unless it is known not to).
fn reads_acc(insn: &Insn) -> bool {
    insn.takes_acc()
        || !matches!(
            insn.op,
            Op::Ldar
                | Op::LdaCallee
                | Op::LdaNewTarget
                | Op::LdaSmi
                | Op::LdaUndefined
                | Op::LdaNull
                | Op::LdaHole
                | Op::LdaTrue
                | Op::LdaFalse
                | Op::LdaGlobal
                | Op::LdaConstant
                | Op::Jump
                | Op::Nop
                | Op::GetNamed
                | Op::CreateArray
                | Op::CreateObject
                | Op::CreateClosure
                | Op::CreateRegExp
                | Op::CreateArguments
                | Op::Call
                | Op::CallUndefined
                | Op::Construct
                | Op::IteratorOpen
                | Op::IteratorNext
        )
}

fn apply_replacement(out: &mut Lowered, a: usize, plan: Replacement) {
    let base = out.nregs;
    out.nregs += plan.slots;
    let h = |slot: usize| (base + slot) as u8;
    for (i, slot, load) in plan.rewrites {
        let j = out.insns[i];
        out.insns[i] = synth(if load { Op::Ldar } else { Op::Star }, h(slot), j.frame as usize, j.pc);
        out.props[i] = Prop::None;
    }
    // The allocation: only its checks (`acc` = `undefined`).
    out.insns[a].native = 3;
    for (i, shape, regs) in plan.live {
        // (An exit allocates the object with it.)
        crate::object::pin_shape(shape);
        let fields = (0..shape.live().keys().len()).map(h).collect();
        // Before the objects replaced earlier: one may hold this one in a
        // field (a slot register this allocation writes). (Not the other
        // way: an object stored into one replaced later escapes there.)
        out.mats.entry(i).or_default().insert(0, Rc::new(Mat { shape, fields, regs }));
    }
}

/// A global loaded again in straight-line code, its earlier load still in
/// a register: `Ldar` that register, a copy (see [`TypeState::same`]), so
/// a shape guard on one holds for both. Not past a jump target, a store
/// to a global, a call not inlined (which may store one), a bail, or a
/// property store that might be to the global object (its receiver's
/// shape unknown, or the global's).
fn reuse_global_loads(out: &mut Lowered) {
    let n = out.insns.len();
    let mut target = vec![false; n + 1];
    for i in out.insns.iter().filter(|i| i.jumps()) {
        if i.target <= n {
            target[i.target] = true;
        }
    }
    let global_shape = out.fbs.first().map_or(0, |f| unsafe { Obj::from_ptr(f.global) }.shape() as u64);
    let may_store_global = |p: &Prop| match *p {
        Prop::Own { shape, .. } | Prop::Oop { shape, .. } | Prop::Transition { shape, .. } => shape == global_shape,
        Prop::Poly { n, at } => poly_cases(&out.polys, n, at).iter().any(|c| c.is_family() || c.shape == global_shape),
        _ => true,
    };
    // (name, register holding its value), and the name `acc` holds.
    let mut known: Vec<(Atom, u8)> = Vec::new();
    let mut acc: Option<Atom> = None;
    for k in 0..n {
        if target[k] {
            known.clear();
            acc = None;
        }
        let i = out.insns[k];
        if i.bail {
            known.clear();
            acc = None;
            continue;
        }
        match i.op {
            Op::LdaGlobal => {
                let name = out.fbs[i.ic_frame()].name(&i);
                if let Some(&(_, r)) = known.iter().find(|(m, _)| *m == name) {
                    out.insns[k] = synth(Op::Ldar, r, i.frame as usize, i.pc);
                    out.props[k] = Prop::None;
                }
                acc = Some(name);
            }
            Op::Star => {
                known.retain(|&(_, r)| r != i.reg);
                if let Some(name) = acc {
                    known.push((name, i.reg));
                }
            }
            Op::Ldar => acc = known.iter().find(|&&(_, r)| r == i.reg).map(|&(m, _)| m),
            Op::StaGlobal | Op::Call | Op::CallUndefined | Op::Construct => {
                known.clear();
                acc = None;
            }
            Op::TestIn if i.delete != 0 => {
                known.clear();
                acc = None;
            }
            Op::SetNamed | Op::SetKeyed if may_store_global(&out.props[k]) && i.op == Op::SetNamed => {
                known.clear();
                acc = None;
            }
            _ => {
                if writes_acc(&i).is_some() {
                    acc = None;
                }
            }
        }
    }
}

/// A field loaded again from a register not written since, its earlier
/// load still in a register on every path there: `Ldar` that register (a
/// copy of it, typed as the loads made it). Forward, known fields meeting
/// by intersection at joins; nothing known at a loop header (compiled code
/// may be entered there) or the start. A field
/// changes only by a store or by bytecode run meanwhile, and compiled code
/// runs bytecode only in calls (a conversion needing a `valueOf`, a getter,
/// a setter, a trap leave it for the interpreter: see `RT_REDO`). So the
/// known fields are forgotten at a call but to an inlined native, a
/// `delete`, a store but a field's (which forgets the fields at its offset),
/// and any instruction not known to run none (`keeps_fields`).
fn reuse_field_loads(out: &mut Lowered) {
    type Field = (u64, i32, bool);
    /// (receiver, field, register holding it), and the field `acc` holds.
    #[derive(Clone, Default, PartialEq)]
    struct Known {
        fields: Vec<(u8, Field, u8)>,
        acc: Option<(u8, Field)>,
    }
    let n = out.insns.len();
    if n == 0 {
        return;
    }
    let field = |p: &Prop| match *p {
        Prop::Own { shape, off, .. } => Some((shape, off, false)),
        Prop::Oop { shape, off, .. } => Some((shape, off, true)),
        _ => None,
    };
    let reusable = |i: &Insn| !i.check_only && i.hoisted.get().is_none() && i.guard == 0 && i.assume == 0;
    let insns = &out.insns;
    let props = &out.props;
    // The state after instruction `k`, from the state before it.
    let step = |k: usize, s: &mut Known| {
        let i = &insns[k];
        if i.bail || i.delete != 0 {
            *s = Known::default();
            return;
        }
        match (i.op, field(&props[k])) {
            (Op::GetNamed, Some(f)) if !i.check_only && i.hoisted.get().is_none() => s.acc = Some((i.reg, f)),
            // (A code-less `Star`, `check_only`, writes nothing the register
            // can be trusted to hold; a code-less `Ldar` loads nothing.)
            (Op::Star, _) => {
                s.fields.retain(|e| e.0 != i.reg && e.2 != i.reg);
                if let Some((o, f)) = s.acc
                    && o != i.reg
                    && !i.check_only
                {
                    s.fields.push((o, f, i.reg));
                }
            }
            (Op::Ldar, _) if i.check_only => s.acc = None,
            (Op::Ldar, _) => s.acc = s.fields.iter().find(|e| e.2 == i.reg).map(|e| (e.0, e.1)),
            (Op::Mov, _) => {
                s.fields.retain(|e| e.0 != i.reg2 && e.2 != i.reg2);
                s.acc = s.acc.filter(|a| a.0 != i.reg2);
            }
            // (Another object's field at that offset, or this one's.)
            (Op::SetNamed, Some((_, off, oop))) => {
                s.fields.retain(|e| (e.1.1, e.1.2) != (off, oop));
                s.acc = s.acc.filter(|a| (a.1.1, a.1.2) != (off, oop));
            }
            (op, _) if i.is_call() && i.native != 0 && !i.rt_intrinsic() || keeps_fields(op) => {
                if writes_acc(i).is_some() {
                    s.acc = None;
                }
            }
            _ => *s = Known::default(),
        }
    };
    // In order, one pass: a loop header starts with nothing known, so
    // only forward jumps carry states (`pending`, met there).
    let mut header = vec![false; n];
    for (k, i) in insns.iter().enumerate() {
        if i.jumps() && i.target <= k {
            header[i.target] = true;
        }
    }
    let meet = |d: &mut Known, s: &Known| {
        d.fields.retain(|e| s.fields.contains(e));
        if d.acc != s.acc {
            d.acc = None;
        }
    };
    let mut pending: HashMap<usize, Known> = HashMap::default();
    // The state falling into instruction `k` (None: nothing falls in).
    let mut cur: Option<Known> = Some(Known::default());
    let mut reuse: Vec<(usize, u8)> = Vec::new();
    for k in 0..n {
        let jumped = pending.remove(&k);
        let mut s = match (cur.take(), jumped) {
            _ if header[k] => Known::default(),
            (Some(mut a), Some(b)) => {
                meet(&mut a, &b);
                a
            }
            (Some(a), None) | (None, Some(a)) => a,
            // Unreachable.
            (None, None) => continue,
        };
        let i = &insns[k];
        if i.op == Op::GetNamed
            && reusable(i)
            && let Some(f) = field(&props[k])
            && let Some(&(.., r)) = s.fields.iter().find(|e| e.0 == i.reg && e.1 == f)
        {
            reuse.push((k, r));
        }
        step(k, &mut s);
        if i.jumps() && i.target > k && i.target < n {
            match pending.get_mut(&i.target) {
                Some(d) => meet(d, &s),
                None => {
                    pending.insert(i.target, s.clone());
                }
            }
        }
        if i.falls_through() {
            cur = Some(s);
        }
    }
    // (An `Ldar` of the register holding the field leaves the same state as
    // the load did.)
    for (k, r) in reuse {
        let i = out.insns[k];
        out.insns[k] = synth(Op::Ldar, r, i.frame as usize, i.pc);
        out.props[k] = Prop::None;
    }
}

/// Whether an instruction stores no field and runs no bytecode in compiled
/// code (see [`reuse_field_loads`]). (A conversion's `valueOf`, a getter,
/// leave for the interpreter; an allocation's collection moves no field.)
fn keeps_fields(op: Op) -> bool {
    matches!(
        op,
        Op::Nop
            | Op::LdaSmi
            | Op::LdaConstant
            | Op::LdaUndefined
            | Op::LdaNull
            | Op::LdaTrue
            | Op::LdaFalse
            | Op::LdaHole
            | Op::LdaGlobal
            | Op::LdaGlobalInsideTypeof
            | Op::LdaUpvalue
            | Op::LdaCallee
            | Op::LdaNewTarget
            | Op::StaUpvalue
            | Op::CloseUpvalue
            | Op::CheckHole
            | Op::SuperConstructor
            | Op::GetNamed
            | Op::GetKeyed
            | Op::Add
            | Op::AddSmi
            | Op::Sub
            | Op::SubSmi
            | Op::Mul
            | Op::MulSmi
            | Op::Div
            | Op::DivSmi
            | Op::Mod
            | Op::ModSmi
            | Op::Inc
            | Op::Dec
            | Op::Negate
            | Op::BitNot
            | Op::BitAnd
            | Op::BitAndSmi
            | Op::BitOr
            | Op::BitOrSmi
            | Op::BitXor
            | Op::ShiftLeft
            | Op::ShiftLeftSmi
            | Op::ShiftRight
            | Op::ShiftRightSmi
            | Op::ShiftRightLogical
            | Op::ShiftRightLogicalSmi
            | Op::ToNumber
            | Op::ToNumeric
            | Op::TypeOf
            | Op::TestEqual
            | Op::TestStrictEqual
            | Op::TestEqualSmi
            | Op::TestLessThan
            | Op::TestGreaterThan
            | Op::TestLessThanOrEqual
            | Op::TestGreaterThanOrEqual
            | Op::TestNull
            | Op::TestUndefined
            | Op::TestNullish
            | Op::Jump
            | Op::JumpIfTrue
            | Op::JumpIfFalse
            | Op::JumpIfToBooleanTrue
            | Op::JumpIfToBooleanFalse
            | Op::JumpIfLess
            | Op::JumpIfLessEqual
            | Op::JumpIfGreater
            | Op::JumpIfGreaterEqual
            | Op::JumpIfLessSmi
            | Op::JumpIfLessEqualSmi
            | Op::JumpIfGreaterSmi
            | Op::JumpIfGreaterEqualSmi
            | Op::JumpIfStrictEqualSmi
            | Op::CreateObject
            | Op::CreateArray
            | Op::CreateClosure
            | Op::CreateRegExp
    )
}

/// Loads of objects that mostly stay what they are: a global's (a
/// function, say) and properties of an object so loaded, or loaded so
/// (`C.parent.prototype.m`), and int32s of int32 fields so found
/// (`Dir.FORWARD`). Each becomes the value it has now
/// ([`Prop::Const`]), after a check that its slot still holds it (or, for
/// a prototype's property, that the receiver's shape is the one the cache
/// found it under); none for a slot of a prototype, which holds its value
/// while the prototype epoch the code is compiled under holds (see
/// `Vm::store_field`). A guard on the callee then needs no code if its
/// register holds the function. Only in-object slots (out-of-line ones
/// move when they grow), in straight-line code (registers' values known
/// from the last jump target on), not where such a check exited, and not
/// a global the code stores to. None for a constant field (see
/// `FieldCell`): a store that changes it drops the code, which notices
/// after calls; so not one the code itself may store to (by name, or any
/// with a keyed store), through the runtime.
fn fold_constant_loads(out: &mut Lowered, exits: &HashMap<(usize, usize), u32>) {
    use crate::object::{Object, PROTOTYPE};
    let n = out.insns.len();
    let mut target = vec![false; n + 1];
    for i in out.insns.iter().filter(|i| i.jumps()) {
        if i.target <= n {
            target[i.target] = true;
        }
    }
    let word = |at: u64| unsafe { *(at as *const u64) };
    let object = |v: u64| Value::from_bits(v).is_cell().then_some(v as *mut Object);
    let proto = |o: *mut Object| unsafe { Obj::from_ptr(o) }.flags() & PROTOTYPE != 0;
    // Fields the code may store to. A keyed store's stencils write an
    // array's elements, or go through the runtime for a typed array (which
    // may add it a named property); only `set_keyed_rt` writes any object's.
    let keyed_store = |rt: bool| {
        (0..n).any(|k| out.insns[k].op == Op::SetKeyed && matches!(out.props[k], Prop::Runtime | Prop::Append) == rt)
    };
    let (keyed, keyed_typed) = (keyed_store(true), keyed_store(false));
    let set: Vec<Atom> =
        (out.insns.iter()).filter(|i| i.op == Op::SetNamed).map(|i| out.fbs[i.ic_frame()].name(i)).collect();
    // The cell of `o`'s field `name`, if constant and not stored to.
    let constant = |o: *mut Object, name: Atom| {
        let s = unsafe { Obj::from_ptr(o) }.shape().live();
        let typed = unsafe { Obj::from_ptr(o) }.class() == crate::object::Class::TypedArray;
        (s.lookup(name).map(|slot| s.field_cell(slot)))
            .filter(|c| c.is_constant() && !keyed && !(typed && keyed_typed) && !set.contains(&name))
    };
    // Globals the code stores to: likely to change.
    let stored: Vec<Atom> =
        (out.insns.iter()).filter(|i| i.op == Op::StaGlobal).map(|i| out.fbs[i.ic_frame()].name(i)).collect();
    // Registers known to hold a value, and what `acc` holds.
    let mut known: Vec<(u8, u64)> = Vec::new();
    let mut acc: Option<u64> = None;
    for k in 0..n {
        let i = out.insns[k];
        if target[k] || i.bail {
            known.clear();
            acc = None;
        }
        if i.bail {
            continue;
        }
        let exited = || exits.contains_key(&(out.frames[i.frame as usize].code as usize, i.pc));
        let of = |r: u8| known.iter().find(|&&(x, _)| x == r).map(|&(_, v)| v);
        // (value, the word checked and what it must be, field type, the
        // object).
        let folded = match (i.op, out.props[k]) {
            _ if i.check_only => None,
            (
                Op::LdaGlobal,
                Prop::Global { shape, global, off, oop, ft },
                // (Not a global the global scope's block-scoped binding has
                // shadowed since: the global object's shape changed then, see
                // `Vm::declare_lexical`.)
            ) if word(global) == shape => {
                let at = global + off as u64;
                let name = out.fbs[i.ic_frame()].name(&i);
                // An out-of-line slot moves when the slots grow: only
                // without a check (a constant field).
                let at = if oop { unsafe { *((global + 16) as *const u64) + off as u64 } } else { at };
                let check = if constant(global as *mut Object, name).is_some() { 0 } else { at };
                (!(oop && check != 0) && !stored.contains(&name)).then(|| (word(at), check, word(at), ft, global))
            }
            (Op::GetNamed, Prop::Own { shape, off, ft }) => {
                of(i.reg).and_then(object).filter(|&o| word(o as u64) == shape).and_then(|o| {
                    let at = o as u64 + off as u64;
                    let name = out.fbs[i.ic_frame()].name(&i);
                    let fixed = proto(o) || constant(o, name).is_some();
                    if proto(o) {
                        rely_on_slot(at);
                    }
                    // Checked by the slot's word only, which holds the
                    // field while the object keeps its shape's slots: a
                    // delete of another property moves the next one's
                    // value into it (`Vm::delete_named`), which may be the
                    // same. The object leaving its shape drops the code
                    // (`Shape::lineage_relied`, as for an `Ext` type).
                    if !fixed {
                        let s = (shape as *const Shape).live();
                        if s.left.get() {
                            return None;
                        }
                        s.lineage_relied.set(true);
                    }
                    Some((word(at), if fixed { 0 } else { at }, word(at), ft, o as u64))
                })
            }
            (Op::GetNamed, Prop::Proto { shape, addr, ft }) => {
                of(i.reg).and_then(object).filter(|&o| word(o as u64) == shape).map(|o| {
                    rely_on_slot(addr);
                    // (A prototype's, unchecked: which keeps its shape.)
                    if proto(o) {
                        rely_on_protos(crate::object::object_value(o));
                    }
                    (word(addr), if proto(o) { 0 } else { o as u64 }, shape, ft, o as u64)
                })
            }
            _ => None,
        };
        let folded = folded
            .filter(|&(value, _, _, ft, _)| {
                // An object, or an int32 of an int32 field.
                let int = Value::from_bits(value).is_int32() && ft == FieldType::Int;
                (object(value).is_some() || int) && !exited()
            })
            .map(|(value, at, expect, ft, obj)| {
                // The lowered code (versions compile from it) refers to the
                // cell from now on, whether or not a version embeds it.
                let vm = crate::interp::current_vm();
                if Value::from_bits(value).is_cell() && !vm.is_null() {
                    unsafe { (*vm).heap.keep(value as usize) };
                }
                (value, at, expect, ft, obj)
            })
            .map(|(value, at, expect, ft, obj)| Prop::Const {
                value,
                at,
                expect: if at == 0 { 0 } else { expect },
                ft,
                obj,
            });
        match i.op {
            Op::LdaGlobal | Op::GetNamed => {
                acc = None;
                if let Some(p @ Prop::Const { value, at, obj, .. }) = folded {
                    // Without a check: a store that changes it must drop
                    // the code.
                    if at == 0
                        && let Some(c) = constant(obj as *mut Object, out.fbs[i.ic_frame()].name(&i))
                    {
                        c.fold();
                    }
                    out.props[k] = p;
                    acc = Some(value);
                }
            }
            Op::Star => {
                known.retain(|&(r, _)| r != i.reg);
                if let Some(v) = acc
                    && !i.check_only
                {
                    known.push((i.reg, v));
                }
            }
            Op::Ldar => acc = of(i.reg),
            Op::Nop if i.guard != 0 && !i.next_case && !i.on_shape && !i.tail && i.alloc == 0 => {
                if of(i.reg) == Some(i.guard) {
                    out.insns[k].guard = 0;
                }
            }
            _ => {
                if writes_acc(&i).is_some() || i.is_call() {
                    acc = None;
                }
            }
        }
    }
}

/// The checks of constant loads ([`Prop::Const`]) in a loop that nothing
/// in the loop can make fail, moved before it: the load in the loop is the
/// constant alone. Not in a loop that calls (anything may change then),
/// stores through the runtime or by key, or stores into objects with the
/// checked object's shape or one extending it (`StaGlobal`: into the
/// global object). The checks go where the loop is entered: before its
/// header if that is entered by falling into it (and jumps from outside
/// to it go to them), else before the jump into the loop (a `for` jumping
/// to its condition), with a copy before the header for code entered
/// there (compiled code is entered at a loop's header, by its bytecode
/// offset, which the checks carry: see `JitFunction::index_of`). Not into
/// a loop holding another loop of the function itself (entered at its
/// header, it would skip the checks), nor one jumped into elsewhere.
/// A check failing exits before the loop (`HOISTED`), and its load isn't
/// compiled as a constant again.
fn hoist_guards(out: &mut Lowered) {
    let n = out.insns.len();
    let insns = &out.insns;
    // Loops: header, last backward jump to it.
    let mut loops: Vec<(usize, usize)> = Vec::new();
    for (j, i) in insns.iter().enumerate() {
        if i.jumps() && i.target <= j {
            match loops.iter_mut().find(|l| l.0 == i.target) {
                Some(l) => l.1 = l.1.max(j),
                None => loops.push((i.target, j)),
            }
        }
    }
    loops.sort_by_key(|&(t, e)| e - t);
    let global = out.fbs.first().map_or(0, |f| f.global as u64);
    let word = |at: u64| unsafe { *(at as *const u64) };
    // Insertions before an instruction: the checks, and which jumps to
    // the instruction go to them (`Some(loop)`: from outside the loop;
    // `None`: all, or with `false` none).
    struct Group {
        at: usize,
        checks: Vec<usize>,
        frame: u8,
        pc: usize,
        enter: Option<(usize, usize)>,
        all: bool,
    }
    let mut groups: Vec<Group> = Vec::new();
    let mut taken = vec![false; n];
    for &(t, e) in &loops {
        let inside = |k: usize| t <= k && k <= e;
        // Another loop of the function's own frame inside: entered there.
        if loops.iter().any(|&(u, _)| u != t && inside(u) && insns[u].frame == 0) {
            continue;
        }
        // What the loop may store into.
        let (mut all, mut shapes, mut globals) = (false, Vec::new(), false);
        for i in &insns[t..=e] {
            if i.bail {
                continue;
            }
            if i.is_call() && (i.native == 0 || i.rt_intrinsic()) || i.delete != 0 {
                all = true;
            }
        }
        for k in t..=e {
            let i = &insns[k];
            if i.bail {
                continue;
            }
            match (i.op, out.props[k]) {
                (Op::SetNamed, Prop::Own { shape, .. } | Prop::Oop { shape, .. } | Prop::Transition { shape, .. }) => {
                    shapes.push(shape)
                }
                // (A family's stores may be to any of its descendants.)
                (Op::SetNamed, Prop::Poly { n, at }) => {
                    let cases = poly_cases(&out.polys, n, at);
                    all |= cases.iter().any(|c| c.is_family());
                    shapes.extend(cases.iter().map(|c| c.shape))
                }
                (Op::SetNamed | Op::SetKeyed, _) => all = true,
                (Op::StaGlobal, _) => globals = true,
                _ => {}
            }
        }
        if all {
            continue;
        }
        // Entered by falling into the header (`A`), or by a jump just
        // before it (`B`); from outside, nothing else jumps in.
        let fall = t == 0 || insns[t - 1].falls_through() && !insns[t - 1].jumps();
        let jump = t > 0 && insns[t - 1].op == Op::Jump && !insns[t - 1].bail && inside(insns[t - 1].target);
        if !fall && !jump {
            continue;
        }
        let jumps_in = insns.iter().enumerate().any(|(j, i)| {
            i.jumps() && !inside(j) && inside(i.target) && !(fall && i.target == t) && !(jump && j == t - 1)
        });
        if jumps_in {
            continue;
        }
        let checks: Vec<usize> = (t..=e)
            .filter(|&k| {
                !taken[k]
                    && !insns[k].bail
                    && matches!(out.props[k], Prop::Const { at, obj, .. } if at != 0 && obj != 0
                    && !(globals && obj == global)
                    && !shapes.iter().any(|&s| {
                        let o = word(obj) as *const Shape;
                        s == o as u64 || unsafe { extends(s as *const Shape, o) }
                    }))
            })
            .collect();
        if checks.is_empty() {
            continue;
        }
        // (where, from outside which loop jumps enter, whether all do).
        type Place = (usize, Option<(usize, usize)>, bool);
        let places: Vec<Place> = if fall {
            vec![(t, Some((t, e)), false)]
        } else if insns[t].frame == 0 {
            vec![(t - 1, None, true), (t, None, false)]
        } else {
            vec![(t - 1, None, true)]
        };
        if places.iter().any(|p| groups.iter().any(|g| g.at == p.0)) {
            continue;
        }
        for &k in &checks {
            taken[k] = true;
        }
        for (at, enter, all) in places {
            groups.push(Group { at, checks: checks.clone(), frame: insns[at].frame, pc: insns[at].pc, enter, all });
        }
    }
    if groups.is_empty() {
        return;
    }
    groups.sort_by_key(|g| g.at);
    // Rebuild, with the checks inserted.
    let mut new_of = vec![0; n + 1];
    let mut start_of: HashMap<usize, usize> = HashMap::default();
    let extra: usize = groups.iter().map(|g| g.checks.len()).sum();
    let (mut insns2, mut props2) = (Vec::with_capacity(n + extra), Vec::with_capacity(n + extra));
    let mut g = 0;
    for k in 0..=n {
        while g < groups.len() && groups[g].at == k {
            start_of.insert(k, insns2.len());
            for &c in &groups[g].checks {
                let mut check = synth(Op::Nop, 0, groups[g].frame as usize, groups[g].pc);
                check.hoisted = Hoisted::at(out.insns[c].frame, out.insns[c].pc as u32);
                insns2.push(check);
                props2.push(out.props[c]);
            }
            g += 1;
        }
        new_of[k] = insns2.len();
        if k < n {
            insns2.push(out.insns[k]);
            props2.push(out.props[k]);
        }
    }
    // The loads keep only their constants.
    for g in &groups {
        for &c in &g.checks {
            if let Prop::Const { at, expect, .. } = &mut props2[new_of[c]] {
                (*at, *expect) = (0, 0);
            }
        }
    }
    for (k, i) in out.insns.iter().enumerate() {
        if !(i.jumps() || i.bail && i.target > 0) {
            continue;
        }
        let t = i.target;
        let to = match groups.iter().find(|g| g.at == t) {
            Some(g) if g.all => start_of[&t],
            Some(g) => match g.enter {
                Some((a, b)) if !(a <= k && k <= b) => start_of[&t],
                _ => new_of[t],
            },
            None => new_of[t],
        };
        insns2[new_of[k]].target = to;
    }
    out.insns = insns2;
    out.props = props2;
}

/// Loads of constant fields (see `object::FieldCell`) from objects a loop
/// doesn't change, moved before the loop into registers of their own
/// (the first and how many, reserved by [`hoist_candidates`]): the loop
/// reads the register. In DeltaBlue's `Plan.execute`, `this.v`
/// and `v.elms` were loaded every iteration (by hand, moving them out of
/// the loop: -5.2% cycles). The value can't change while the code runs: a
/// store changing a constant field drops code that took its value
/// (`FieldCell::fold`), which a running loop notices after its calls; and
/// the loop must not store to such a field itself (a store through the
/// runtime checks nothing after). Only fields of numbers or objects, which
/// never held `undefined` (filling one keeps it constant).
///
/// The receiver: a register the loop doesn't write, or one written just
/// before the load (no jump target between) with a copy of such a register
/// or of a hoisted load's value (the copies an inlined call makes of its
/// receiver). Placed as `hoist_guards` places checks, after them and after
/// scalar replacement: an exit from a moved load allocates what one at the
/// loop's header would. A load failing its check there exits before the
/// loop (`HOISTED`), and isn't moved again.
/// An upper bound on what [`hoist_loads`] moves, in one pass, to reserve
/// registers and to skip it where it would find nothing (it went over the
/// code several times: lowering 0.8 ms more on 87): twice the loads in
/// loops of a field it could move from a register written just before
/// with such a load's value (the chains it moves, with their heads).
fn hoist_candidates(out: &Lowered) -> usize {
    let insns = &out.insns;
    let n = insns.len();
    // How many loops each instruction is in (back jumps' ranges).
    let mut depth = vec![0i32; n + 1];
    let mut any = false;
    for (j, i) in insns.iter().enumerate() {
        if i.jumps() && i.target <= j {
            depth[i.target] += 1;
            depth[j + 1] -= 1;
            any = true;
        }
    }
    if !any {
        return 0;
    }
    let movable = |k: usize| {
        let i = &insns[k];
        i.op == Op::GetNamed
            && !i.bail
            && !i.check_only
            && i.guard == 0
            && matches!(
                out.props[k],
                Prop::Own { ft: FieldType::Int | FieldType::Num | FieldType::Obj(_), .. }
                    | Prop::Oop { ft: FieldType::Int | FieldType::Num | FieldType::Obj(_), .. }
            )
    };
    let mut from_load = [false; 256];
    let (mut count, mut inside) = (0, 0);
    for k in 0..n {
        inside += depth[k];
        let i = &insns[k];
        if inside > 0 && movable(k) && from_load[i.reg as usize] {
            count += 2;
        }
        match i.op {
            _ if i.bail => {}
            Op::Star => from_load[i.reg as usize] = k > 0 && movable(k - 1),
            Op::Mov => from_load[i.reg2 as usize] = false,
            _ => {}
        }
    }
    count
}

fn hoist_loads(out: &mut Lowered, exits: &HashMap<(usize, usize), u32>, (base, max): (usize, usize)) -> usize {
    let n = out.insns.len();
    let insns = &out.insns;
    // One pass: the loops (header, last backward jump to it), the jumps,
    // jump targets, the fields the code may change by name (not by a
    // transition, which adds the field to an object that hadn't it:
    // filling it, see `FieldCell`), and the registers earlier rounds took.
    let spare_regs = base..base + max;
    let mut loops: Vec<(usize, usize)> = Vec::new();
    let mut jumps: Vec<(usize, usize)> = Vec::new();
    let mut target = vec![false; n + 1];
    let mut set: Vec<Atom> = Vec::new();
    let mut used = 0;
    for (j, i) in insns.iter().enumerate() {
        if i.jumps() {
            jumps.push((j, i.target));
            target[i.target.min(n)] = true;
            if i.target <= j {
                match loops.iter_mut().find(|l| l.0 == i.target) {
                    Some(l) => l.1 = l.1.max(j),
                    None => loops.push((i.target, j)),
                }
            }
        } else if i.bail && i.target > 0 {
            target[i.target.min(n)] = true;
        }
        match i.op {
            _ if i.bail => {}
            Op::SetNamed if !matches!(out.props[j], Prop::Transition { .. }) => set.push(out.fbs[i.ic_frame()].name(i)),
            Op::Star if spare_regs.contains(&(i.reg as usize)) => used = used.max(i.reg as usize + 1 - base),
            _ => {}
        }
    }
    if loops.is_empty() {
        return 0;
    }
    // Innermost first: a load moves once, out of its innermost loop.
    loops.sort_by_key(|&(t, e)| e - t);
    // A hoisted load's value: from a register, or another hoisted load's.
    #[derive(Clone, Copy, PartialEq)]
    enum Src {
        Reg(u8),
        Load(usize),
    }
    struct Group {
        at: usize,
        loads: Vec<(usize, Src)>,
        frame: u8,
        pc: usize,
        enter: Option<(usize, usize)>,
        all: bool,
    }
    // A load an earlier round moved before an inner loop (`GetNamed;
    // Star` into a register of its own): moving it again keeps its
    // register, and the pair before the inner loop goes.
    let moved = |k: usize| -> Option<u8> {
        let (i, next) = (insns[k], insns.get(k + 1)?);
        (i.hoisted.get().is_some() && next.op == Op::Star && spare_regs.contains(&(next.reg as usize)))
            .then_some(next.reg)
    };
    let mut groups: Vec<Group> = Vec::new();
    let mut taken = vec![false; n];
    let mut count = 0;
    // Where compiled code entered at loop header `u` (by its bytecode
    // offset, `JitFunction::index_of`) starts: the first of the copies
    // earlier rounds put before it, which carry its offset.
    let entry_at = |u: usize| {
        let mut k = u;
        while k > 0 && insns[k - 1].frame == 0 && insns[k - 1].pc == insns[u].pc && !target[k] {
            k -= 1;
        }
        k
    };
    for &(t, e) in &loops {
        let inside = |k: usize| t <= k && k <= e;
        // Loops of the function's own frame inside, where compiled code
        // may be entered (tiering up there): each gets a copy of the loads
        // where that entry lands. Only loops entered by a jump to their
        // condition, so nothing else gets there: a loop entered by falling
        // into it would run the copy at every iteration around it.
        let mut nested: Vec<usize> = Vec::new();
        let mut ok = true;
        for &(u, _) in loops.iter().filter(|&&(u, _)| u != t && inside(u) && insns[u].frame == 0) {
            let at = entry_at(u);
            let jumped =
                at > 0 && insns[at - 1].op == Op::Jump && !insns[at - 1].bail && (at..=u).all(|k| k == u || !target[k]);
            if !jumped {
                ok = false;
                break;
            }
            nested.push(at);
        }
        if !ok {
            continue;
        }
        // Entered as `hoist_guards` requires.
        let fall = t == 0 || insns[t - 1].falls_through() && !insns[t - 1].jumps();
        let jump = t > 0 && insns[t - 1].op == Op::Jump && !insns[t - 1].bail && inside(insns[t - 1].target);
        if !fall && !jump {
            continue;
        }
        let jumps_in =
            jumps.iter().any(|&(j, to)| !inside(j) && inside(to) && !(fall && to == t) && !(jump && j == t - 1));
        if jumps_in {
            continue;
        }
        // One pass over the loop: the registers it writes, whether it has
        // loads, and no call through the runtime, which puts its callee's
        // frame at the call's window, below the moved loads' registers: the
        // callee's registers run over them. Direct calls' frames are past
        // them (`place_direct_frames`), as are their callees' after an exit.
        let mut wset: RegSet = [0; 4];
        let (mut loads_in, mut runtime_call) = (false, false);
        for k in t..=e {
            let i = &insns[k];
            if i.bail {
                continue;
            }
            match i.op {
                Op::Star => rs_add(&mut wset, i.reg as usize),
                Op::Mov => rs_add(&mut wset, i.reg2 as usize),
                Op::GetNamed => loads_in = true,
                _ if i.is_call() => runtime_call |= !matches!(out.props[k], Prop::Call { direct: true, .. }),
                _ if i.delete != 0 => runtime_call = true,
                _ => {}
            }
        }
        if !loads_in || runtime_call {
            continue;
        }
        let written = |r: u8| rs_has(&wset, r as usize);
        let mut loads: Vec<(usize, Src)> = Vec::new();
        // Going through the loop: each register's last write, and the
        // last jump target, so far.
        let mut last_write = [usize::MAX; 256];
        let mut last_target = t;
        for k in t..=e {
            let i = insns[k];
            if target[k] {
                last_target = k;
            }
            let wrote = (!i.bail).then_some(match i.op {
                Op::Star => Some(i.reg),
                Op::Mov => Some(i.reg2),
                _ => None,
            });
            let record = |last_write: &mut [usize; 256]| {
                if let Some(Some(r)) = wrote {
                    last_write[r as usize] = k;
                }
            };
            if taken[k] || i.op != Op::GetNamed || i.bail || i.check_only || i.guard != 0 {
                record(&mut last_write);
                continue;
            }
            let (shape, ft) = match out.props[k] {
                Prop::Own { shape, ft, .. } | Prop::Oop { shape, ft, .. } => (shape, ft),
                _ => continue,
            };
            if !matches!(ft, FieldType::Int | FieldType::Num | FieldType::Obj(_)) {
                continue;
            }
            let name = out.fbs[i.ic_frame()].name(&i);
            let sh = unsafe { &*(shape as *const Shape) };
            let constant = sh.lookup(name).is_some_and(|slot| sh.field_cell(slot).is_constant());
            let origin = match i.hoisted.get() {
                Some((f, pc)) => (out.frames[f as usize].code as usize, pc as usize),
                None => (out.frames[i.frame as usize].code as usize, i.pc),
            };
            if !constant || set.contains(&name) || exits.contains_key(&origin) {
                continue;
            }
            let src = if !written(i.reg) {
                Src::Reg(i.reg)
            } else {
                // The write just before it, in the same block.
                let j = last_write[i.reg as usize];
                if j == usize::MAX || last_target > j || j == t || target[j] {
                    continue;
                }
                let (w, prev) = (insns[j], insns[j - 1]);
                match (w.op, prev.op) {
                    (Op::Star, Op::Ldar) if !prev.bail && !written(prev.reg) => Src::Reg(prev.reg),
                    (Op::Star, Op::GetNamed) if loads.iter().any(|l| l.0 == j - 1) => Src::Load(j - 1),
                    (Op::Mov, _) if !written(w.reg) => Src::Reg(w.reg),
                    _ => continue,
                }
            };
            loads.push((k, src));
        }
        // Only chains: a load from a hoisted load's value (`this.v.elms`),
        // and those it reads. One load from a register the loop keeps
        // would be one load from the frame instead: nothing gained (31
        // 20% slower, the stores to the frame in the loop).
        let mut keep: Vec<bool> = loads.iter().map(|l| matches!(l.1, Src::Load(_))).collect();
        for k in (0..loads.len()).rev() {
            if let (true, Src::Load(j)) = (keep[k], loads[k].1)
                && let Some(p) = loads.iter().position(|l| l.0 == j)
            {
                keep[p] = true;
            }
        }
        let mut kept = keep.iter();
        loads.retain(|_| *kept.next().unwrap());
        if loads.is_empty() {
            continue;
        }
        type Place = (usize, Option<(usize, usize)>, bool);
        let mut places: Vec<Place> = if fall {
            vec![(t, Some((t, e)), false)]
        } else if insns[t].frame == 0 {
            vec![(t - 1, None, true), (entry_at(t), None, false)]
        } else {
            vec![(t - 1, None, true)]
        };
        places.extend(nested.iter().map(|&at| (at, None, false)));
        if places.iter().any(|p| groups.iter().any(|g| g.at == p.0)) {
            continue;
        }
        let new = loads.iter().filter(|l| moved(l.0).is_none()).count();
        if used + count + new > max {
            continue;
        }
        count += new;
        for &(k, _) in &loads {
            taken[k] = true;
        }
        for (at, enter, all) in places {
            groups.push(Group { at, loads: loads.clone(), frame: insns[at].frame, pc: insns[at].pc, enter, all });
        }
    }
    if groups.is_empty() {
        return 0;
    }
    // Each hoisted load's register: its own, if moved before.
    let mut reg_of: HashMap<usize, u8> = HashMap::default();
    let mut next = base + used;
    for g in &groups {
        for &(k, _) in &g.loads {
            reg_of.entry(k).or_insert_with(|| {
                moved(k).unwrap_or_else(|| {
                    next += 1;
                    (next - 1) as u8
                })
            });
        }
    }
    // The `Star`s of loads moved again go with them.
    let gone: HashSet<usize> = (reg_of.keys()).filter(|&&k| moved(k).is_some()).map(|&k| k + 1).collect();
    for g in &groups {
        for &(k, _) in &g.loads {
            let i = &out.insns[k];
            let name = out.fbs[i.ic_frame()].name(i);
            if let Prop::Own { shape, .. } | Prop::Oop { shape, .. } = out.props[k] {
                let sh = unsafe { &*(shape as *const Shape) };
                if let Some(slot) = sh.lookup(name) {
                    sh.field_cell(slot).fold();
                }
            }
        }
    }
    groups.sort_by_key(|g| g.at);
    let mut new_of = vec![0; n + 1];
    let mut start_of: HashMap<usize, usize> = HashMap::default();
    let extra: usize = groups.iter().map(|g| 2 * g.loads.len()).sum();
    let (mut insns2, mut props2) = (Vec::with_capacity(n + extra), Vec::with_capacity(n + extra));
    let mut g = 0;
    for k in 0..=n {
        while g < groups.len() && groups[g].at == k {
            start_of.insert(k, insns2.len());
            let (frame, pc) = (groups[g].frame as usize, groups[g].pc);
            // (Copies of one load, before two entries of an inner loop,
            // load once.)
            let mut done: Vec<u8> = Vec::new();
            for &(l, src) in &groups[g].loads {
                if done.contains(&reg_of[&l]) {
                    continue;
                }
                done.push(reg_of[&l]);
                let orig = out.insns[l];
                let mut load = Insn {
                    frame: frame as u8,
                    pc,
                    hoisted: if orig.hoisted.get().is_some() {
                        orig.hoisted
                    } else {
                        Hoisted::at(orig.frame, orig.pc as u32)
                    },
                    ..orig
                };
                load.reg = match src {
                    Src::Reg(r) => r,
                    Src::Load(j) => reg_of[&j],
                };
                insns2.push(load);
                props2.push(out.props[l]);
                insns2.push(synth(Op::Star, reg_of[&l], frame, pc));
                props2.push(Prop::None);
            }
            g += 1;
        }
        new_of[k] = insns2.len();
        if k < n {
            let i = out.insns[k];
            match reg_of.get(&k) {
                // Moved again, with its `Star`: nothing left here.
                Some(_) if moved(k).is_some() => {
                    insns2.push(synth(Op::Nop, 0, i.frame as usize, i.pc));
                    props2.push(Prop::None);
                }
                _ if gone.contains(&k) => {
                    insns2.push(synth(Op::Nop, 0, i.frame as usize, i.pc));
                    props2.push(Prop::None);
                }
                // The loop reads the register.
                Some(&r) => {
                    insns2.push(synth(Op::Ldar, r, i.frame as usize, i.pc));
                    props2.push(Prop::None);
                }
                None => {
                    insns2.push(i);
                    props2.push(out.props[k]);
                }
            }
        }
    }
    for (k, i) in out.insns.iter().enumerate() {
        if !(i.jumps() || i.bail && i.target > 0) {
            continue;
        }
        let t = i.target;
        let to = match groups.iter().find(|g| g.at == t) {
            Some(g) if g.all => start_of[&t],
            Some(g) => match g.enter {
                Some((a, b)) if !(a <= k && k <= b) => start_of[&t],
                _ => new_of[t],
            },
            None => new_of[t],
        };
        insns2[new_of[k]].target = to;
    }
    // Objects to allocate at exits: by the new indices, and for the moved
    // loads those of the instruction they go before.
    let mut mats: HashMap<usize, Vec<Rc<Mat>>> = HashMap::default();
    for (k, m) in std::mem::take(&mut out.mats) {
        if let Some(&start) = start_of.get(&k) {
            for j in start..new_of[k] {
                mats.insert(j, m.clone());
            }
        }
        mats.insert(new_of[k], m);
    }
    // Another round only if loads went before a loop inside another.
    let nested = groups.iter().any(|g| loops.iter().any(|&(u, v)| u < g.at && g.at <= v));
    out.mats = mats;
    out.insns = insns2;
    out.props = props2;
    if nested { reg_of.len() } else { 0 }
}

/// Jumps on a value known where they are: taken or not whatever happens,
/// so they become `Jump` or nothing. Known: what `LdaTrue`, `LdaFalse`,
/// `LdaUndefined`, `LdaNull` and `LdaSmi` load, through `Star`, `Ldar` and
/// `Mov`, along straight-line code: an inlined `return true` tested by the
/// caller, or a parameter an inlined call leaves `undefined`
/// (05-logical-or-default's `initial || 0`). Not past where control also
/// arrives from elsewhere (a jump target, which loop entries are), a bail,
/// or a call. `JumpIfTrue` and `JumpIfFalse` fold on booleans only. Never
/// in the registers closures capture (`captured`): an inlined closure's
/// `StaUpvalue`, or code any instruction may run (a getter, `valueOf`),
/// writes them; `fold_captured_tests` folds those once stencils are chosen.
fn fold_constant_tests(insns: &mut [Insn], captured: &[bool]) {
    // A value's truth, and whether it's a boolean.
    #[derive(Clone, Copy)]
    struct Known {
        truth: bool,
        boolean: bool,
    }
    let mut target = vec![false; insns.len()];
    for i in insns.iter().filter(|i| i.jumps()) {
        if let Some(t) = target.get_mut(i.target) {
            *t = true;
        }
    }
    // Each register's value, if set in generation `era` (forgetting them
    // all is starting the next).
    let mut regs: Vec<(u32, Option<Known>)> = vec![(0, None); 256];
    let mut era = 1;
    let get = |regs: &[(u32, Option<Known>)], era, r: u8| {
        let (g, v) = regs[r as usize];
        if g == era && captured.get(r as usize) != Some(&true) { v } else { None }
    };
    let mut acc: Option<Known> = None;
    let constant = |truth, boolean| Some(Known { truth, boolean });
    for k in 0..insns.len() {
        let i = insns[k];
        if target[k] || i.bail || i.is_call() {
            era += 1;
            acc = None;
        }
        if i.bail {
            continue;
        }
        match i.op {
            Op::LdaTrue => acc = constant(true, true),
            Op::LdaFalse => acc = constant(false, true),
            Op::LdaUndefined | Op::LdaNull => acc = constant(false, false),
            Op::LdaSmi => acc = constant(i.imm != 0, false),
            Op::Ldar => acc = get(&regs, era, i.reg),
            Op::Star => regs[i.reg as usize] = (era, acc),
            Op::Mov => regs[i.reg2 as usize] = (era, get(&regs, era, i.reg)),
            Op::Nop if i.alloc == 0 => {}
            Op::JumpIfToBooleanTrue | Op::JumpIfToBooleanFalse | Op::JumpIfTrue | Op::JumpIfFalse => {
                let on = matches!(i.op, Op::JumpIfToBooleanTrue | Op::JumpIfTrue);
                let to_boolean = matches!(i.op, Op::JumpIfToBooleanTrue | Op::JumpIfToBooleanFalse);
                if let Some(v) = acc
                    && (to_boolean || v.boolean)
                {
                    insns[k].op = if v.truth == on { Op::Jump } else { Op::Nop };
                }
            }
            _ => acc = None,
        }
        if !insns[k].falls_through() {
            era += 1;
            acc = None;
        }
    }
}

/// `fold_constant_tests` again, once `select` has chosen the stencils
/// (`sel`), for the tests it leaves: of registers closures capture
/// (`captured`). What a captured register holds is known only across
/// instructions whose stencils provably run no JS and write no upvalue:
/// register moves, constant loads, `Nop`s with no code, tests (ToBoolean
/// runs nothing), and arithmetic and compares on int32s and doubles (an
/// empty `case` is the generic stencil, through the runtime, which may
/// call `valueOf`; the typed ones compute inline, or exit, after which
/// this code doesn't go on). Anything else, an inlined `StaUpvalue` among
/// them, forgets the captured registers; the others are known as in
/// `fold_constant_tests`. The instructions with tests folded (`Jump` if
/// taken, else `Nop`), if any. Control flow only loses edges, so the
/// types, liveness and homes found with them still hold.
fn fold_captured_tests(insns: &[Insn], sel: &[Option<Sel>], captured: &[bool]) -> Option<Vec<Insn>> {
    if !captured.contains(&true) {
        return None;
    }
    let keeps = |i: &Insn, s: &Sel| {
        i.guard == 0
            && !i.next_case
            && match i.op {
                Op::Ldar
                | Op::Star
                | Op::Mov
                | Op::LdaTrue
                | Op::LdaFalse
                | Op::LdaUndefined
                | Op::LdaNull
                | Op::LdaSmi
                | Op::Jump
                | Op::JumpIfTrue
                | Op::JumpIfFalse
                | Op::JumpIfToBooleanTrue
                | Op::JumpIfToBooleanFalse => true,
                Op::Nop => s.base == "nop",
                Op::Add
                | Op::Sub
                | Op::Mul
                | Op::AddSmi
                | Op::Inc
                | Op::BitAnd
                | Op::BitOr
                | Op::BitXor
                | Op::ShiftLeft
                | Op::ShiftRight
                | Op::ShiftRightLogical
                | Op::BitAndSmi
                | Op::BitOrSmi => s.base == "nop" || !s.case.is_empty(),
                op => is_compare_jump(op) && !s.case.is_empty(),
            }
    };
    #[derive(Clone, Copy)]
    struct Known {
        truth: bool,
        boolean: bool,
    }
    let n = insns.len();
    let mut target = vec![false; n];
    for i in insns.iter().filter(|i| i.jumps()) {
        if let Some(t) = target.get_mut(i.target) {
            *t = true;
        }
    }
    // Each register's value, if set in generation `era` and, for a
    // captured one, `cap` (forgetting them all is starting the next era;
    // the captured ones, the next `cap`).
    let mut regs: Vec<(u32, u32, Option<Known>)> = vec![(0, 0, None); 256];
    let (mut era, mut cap) = (1, 1);
    let is_captured = |r: u8| captured.get(r as usize) == Some(&true);
    let get = |regs: &[(u32, u32, Option<Known>)], era, cap, r: u8| {
        let (g, c, v) = regs[r as usize];
        if g == era && (c == cap || !is_captured(r)) { v } else { None }
    };
    let mut acc: Option<Known> = None;
    let constant = |truth, boolean| Some(Known { truth, boolean });
    let mut out: Option<Vec<Insn>> = None;
    for k in 0..n {
        let i = insns[k];
        if target[k] || i.bail || i.is_call() {
            era += 1;
            acc = None;
        }
        if i.bail {
            continue;
        }
        let Some(s) = &sel[k] else {
            era += 1;
            acc = None;
            continue;
        };
        if !keeps(&i, s) {
            cap += 1;
        }
        match i.op {
            Op::LdaTrue => acc = constant(true, true),
            Op::LdaFalse => acc = constant(false, true),
            Op::LdaUndefined | Op::LdaNull => acc = constant(false, false),
            Op::LdaSmi => acc = constant(i.imm != 0, false),
            Op::Ldar => acc = get(&regs, era, cap, i.reg),
            Op::Star => regs[i.reg as usize] = (era, cap, acc),
            Op::Mov => regs[i.reg2 as usize] = (era, cap, get(&regs, era, cap, i.reg)),
            Op::Nop if i.alloc == 0 => {}
            Op::JumpIfToBooleanTrue | Op::JumpIfToBooleanFalse | Op::JumpIfTrue | Op::JumpIfFalse => {
                let on = matches!(i.op, Op::JumpIfToBooleanTrue | Op::JumpIfTrue);
                let to_boolean = matches!(i.op, Op::JumpIfToBooleanTrue | Op::JumpIfToBooleanFalse);
                if let Some(v) = acc
                    && (to_boolean || v.boolean)
                {
                    let f = out.get_or_insert_with(|| insns.to_vec());
                    f[k].op = if v.truth == on { Op::Jump } else { Op::Nop };
                }
            }
            _ => acc = None,
        }
        if !i.falls_through() {
            era += 1;
            acc = None;
        }
    }
    out
}

/// Jumps to a test on a constant, threaded across the join where it is
/// (where `fold_constant_tests` forgets what it knew): `a || b` and
/// `x != 0` load `true` or `false` in each arm, then test it after they
/// meet, and an inlined `return` jumps to its caller's test. A jump whose
/// `acc` is a known constant where it lands on a test goes where the test
/// would send it (`LdaK; Jump t`: K stays in `acc`), and a jump to `LdaK;
/// t` goes there past the load when `acc` is dead where the test sends it.
/// None of these instructions exits, so what an exit reads is unchanged.
/// Forward jumps only, to forward destinations: no new loop for the passes
/// after (`hoist_loads`) to find. A few rounds: an inlined return's join is threaded after the callee's
/// own.
fn thread_constant_jumps(insns: &mut [Insn]) {
    let n = insns.len();
    // An instruction's constant `acc`: its truth, and whether a boolean.
    let constant = |i: &Insn| match i.op {
        _ if i.bail => None,
        Op::LdaTrue => Some((true, true)),
        Op::LdaFalse => Some((false, true)),
        Op::LdaUndefined | Op::LdaNull => Some((false, false)),
        Op::LdaSmi => Some((i.imm != 0, false)),
        _ => None,
    };
    // Where test `t` (at `j`) sends an `acc` of this truth.
    let dest = |t: &Insn, j: usize, (truth, boolean): (bool, bool)| {
        let on = match t.op {
            _ if t.bail || t.guard != 0 => return None,
            Op::JumpIfTrue | Op::JumpIfFalse if !boolean => return None,
            Op::JumpIfTrue | Op::JumpIfToBooleanTrue => true,
            Op::JumpIfFalse | Op::JumpIfToBooleanFalse => false,
            _ => return None,
        };
        let d = if truth == on { t.target } else { j + 1 };
        (d < n).then_some(d)
    };
    // (Most compilations have no jump to a test on a constant: no
    // analysis for them.)
    let is_test = |i: &Insn| {
        !i.bail && matches!(i.op, Op::JumpIfTrue | Op::JumpIfFalse | Op::JumpIfToBooleanTrue | Op::JumpIfToBooleanFalse)
    };
    let candidate = |k: usize| {
        let j = insns[k].target;
        insns[k].jumps()
            && j > k
            && j + 1 < n
            && (is_test(&insns[j]) || constant(&insns[j]).is_some() && is_test(&insns[j + 1]))
    };
    if !(0..n).any(candidate) {
        return;
    }
    for _ in 0..4 {
        let reach = reachable(insns, 0);
        let (acc_in, _) = acc_liveness(insns, &reach);
        let mut is_target = vec![false; n];
        for i in insns.iter().filter(|i| i.jumps() && i.target < n) {
            is_target[i.target] = true;
        }
        let mut changed = false;
        for i in 0..n {
            let insn = insns[i];
            if !reach[i] || !insn.jumps() || insn.guard != 0 || insn.target <= i || insn.target >= n {
                continue;
            }
            let j = insn.target;
            let d = if insn.op == Op::Jump
                && i > 0
                && !is_target[i]
                && insns[i - 1].falls_through()
                && let Some(k) = constant(&insns[i - 1])
            {
                dest(&insns[j], j, k)
            } else if j + 1 < n
                && let Some(k) = constant(&insns[j])
                && let Some(d) = dest(&insns[j + 1], j + 1, k)
                && !acc_in[d]
            {
                Some(d)
            } else {
                None
            };
            if let Some(d) = d
                && d != j
                && d > i
            {
                insns[i].target = d;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
}

impl Lowering<'_> {
    fn feedback(&self, code: *const crate::vm::Code) -> Feedback {
        let code = code.live();
        Feedback {
            ics: code.ics().as_ptr().cast(),
            names: code.ic_names.as_ptr(),
            global: unsafe { (*self.state.vm).global },
            vm: self.state.vm,
            constants: code.constants.as_ptr(),
        }
    }

    /// See [`Caches::pc_live`].
    fn pc_live(&mut self, code: *const crate::vm::Code) -> Rc<PcLive> {
        self.caches().pc_live(code)
    }

    /// See [`Caches::entry_live`].
    fn entry_live(&mut self, code: *const crate::vm::Code) -> Rc<Vec<bool>> {
        self.caches().entry_live(code)
    }

    /// The VM's [`Caches`].
    fn caches(&mut self) -> &mut Caches {
        unsafe { &mut (*self.state.vm).jit_caches }
    }

    fn decoded(&mut self, code: *const crate::vm::Code) -> Decoded {
        self.caches().decoded(code)
    }

    fn push(&mut self, insn: Insn, prop: Prop) -> usize {
        self.out.insns.push(insn);
        self.out.props.push(prop);
        self.out.insns.len() - 1
    }

    /// Emit frame `frame`'s instructions; returns the indices of the jumps
    /// its `Return`s became (an inlined frame's), to point past it.
    fn emit_frame(&mut self, frame: usize, depth: usize) -> Vec<usize> {
        let f = self.out.frames[frame];
        let code_key = f.code as usize;
        let d = self.decoded(f.code);
        let (insns, acc_out) = (&d.0, &d.1);
        let base = f.base;
        let mut start = vec![0usize; insns.len() + 1];
        let (mut fix, mut rets) = (Vec::new(), Vec::new());
        let aliases: Vec<(u8, u8)> =
            (self.out.aliases.iter()).filter(|a| a.0 as usize == frame).map(|a| (a.1, a.2)).collect();
        let mut is_target = vec![false; insns.len() + 1];
        for j in insns.iter().filter(|j| j.jumps()) {
            is_target[j.target] = true;
        }
        let smis = smi_registers(self.state.vm, f.code, insns, &is_target);
        // The root's captured registers, found once: each of its calls
        // and returns asks, and finding them goes over all its closures'
        // upvalues. (Lowering Univer's module function, 330,000
        // instructions, took 8 s, most of it here: #125.)
        let captured = if frame == 0 { captured_regs(self.state.root) } else { Vec::new() };
        let captures = captured.iter().any(|&c| c);
        for (k, orig) in insns.iter().enumerate() {
            start[k] = self.out.insns.len();
            let mut i = *orig;
            i.frame = frame as u8;
            // A register only ever set to one int32 literal: read as it.
            if i.op == Op::Ldar
                && !i.bail
                && let Some(&Some(v)) = smis.get(i.reg as usize)
            {
                (i.op, i.imm) = (Op::LdaSmi, v);
            }
            let renamed = |r: u8| {
                let r = (r as usize + base) as u8;
                aliases.iter().find(|a| a.0 == r).map_or(r, |a| a.1)
            };
            match i.op {
                Op::Ldar
                | Op::Star
                | Op::Add
                | Op::Sub
                | Op::Mul
                | Op::Div
                | Op::Mod
                | Op::BitAnd
                | Op::BitOr
                | Op::BitXor
                | Op::ShiftLeft
                | Op::ShiftRight
                | Op::ShiftRightLogical
                | Op::JumpIfLess
                | Op::JumpIfLessEqual
                | Op::JumpIfGreater
                | Op::JumpIfGreaterEqual
                | Op::TestLessThan
                | Op::TestGreaterThan
                | Op::TestLessThanOrEqual
                | Op::TestGreaterThanOrEqual
                | Op::TestEqual
                | Op::TestStrictEqual
                | Op::TestInstanceOf
                | Op::TestIn
                | Op::GetNamed
                | Op::SetNamed
                | Op::GetKeyed
                | Op::CreateArguments => i.reg = renamed(i.reg),
                Op::Mov | Op::Call | Op::CallUndefined | Op::Construct | Op::SetKeyed => {
                    (i.reg, i.reg2) = (renamed(i.reg), renamed(i.reg2))
                }
                _ => {}
            }
            self.fwd = match i.op {
                // (Not from a captured register, which a closure may write
                // between the copy and the call.)
                Op::Call | Op::CallUndefined | Op::Construct if !i.bail => window_sources(insns, &is_target, k)
                    .into_iter()
                    .filter(|&(_, x)| captured.get(x as usize) != Some(&true))
                    .map(|(w, x)| (renamed(w), renamed(x)))
                    .collect(),
                _ => Vec::new(),
            };
            let origin = (code_key, i.pc);
            // The callee's register as the bytecode numbers it, for
            // `dead_after`: the one a dropped load of the callee leaves
            // unwritten, `f`'s below for `f.call(…)`, not `call`'s.
            let mut callee_reg = orig.reg;
            // `f.call(that, …args)` (see `vm::VIA_CALL`): a guard that the
            // callee is `Function.prototype.call`, then a call of `f`, the
            // window one register on.
            if i.op == Op::Call && !i.bail && !i.forward && i.native == 0 {
                let ic = unsafe { *self.out.fbs[frame].ic(i.ic as usize) };
                if ic.loc == crate::vm::VIA_CALL && !ic.holder.is_null() {
                    let call = unsafe { (*self.state.vm).function_call_fn };
                    if !self.proven_callee(frame, i.reg, call) {
                        let mut guard = synth(Op::Nop, i.reg, frame, i.pc);
                        guard.guard = call as u64;
                        self.push(guard, Prop::None);
                    }
                    i.reg = i.reg2;
                    i.reg2 += 1;
                    callee_reg = orig.reg2;
                    // `X.call(this, …)` passes the caller's `this`, never
                    // `undefined` or `null` in sloppy mode (a strict
                    // caller's may be).
                    let this = renamed(0);
                    let strict = unsafe { (*self.out.frames[frame].code).strict };
                    i.nullable_this = strict || !self.fwd.iter().any(|&(w, x)| w == i.reg2 && x == this);
                    if i.imm == 0 {
                        i.op = Op::CallUndefined;
                    } else {
                        i.imm -= 1;
                    }
                }
            }
            if i.op == Op::Call {
                let this = renamed(0);
                let strict = unsafe { (*self.out.frames[frame].code).strict };
                i.this_object = !strict && (i.reg2 == this || self.fwd.iter().any(|&(w, x)| w == i.reg2 && x == this));
            }
            // An array literal's element: its `push`, nothing to guard.
            if i.own_push && !i.bail {
                self.push(i, Prop::None);
                continue;
            }
            // A derived class's constructor returning `undefined`: its
            // `this`, leaving (for the intrinsic, which throws) if still
            // the hole.
            if i.rt_intrinsic() && !i.bail && i.ic == crate::intrinsics::DERIVED_THIS_ID as u32 {
                self.push(synth(Op::Ldar, i.reg2, frame, i.pc), Prop::None);
                self.push(synth(Op::CheckHole, 0, frame, i.pc), Prop::None);
                continue;
            }
            // `super(…)` of a parent known now: a `new` of it, called
            // directly (see `Insn::superc`), with the registers in a row.
            if i.rt_intrinsic()
                && !i.bail
                && i.ic == crate::intrinsics::SUPER_CALL_N as u32
                && (orig.reg2 as usize..orig.reg2 as usize + i.imm as usize)
                    .all(|r| u8::try_from(r).is_ok_and(|q| renamed(q) as usize == r + base))
                && let Some(parent) = self.super_parent(frame)
            {
                let mut j = i;
                (j.op, j.native, j.superc) = (Op::Construct, 0, true);
                (j.reg2, j.imm) = (i.reg + 3, i.imm - 3);
                self.emit_call(frame, j, parent, false);
                continue;
            }
            // Through the runtime, over its window, then the compiled
            // function's epoch checked, as after a call. (Not if a register
            // of the window is a parameter renamed to its argument's: the
            // window is the frame's registers in a row.)
            if i.rt_intrinsic() && !i.bail {
                let window = orig.reg2 as usize..orig.reg2 as usize + i.imm as usize;
                if window.clone().any(|r| renamed(r as u8) as usize != r + base) {
                    i.bail = true;
                    self.push(i, Prop::None);
                    continue;
                }
                let top = frame_end(&f);
                let n = if i.ic < 256 { f.code.live().bytecode[i.pc + 3] } else { 0 };
                let root = self.state.root;
                let guard = unsafe { &*(*self.state.vm).iter_guard } as *const crate::layout::IterGuard;
                let fast = match i.ic {
                    RT_ITERATOR_OPEN => iter_desc(guard, 0, i.reg2, top),
                    k if is_iterator_close(k) => {
                        let quiet = k == crate::intrinsics::ITERATOR_CLOSE_QUIET as u32;
                        iter_desc(guard, 1 + quiet as u64, i.reg2, top)
                    }
                    _ => None,
                };
                let prop = Prop::Intrinsic {
                    desc: fast.unwrap_or_else(|| rt_intrinsic_desc(i.ic, i.reg2, n, top)),
                    iter: fast.is_some(),
                    epoch: root.live().field_deps.get(),
                    addr: root.live().field_deps.as_ptr() as u64,
                };
                self.push(i, prop);
                continue;
            }
            // `a.push(v)` and `a.pop()`, when that is all the call has
            // called: a guard on the callee (unless `proven_callee`), then
            // inline (see `array_push` in the stencils). Not after exits
            // there (a receiver not an array).
            if matches!(i.op, Op::Call | Op::CallUndefined) && !i.bail && !i.forward {
                let ic = self.out.fbs[frame].ic(i.ic as usize);
                let (fo, other) = unsafe { ((*ic).holder, (*ic.add(1)).holder) };
                let vm = unsafe { &*self.state.vm };
                let realm = f.code.live().realm;
                let native = match (fo, i.imm) {
                    // (Without a receiver: a leaf native of one argument,
                    // which takes none, `isNaN(x)`.)
                    (f, 1) if i.op == Op::CallUndefined && leaf_native(f, realm) => 13,
                    _ if i.op == Op::CallUndefined => 0,
                    (f, 1) if f == vm.array_push_fn && !vm.indices_protected => 1,
                    (f, 0) if f == vm.array_pop_fn => 2,
                    (f, 1) if f == vm.char_code_at_fn => 4,
                    (f, 1) if f == vm.from_char_code_fn => 5,
                    (f, 1) if f == vm.math_sqrt_fn => 6,
                    (f, 2) if f == vm.math_pow_fn => 7,
                    (f, 2) if f == vm.math_max_fn => 8,
                    (f, 2) if f == vm.math_min_fn => 9,
                    (f, 1) if f == vm.math_abs_fn => 12,
                    // Any other leaf native of one argument (`Math.floor`,
                    // `Math.sin`, …: BeepBox's synths, Excalidraw's
                    // geometry), called directly.
                    (f, 1) if leaf_native(f, realm) => 13,
                    (f, 2) if leaf_native(f, realm) && is_native(f, crate::builtins::math_imul) => 16,
                    // Of two arguments (`Math.atan2`, `Math.hypot`), or a
                    // receiver and one (`Map.prototype.has`,
                    // `codePointAt`).
                    (f, 2) if leaf_native(f, realm) => 14,
                    (f, 1) if leaf_this_native(f, realm) => 15,
                    // A receiver and at most one argument, allocating
                    // (`Set.prototype.add`, `trim`, `toLowerCase`).
                    (f, n @ (0 | 1)) if alloc_this_native(f, realm, n) => 17,
                    _ => 0,
                };
                let exits = self.state.callee_exits.get(&origin).copied().unwrap_or(0);
                if native != 0 && other.is_null() && exits < MAX_PROPERTY_EXITS {
                    // `push`, `charCodeAt`, `fromCharCode`, `sqrt` and `abs`
                    // take their argument in `acc`, `pow`, `max` and `min`
                    // their second (there already if the call's setup stored
                    // it last).
                    let last_arg = i.reg2
                        + match native {
                            _ if i.op == Op::CallUndefined => 0,
                            7..=9 | 14 | 16 => 2,
                            _ => 1,
                        };
                    let stored = self
                        .out
                        .insns
                        .last()
                        .is_some_and(|l| l.op == Op::Star && l.reg == last_arg && l.frame == i.frame && !l.bail);
                    if !self.proven_callee(frame, i.reg, fo) {
                        let mut guard = synth(Op::Nop, i.reg, frame, i.pc);
                        guard.guard = fo as u64;
                        self.push(guard, Prop::None);
                    } else if self.dead_after(f.code, k, callee_reg) && self.drop_callee_load(frame, i.reg) {
                        i.exit_const = crate::object::object_value(fo).to_bits();
                    }
                    if native == 17 && i.imm == 0 {
                        self.push(synth(Op::LdaUndefined, 0, frame, i.pc), Prop::None);
                    } else if native != 2 && !stored {
                        self.push(synth(Op::Ldar, last_arg, frame, i.pc), Prop::None);
                    }
                    i.native = native;
                    let prop = match native {
                        13..=15 | 17 => Prop::Leaf { func: crate::object::object_value(fo).to_bits() },
                        _ => Prop::None,
                    };
                    self.push(i, prop);
                    continue;
                }
            }
            // `new Array()`: a guard on the callee (unless proven), then a
            // new empty array, as `[]` makes (DeltaBlue's collections make
            // one each, which went through the runtime's `construct`).
            if i.op == Op::Construct && i.imm == 0 && !i.bail {
                let ic = self.out.fbs[frame].ic(i.ic as usize);
                let (fo, other) = unsafe { ((*ic).holder, (*ic.add(1)).holder) };
                let array = unsafe { (*self.state.vm).array_fn };
                let exits = self.state.callee_exits.get(&origin).copied().unwrap_or(0);
                if !array.is_null() && fo == array && other.is_null() && exits < MAX_PROPERTY_EXITS {
                    if !self.proven_callee(frame, i.reg, fo) {
                        let mut guard = synth(Op::Nop, i.reg, frame, i.pc);
                        guard.guard = fo as u64;
                        self.push(guard, Prop::None);
                    }
                    self.push(synth(Op::CreateArray, 0, frame, i.pc), Prop::None);
                    continue;
                }
            }
            match i.op {
                _ if i.bail => {
                    self.push(i, Prop::None);
                }
                // `g.apply(x, arguments)` in an inlined frame, `apply` and `g`
                // loaded from prototypes (Prototype's `Class.create`
                // constructors, `this.initialize.apply(this, arguments)`):
                // a call of `g` with `this` `x` and the frame's arguments,
                // moved into its window past the frame's registers. (Else
                // the interpreter does it, which finds them in the caller's
                // window.) In the compiled function's own frame: through
                // the runtime.
                Op::Call if i.forward && frame != 0 => {
                    let vm = self.state.vm;
                    let apply = self.loaded_value(frame, i.reg);
                    let g = self.loaded_value(frame, i.reg2);
                    let is_apply = apply.is_some_and(|v| {
                        crate::builtins::is_class(v, crate::object::Class::Native)
                            && unsafe { Obj::of(v).code() == (*vm).function_apply }
                    });
                    let (a, n) = f.args;
                    let w = base + f.code.live().nregs as usize;
                    match g {
                        Some(g)
                            if is_apply
                                && w + 1 + (n as usize) <= 256
                                && g.is_cell()
                                && Obj::of(g).class() == crate::object::Class::Function =>
                        {
                            let w = w as u8;
                            self.mov(frame, i.pc, Some(i.reg2 + 1), w);
                            for p in 0..n {
                                self.mov(frame, i.pc, Some(a + p), w + 1 + p);
                            }
                            let mut c = i;
                            (c.forward, c.reg, c.reg2, c.imm) = (false, i.reg2, w, n as i32);
                            let fo = crate::object::as_object(g);
                            // (As `inline_target` would for a cached callee.)
                            self.call_in_loop = self.in_loop(f.code, i.pc);
                            if self.state.tier != Tier::Warm
                                && self.out.frames.len() < 255
                                && (depth < MAX_INLINE_DEPTH || self.small_leaf(fo))
                                && !self.state.uninlined(f.code, i.pc)
                                && !self.nullable_this(&c, fo)
                                && self.inlinable(frame, fo, n as usize)
                            {
                                self.inline(frame, &c, fo, depth);
                            } else {
                                self.emit_call(frame, c, fo, true);
                            }
                        }
                        _ => {
                            i.bail = true;
                            self.push(i, Prop::None);
                        }
                    }
                }
                // `g.apply(x, arguments)`: through the runtime.
                Op::Call if i.forward => self.emit_call(frame, i, std::ptr::null_mut(), false),
                // The function returns from its compiled code: the caller of
                // the code (`vm_run`) finishes the return.
                Op::Return if frame == 0 => {
                    if captures {
                        let mut close = synth(Op::Nop, 0, frame, i.pc);
                        close.close = true;
                        self.push(close, Prop::None);
                    }
                    self.push(i, Prop::None);
                }
                Op::Return => {
                    // An inlined frame returns: `acc` is the result.
                    let mut j = synth(Op::Jump, 0, frame, i.pc);
                    j.target = usize::MAX;
                    rets.push(self.push(j, Prop::None));
                }
                Op::Mov if !acc_out[k] => {
                    self.push(synth(Op::Ldar, i.reg, frame, i.pc), Prop::None);
                    self.push(synth(Op::Star, i.reg2, frame, i.pc), Prop::None);
                }
                // `acc` is live across it: kept in a scratch register.
                Op::Mov if self.out.nregs + interp::HEADER < 240 => {
                    let k = self.push(synth(Op::Star, 0, frame, i.pc), Prop::None);
                    self.push(synth(Op::Ldar, i.reg, frame, i.pc), Prop::None);
                    self.push(synth(Op::Star, i.reg2, frame, i.pc), Prop::None);
                    let l = self.push(synth(Op::Ldar, 0, frame, i.pc), Prop::None);
                    self.mov_scratch.extend([k, l]);
                }
                Op::Mov => {
                    i.bail = true;
                    self.push(i, Prop::None);
                }
                // (Not in a function that finds its arguments through its
                // frame's header, which a self tail call keeps.)
                Op::Call | Op::CallUndefined
                    if frame == 0
                        && self.tail_call(&i, insns.get(k + 1)).is_some()
                        && !self.frame_args(self.state.root)
                        && !captures =>
                {
                    let fo = self.tail_call(&i, insns.get(k + 1)).unwrap();
                    let jump = self.emit_tail_call(&i, fo);
                    fix.push(jump);
                }
                // A call that never ran: nothing to inline or call directly
                // yet. The interpreter runs it, filling its cache, and the
                // exit makes the next entry lower the function again.
                Op::Call | Op::CallUndefined
                    if unsafe { (*self.out.fbs[frame].ic(i.ic as usize)).holder.is_null() } =>
                {
                    i.bail = true;
                    self.push(i, Prop::None);
                }
                Op::Call | Op::CallUndefined if self.inline_targets(frame, &i, depth).len() > 1 => {
                    let fos = self.inline_targets(frame, &i, depth);
                    let dead = self.dead_after(f.code, k, callee_reg);
                    self.inline_poly(frame, &i, &fos, depth, dead);
                }
                Op::Call | Op::CallUndefined if self.inline_target(frame, &i, depth).is_some() => {
                    let callee = self.inline_target(frame, &i, depth).unwrap();
                    let fwd = self.fwd.clone();
                    let guard = self.inline(frame, &i, callee, depth);
                    self.drop_setup(frame, k, callee_reg, &i, guard, callee, &fwd);
                }
                Op::Construct if self.inline_ctor(frame, &i, depth).is_some() => {
                    let callee = self.inline_ctor(frame, &i, depth).unwrap();
                    self.inline_construct(frame, &i, callee, depth);
                }
                Op::Call | Op::CallUndefined if self.cached_callees(frame, &i).len() > 1 => {
                    // Several callees, not inlined: a direct call to each,
                    // dispatched on the callee; the last one's site calls
                    // any other through the runtime. (Its guards jump to
                    // the next case, never exit: exits that gave up
                    // inlining here don't count. With them, DeltaBlue's
                    // `plan.execute()` called its second test's `execute`
                    // through the runtime: 135 calls a run.)
                    let fos = self.cached_callees(frame, &i);
                    let mut ends = Vec::new();
                    for (n, &fo) in fos.iter().enumerate() {
                        let last = n + 1 == fos.len();
                        let guard = (!last).then(|| {
                            let mut g = synth(Op::Nop, i.reg, frame, i.pc);
                            // (Any closure of its code, where its site
                            // binds to that: see `cached_callees`.)
                            // (The low bits are the guard's flags.)
                            debug_assert!(fo as u64 & 3 == 0 && unsafe { Obj::from_ptr(fo) }.code() as u64 & 3 == 0);
                            g.guard = match binds_by_code(fo) {
                                true => unsafe { Obj::from_ptr(fo) }.code() as u64 | CALL_CODE_GUARD,
                                false => fo as u64,
                            };
                            g.next_case = true;
                            self.push(g, Prop::None)
                        });
                        self.emit_call(frame, i, fo, guard.is_some());
                        if let Some(g) = guard {
                            let mut j = synth(Op::Jump, 0, frame, i.pc);
                            j.target = usize::MAX;
                            ends.push(self.push(j, Prop::None));
                            self.out.insns[g].target = self.out.insns.len();
                        }
                    }
                    self.return_past(ends);
                }
                Op::Call | Op::CallUndefined | Op::Construct => {
                    let fo = unsafe { (*self.out.fbs[frame].ic(i.ic as usize)).holder };
                    self.emit_call(frame, i, fo, false);
                }
                _ if i.jumps() => {
                    let x = self.push(i, Prop::None);
                    fix.push(x);
                }
                // `arguments`, into `acc` and then its register. In an
                // inlined frame, an array of the call's arguments, pushed
                // (an exit in it does it again in the interpreter, from the
                // frame's call), then made the frame's `arguments` by the
                // runtime (`arguments_of`): an array is not one, it has no
                // `callee` (#41) and is `Array.isArray`; kept the array
                // where only its length and elements are read (see
                // `array_arguments`). In the compiled function's own, from
                // the runtime (`create_arguments`). (Not where `acc` lives
                // on.)
                Op::CreateArguments if acc_out[k] => {
                    i.bail = true;
                    self.push(i, Prop::None);
                }
                Op::CreateArguments => {
                    let r = i.reg;
                    if frame == 0 {
                        self.push(i, Prop::None);
                    } else {
                        let (first, n) = self.out.frames[frame].args;
                        self.push(synth(Op::CreateArray, 0, frame, i.pc), Prop::None);
                        self.push(synth(Op::Star, r, frame, i.pc), Prop::None);
                        for a in 0..n {
                            self.push(synth(Op::Ldar, first + a, frame, i.pc), Prop::None);
                            let mut push = synth(Op::Call, r, frame, i.pc);
                            (push.reg2, push.imm, push.native, push.own_push) = (r, 0, 1, true);
                            self.push(push, Prop::None);
                        }
                        if self.out.frames[frame].array_args.is_some() {
                            continue;
                        }
                        self.push(synth(Op::Ldar, r, frame, i.pc), Prop::None);
                        let f = self.out.frames[frame];
                        let mut of = synth(Op::CreateArguments, r, frame, i.pc);
                        of.native = 10;
                        let off = (8 * f.base) as i32 - interp::FUNC_OFF as i32;
                        self.push(of, Prop::ArgumentsOf { func: f.func as u64, off });
                        self.push(synth(Op::Star, r, frame, i.pc), Prop::None);
                        continue;
                    }
                    self.push(synth(Op::Star, r, frame, i.pc), Prop::None);
                }
                // A delete, then the compiled function's epoch checked, as
                // after a call.
                Op::TestIn if i.delete != 0 => {
                    let root = self.state.root;
                    let prop = Prop::Delete {
                        epoch: root.live().field_deps.get(),
                        addr: root.live().field_deps.as_ptr() as u64,
                    };
                    self.push(i, prop);
                }
                // `instanceof`: a cache of its own (see `Prop::InstanceOf`).
                Op::TestInstanceOf => {
                    let cache: Box<InstanceOfCache> = Box::default();
                    let prop = Prop::InstanceOf { cache: cache.as_ptr() as u64 };
                    self.out.caches.push(cache);
                    self.push(i, prop);
                }
                // A closure: its code, and the function whose upvalues it
                // takes, known in an inlined frame (its checked callee).
                Op::CreateClosure => {
                    let f = self.out.frames[frame];
                    let callee = unsafe { (&(*f.code).closures)[i.imm as usize] };
                    let local = unsafe { (&(*callee).upvalues).iter().any(|&(l, _)| l) };
                    // (Only in the function's own frame: one capturing
                    // its registers isn't inlined, else the closure would
                    // capture the compiled frame's: it exits there.)
                    let prop = if local && frame != 0 {
                        Prop::None
                    } else if local {
                        Prop::ClosureLocal { callee: callee as u64 }
                    } else {
                        Prop::Closure { callee: callee as u64, func: f.func as u64 }
                    };
                    self.push(i, prop);
                }
                // The frame's function (a named function expression's own
                // name): an inlined frame's callee, checked by its guard, a
                // constant; one inlined by code, where its guard wrote it;
                // the root's, in its header. (Not the root's only closure
                // as a constant, as `constant_upvalue` takes its upvalues:
                // no faster than the header's, and the code would keep the
                // closure alive.)
                Op::LdaCallee => {
                    let f = self.out.frames[frame].func;
                    if !f.is_null() {
                        unsafe { (*self.state.vm).heap.keep(f as usize) };
                        let prop = Prop::Const {
                            value: crate::object::object_value(f).to_bits(),
                            at: 0,
                            expect: 0,
                            ft: FieldType::Any,
                            obj: 0,
                        };
                        self.push(synth(Op::LdaConstant, 0, frame, i.pc), prop);
                    } else {
                        let mut i = i;
                        let off = (8 * self.out.frames[frame].base) as i32 - interp::FUNC_OFF as i32;
                        // (Past what an access's immediate reaches: the
                        // interpreter's.)
                        i.bail = frame != 0 && !(0..=MAX_SLOT_OFF).contains(&off);
                        i.imm = off;
                        self.push(i, Prop::None);
                    }
                }
                // `new.target`: an inlined frame's, its function if inlined
                // for `new` (as `LdaCallee`'s), else `undefined`; the
                // compiled function's, from the VM and its frame's header
                // (`lda_new_target`).
                Op::LdaNewTarget if frame != 0 => {
                    let f = self.out.frames[frame];
                    if !f.construct {
                        self.push(synth(Op::LdaUndefined, 0, frame, i.pc), Prop::None);
                    } else if !f.func.is_null() {
                        unsafe { (*self.state.vm).heap.keep(f.func as usize) };
                        let prop = Prop::Const {
                            value: crate::object::object_value(f.func).to_bits(),
                            at: 0,
                            expect: 0,
                            ft: FieldType::Any,
                            obj: 0,
                        };
                        self.push(synth(Op::LdaConstant, 0, frame, i.pc), prop);
                    } else {
                        let mut j = synth(Op::LdaCallee, 0, frame, i.pc);
                        let off = (8 * f.base) as i32 - interp::FUNC_OFF as i32;
                        j.bail = !(0..=MAX_SLOT_OFF).contains(&off);
                        j.imm = off;
                        self.push(j, Prop::None);
                    }
                }
                Op::LdaNewTarget => {
                    let at = unsafe { &raw mut (*self.state.vm).new_target } as u64;
                    self.push(i, Prop::NewTarget { at });
                }
                // An upvalue: in an inlined frame, of its (checked) callee,
                // whose cells are known; in the root frame, through the
                // frame's function (`lda_upvalue`).
                // An upvalue no code assigns once its cell is closed (an
                // asm.js module's heap views): its value, as a constant.
                Op::LdaUpvalue if let Some(v) = self.constant_upvalue(frame, i.imm as usize) => {
                    unsafe { (*self.state.vm).heap.keep(v.to_bits() as usize) };
                    let prop = Prop::Const { value: v.to_bits(), at: 0, expect: 0, ft: FieldType::Any, obj: 0 };
                    self.push(i, prop);
                }
                Op::LdaUpvalue | Op::StaUpvalue => {
                    let func = self.out.frames[frame].func;
                    let cell =
                        |f: *mut Object| unsafe { *crate::vm::Vm::upvalues(Obj::from_ptr(f)).add(i.imm as usize) };
                    // An int32 now (the root's: when it was first entered,
                    // see `VmState::int_upvalues`), and not exited at
                    // since: speculated to stay one.
                    let code = self.out.frames[frame].code as usize;
                    let int = i.op == Op::LdaUpvalue
                        && !self.state.widened.contains(&(code, i.pc))
                        && if func.is_null() {
                            frame == 0 && self.state.int_upvalues.get(i.imm as usize) == Some(&true)
                        } else {
                            unsafe { (**(cell(func) as *const *const Value)).is_int32() }
                        };
                    let prop = if func.is_null() && frame != 0 {
                        // (An inlined frame's function known by its code:
                        // its guard wrote it to the frame's header.)
                        let base = self.out.frames[frame].base;
                        Prop::UpvalueAt { off: (8 * base) as i32 - interp::FUNC_OFF as i32 }
                    } else if func.is_null() {
                        if int { Prop::Upvalue { cell: 0, int } } else { Prop::None }
                    } else {
                        Prop::Upvalue { cell: cell(func) as u64, int }
                    };
                    self.push(i, prop);
                }
                // In a constructor passing its arguments on, inlined for
                // A typed array's `length` by %TypedArray%.prototype's
                // getter: the receiver's shape checked, as for an
                // accessor's call below, then the length read
                // (`Prop::TypedLength`).
                Op::GetNamed if let Some((shapes, addr)) = self.typed_length(frame, &i) => {
                    let mut check = i;
                    check.check_only = true;
                    let ft = FieldType::Any;
                    let prop = if let [shape] = shapes[..] {
                        Prop::Proto { shape, addr, ft }
                    } else {
                        let mut cases = [Case::NONE; crate::vm::IC_WAYS];
                        for (c, &shape) in cases.iter_mut().zip(&shapes) {
                            *c = Case { shape, loc: CaseLoc::Proto(addr), ft };
                        }
                        self.out.polys.push(cases);
                        Prop::Poly { n: shapes.len() as u8, at: self.out.polys.len() as u32 - 1 }
                    };
                    self.push(check, prop);
                    self.push(i, Prop::TypedLength);
                }
                // A getter or setter found in a prototype: the receiver's
                // shape checked (a load of the accessor, `check_only`), then
                // a call of the function with the receiver as `this` and,
                // for a setter, `acc` (stored first, which an exit at the
                // check leaves for the interpreter's store) as its
                // argument: inlined, or from the registers past the frame's
                // own (`ACCESSOR_EXTRA`: the function, `this`, the value).
                Op::GetNamed | Op::SetNamed
                    if let Some((fo, shapes, addr, inline)) = self.accessor(frame, &i, depth, acc_out[k]) =>
                {
                    let set = i.op == Op::SetNamed;
                    let w = (base + f.code.live().nregs as usize) as u8;
                    if set && !inline {
                        self.push(synth(Op::Star, w + 2, frame, i.pc), Prop::None);
                    } else if set && unsafe { Obj::from_ptr(fo) }.code().live().nparams > 0 {
                        let param = (frame_end(&f) + 1) as u8;
                        self.push(synth(Op::Star, param, frame, i.pc), Prop::None);
                    }
                    let mut check = i;
                    (check.op, check.check_only, check.store_check) = (Op::GetNamed, true, set);
                    let ft = FieldType::Any;
                    let prop = if let [shape] = shapes[..] {
                        Prop::Proto { shape, addr, ft }
                    } else {
                        let mut cases = [Case::NONE; crate::vm::IC_WAYS];
                        for (c, &shape) in cases.iter_mut().zip(&shapes) {
                            *c = Case { shape, loc: CaseLoc::Proto(addr), ft };
                        }
                        self.out.polys.push(cases);
                        Prop::Poly { n: shapes.len() as u8, at: self.out.polys.len() as u32 - 1 }
                    };
                    self.push(check, prop);
                    if !inline {
                        self.mov(frame, i.pc, Some(i.reg), w + 1);
                        unsafe { (*self.state.vm).heap.keep(fo as usize) };
                        let prop = Prop::Const {
                            value: crate::object::object_value(fo).to_bits(),
                            at: 0,
                            expect: 0,
                            ft: FieldType::Any,
                            obj: 0,
                        };
                        self.push(synth(Op::LdaConstant, 0, frame, i.pc), prop);
                        self.push(synth(Op::Star, w, frame, i.pc), Prop::None);
                        let mut call = synth(Op::Call, w, frame, i.pc);
                        (call.reg2, call.imm) = (w + 1, i32::from(set));
                        self.emit_call(frame, call, fo, true);
                        continue;
                    }
                    let mut call = i;
                    (call.op, call.reg2, call.imm) = (Op::Call, i.reg, 0);
                    let id = self.out.frames.len();
                    self.preset_args = usize::from(set);
                    self.accessor_call = true;
                    let guard = self.inline(frame, &call, fo, depth);
                    (self.preset_args, self.accessor_call) = (0, false);
                    // (The function the shape proves: the frame's, not one
                    // of its code's that a guard would write; see
                    // `inline_case`.)
                    self.out.insns[guard].guard = 0;
                    self.out.frames[id].ret_pc = i.pc + i.op.size();
                }
                // `new`: a load from `this`, whose shape is the root one
                // for the closure's prototype, from the prototype chain.
                // (Its code is every class's: its cache isn't this one's.)
                Op::GetNamed
                    if f.construct
                        && !f.func.is_null()
                        && i.reg as usize == base
                        && self.forwards(f.code)
                        && let Some(prop) = self.this_proto_load(f.func, &i, frame) =>
                {
                    self.push(i, prop);
                }
                // The length and elements of an inlined frame's `arguments`
                // kept an array: the array's, its elements' stencils
                // leaving for anything but an element it has (the
                // interpreter reads the arguments object then).
                Op::GetNamed | Op::GetKeyed
                    if (i.reg as usize)
                        .checked_sub(base)
                        .is_some_and(|r| self.out.frames[frame].array_args.is_some_and(|a| a.has(r))) =>
                {
                    let prop = if i.op == Op::GetNamed { Prop::Length } else { Prop::None };
                    self.push(i, prop);
                }
                // A load the runtime's path kept leaving at (a bytecode
                // getter: MathJax's `node.kind`, `isEmbellished`, …, a
                // getter in each of dozens of classes, 2 M exits a run;
                // Univer's `nodeType`, 90 M loads): through the runtime
                // still, which jumps where it would leave (`get_named_rt_j`)
                // with the getter to call (from its megamorphic table, or
                // `Vm::getter_of`), or else a native that loads
                // (`vm::get_named_via`), in `acc`. It is called with the
                // receiver as `this` and no argument, as a getter not
                // inlined is (see `accessor`), from the root's registers
                // past its own (an exit leaves none of them live: only the
                // frames' own): directly, the site bound to a getter its
                // cache saw and dispatching to the others (Univer's 13
                // classes). Compiled code goes on after. (Not the call at
                // every load: a site whose receivers' getter is rare, once
                // in 200,000 loads, took 3 times the instructions so.)
                Op::GetNamed if self.out.frames[0].extra as usize >= ACCESSOR_EXTRA && self.via_call(origin) => {
                    let mut load = i;
                    (load.next_case, load.soft) = (true, false);
                    let at = self.push(load, Prop::Runtime);
                    let mut skip = synth(Op::Jump, 0, frame, i.pc);
                    skip.target = usize::MAX;
                    let skip = self.push(skip, Prop::None);
                    self.out.insns[at].target = self.out.insns.len();
                    let root = self.out.frames[0];
                    let w = (root.base + root.code.live().nregs as usize) as u8;
                    self.push(synth(Op::Star, w, frame, i.pc), Prop::None);
                    self.mov(frame, i.pc, Some(i.reg), w + 1);
                    let mut call = synth(Op::Call, w, frame, i.pc);
                    (call.reg2, call.imm) = (w + 1, 0);
                    let fo = self.cached_getter(frame, &i);
                    self.emit_call(frame, call, fo, false);
                    self.out.insns[skip].target = self.out.insns.len();
                }
                _ => {
                    let max = match i.op {
                        Op::GetKeyed | Op::SetKeyed | Op::GetNamed | Op::SetNamed => RUNTIME_ACCESS_EXITS,
                        _ => MAX_PROPERTY_EXITS,
                    };
                    let given_up = self.state.property_exits.get(&origin).is_some_and(|&n| n >= max);
                    let prop = match i.op {
                        // (Any key: a name, a typed array's index, ….)
                        Op::GetKeyed if given_up => Prop::Runtime,
                        Op::SetKeyed if given_up => Prop::Runtime,
                        Op::GetNamed | Op::SetNamed if given_up => Prop::Runtime,
                        _ if given_up && i.is_property() => {
                            i.bail = true;
                            Prop::None
                        }
                        _ => self.out.fbs[frame].prop(&i, self.epoch, &mut self.out.polys),
                    };
                    i.soft = i.op == Op::GetNamed
                        && self.state.property_exits.get(&origin).is_some_and(|&n| n >= SOFT_EXITS);
                    self.push(i, prop);
                }
            }
        }
        start[insns.len()] = self.out.insns.len();
        for x in fix {
            let t = self.out.insns[x].target;
            self.out.insns[x].target = start[t];
        }
        rets
    }

    /// Whether call `i` of frame `frame` may go straight into its callee's
    /// compiled code: its cache names a bytecode function. Small ones,
    /// which calls from the interpreter don't enter compiled (see
    /// `vm::has_loop`), are worth it here too: a direct call
    /// costs much less than one through the runtime. Fills `site` in with
    /// the callee; [`bind_direct`] picks the version when compiling, from the
    /// arguments' types, or for this function `JitCode::compile` binds the
    /// version it compiles, if they fit it. Notes the function the cache
    /// names in `site.cached` either way, natives included.
    /// A call site for call `i` of frame `frame`, its callee unknown yet.
    fn call_site(&self, frame: usize, i: &Insn) -> CallSite {
        let f = self.out.frames[frame];
        let vm = self.state.vm;
        CallSite {
            entry: 0,
            closure: 0,
            f_off: 8 * i.reg as u64,
            end_off: 0,
            stack_end: unsafe { (*vm).stack_end } as u64,
            native_limit: unsafe { &raw const (*vm).native_limit },
            this_shape: 0,
            ctor: None,
            vm,
            op: i.op,
            f: i.reg as usize,
            w: i.reg2 as usize,
            argc: i.imm as usize,
            frame: frame_end(&f),
            nparams: 0,
            exits: 0,
            callee: std::ptr::null(),
            caller: self.state.root,
            cached: std::ptr::null(),
            target: None,
            self_call: false,
            self_code: std::ptr::null(),
            bound: false,
            rebind: false,
            claim: None,
            pending: false,
            retry: 0,
            by_code: false,
            misses: 0,
            waits: 0,
            table: std::ptr::null_mut(),
            dispatch: None,
            wait_hot: false,
            sets: [0; 4],
            this_object: false,
            superc: false,
            why: "",
            native: false,
        }
    }

    /// How `new fo` allocates `this` now (see [`CtorSite`]), and the shape
    /// it gives it.
    fn ctor_site(&mut self, fo: *mut Object) -> (Box<CtorSite>, *const Shape) {
        // SAFETY: a live cell, never null here.
        let fo = unsafe { Obj::from_ptr(fo) };
        unsafe {
            let vm = &mut *self.state.vm;
            let callee = fo.code();
            let shape = vm.ctor_root(fo);
            // (The site allocates `this` with it.)
            crate::object::pin_shape(shape);
            let proto_at = Object::inline(fo.ptr(), 0).cast::<u64>();
            vm.heap.keep(fo.ptr() as usize);
            vm.heap.keep(*proto_at as usize);
            let cap_at = match vm.ctor_proto(callee.live(), shape.live().proto) {
                Some(e) => (*e).cap.as_ptr(),
                None => callee.live().ctor_capacity.as_ptr(),
            };
            let site = Box::new(CtorSite {
                heap: vm.heap.bump(),
                proto_at,
                proto: *proto_at,
                cap_at,
                cap: *cap_at as u64,
                slots: shape.live().capacity.get() as u64,
                // Set when the frame is placed.
                this_off: 0,
                done_shape: 0,
                header: crate::object::object_header(shape.live()),
            });
            (site, shape)
        }
    }

    /// Call `i` of frame `frame` through a site of its own: straight into
    /// `fo`'s compiled code if it may (see [`Lowering::direct_target`]),
    /// else through the runtime.
    /// `guarded`: a guard that the callee register holds `fo` comes just
    /// before.
    fn emit_call(&mut self, frame: usize, i: Insn, fo: *mut Object, guarded: bool) {
        let mut site = self.call_site(frame, &i);
        if i.forward {
            site.op = Op::CallApplyArguments;
        }
        let mut direct = self.direct_target(&i, fo, &mut site) && self.takes_args(&site, i.imm as usize);
        if !direct && site.why.is_empty() {
            site.why = "extra_args";
        }
        // (Through the runtime, which boxes it, once a primitive `this` has
        // left at the guard too often.)
        site.this_object = self.receiver_is_object(frame, &i);
        if direct && self.boxes_this(&i, fo) && !site.this_object {
            let code = self.out.frames[frame].code;
            if (self.state.this_exits.get(&(code as usize, i.pc))).is_some_and(|&n| n >= MAX_PROPERTY_EXITS) {
                direct = false;
                site.why = "boxes_this";
            } else {
                self.guard_this(frame, &i, fo);
                site.this_object = true;
            }
        }
        let proven = direct && (guarded || self.proven_callee(frame, i.reg, fo));
        let derived = direct && i.op == Op::Construct && site.callee.live().kind == 3 && !i.superc;
        site.superc = i.superc;
        let p = Prop::Call {
            site: self.out.sites.len() as u32,
            direct,
            proven,
            derived,
            superc: i.superc,
            // (The compiled function's own epoch: see `Code::field_deps`.)
            epoch: self.state.root.live().field_deps.get(),
            epoch_addr: self.state.root.live().field_deps.as_ptr() as u64,
        };
        let callee = site.callee;
        self.out.sites.push(Box::new(std::cell::UnsafeCell::new(site)));
        if direct {
            self.direct_setup(frame, i, callee, p);
        } else {
            self.push(i, p);
        }
    }

    /// Whether direct call candidate `site` may pass its callee `argc`
    /// arguments: no more than its parameters, or more that it can't
    /// tell: it doesn't read its arguments through its frame's header
    /// (`arguments`, a rest parameter), and reads none of the registers
    /// past its parameters the extra ones land in before writing them
    /// (the call's setup writes them for a call through the runtime,
    /// whose window they are). dart2js's Sass calls `addStackFrame` with
    /// more arguments than it takes, 18 million calls through the
    /// runtime; PCjs, 7.7 million.
    fn takes_args(&mut self, site: &CallSite, argc: usize) -> bool {
        let nparams = site.nparams as usize;
        if argc <= nparams {
            return true;
        }
        let live = self.entry_live(site.callee);
        frame_args_upto(site.callee).is_none() && (nparams + 1..=argc).all(|r| !live.get(r).is_some_and(|&l| l))
    }

    /// The bytecode functions call `i`'s cache has seen, if more than one
    /// and all of them are (natives, `f.call`, … go through the runtime).
    fn cached_callees(&self, frame: usize, i: &Insn) -> Vec<*mut Object> {
        use crate::object::Class;
        let ic = self.out.fbs[frame].ic(i.ic as usize);
        let mut fos = Vec::new();
        for k in 0..crate::vm::IC_WAYS {
            let w = unsafe { *ic.add(k) };
            if w.holder.is_null() {
                break;
            }
            if unsafe { Obj::from_ptr(w.holder) }.class() != Class::Function || w.loc == crate::vm::VIA_CALL {
                return Vec::new();
            }
            // (One case for the closures of a code its site binds to: the
            // TypeScript checker's functions, closures made anew for each
            // program, had a case each here, whose guard kept its program,
            // and were compiled again once that went.)
            let same = |&fo: &*mut Object| {
                fo == w.holder
                    || (unsafe { Obj::from_ptr(fo) }.code() == unsafe { Obj::from_ptr(w.holder) }.code())
                        && binds_by_code(fo)
            };
            if !fos.iter().any(same) {
                fos.push(w.holder);
            }
        }
        if fos.len() > 1 { fos } else { Vec::new() }
    }

    fn direct_target(&mut self, i: &Insn, fo: *mut Object, site: &mut CallSite) -> bool {
        use crate::object::Class;
        if fo.is_null() {
            site.why = "uncached";
            return false;
        }
        let class = unsafe { Obj::from_ptr(fo) }.class();
        if matches!(class, Class::Function | Class::Native) {
            site.cached = unsafe { Obj::from_ptr(fo) }.code();
        }
        if class != Class::Function {
            site.why = "native";
            let vm = self.state.vm;
            site.native = class == Class::Native
                && matches!(i.op, Op::Call | Op::CallUndefined)
                && !i.forward
                && !i.superc
                && unsafe { site.cached != (*vm).function_call && site.cached != (*vm).function_apply };
            return false;
        }
        let callee = unsafe { Obj::from_ptr(fo) }.code();
        // Not one that must run interpreted (but for its exception
        // handlers: see `direct_exit`).
        // Nor a `that` of `f.call(that, …)` to convert: the runtime does.
        // Nor a function passing its arguments on, which reads them from
        // its frame's header (see `Insn::forward`).
        // Nor `new` of one that isn't a constructor: the runtime throws.
        site.why = if callee.live().interpreted && !callee.live().catches_only {
            "interpreted"
        } else if self.nullable_this(i, fo) {
            "nullable_this"
        } else if self.frame_args(callee) {
            "frame_args"
        } else if i.op == Op::Construct && !callee.live().constructor() {
            "not_constructor"
        } else {
            ""
        };
        if !site.why.is_empty() {
            return false;
        }
        // Its only closure, which its lowerings for direct calls (with no
        // frame of its own to find it in) fold constant upvalues of (see
        // `VmState::root_func`). (Past the checks above: a function that
        // must run interpreted gets no JIT state.)
        if callee.live().closures_made.get() == 1
            && let Ok(mut slot) = callee.live().jit.try_borrow_mut()
            && let Some(v) =
                slot.get_or_insert_with(|| Box::new(JitFunction::for_vm(callee, self.state.vm))).vm.as_mut()
            && v.root_func.is_null()
        {
            v.root_func = fo;
            // (Kept by no collection: a young one, through the next minor
            // collection, which doesn't visit this state; a full one
            // forgets it once dead, `forget_dead_root_funcs`.)
            unsafe { (*self.state.vm).heap.note(crate::object::object_value(fo)) };
        }
        // A constructor's `this` is allocated by the call
        // (`cloison_rt_construct`), with the shape its root has now. (Not a
        // derived class's: `super()` makes it; nor `super()`'s, which the
        // runtime makes from `new.target`.)
        if i.op == Op::Construct && callee.live().kind != 3 && !i.superc {
            let (ctor, shape) = self.ctor_site(fo);
            site.this_shape = shape as u64;
            site.ctor = Some(ctor);
        }
        site.self_call = callee == self.state.root && i.op != Op::Construct;
        // Warm code calls directly only code compiled already (itself
        // included): binding compiles the callee, which a warm caller
        // shouldn't pay for (its callees tier up on their own). Nor does
        // a call compile a function whose registers closures capture
        // before its calls made it hot (its countdown ran out): CodeLoad's,
        // made anew by each run's code and called a few times, were
        // compiled so, for nothing.
        // One whose countdown is running binds once it has run out
        // (`wait_hot`): EarleyBoyer's `loop2` called `deriv_trees` through
        // the runtime 12 million times, lowered before it was hot.
        let left = callee.live().calls_left.get();
        let cold_capturing = self.captures(callee) && left > 0;
        if (self.state.tier == Tier::Warm || cold_capturing) && !site.self_call {
            let compiled =
                callee.live().jit.try_borrow().ok().is_some_and(|f| f.as_ref().is_some_and(|f| !f.versions.is_empty()));
            if !compiled && (self.state.tier == Tier::Warm || left == i32::MAX) {
                site.why = if self.state.tier == Tier::Warm { "warm_caller" } else { "cold_capturing" };
                return false;
            }
            site.wait_hot = !compiled;
        }
        site.closure = fo as u64;
        // A closure with upvalues, likely made anew at each call of the
        // function making it (EarleyBoyer's `loop2`, made at each call of
        // `sc_loop1_98`), or one made more than once already (its
        // `conf_set_adjoin`, without upvalues: 664,000 calls through the
        // runtime, each a closure other than the one bound): any closure of
        // its code is called directly. (Not for `new`, whose `this` comes
        // from the closure's prototype.)
        if i.op != Op::Construct && binds_by_code(fo) {
            site.by_code = true;
            site.closure = callee as u64;
        } else {
            unsafe { (*self.state.vm).heap.keep(fo as usize) };
        }
        site.nparams = callee.live().nparams;
        site.callee = callee;
        true
    }

    /// Whether call `i` of the function compiled (frame 0), followed by
    /// `next`, is a self tail call to compile as a jump to its start: its
    /// result is returned at once, its cache names this function, it passes
    /// no more arguments than there are parameters, and (for `Call`) the
    /// receiver isn't one of the registers the arguments go to. Not in a
    /// `try`: an exception in the callee goes to the handler, in this
    /// frame, which reusing it would lose (an overflow caught there, the
    /// recursion ran on in constant space without end). Not after
    /// [`MAX_PROPERTY_EXITS`] exits at its guard. Returns the function.
    fn tail_call(&self, i: &Insn, next: Option<&Insn>) -> Option<*mut Object> {
        use crate::object::Class;
        let root = self.state.root;
        if next.is_none_or(|n| n.op != Op::Return || n.bail)
            || handler_at(&root.live().handlers, i.pc).is_some()
            || i.imm as u32 > root.live().nparams
            || (i.op == Op::Call && i.reg2 as i32 <= i.imm)
            || (i.op == Op::Call && i.nullable_this)
            || self.state.callee_exits.get(&(root as usize, i.pc)).is_some_and(|&n| n >= MAX_PROPERTY_EXITS)
        {
            return None;
        }
        let fo = unsafe { (*self.out.fbs[0].ic(i.ic as usize)).holder };
        // (Not for a function with upvalues: another closure of the same
        // code has other cells, and the frame's header would keep this
        // one's. With `LdaCallee`, which reads it, only while its code has
        // one closure: a second drops the code, see
        // `Code::upvalues_folded`.)
        let ok = !fo.is_null()
            && unsafe {
                Obj::from_ptr(fo).class() == Class::Function
                    && Obj::from_ptr(fo).code() == root
                    && (&(*root).upvalues).is_empty()
            }
            && (!root.live().uses_callee || root.live().closures_made.get() == 1);
        if ok && root.live().uses_callee {
            root.live().upvalues_folded.set(true);
        }
        ok.then_some(fo)
    }

    /// A self tail call `i` (see [`Lowering::tail_call`]) to `fo`: a guard
    /// that the callee register holds `fo` and the frame isn't a `new`
    /// one, one that its receiver is an object if `fo` boxes it
    /// ([`Lowering::guard_this`]), the arguments moved into the parameters, `this` set, the
    /// registers the function may read before writing (`entry_live`) set
    /// to `undefined`, and a jump to the start, whose index it returns for
    /// fixing up. The frame is reused: deep tail recursion runs in constant
    /// space. The moves need no temporaries: the arguments are consecutive
    /// registers, moved in the order that reads each before it is
    /// overwritten.
    fn emit_tail_call(&mut self, i: &Insn, fo: *mut Object) -> usize {
        let root = self.state.root;
        let live = self.entry_live(root);
        let (pc, argc) = (i.pc, i.imm as usize);
        let mut guard = synth(Op::Nop, i.reg, 0, pc);
        guard.guard = fo as u64;
        guard.tail = true;
        // (Kept with the lowering, as the callees inlined or called directly
        // are: a version only keeps what it embeds, and one entered at a
        // loop the tail call isn't after doesn't. Unkept, the closure could
        // die, or move, and a version compiled later from this lowering
        // jump to this function's start for whatever function took its
        // address.)
        unsafe { (*self.state.vm).heap.keep(fo as usize) };
        self.push(guard, Prop::None);
        // A primitive receiver, which a sloppy function that reads `this`
        // sees boxed, exits to the call before anything moves.
        self.guard_this(0, i, fo);
        let mov = |cx: &mut Self, src: Option<usize>, dst: usize| {
            match src {
                Some(r) => cx.push(synth(Op::Ldar, r as u8, 0, pc), Prop::None),
                None => cx.push(synth(Op::LdaUndefined, 0, 0, pc), Prop::None),
            };
            cx.push(synth(Op::Star, dst as u8, 0, pc), Prop::None);
        };
        let w = i.reg2 as usize;
        let first = w + usize::from(i.op == Op::Call);
        // Arguments from below the parameters move last-first, from above
        // first-first (they don't overlap `this`: see `tail_call`).
        let order: Vec<usize> = if first == 0 {
            (0..argc).rev().collect()
        } else if first > 1 {
            (0..argc).collect()
        } else {
            Vec::new()
        };
        for a in order {
            mov(self, Some(first + a), 1 + a);
        }
        if i.op == Op::Call {
            mov(self, Some(w), 0);
        } else if live[0] {
            self.global_this(0, pc, root.live().strict);
            self.push(synth(Op::Star, 0, 0, pc), Prop::None);
        }
        for (r, &l) in live.iter().enumerate().skip(1 + argc) {
            if l {
                mov(self, None, r);
            }
        }
        let mut jump = synth(Op::Jump, 0, 0, pc);
        jump.target = 0;
        self.push(jump, Prop::None)
    }

    /// The function to inline for call `i` of frame `frame`, if any.
    fn inline_target(&mut self, frame: usize, i: &Insn, depth: usize) -> Option<*mut Object> {
        if self.state.tier == Tier::Warm {
            return None;
        }
        let f = self.out.frames[frame];
        let ic = unsafe { *self.out.fbs[frame].ic(i.ic as usize) };
        self.call_in_loop = self.in_loop(f.code, i.pc);
        if (depth >= MAX_INLINE_DEPTH && !self.small_leaf(ic.holder) && !self.trampoline(ic.holder))
            || self.out.frames.len() >= 255
            || self.state.callee_exits.get(&(f.code as usize, i.pc)).is_some_and(|&n| n >= MAX_PROPERTY_EXITS)
            || self.state.uninlined(f.code, i.pc)
        {
            return None;
        }
        if self.nullable_this(i, ic.holder) {
            return None;
        }
        self.inlinable(frame, ic.holder, i.imm as usize).then_some(ic.holder)
    }

    /// Whether call `i` passes its receiver to `fo` as `this`, which `fo`
    /// reads and, sloppy, sees as an object: a primitive's cell (a string,
    /// …) boxed, as the interpreter's calls do (`interp::sloppy_this`).
    fn boxes_this(&mut self, i: &Insn, fo: *mut Object) -> bool {
        i.op == Op::Call
            && !fo.is_null()
            && unsafe { Obj::from_ptr(fo) }.class() == crate::object::Class::Function
            && !unsafe { Obj::from_ptr(fo) }.code().live().strict
            && self.entry_live(unsafe { Obj::from_ptr(fo) }.code())[0]
    }

    /// Whether call `i`'s receiver is an object: its sloppy frame's `this`
    /// (`Insn::this_object`), or as the load of its callee from it says: one
    /// guarded on shapes (`Own`, `Oop`, `Proto`, `Poly`),
    /// all of objects, from the call's `this` register or one it was copied
    /// to since (see [`Self::receiver_shapes`]), not written again.
    fn receiver_is_object(&self, frame: usize, i: &Insn) -> bool {
        if i.this_object {
            return true;
        }
        let insns = &self.out.insns;
        let Some(k) = insns.iter().rposition(|j| j.frame as usize == frame && j.op == Op::Star && j.reg == i.reg)
        else {
            return false;
        };
        let Some(get) = k.checked_sub(1) else {
            return false;
        };
        let g = insns[get];
        if g.op != Op::GetNamed || g.frame as usize != frame || g.bail || g.soft {
            return false;
        }
        let writes = |j: &Insn, r: u8| {
            j.frame as usize == frame && (j.op == Op::Star && j.reg == r || j.op == Op::Mov && j.reg2 == r)
        };
        let last = insns[k + 1..].iter().rposition(|j| writes(j, i.reg2));
        let same = match last {
            None => i.reg2 == g.reg,
            Some(m) => {
                let (j, prev) = (insns[k + 1 + m], insns[k + m]);
                j.op == Op::Mov && j.reg == g.reg
                    || j.op == Op::Star && m > 0 && prev.op == Op::Ldar && prev.reg == g.reg && prev.frame == j.frame
            }
        };
        if !same || insns[k + 1..].iter().any(|j| writes(j, g.reg)) {
            return false;
        }
        let object = |s: u64| s != 0 && !primitive_cell(s);
        match self.out.props[get] {
            Prop::Own { shape, .. } | Prop::Oop { shape, .. } | Prop::Proto { shape, .. } => object(shape),
            Prop::Poly { n, at } => poly_cases(&self.out.polys, n, at).iter().all(|c| object(c.base())),
            _ => false,
        }
    }

    /// Before call `i`, inlined or direct, to `fo` (see [`Self::boxes_this`]):
    /// a guard leaving to the interpreter, at the call, on a receiver that
    /// isn't an object (`guard_object`; nothing where its type says it is,
    /// nor where the callee's load from it does).
    fn guard_this(&mut self, frame: usize, i: &Insn, fo: *mut Object) {
        if self.boxes_this(i, fo) && !self.receiver_is_object(frame, i) {
            let mut g = synth(Op::Nop, i.reg2, frame, i.pc);
            (g.guard, g.on_shape) = (THIS_GUARD, true);
            self.push(g, Prop::None);
        }
    }

    /// Whether call `i` may pass `fo` an `undefined` or `null` `this`
    /// (`f.call(null, …)`) that `fo` reads, and would see as the global
    /// object: then made through the runtime, which converts it.
    fn nullable_this(&mut self, i: &Insn, fo: *mut Object) -> bool {
        i.op == Op::Call
            && i.nullable_this
            && !fo.is_null()
            && unsafe { Obj::from_ptr(fo) }.class() == crate::object::Class::Function
            && self.entry_live(unsafe { Obj::from_ptr(fo) }.code())[0]
    }

    /// Load `this` of a call without a receiver into `acc`: the global
    /// object, or `undefined` for a `strict` callee.
    fn global_this(&mut self, frame: usize, pc: usize, strict: bool) {
        if strict {
            self.push(synth(Op::LdaUndefined, 0, frame, pc), Prop::None);
            return;
        }
        let g = unsafe { (*self.state.vm).global };
        let prop = Prop::Const {
            value: crate::object::object_value(g).to_bits(),
            at: 0,
            expect: 0,
            ft: FieldType::Any,
            obj: 0,
        };
        self.push(synth(Op::LdaConstant, 0, frame, pc), prop);
    }

    /// Whether the instruction at bytecode offset `pc` of `code` is in a
    /// loop of `code` (between a backward jump and its target).
    fn in_loop(&mut self, code: *const crate::vm::Code, pc: usize) -> bool {
        let d = self.decoded(code);
        d.0.binary_search_by_key(&pc, |j| j.pc).is_ok_and(|k| d.2[k])
    }

    /// Whether `code` passes its own arguments on (see `Insn::forward`).
    fn forwards(&mut self, code: *const crate::vm::Code) -> bool {
        self.decoded(code).0.iter().any(|j| j.forward)
    }

    /// Whether each of `code`'s forward calls calls a method of `this`
    /// (`this.initialize.apply(this, arguments)`): its function the result
    /// of a load from register 0 stored to its window.
    fn forwards_this_method(&mut self, code: *const crate::vm::Code) -> bool {
        let d = self.decoded(code);
        let insns = &d.0;
        insns.iter().enumerate().filter(|(_, j)| j.forward).all(|(k, j)| {
            insns[..k]
                .iter()
                .rposition(|s| s.op == Op::Star && s.reg == j.reg2)
                .is_some_and(|s| s > 0 && insns[s - 1].op == Op::GetNamed && insns[s - 1].reg == 0)
        })
    }

    /// Whether `fo` is a trampoline, a bytecode function passing its
    /// arguments on to a method of `this` (Prototype's `Class.create`
    /// constructors): no inlining level (see [`Lowering::inline_case`]),
    /// inlined at any depth; its method within the limit (or a small leaf).
    fn trampoline(&mut self, fo: *mut Object) -> bool {
        if fo.is_null() || unsafe { Obj::from_ptr(fo) }.class() != crate::object::Class::Function {
            return false;
        }
        let code = unsafe { Obj::from_ptr(fo) }.code();
        self.forwards(code) && self.forwards_this_method(code)
    }

    /// Whether an inlined frame of `code` may keep its `arguments` the
    /// array of its call's arguments: nothing tells them apart. Its one
    /// `CreateArguments`'s register, and those it is copied to (`Ldar`
    /// then `Star`, `acc` dead after), are read by `GetNamed` of `length`
    /// and `GetKeyed` only (an element in the array is the object's; the
    /// stencils leave for any other key, see `get_keyed`), written by
    /// nothing else, and aren't parameters (which the frame's `arguments`
    /// may alias). Every instruction is one the JIT decodes (a bail's
    /// operands aren't known). At most four such registers.
    fn array_arguments(&mut self, code: *const crate::vm::Code) -> Option<ArgsRegs> {
        let d = self.decoded(code);
        let insns = &d.0;
        let n = insns.len();
        let mut creates = insns.iter().filter(|j| j.op == Op::CreateArguments);
        let a = creates.next()?.reg;
        if creates.next().is_some() || insns.iter().any(|j| j.bail) {
            return None;
        }
        let nparams = code.live().nparams as usize;
        let mut target = vec![false; n + 1];
        for j in insns.iter().filter(|j| j.jumps()) {
            target[j.target] = true;
        }
        let acc_out = acc_liveness(insns, &vec![true; n]).1;
        let copy = |k: usize| {
            insns[k].op == Op::Ldar && k + 1 < n && insns[k + 1].op == Op::Star && !target[k + 1] && !acc_out[k + 1]
        };
        let mut regs = vec![a];
        loop {
            let more: Vec<u8> = (0..n)
                .filter(|&k| copy(k) && regs.contains(&insns[k].reg) && !regs.contains(&insns[k + 1].reg))
                .map(|k| insns[k + 1].reg)
                .collect();
            if more.is_empty() {
                break;
            }
            regs.extend(more);
            regs.sort_unstable();
            regs.dedup();
        }
        if regs.len() > 4 || regs.iter().any(|&r| (r as usize) <= nparams) {
            return None;
        }
        let length = unsafe { (*self.state.vm).a_length };
        for (k, j) in insns.iter().enumerate() {
            let mut named: Vec<u8> = match j.op {
                Op::Mov | Op::SetKeyed => vec![j.reg, j.reg2],
                Op::Call | Op::CallUndefined | Op::Construct => {
                    let w = j.reg2 as usize..=j.reg2 as usize + j.imm.max(0) as usize + 1;
                    w.map(|r| r as u8).chain([j.reg]).collect()
                }
                Op::Ldar
                | Op::Star
                | Op::Add
                | Op::Sub
                | Op::Mul
                | Op::Div
                | Op::Mod
                | Op::BitAnd
                | Op::BitOr
                | Op::BitXor
                | Op::ShiftLeft
                | Op::ShiftRight
                | Op::ShiftRightLogical
                | Op::JumpIfLess
                | Op::JumpIfLessEqual
                | Op::JumpIfGreater
                | Op::JumpIfGreaterEqual
                | Op::TestLessThan
                | Op::TestGreaterThan
                | Op::TestLessThanOrEqual
                | Op::TestGreaterThanOrEqual
                | Op::TestEqual
                | Op::TestStrictEqual
                | Op::TestInstanceOf
                | Op::TestIn
                | Op::GetNamed
                | Op::SetNamed
                | Op::GetKeyed
                | Op::CreateArguments => vec![j.reg],
                _ => Vec::new(),
            };
            named.retain(|r| regs.contains(r));
            if named.is_empty() {
                continue;
            }
            let ok = match j.op {
                Op::CreateArguments => true,
                Op::GetNamed => code.live().ic(j.imm as u32).1 == length,
                Op::GetKeyed => true,
                Op::Ldar => copy(k),
                Op::Star => k > 0 && copy(k - 1) && regs.contains(&insns[k - 1].reg),
                _ => false,
            };
            if !ok {
                return None;
            }
        }
        let mut out = ArgsRegs { regs: [0; 4], n: regs.len() as u8 };
        out.regs[..regs.len()].copy_from_slice(&regs);
        Some(out)
    }

    /// Whether `code` finds its arguments through its frame's header:
    /// it passes them on, or makes `arguments` (in its own frame; an
    /// inlined one's come from its call). A direct call or a self tail
    /// call's frame has no header for them.
    fn frame_args(&mut self, code: *const crate::vm::Code) -> bool {
        self.decoded(code).0.iter().any(|j| j.forward || j.op == Op::CreateArguments)
    }

    /// Whether closures capture registers of `code`'s frames (see
    /// [`captured_regs`]): it isn't inlined nor compiled as a self tail
    /// call (whose frame they would keep), and its frames' header says to
    /// close them (`CAPTURED`, which an exit from a direct call keeps).
    fn captures(&self, code: *const crate::vm::Code) -> bool {
        captured_regs(code).iter().any(|&c| c)
    }

    /// Whether `fo` is a bytecode function whose calls are all compiled
    /// inline: `push`, `pop` and `new Array()` (see `Lowering::emit_frame`),
    /// or calls and `new`s of small leaves themselves, one level down
    /// (`Strength.weakestOf` calling `weaker`, `OrderedCollection.add`
    /// pushing, and `Plan`'s constructor making an `OrderedCollection`, in
    /// DeltaBlue), at most [`MAX_LEAF_INSNS`] instructions with those
    /// leaves. Inlined past [`MAX_INLINE_DEPTH`], as it costs little code
    /// and inlines nothing further. Counting only its own instructions let
    /// DeltaBlue's constraint methods through (`execute`, 36 with its
    /// leaves; `inputsKnown`, 26; `markInputs`, 20), inlined at every
    /// polymorphic site calling them: 27% more compiled code, and 6% more
    /// cycles than with the cap.
    fn small_leaf(&mut self, fo: *mut Object) -> bool {
        self.small_tree(fo, 2).is_some_and(|n| n <= MAX_LEAF_INSNS)
    }

    /// The instructions `fo` and the small leaves it calls inline into, if
    /// it is a small leaf `levels` levels deep (see [`Lowering::small_leaf`]).
    fn small_tree(&mut self, fo: *mut Object, levels: u32) -> Option<usize> {
        if fo.is_null() || unsafe { Obj::from_ptr(fo) }.class() != crate::object::Class::Function {
            return None;
        }
        let code = unsafe { Obj::from_ptr(fo) }.code();
        let d = self.decoded(code);
        if d.0.len() > MAX_LEAF_INSNS {
            return None;
        }
        let mut n = d.0.len();
        // (An array literal's pushes are calls without an inline cache.)
        let cached_call = |j: &&Insn| j.is_call() && j.native == 0;
        if !d.0.iter().any(|j| cached_call(&j)) {
            return Some(n);
        }
        let fb = self.feedback(code);
        let vm = self.state.vm;
        let (push, pop, array) = unsafe { ((*vm).array_push_fn, (*vm).array_pop_fn, (*vm).array_fn) };
        for j in d.0.iter().filter(cached_call) {
            if !matches!(j.op, Op::Call | Op::Construct) || j.bail || j.forward {
                return None;
            }
            let ic = fb.ic(j.ic as usize);
            if unsafe { (*ic).loc } == crate::vm::VIA_CALL {
                return None;
            }
            let (h, other) = unsafe { ((*ic).holder, (*ic.add(1)).holder) };
            if !other.is_null() {
                return None;
            }
            let inline = match j.op {
                Op::Call => (h == push && j.imm == 1) || (h == pop && j.imm == 0),
                _ => h == array && j.imm == 0,
            };
            if !inline {
                if levels <= 1 {
                    return None;
                }
                n += self.small_tree(h, levels - 1)?;
            }
        }
        Some(n)
    }

    /// The functions to inline for call `i` of frame `frame` when its
    /// cache recorded several callees: all of them (up to four), if each
    /// can be inlined (see [`Lowering::inline_target`]).
    fn inline_targets(&mut self, frame: usize, i: &Insn, depth: usize) -> Vec<*mut Object> {
        let Some(first) = self.inline_target(frame, i, depth) else {
            return Vec::new();
        };
        // At the last level, a callee's own calls couldn't be inlined: a
        // direct call into its compiled code, which inlines them, is
        // better than inlining it. Calls to small leaves are inlined at
        // any depth, so they don't count (`EqualityConstraint.execute`'s
        // `this.output()` in DeltaBlue: counting them left a call in
        // `chainTest`'s hottest loop, 87M direct calls a run).
        let calls = |cx: &mut Self, fo: *mut Object| {
            let code = unsafe { Obj::from_ptr(fo) }.code();
            let fb = cx.feedback(code);
            let d = cx.decoded(code);
            d.0.iter().filter(|j| j.is_call() && j.native == 0).any(|j| {
                let ic = fb.ic(j.ic as usize);
                if unsafe { (*ic).loc } == crate::vm::VIA_CALL {
                    return true;
                }
                let holders: Vec<*mut Object> = (0..crate::vm::IC_WAYS)
                    .map(|k| unsafe { (*ic.add(k)).holder })
                    .take_while(|h| !h.is_null())
                    .collect();
                holders.is_empty() || !holders.iter().all(|&h| cx.small_leaf(h))
            })
        };
        let last_level = depth + 1 >= MAX_INLINE_DEPTH;
        let ic = self.out.fbs[frame].ic(i.ic as usize);
        let mut fos = vec![first];
        for k in 1..crate::vm::IC_WAYS {
            let fo = unsafe { (*ic.add(k)).holder };
            if fo.is_null() {
                break;
            }
            // (Inlinable first: a callee the cache saw that isn't a bytecode
            // function, a native or an object the call threw on, has no
            // code to compare. Another closure of `first`'s code is
            // inlinable as `first` is.)
            if !self.inlinable(frame, fo, i.imm as usize) {
                return Vec::new();
            }
            // (Another closure of the code inlined for any of them.)
            if (unsafe { Obj::from_ptr(fo) }.code() == unsafe { Obj::from_ptr(first) }.code())
                && inline_by_code(first, i)
            {
                continue;
            }
            if self.nullable_this(i, fo) || self.out.frames.len() + fos.len() >= 255 {
                return Vec::new();
            }
            fos.push(fo);
        }
        if last_level && fos.len() > 1 && fos.iter().any(|&fo| calls(self, fo)) {
            return Vec::new();
        }
        // Without a receiver, `this` is the global object for sloppy
        // callees and `undefined` for strict ones: not both (`arg_moves`).
        if i.op == Op::CallUndefined {
            let strict: Vec<bool> = (fos.iter())
                .map(|&fo| unsafe { Obj::from_ptr(fo) }.code())
                .filter(|&c| self.entry_live(c)[0])
                .map(|c| c.live().strict)
                .collect();
            if strict.iter().any(|&x| x != strict[0]) {
                return Vec::new();
            }
        }
        fos
    }

    /// Whether `fo` is a bytecode function call sites in frame `frame` may
    /// inline, called with `argc` arguments: not recursively more than one
    /// level deep, and small enough.
    fn inlinable(&mut self, frame: usize, fo: *mut Object, argc: usize) -> bool {
        use crate::object::Class;
        let f = self.out.frames[frame];
        if fo.is_null() || unsafe { Obj::from_ptr(fo) }.class() != Class::Function {
            return false;
        }
        let callee = unsafe { Obj::from_ptr(fo) }.code();
        // Exceptions unwind only through interpreted frames. A function
        // passing its arguments on reads them from its frame's header; one
        // whose registers closures capture keeps them in its own frame.
        // (A function passing its arguments on is, its forward call made
        // an ordinary one with the call's arguments, if it calls a method
        // of `this`, which its frame resolves: see `emit_frame`. Box2D's
        // `b2Vec2.b2Vec2.apply(this, arguments)`, not, left there: +6%.)
        if callee.live().interpreted
            || self.captures(callee)
            || self.forwards(callee) && !self.forwards_this_method(callee)
        {
            return false;
        }
        // A closure this code makes (one of its frames' nested functions,
        // with upvalues): another object at each call of the function, so
        // a guard on this one would fail at the next (pdfjs's
        // `Type1Parser_extractFontProgram` was compiled 29 times so, once
        // capturing functions compiled). Called directly, by its code.
        let made_here = self.out.frames.iter().any(|g| unsafe { (&(*g.code).closures).contains(&callee) });
        if made_here && unsafe { !(&(*callee).upvalues).is_empty() } {
            return false;
        }
        // (Not a constructor passing its arguments on, whose `new` would
        // go through the runtime and both functions run interpreted:
        // Raytrace's `Class.create` ones, past the budget in `renderScene`.)
        if !self.call_in_loop
            && self.inlined + self.decoded(callee).0.len() > INLINE_BUDGET
            && !self.small_leaf(fo)
            && !self.forwards(callee)
        {
            return false;
        }
        // Recursively only one level deep: below that, calls to it are
        // direct (to the code being compiled, for this function).
        let mut seen = false;
        let mut g = frame;
        loop {
            if self.out.frames[g].code == callee {
                if seen {
                    return false;
                }
                seen = true;
            }
            if g == 0 {
                break;
            }
            g = self.out.frames[g].parent;
        }
        if self.decoded(callee).0.len() > MAX_INLINE_INSNS {
            return false;
        }
        // Its registers and those past them (`frame_extra`) within the 256
        // instructions can name, leaving one for the scratch register a
        // move keeping `acc` may take, numbered past them all once the
        // function is lowered: the cases of a polymorphic call are all
        // checked before the first, which may take it, is emitted.
        let end = frame_end(&f) + callee.live().nregs as usize + self.frame_extra(callee, argc);
        end < 256
    }

    /// Registers an inlined frame of `callee`, called with `argc`
    /// arguments, gets past its own ([`InlineFrame::extra`]): the window of
    /// its forward call, made an ordinary one, and the accessors' calls'
    /// ([`ACCESSOR_EXTRA`]).
    fn frame_extra(&mut self, callee: *const crate::vm::Code, argc: usize) -> usize {
        let mut extra = if self.forwards(callee) { argc + 1 } else { 0 };
        if self.accessor_sites(callee) {
            extra = extra.max(ACCESSOR_EXTRA);
        }
        extra
    }

    /// Direct call `i` (with `p`) of frame `frame` to `callee`: store `this`
    /// (for `Call`) and the arguments into the callee's frame, and
    /// `undefined` into the other registers the callee may read before
    /// writing ([`entry_live`]), then call with the frame as the window. The
    /// stores' registers are relative to the frame until
    /// [`Lowering::place_direct_frames`] places it. The direct call then
    /// copies nothing, and the runtime path finds the arguments in the
    /// window. (There are no more arguments than parameters: the fills
    /// would overwrite those the runtime path needs.)
    fn direct_setup(&mut self, frame: usize, mut i: Insn, callee: *const crate::vm::Code, p: Prop) {
        let live = self.entry_live(callee);
        let pc = i.pc;
        let (w, argc) = (i.reg2 as usize, i.imm as usize);
        let has_this = i.op == Op::Call;
        let mut stores = Vec::new();
        // `src`: a register, `undefined` (`None`), the global object
        // (`usize::MAX`: `this` of a call without a receiver), or the hole
        // (`HOLE`: a derived class's `this`).
        const HOLE: usize = usize::MAX - 1;
        let mut store = |cx: &mut Self, src: Option<usize>, j: usize| {
            match src {
                Some(usize::MAX) => cx.global_this(frame, pc, callee.live().strict),
                Some(HOLE) => {
                    cx.push(synth(Op::LdaHole, 0, frame, pc), Prop::None);
                }
                Some(r) => {
                    cx.push(synth(Op::Ldar, r as u8, frame, pc), Prop::None);
                }
                None => {
                    cx.push(synth(Op::LdaUndefined, 0, frame, pc), Prop::None);
                }
            };
            stores.push(cx.push(synth(Op::Star, j as u8, frame, pc), Prop::None));
        };
        if has_this {
            store(self, Some(w), 0);
        } else if i.op == Op::Construct && callee.live().kind == 3 {
            // A derived class's `this`, the hole until `super()` returns.
            store(self, Some(HOLE), 0);
        } else if live[0] && i.op != Op::Construct {
            store(self, Some(usize::MAX), 0);
        }
        let args = w + usize::from(has_this);
        for a in 0..argc {
            store(self, Some(args + a), 1 + a);
        }
        for (r, &l) in live.iter().enumerate().skip(1 + argc) {
            if l {
                store(self, None, r);
            }
        }
        // (The registers written, for calls dispatched to other callees.)
        if let Prop::Call { site, .. } = p {
            let site = unsafe { &mut *self.out.sites[site as usize].get() };
            site.sets = [0; 4];
            for &k in &stores {
                rs_add(&mut site.sets, self.out.insns[k].reg as usize);
            }
        }
        let window = i.reg2;
        i.reg2 = u8::from(!has_this);
        let call = self.push(i, p);
        self.direct.push(DirectSetup {
            site: match p {
                Prop::Call { site, .. } => site as usize,
                _ => unreachable!(),
            },
            call,
            stores,
            window,
        });
    }

    /// Place direct calls' frames past every register the compiled code
    /// uses (and a frame header), where they can't overlap an inlined
    /// frame's registers, which may live in slots. If that's past the 256
    /// registers instructions can name, the calls go through the runtime
    /// from their original windows instead.
    fn place_direct_frames(&mut self) {
        if self.direct.is_empty() {
            return;
        }
        let base = self.out.nregs + interp::HEADER;
        let extent = self
            .direct
            .iter()
            .flat_map(|d| d.stores.iter().map(|&k| self.out.insns[k].reg as usize + 1))
            .max()
            .unwrap_or(0);
        let fits = base + extent.max(1) <= 256;
        for d in std::mem::take(&mut self.direct) {
            let site = unsafe { &mut *self.out.sites[d.site].get() };
            if fits {
                for &k in &d.stores {
                    self.out.insns[k].reg += base as u8;
                }
                self.out.insns[d.call].reg2 += base as u8;
                site.frame = base;
                site.w = self.out.insns[d.call].reg2 as usize;
                if let Some(c) = &mut site.ctor {
                    c.this_off = 8 * base as u64;
                }
            } else {
                for &k in &d.stores {
                    // The `Ldar` / `LdaUndefined` before each store too, or
                    // the global object's `LdaConstant` (whose constant, on
                    // a `Nop`, would be a hoisted check's: `guard_word`).
                    self.out.insns[k - 1].op = Op::Nop;
                    self.out.insns[k].op = Op::Nop;
                    self.out.props[k - 1] = Prop::None;
                }
                self.out.insns[d.call].reg2 = d.window;
                if let Prop::Call { direct, .. } = &mut self.out.props[d.call] {
                    *direct = false;
                }
                site.why = "registers";
            }
        }
        if fits {
            self.out.direct_base = base;
            self.out.nregs = base + extent;
        }
    }

    /// The constructor to inline for `new` `i` of frame `frame`, if any: as
    /// for a call ([`Lowering::inline_target`]), and one whose objects
    /// have settled (see `Code::ctor_settled`) on one shape that
    /// `construct_done` has nothing to do for (see `cloison_rt_construct_done`),
    /// and that returns nothing (`this` is the result).
    fn inline_ctor(&mut self, frame: usize, i: &Insn, depth: usize) -> Option<*mut Object> {
        let fo = self.inline_target(frame, i, depth)?;
        let code = unsafe { Obj::from_ptr(fo) }.code().live();
        // Not a derived class's: its `this` is `super(…)`'s, and a return
        // without that call throws (test262's `super-must-be-called`, once
        // `assert.throws`, which has a `try`, ran compiled).
        // Nor one that isn't a constructor: `new` throws, in the runtime.
        if code.kind == 3 || !code.constructor() {
            return None;
        }
        let seen = code.ctor_result.get();
        let fits = !seen.is_null()
            && seen != crate::vm::MANY_SHAPES
            && seen.live().keys().len() as u32 <= code.ctor_capacity.get();
        // A constructor passing its arguments on (Prototype's
        // `Class.create`, `this.initialize.apply(this, arguments)`) is one
        // code for every class: the shapes its objects end with say
        // nothing of this one's, whose `this` gets its own root shape.
        let forwards = self.forwards(unsafe { Obj::from_ptr(fo) }.code());
        if !forwards && (!code.ctor_settled.get() || !fits) {
            return None;
        }
        // (Nor, for code several classes share, before this one's capacity
        // settled: its objects would get room for `MAX_INLINE_CAPACITY`.)
        if code.ctor_shared.get() {
            let vm = unsafe { &mut *self.state.vm };
            let proto = unsafe { (*vm.ctor_root(Obj::from_ptr(fo))).proto };
            if vm.ctor_proto(code, proto).is_some_and(|e| unsafe { !(*e).settled() }) {
                return None;
            }
        }
        let d = self.decoded(code);
        let only_undefined =
            d.0.iter()
                .enumerate()
                .all(|(k, j)| j.op != Op::Return || (k > 0 && d.0[k - 1].op == Op::LdaUndefined && !d.0[k - 1].bail));
        only_undefined.then_some(fo)
    }

    /// `new` `i` of frame `frame` inlined: the guard on the constructor,
    /// `this` allocated (`guard_word` + `create_object`, leaving before
    /// the `new` if the constructor's prototype changed, which would change
    /// its shape) into the callee's `r0`, the arguments, the body, then
    /// `this`.
    /// `construct_done` is left out: the objects have the shape it has
    /// nothing to do for (see [`Lowering::inline_ctor`]); one that ends
    /// with another only misses growing the capacity for later objects.
    fn inline_construct(&mut self, frame: usize, i: &Insn, fo: *mut Object, depth: usize) {
        let f = self.out.frames[frame];
        let base = frame_end(&f);
        let mut site = self.call_site(frame, i);
        let (ctor, shape) = self.ctor_site(fo);
        site.ctor = Some(ctor);
        site.this_shape = shape as u64;
        site.closure = fo as u64;
        unsafe { (*self.state.vm).heap.keep(fo as usize) };
        site.callee = unsafe { Obj::from_ptr(fo) }.code();
        let site = Box::new(std::cell::UnsafeCell::new(site));
        let alloc = site.get() as u64;
        self.out.sites.push(site);
        let (_, rets) = self.inline_case(frame, i, fo, depth, false, None, alloc);
        self.return_past(rets);
        self.push(synth(Op::Ldar, base as u8, frame, i.pc), Prop::None);
    }

    /// Returns the index of the callee's guard.
    /// The parent constructor a `super(…)` in frame `frame` calls now, if
    /// known: the frame runs a derived class's constructor (not an arrow
    /// function in it) whose function is known (an inlined frame's, or the
    /// compiled function's only closure), and its prototype is a bytecode
    /// constructor. (`rt_super` checks the call's is that one.)
    fn super_parent(&mut self, frame: usize) -> Option<*mut Object> {
        let f = self.out.frames[frame];
        if f.code.live().kind != 3 {
            return None;
        }
        let func = if !f.func.is_null() {
            f.func
        } else if frame == 0 && f.code.live().closures_made.get() == 1 {
            self.state.root_func
        } else {
            return None;
        };
        if func.is_null() {
            return None;
        }
        let o = unsafe { Obj::from_ptr(func) };
        if o.class() != Class::Function || o.code() != f.code {
            return None;
        }
        let p = o.shape().live().proto;
        let parent = p.is_cell().then(|| Obj::of(p)).filter(|p| p.class() == Class::Function)?;
        parent.code().live().constructor().then(|| parent.ptr())
    }

    /// Upvalue `k` of frame `frame`'s function, if it is a constant: the
    /// frame's function object is known (an inlined frame's, or the
    /// compiled function's if its code made one closure), the upvalue's
    /// cell is closed (the function declaring the variable has returned:
    /// only closures reach it now) and no closure assigns the variable
    /// ([`variable_assigned`]). Only objects: a number's or other
    /// primitive's type the load's own speculation takes.
    fn constant_upvalue(&mut self, frame: usize, k: usize) -> Option<Value> {
        let f = self.out.frames[frame];
        let func = if !f.func.is_null() {
            f.func
        } else if frame == 0 && f.code.live().closures_made.get() == 1 {
            f.code.live().upvalues_folded.set(true);
            self.state.root_func
        } else {
            return None;
        };
        // (Read through: it must be a live cell, see `forget_dead_root_funcs`.)
        #[cfg(debug_assertions)]
        if !func.is_null() {
            let a = func as usize;
            let cell = unsafe { (*self.state.vm).heap.cell_containing(a) };
            assert!(cell == Some(a), "constant_upvalue: func {a:#x} is no cell's start");
        }
        // (A script's or an eval's frame may hold another object than a
        // function there, with no code word.)
        if func.is_null()
            || unsafe { Obj::from_ptr(func) }.class() != Class::Function
            || unsafe { Obj::from_ptr(func) }.code() != f.code
            || k >= unsafe { (&(*f.code).upvalues).len() }
        {
            return None;
        }
        let v = unsafe {
            let u = *crate::vm::Vm::upvalues(Obj::from_ptr(func)).add(k);
            if (*u).at != &raw mut (*u).closed {
                return None;
            }
            (*u).closed
        };
        if !crate::props::is_object(v) {
            return None;
        }
        (!variable_assigned(self.state.vm, f.code, k)).then_some(v)
    }

    fn inline(&mut self, frame: usize, i: &Insn, fo: *mut Object, depth: usize) -> usize {
        let (guard, rets) = self.inline_case(frame, i, fo, depth, false, None, 0);
        self.return_past(rets);
        guard
    }

    /// After call `i` (instruction `k` of frame `frame`'s code, its callee
    /// register `orig_reg` there) was inlined behind the guard at `guard`
    /// to `fo`: drop the setup only an exit would read. Its callee's load,
    /// if the guard needed no check (`proven_callee`) and the register is
    /// dead after the call: the load only checks the receiver's shape and
    /// its `Star` emits nothing (`Insn::check_only`). A window register
    /// that is a copy of another, `x` (`fwd`, see [`window_sources`]),
    /// which the callee reads instead, if it is dead after the call and the
    /// callee doesn't read it: its `Star` emits nothing. An exit resuming
    /// in the frame between the dropped `Star` and the call gives the
    /// interpreter the function, or `x`'s value ([`Restore`],
    /// `materialize`); one in the callee or after it resumes past the call.
    #[allow(clippy::too_many_arguments)]
    fn drop_setup(
        &mut self,
        frame: usize,
        k: usize,
        orig_reg: u8,
        i: &Insn,
        guard: usize,
        fo: *mut Object,
        fwd: &[(u8, u8)],
    ) {
        let code = self.out.frames[frame].code;
        let insns = &self.out.insns;
        let reads = |j: &Insn, r: u8| {
            (j.uses_reg_value() && j.reg == r)
                || (j.is_call() && !j.bail && j.call_reads().any(|x| x == r as usize))
                || (j.op == Op::SetKeyed && j.reg2 == r)
                || (j.op == Op::Mov && j.reg == r)
        };
        let star = |r: u8| {
            insns[..guard]
                .iter()
                .rposition(|j| j.frame as usize == frame && j.op == Op::Star && j.reg == r)
                .filter(|&s| !insns[s].bail && !insns[s].check_only)
        };
        let body = guard..insns.len();
        // The first instruction after `s` (past code-less `Nop`s) sets
        // `acc` without reading it: a value the dropped code left in `acc`
        // (or didn't) is never seen.
        let then_sets_acc = |s: usize| {
            insns[s + 1..]
                .iter()
                .find(|j| !(j.op == Op::Nop && j.guard == 0 && j.alloc == 0 && j.assume == 0))
                .is_some_and(|j| {
                    !j.bail
                        && j.native == 0
                        && matches!(
                            j.op,
                            Op::Ldar
                                | Op::LdaSmi
                                | Op::LdaUndefined
                                | Op::LdaNull
                                | Op::LdaTrue
                                | Op::LdaFalse
                                | Op::LdaConstant
                                | Op::LdaGlobal
                                | Op::GetNamed
                        )
                })
        };
        let mut drops = Vec::new();
        // The callee's load.
        if insns[guard].guard == 0
            && let Some(s) = star(i.reg)
            && s > 0
            && insns[s - 1].op == Op::GetNamed
            && !insns[s - 1].bail
            && insns[s + 1..].iter().all(|j| !reads(j, i.reg))
            && then_sets_acc(s)
        {
            let value = Restored::Const(crate::object::object_value(fo).to_bits());
            drops.push((s, Some(s - 1), insns[s - 1].pc, orig_reg, i.reg, value));
        }
        for &(w, x) in fwd {
            let Some(s) = star(w) else { continue };
            if insns[s + 1..].iter().any(|j| reads(j, w)) || !insns[body.clone()].iter().any(|j| reads(j, x)) {
                continue;
            }
            let orig_w = w - (self.out.frames[frame].base as u8);
            // Its `Ldar x` too, if `acc` isn't read after.
            let ldar = (s > 0
                && insns[s - 1].op == Op::Ldar
                && insns[s - 1].reg == x
                && insns[s - 1].frame as usize == frame
                && !insns[s - 1].bail
                && then_sets_acc(s))
            .then_some(s - 1);
            drops.push((s, ldar, insns[s].pc, orig_w, w, Restored::Reg(x)));
        }
        for (s, get, after, orig, reg, value) in drops {
            if !self.dead_after(code, k, orig) {
                continue;
            }
            self.out.insns[s].check_only = true;
            if let Some(g) = get {
                self.out.insns[g].check_only = true;
            }
            self.out.restores.push(Restore { frame: frame as u8, after, upto: i.pc, reg, value });
        }
    }

    /// Call `i` inlined for each of the functions `fos`: a case per
    /// function, as [`Lowering::inline`] does it, but for the last one's a
    /// guard that jumps to the next case on another callee (`next_case`),
    /// so only the last exits. The cases' frames share registers (one runs),
    /// so `this` and the arguments move into them once, before the cases
    /// (as many as any callee has parameters; each case sets its other
    /// registers).
    ///
    /// When each callee implies its own receiver shape and nothing reads
    /// the callee's register after the call (`dead`), the load of the
    /// callee goes, and the cases dispatch on the receiver's shape (a cell
    /// check, `shape_jne`, the last `shape_guard`): one dispatch, not two.
    /// The guards then exit to the load, which the interpreter redoes;
    /// exits there count against this. Only if nothing between the load
    /// and the call may exit: the interpreter would resume past the load,
    /// with the callee's register never written (TypeScript's
    /// `table.add(symbol.name, symbol)` left at `symbol.name` and called
    /// what the register held before).
    fn inline_poly(&mut self, frame: usize, i: &Insn, fos: &[*mut Object], depth: usize, dead: bool) {
        let (by_callee, load) = self.receiver_shapes(frame, i, fos);
        // The receiver's shape, where just one finds the callee. (Inlining a
        // callee found under several shapes once per shape, to dispatch on
        // the shape alone, cost 87 more compiling than it saved: +15%.)
        let shapes: Vec<u64> =
            (by_callee.iter()).map(|ss| if ss.len() == 1 && ss[0] & FAMILY == 0 { ss[0] } else { 0 }).collect();
        let mut fused = None;
        // (Not with a case whose receiver is a primitive's cell, a string's,
        // that its sloppy callee sees boxed: its `guard_this` leaves at the
        // call, which would call what the unwritten register held before.)
        let boxed = (0..fos.len()).any(|k| shapes[k] != 0 && primitive_cell(shapes[k]) && self.boxes_this(i, fos[k]));
        if dead
            && !boxed
            && let Some((get, star)) = load
            && self.out.insns[star + 1..].iter().all(|j| !may_exit_between(j))
            && shapes.iter().all(|&s| s != 0)
            && shapes.iter().enumerate().all(|(a, s)| !shapes[..a].contains(s))
        {
            let g = self.out.insns[get];
            let code = self.out.frames[frame].code as usize;
            let exits = self.state.callee_exits.get(&(code, g.pc)).copied();
            if exits.is_none_or(|n| n < MAX_PROPERTY_EXITS) {
                for x in [get, star] {
                    self.out.insns[x] = synth(Op::Nop, 0, frame, g.pc);
                    self.out.props[x] = Prop::None;
                }
                fused = Some(g.pc);
            }
        }
        let nparams = fos.iter().map(|&fo| unsafe { Obj::from_ptr(fo) }.code().live().nparams as usize).max();
        let codes: Vec<_> = fos.iter().map(|&fo| unsafe { Obj::from_ptr(fo) }.code()).collect();
        let aliases = self.arg_moves(frame, i, nparams.unwrap_or(0), &codes);
        if let Some(pc) = fused {
            let mut cell = synth(Op::Nop, i.reg2, frame, pc);
            (cell.guard, cell.on_shape) = (1, true);
            self.push(cell, Prop::None);
        }
        // (A case inlined for any closure of its code takes the others of
        // that code after it.)
        let taken = |k: usize| {
            (0..k).any(|a| {
                case_by_code(Some(shapes[a]), 0, false, fos[a], i)
                    && unsafe { (*fos[a]).code.get() == (*fos[k]).code.get() }
            })
        };
        let cases: Vec<usize> = (0..fos.len()).filter(|&k| !taken(k)).collect();
        let mut rets = Vec::new();
        for (n, &k) in cases.iter().enumerate() {
            let fo = fos[k];
            let last = n + 1 == cases.len();
            let (guard, r) = self.inline_case(frame, i, fo, depth, !last, Some((shapes[k], &aliases)), 0);
            if let Some(pc) = fused {
                let g = &mut self.out.insns[guard];
                (g.reg, g.guard, g.on_shape, g.pc) = (i.reg2, shapes[k], true, pc);
            }
            rets.extend(r);
            if !last {
                if self.out.insns.last().is_some_and(|j| j.falls_through()) {
                    let mut j = synth(Op::Jump, 0, frame, i.pc);
                    j.target = usize::MAX;
                    rets.push(self.push(j, Prop::None));
                }
                self.out.insns[guard].target = self.out.insns.len();
            }
        }
        self.return_past(rets);
    }

    /// For a polymorphic call `i` (`Call`) of frame `frame` to `fos`: per
    /// callee, the shapes its receiver must have one of (none if not known).
    /// The callee was
    /// loaded from the receiver, unchanged since, by a polymorphic access
    /// whose shapes all find it in a prototype: a prototype's slots hold
    /// the same values while the prototype epoch the code is compiled
    /// under holds (see `Vm::store_field`), so the shapes a callee is found
    /// under are the ones the receiver may have. Only with nothing but moves
    /// and constants between (`may_exit_between`): a store to the receiver
    /// (`o.m(o.x = v)`, a new property or a field or element type
    /// generalized), a delete, an inlined call's body, or a conversion or
    /// getter that runs code would leave it another shape, which the
    /// inlined callee's loads, unchecked, would read as this one.
    /// Also the indices of the load and of the `Star` of its result.
    fn receiver_shapes(&self, frame: usize, i: &Insn, fos: &[*mut Object]) -> (Vec<Vec<u64>>, Option<(usize, usize)>) {
        let none = (vec![Vec::new(); fos.len()], None);
        if i.op != Op::Call {
            return none;
        }
        let insns = &self.out.insns;
        let Some(k) = insns.iter().rposition(|j| j.frame as usize == frame && j.op == Op::Star && j.reg == i.reg)
        else {
            return none;
        };
        let Some(get) = k.checked_sub(1) else {
            return none;
        };
        let (g, Prop::Poly { n, at }) = (insns[get], self.out.props[get]) else {
            return none;
        };
        // (A soft load's value may come from any receiver.)
        if g.op != Op::GetNamed || g.frame as usize != frame || g.bail || g.soft {
            return none;
        }
        // The call's `this` is the receiver: the same register, or one it
        // was copied to since (`Mov r8, r10` of `s.m()`, `s` a local, which
        // lowers to `Ldar r8; Star r10`), and not written again.
        let writes = |j: &Insn, r: u8| {
            j.frame as usize == frame && (j.op == Op::Star && j.reg == r || j.op == Op::Mov && j.reg2 == r)
        };
        let copied = i.reg2 != g.reg
            && insns[k + 1..].iter().rposition(|j| writes(j, i.reg2)).is_some_and(|m| {
                let (j, prev) = (insns[k + 1 + m], insns[k + m]);
                j.op == Op::Mov && j.reg == g.reg
                    || j.op == Op::Star && m > 0 && prev.op == Op::Ldar && prev.reg == g.reg && prev.frame == j.frame
            });
        if i.reg2 != g.reg && !copied {
            return none;
        }
        // Nothing between may change the receiver's shape, nor rewrites it.
        if insns[k + 1..].iter().any(|j| may_exit_between(j) || writes(j, g.reg)) {
            return none;
        }
        let cases = poly_cases(&self.out.polys, n, at);
        let mut values = Vec::with_capacity(cases.len());
        for c in cases {
            let CaseLoc::Proto(addr) = c.loc else {
                return none;
            };
            rely_on_slot(addr);
            values.push(unsafe { *(addr as *const Value) });
        }
        let shapes = fos
            .iter()
            .map(|&fo| {
                let f = crate::object::object_value(fo);
                (values.iter().zip(cases)).filter(|(v, _)| **v == f).map(|(_, c)| c.shape).collect()
            })
            .collect();
        (shapes, Some((get, k)))
    }

    /// Whether register `r` of `code`'s frame is dead after its instruction
    /// `k` (no path reads it before writing it; an exit to the interpreter
    /// later reads only what it would). What a `catch` or `finally` reads
    /// is read where an exception goes there, at `k` too (an exception in
    /// an inlined call there): the instructions have no edges to them, and
    /// an exit before one leaves the interpreter to run it (a variable
    /// copied into the call's window that only the `catch` read after it,
    /// its `Star` dropped, was never written for it). And the code they
    /// run is live too, though no edge reaches it: a loop there is entered
    /// from the interpreter (one in a `catch`, its reads past such a call
    /// all left unseen, read what the dropped `Star` didn't write).
    fn dead_after(&mut self, code: *const crate::vm::Code, k: usize, r: u8) -> bool {
        let d = self.decoded(code);
        let handlers = unsafe { &(*code).handlers };
        let pc_live = (!handlers.is_empty()).then(|| self.pc_live(code));
        let caught = |pc: usize| {
            let l = pc_live.as_ref()?;
            l.get(handler_at(handlers, pc)?)
        };
        let live = match self.caches().reg_live.get(&code) {
            Some(l) => l.clone(),
            None => {
                let insns = &d.0;
                let nregs = code.live().nregs as usize;
                let extra: Option<Vec<RegSet>> =
                    pc_live.is_some().then(|| insns.iter().map(|i| caught(i.pc).unwrap_or([0; 4])).collect());
                let l = Rc::new(RegSets::pack(&reg_live_in_reads(
                    insns,
                    &vec![true; insns.len()],
                    nregs,
                    &[],
                    None,
                    true,
                    extra.as_deref(),
                )));
                self.caches().reg_live.insert(code, l.clone());
                l
            }
        };
        // (A closure may read a captured register any time.)
        live.get(k + 1).is_some_and(|l| !rs_has(&l, r as usize))
            && !caught(d.0[k].pc).is_some_and(|l| rs_has(&l, r as usize))
            && captured_regs(code).get(r as usize) != Some(&true)
    }

    /// The getter (for `GetNamed` `i` of frame `frame`) or setter (for
    /// `SetNamed`) to inline, if its cache says receivers of up to
    /// `IC_WAYS` shapes found the accessor in a prototype
    /// (`vm::ACCESSOR_LOC`) under this epoch, and exits there haven't given
    /// up on it: the function, the receivers' shapes and the accessor's
    /// slot (its value relied on), and whether to inline it (else it is
    /// called, from the frame's registers past its own: see
    /// [`ACCESSOR_EXTRA`]). A setter only where `acc` is dead after
    /// (`acc_live`): the store's value, which the setter's result replaces
    /// after an exit in it.
    fn accessor(
        &mut self,
        frame: usize,
        i: &Insn,
        depth: usize,
        acc_live: bool,
    ) -> Option<(*mut Object, Vec<u64>, u64, bool)> {
        use crate::object::{ACCESSOR, Class, as_object};
        let f = self.out.frames[frame];
        let fb = self.out.fbs[frame];
        let ic = unsafe { *fb.ic(i.imm as usize) };
        let set = i.op == Op::SetNamed;
        if i.bail
            || ic.loc != crate::vm::ACCESSOR_LOC
            || ic.new_shape.is_null()
            || ic.epoch != self.epoch
            || set && acc_live
            || self.state.tier == Tier::Warm
            || self.out.frames.len() >= 255
            || (self.state.property_exits.get(&(f.code as usize, i.pc))).is_some_and(|&n| n >= MAX_PROPERTY_EXITS)
        {
            return None;
        }
        unsafe {
            let h = ic.holder;
            let s = Obj::from_ptr(h).shape().live();
            let slot = s.lookup(fb.name(i))?;
            if s.attrs()[slot as usize] & ACCESSOR == 0 {
                return None;
            }
            let at = Object::slot(h, s.location(slot));
            let fv = *(*as_object(*at)).elems.get().add(usize::from(set));
            if !fv.is_cell() || Obj::of(fv).class() != Class::Function {
                return None;
            }
            let fo = as_object(fv);
            self.call_in_loop = self.in_loop(f.code, i.pc);
            let inline = !(depth >= MAX_INLINE_DEPTH && !self.small_leaf(fo)
                || self.state.uninlined(f.code, i.pc)
                || self.forwards(Obj::from_ptr(fo).code())
                || !self.inlinable(frame, fo, 0));
            if !inline && (f.extra as usize) < ACCESSOR_EXTRA {
                return None;
            }
            let shapes: Vec<u64> = (0..crate::vm::IC_WAYS)
                .map(|k| *fb.ic(i.imm as usize).add(k))
                .take_while(|w| w.loc == ic.loc && w.epoch == ic.epoch && w.holder == h)
                .map(|w| w.new_shape as u64)
                .collect();
            // A sloppy accessor's `this` of a primitive's cell is boxed: by
            // the runtime.
            if !Obj::from_ptr(fo).code().live().strict
                && self.entry_live(Obj::from_ptr(fo).code())[0]
                && shapes.iter().any(|&s| primitive_cell(s))
            {
                return None;
            }
            for &s in &shapes {
                rely_on_protos_of(s);
            }
            rely_on_slot(at as u64);
            Some((fo, shapes, at as u64, inline))
        }
    }

    /// For `GetNamed` `i` of frame `frame`, a `length` whose cache says
    /// typed arrays of up to `IC_WAYS` shapes found %TypedArray%.prototype's
    /// getter in a prototype (`vm::ACCESSOR_LOC`) under this epoch, and
    /// exits there haven't given up on it: the receivers' shapes and the
    /// accessor's slot (its value relied on). Their shapes have no `length`
    /// and their prototypes one in a slot (`Vm::virtual_before`), while
    /// the epoch holds; the getter reads the length.
    fn typed_length(&mut self, frame: usize, i: &Insn) -> Option<(Vec<u64>, u64)> {
        use crate::object::{ACCESSOR, Class};
        let f = self.out.frames[frame];
        let fb = self.out.fbs[frame];
        let ic = unsafe { *fb.ic(i.imm as usize) };
        if i.bail
            || ic.loc != crate::vm::ACCESSOR_LOC
            || ic.new_shape.is_null()
            || ic.epoch != self.epoch
            || fb.name(i) != unsafe { (*self.state.vm).a_length }
            || (self.state.property_exits.get(&(f.code as usize, i.pc))).is_some_and(|&n| n >= MAX_PROPERTY_EXITS)
        {
            return None;
        }
        unsafe {
            let h = ic.holder;
            let s = Obj::from_ptr(h).shape().live();
            let slot = s.lookup(fb.name(i))?;
            if s.attrs()[slot as usize] & ACCESSOR == 0 {
                return None;
            }
            let at = Object::slot(h, s.location(slot));
            if !crate::typed::is_length_getter(*(*crate::object::as_object(*at)).elems.get()) {
                return None;
            }
            let shapes: Vec<u64> = (0..crate::vm::IC_WAYS)
                .map(|k| *fb.ic(i.imm as usize).add(k))
                .take_while(|w| w.loc == ic.loc && w.epoch == ic.epoch && w.holder == h)
                .map(|w| w.new_shape as u64)
                .collect();
            if !shapes.iter().all(|&s| (*(s as *const Shape)).class == Class::TypedArray) {
                return None;
            }
            for &s in &shapes {
                rely_on_protos_of(s);
            }
            rely_on_slot(at as u64);
            Some((shapes, at as u64))
        }
    }

    /// Whether loads made calls ([`Lowering::via_call`]) may be lowered:
    /// the root's, or those of functions it inlines. (They take the
    /// root's [`ACCESSOR_EXTRA`] registers.)
    fn via_call_sites(&self) -> bool {
        !self.state.via_calls.is_empty()
    }

    /// For load `i` of frame `frame`, made a call (see `via_call`): a
    /// bytecode getter its cache found in a prototype, which the call's
    /// site binds to (the others are dispatched to, see [`Dispatch`]);
    /// null if none.
    fn cached_getter(&self, frame: usize, i: &Insn) -> *mut Object {
        use crate::object::{ACCESSOR, Class, as_object};
        let fb = self.out.fbs[frame];
        let name = fb.name(i);
        // SAFETY: the cache's ways, and their holders, live objects.
        unsafe {
            for k in 0..crate::vm::IC_WAYS {
                let w = *fb.ic(i.imm as usize).add(k);
                if w.loc != crate::vm::ACCESSOR_LOC || w.holder.is_null() {
                    continue;
                }
                let s = Obj::from_ptr(w.holder).shape().live();
                let Some(slot) = s.lookup(name) else { continue };
                if s.attrs()[slot as usize] & ACCESSOR == 0 {
                    continue;
                }
                let g = Obj::of(*Object::slot(w.holder, s.location(slot))).elem(0);
                if g.is_cell() && Obj::of(g).class() == Class::Function {
                    return as_object(g);
                }
            }
        }
        std::ptr::null_mut()
    }

    /// Whether load `origin` (code, offset) is made a call: given up on,
    /// it kept leaving through the runtime (see `vm_finish`).
    fn via_call(&self, origin: (usize, usize)) -> bool {
        self.state.via_calls.contains(&origin)
    }

    /// Whether `code` has a named access whose cache found an accessor in a
    /// prototype (`vm::ACCESSOR_LOC`): its frames get [`ACCESSOR_EXTRA`]
    /// registers.
    fn accessor_sites(&mut self, code: *const crate::vm::Code) -> bool {
        let fb = self.feedback(code);
        self.decoded(code).0.iter().any(|j| {
            matches!(j.op, Op::GetNamed | Op::SetNamed)
                && unsafe { (*fb.ic(j.imm as usize)).loc } == crate::vm::ACCESSOR_LOC
        })
    }

    /// For load `i` (in frame `frame`) from `this` of `new fo`, allocated
    /// with the root shape for `fo`'s prototype: a load from the
    /// prototype holding the property, if one does with a data property.
    fn this_proto_load(&mut self, fo: *mut Object, i: &Insn, frame: usize) -> Option<Prop> {
        unsafe {
            let shape = (*self.state.vm).ctor_root(Obj::from_ptr(fo));
            let name = self.out.fbs[frame].name(i);
            if shape.live().lookup(name).is_some() {
                return None;
            }
            let mut p = shape.live().proto;
            while p.is_cell() {
                let o = crate::object::as_object(p);
                // (A slotless `length` or `name` nearer: see
                // `Vm::virtual_before`.)
                if (*self.state.vm).virtual_own(Obj::from_ptr(o), name).is_some() {
                    return None;
                }
                let s = Obj::from_ptr(o).shape().live();
                if let Some(slot) = s.lookup(name) {
                    if s.attrs()[slot as usize] & crate::object::ACCESSOR != 0 {
                        return None;
                    }
                    let addr = Object::slot(o, s.location(slot)) as u64;
                    rely_on_slot(addr);
                    rely_on_protos(shape.live().proto);
                    return Some(Prop::Proto { shape: shape as u64, addr, ft: s.field_type_relied(slot) });
                }
                p = s.proto;
            }
            None
        }
    }

    /// The value register `r` of frame `frame` holds for sure, if its last
    /// write was the result of a load from a prototype's slot (whose shape
    /// guard passed), for every receiver shape the same (see
    /// [`Lowering::proven_callee`]).
    fn loaded_value(&self, frame: usize, r: u8) -> Option<Value> {
        let insns = &self.out.insns;
        let k = insns.iter().rposition(|j| j.frame as usize == frame && j.op == Op::Star && j.reg == r)?;
        let get = k.checked_sub(1)?;
        let g = insns[get];
        if g.op != Op::GetNamed || g.frame as usize != frame || g.bail || g.soft {
            return None;
        }
        let value = |addr: u64| {
            rely_on_slot(addr);
            unsafe { *(addr as *const Value) }
        };
        match self.out.props[get] {
            Prop::Proto { addr, .. } => Some(value(addr)),
            Prop::Poly { n, at } => {
                let cases = poly_cases(&self.out.polys, n, at);
                let mut vs = cases.iter().map(|c| match c.loc {
                    CaseLoc::Proto(addr) => Some(value(addr)),
                    _ => None,
                });
                let v = vs.next()??;
                vs.all(|w| w == Some(v)).then_some(v)
            }
            _ => None,
        }
    }

    /// Whether register `r` of frame `frame` holds `fo` for sure: its last
    /// write was the result of a load from a prototype's slot (whose shape
    /// guard passed) that holds `fo`. A prototype's slots keep their values
    /// while the prototype epoch the code is compiled under holds (see
    /// `Vm::store_field`), which code checks at entry and after calls.
    fn proven_callee(&self, frame: usize, r: u8, fo: *mut Object) -> bool {
        let insns = &self.out.insns;
        let Some(k) = insns.iter().rposition(|j| j.frame as usize == frame && j.op == Op::Star && j.reg == r) else {
            return false;
        };
        let Some(get) = k.checked_sub(1) else {
            return false;
        };
        let g = insns[get];
        let holds = |addr: u64| {
            rely_on_slot(addr);
            (unsafe { *(addr as *const Value) }) == crate::object::object_value(fo)
        };
        // A load from a prototype slot holding it, for every receiver shape.
        let proven = match self.out.props[get] {
            Prop::Proto { addr, .. } => holds(addr),
            Prop::Poly { n, at } => {
                poly_cases(&self.out.polys, n, at).iter().all(|c| matches!(c.loc, CaseLoc::Proto(addr) if holds(addr)))
            }
            _ => false,
        };
        proven && g.op == Op::GetNamed && g.frame as usize == frame && !g.bail && !g.soft
    }

    /// For a call whose callee register `r` (of frame `frame`) is
    /// `proven_callee` and dead after it: make its load check only the
    /// receiver's shape, and drop the `Star` to `r`, if nothing since reads
    /// `r` (the call's setup moves only other registers), and emit nothing
    /// for the `Star`. The call must then store the callee to `r` in its
    /// exits (`Insn::exit_const`).
    fn drop_callee_load(&mut self, frame: usize, r: u8) -> bool {
        let insns = &self.out.insns;
        let Some(k) = insns.iter().rposition(|j| j.frame as usize == frame && j.op == Op::Star && j.reg == r) else {
            return false;
        };
        let moves_only = insns[k + 1..].iter().all(|j| {
            j.frame as usize == frame && !j.bail && matches!(j.op, Op::Ldar | Op::Star | Op::LdaUndefined) && j.reg != r
        });
        if !moves_only || k == 0 {
            return false;
        }
        self.out.insns[k - 1].check_only = true;
        self.out.insns[k].check_only = true;
        true
    }

    /// Point the jumps `rets` (inlined `Return`s) past the inlined code,
    /// which ends here; a last one falling through to it needs no jump.
    fn return_past(&mut self, rets: Vec<usize>) {
        let mut cont = self.out.insns.len();
        if let Some(&last) = rets.last()
            && last + 1 == cont
        {
            self.out.insns.pop();
            self.out.props.pop();
            cont -= 1;
        }
        for r in rets {
            if r < cont {
                self.out.insns[r].target = cont;
            }
        }
    }

    /// `acc = src` (a register, or `undefined`), then `dst = acc`, for call
    /// setup at `pc` in frame `frame`.
    fn mov(&mut self, frame: usize, pc: usize, src: Option<u8>, dst: u8) {
        match src {
            Some(r) => self.push(synth(Op::Ldar, r, frame, pc), Prop::None),
            None => self.push(synth(Op::LdaUndefined, 0, frame, pc), Prop::None),
        };
        self.push(synth(Op::Star, dst, frame, pc), Prop::None);
    }

    /// For call `i` of frame `frame` inlined: move `this` and the first
    /// `nparams` arguments (`undefined` for missing ones) into the
    /// callee's registers, which start past the caller's and a header.
    /// Not a parameter that none of `callees` writes or passes in a call
    /// window ([`Lowering::read_only`]): the callee reads the argument's
    /// register instead, which nothing writes while the callee runs (it
    /// is the caller's), and an exit copies it over for the interpreter
    /// (see [`materialize`]). Returns those, as (parameter, argument).
    fn arg_moves(
        &mut self,
        frame: usize,
        i: &Insn,
        nparams: usize,
        callees: &[*const crate::vm::Code],
    ) -> Vec<(u8, u8)> {
        let f = self.out.frames[frame];
        let base = frame_end(&f);
        let (w, argc) = (i.reg2, i.imm as usize);
        let (this, args) = match i.op {
            Op::Call => (Some(w), w as usize + 1),
            _ => (None, w as usize),
        };
        let mut aliases = Vec::new();
        let mut arg = |cx: &mut Self, p: usize, src: Option<u8>| match src {
            Some(a) if callees.iter().all(|&c| cx.read_only(c, p)) => {
                let a = cx.fwd.iter().find(|f| f.0 == a).map_or(a, |f| f.1);
                aliases.push(((base + p) as u8, a));
            }
            _ => cx.mov(frame, i.pc, src, (base + p) as u8),
        };
        // `new` allocated `this` already; a call without a receiver passes
        // the global object, or `undefined` to strict callees (all that
        // read it are, or none: see `inline_targets`).
        if i.op == Op::CallUndefined && callees.iter().any(|&c| self.entry_live(c)[0]) {
            let strict = callees.iter().any(|&c| c.live().strict && self.entry_live(c)[0]);
            self.global_this(frame, i.pc, strict);
            self.push(synth(Op::Star, base as u8, frame, i.pc), Prop::None);
        } else if i.op != Op::Construct {
            arg(self, 0, this);
        }
        // (Taken: the calls inlined into this callee move all theirs. A
        // setter calling `this.setAttribute("name", value)` passed it
        // `value` but not `"name"`, which it then read from a register
        // nothing wrote: excalidraw's linkedom inputs.)
        for p in std::mem::take(&mut self.preset_args)..nparams {
            arg(self, 1 + p, (p < argc).then_some((args + p) as u8));
        }
        aliases
    }

    /// Whether register `r` of the function `code` is `this` or a
    /// parameter that it never writes nor passes in a call window (which
    /// must stay contiguous).
    fn read_only(&mut self, code: *const crate::vm::Code, r: usize) -> bool {
        if r > code.live().nparams as usize {
            return false;
        }
        let d = self.decoded(code);
        d.0.iter().all(|j| match j.op {
            Op::Star => j.reg as usize != r,
            Op::Mov => j.reg2 as usize != r,
            Op::Call | Op::CallUndefined | Op::Construct => {
                let n = j.imm as usize + usize::from(j.op == Op::Call);
                !(j.reg2 as usize..j.reg2 as usize + n).contains(&r)
            }
            _ => true,
        })
    }

    /// Inline call `i` of frame `frame` to `fo`, in a new frame: the guard
    /// (jumping on a mismatch if `next_case`; its index is returned), the
    /// moves into the callee's registers (`this` and the arguments only if
    /// not `hoisted` before, which gives the receiver's shape the callee
    /// implies, or 0), its instructions. Returns the
    /// jumps its `Return`s became, still to point past it.
    #[allow(clippy::too_many_arguments)]
    fn inline_case(
        &mut self,
        frame: usize,
        i: &Insn,
        fo: *mut Object,
        depth: usize,
        next_case: bool,
        hoisted: Option<(u64, &[(u8, u8)])>,
        alloc: u64,
    ) -> (usize, Vec<usize>) {
        let f = self.out.frames[frame];
        let callee = unsafe { Obj::from_ptr(fo) }.code();
        let c = callee.live();
        let base = frame_end(&f);
        let id = self.out.frames.len();
        if !self.small_leaf(fo) {
            self.inlined += self.decoded(callee).0.len();
        }
        // (Below 256: `inlinable` checked the frame fits.)
        let extra = self.frame_extra(callee, i.imm as usize) as u8;
        // (Not an accessor's, whose guard isn't kept: the receiver's shape
        // proves its function, which its frame takes upvalues of. A getter
        // shared by many objects' accessors, inlined for any closure of
        // its code, read them through a header nothing wrote: the URL
        // constructor's, called before, in sass's importer.)
        // (Nor a case of a polymorphic call whose callee implies its
        // receiver's shape: another closure of its code may be found under
        // another, and the cases may dispatch on the shape, see
        // `inline_poly`.)
        let accessor = hoisted.is_none() && std::mem::take(&mut self.accessor_call);
        let by_code = case_by_code(hoisted.map(|(shape, _)| shape), alloc, accessor, fo, i);
        // (Checked for by its code, the closure isn't referred to: kept,
        // each function inlining one of a TypeScript checker's held that
        // checker's program while it ran.)
        if !by_code {
            unsafe { (*self.state.vm).heap.keep(fo as usize) };
        }
        let array_args = self.array_arguments(callee);
        self.out.frames.push(InlineFrame {
            construct: i.op == Op::Construct,
            code: callee,
            func: if by_code { std::ptr::null_mut() } else { fo },
            base,
            parent: frame,
            call_pc: i.pc,
            ret_pc: i.pc + i.op.size(),
            args: (i.reg2 + u8::from(i.op == Op::Call), i.imm as u8),
            extra,
            frame_args: frame_args_upto(callee),
            array_args,
        });
        self.out.fbs.push(self.feedback(callee));
        self.out.nregs = self.out.nregs.max(base + c.nregs as usize + extra as usize);
        let pc = i.pc;
        let mut guard = synth(Op::Nop, i.reg, frame, pc);
        // (The low bits are the guard's flags.)
        debug_assert!(fo as u64 & 3 == 0 && callee as u64 & 3 == 0);
        guard.guard = fo as u64;
        guard.next_case = next_case;
        if by_code {
            // (Never dropped: it writes the frame's function.)
            guard.guard = callee as u64 | CODE_GUARD;
            guard.imm = (8 * base) as i32 - interp::FUNC_OFF as i32;
        } else if !next_case && self.proven_callee(frame, i.reg, fo) {
            // A callee loaded from a prototype holding it needs no check.
            guard.guard = 0;
        }
        let guard = self.push(guard, Prop::None);
        // (Not in a case of a polymorphic call whose receiver has a shape
        // of objects: see `inline_poly`.)
        if !hoisted.is_some_and(|(shape, _)| shape != 0 && !primitive_cell(shape)) {
            self.guard_this(frame, i, fo);
        }
        // `new`: `this`, allocated (see `Lowering::inline_construct`).
        if alloc != 0 {
            let mut a = synth(Op::Nop, i.reg, frame, pc);
            (a.guard, a.alloc) = (fo as u64, alloc);
            self.push(a, Prop::None);
            self.push(synth(Op::Star, base as u8, frame, pc), Prop::None);
        }
        let aliases = match hoisted {
            None => self.arg_moves(frame, i, c.nparams as usize, &[callee]),
            Some((_, aliases)) => aliases.to_vec(),
        };
        // The receiver's shape, if this callee implies it: in the window
        // and in the callee's `this` (unless that is the window's).
        if let Some((shape, _)) = hoisted
            && shape != 0
            && shape & FAMILY == 0
        {
            let mut regs = vec![i.reg2];
            if !aliases.iter().any(|a| a.0 == base as u8) {
                regs.push(base as u8);
            }
            for r in regs {
                let mut a = synth(Op::Nop, r, frame, pc);
                a.assume = shape;
                self.push(a, Prop::None);
            }
        }
        (self.out.aliases).extend(aliases.iter().map(|&(p, a)| (id as u8, p, a)));
        // Locals start `undefined` only if the callee may read them before
        // writing them (`entry_live`), which also covers the interpreter
        // after an exit in it: it runs the same bytecode from there.
        let live = self.entry_live(callee);
        for r in 1 + c.nparams as usize..c.nregs as usize {
            if live[r] {
                self.mov(frame, pc, None, (base + r) as u8);
            }
        }
        self.push(synth(Op::LdaUndefined, 0, frame, pc), Prop::None);
        // (A trampoline is no level: its method inlines at its depth, so a
        // `new` in an inlined `initialize` inlines too. Raytrace's
        // `IntersectionInfo`'s `new Color(0, 0, 0)` went through the
        // runtime, and ran interpreted: the constructor never compiles.)
        let level = usize::from(!self.trampoline(fo));
        (guard, self.emit_frame(id, depth + level))
    }
}

/// The registers of `code`'s frames that its closures capture (an upvalue
/// of a nested function that is a register of `code`'s: see
/// `Code::upvalues`), by register.
fn captured_regs(code: *const crate::vm::Code) -> Vec<bool> {
    let code = code.live();
    let mut out = vec![false; code.nregs as usize];
    for &c in &code.closures {
        for &(local, r) in c.live().upvalues.iter() {
            if local && (r as usize) < out.len() {
                out[r as usize] = true;
            }
        }
    }
    out
}

/// `found` (a version, the accumulator for it, the register count), if
/// the version's frame, its inlined frames' registers included, fits the
/// VM stack from `regs`: its entry zeroes the registers dead there and
/// its inlined calls write theirs, unchecked. Checked at every entry,
/// with the version's own count: entered near the end of the stack
/// (unbounded recursion), the zeroing wrote past it, into the next
/// allocation (another VM's stack, in the tests run in parallel).
fn fits_stack(
    found: (Rc<JitCode>, Value, usize),
    regs: *mut Value,
    stack_end: *mut Value,
) -> Option<(Rc<JitCode>, Value, usize)> {
    let words = found.0.homes.len().max(found.2) + interp::HEADER;
    (regs.wrapping_add(words) <= stack_end).then_some(found)
}

impl JitFunction {
    /// Its function freed: drop the versions its call sites are bound to,
    /// which versions calling each other would keep, with what they refer
    /// to, after both functions are freed.
    pub(crate) fn unbind_targets(&mut self) {
        if let Some(v) = &self.vm {
            v.snap.drop_targets();
        }
        for (_, c) in self.versions.values().flatten() {
            c.drop_targets();
        }
    }

    /// Drop its versions and its lowering, handed to `versions` and `snaps`
    /// (see [`retire_functions`]): it is lowered again and compiles anew
    /// after a cooling, the caches cleared with it filling meanwhile. What
    /// it learned from its exits stays. Neither the compilations of the
    /// versions dropped nor those since its last retirement count against
    /// it, nor its bails so far: a call compiled before its cleared cache
    /// had a callee again bails once, and costs a compilation. pdfjs's
    /// `decodeBaseline`, its closures made anew for each image and retired
    /// at each collection, spent its 32 compilations so, then ran in the
    /// interpreter: +5% for the whole run.
    fn retire(&mut self, versions: &mut Vec<Rc<JitCode>>, snaps: &mut Vec<Rc<Snapshot>>) {
        let Some(vm) = self.vm.as_mut() else { return };
        let before = versions.len();
        self.stats.retirements += 1;
        versions.extend(self.versions.drain().flat_map(|(_, vs)| vs).map(|(_, c)| c));
        // (Repeats were never charged: see `note_repeat`.)
        let charged = versions[before..].iter().filter(|c| !c.repeat.get()).count();
        let left = self.stats.compiles.saturating_sub(charged as u32);
        let base = *self.retired_base.get_or_insert(left);
        self.stats.compiles = left.min(base);
        self.fits.get_mut().clear();
        self.live_at.clear();
        self.last = None;
        snaps.push(std::mem::replace(&mut vm.snap, Rc::new(Snapshot::empty())));
        // The lowering goes whole, not only what the snapshot owns: with
        // no version and `dirty`, nothing reads it before `refresh`
        // replaces it (a parked version's exit stops at its snapshot not
        // being the current one), and a function never entered again
        // (an initialization's) kept it for good.
        self.insns = Rc::new([]);
        self.widened = HashSet::default();
        (vm.props, vm.polys, vm.fbs) = (Props::default(), Vec::new(), Vec::new());
        vm.dirty = true;
        vm.cool = COOL_ENTRIES;
        (vm.settle_mark, vm.settles) = (vm.root.live().ic_misses.get(), 0);
        vm.bail_exits.retain(|pc, _| vm.no_entry.contains(pc));
        self.note_spent();
    }

    /// Prepare `code`, to start in the interpreter and tier up with the
    /// default [`Tiering`]. Panics on malformed bytecode.
    pub fn new(code: &[u8]) -> JitFunction {
        let insns = decode(code, false);
        assert!(!insns.is_empty(), "empty bytecode");
        let nregs = insns.iter().filter(|i| i.reads_reg()).map(|i| i.reg as usize + 1).max().unwrap_or(0);
        JitFunction::new_from(code, insns, nregs)
    }

    fn new_from(code: &[u8], insns: Vec<Insn>, nregs: usize) -> JitFunction {
        JitFunction {
            code: code.to_vec(),
            insns: insns.into(),
            nregs,
            opts: Options { specialize: true, register_homes: true, fusion: true, unboxed_ints: true },
            widened: HashSet::default(),
            versions: HashMap::default(),
            wide: HashMap::default(),
            live_at: HashMap::default(),
            last: None,
            fits: Default::default(),
            retired_base: None,
            used: std::cell::Cell::new(true),
            idle: 0,
            patience: 0,
            tiering: Some(Tiering::default()),
            back_edges_left: Tiering::default().back_edges,
            calls: 0,
            stats: JitStats::default(),
            too_large: false,
            vm: None,
        }
    }

    /// Prepare `code`, a function of a VM program, for on-stack replacement
    /// from its frames ([`JitFunction::vm_enter`]). Its calls are compiled,
    /// inlined or through the runtime; instructions the JIT doesn't compile
    /// (allocation, `return`) become exits to the interpreter (see
    /// [`lower`]).
    pub(crate) fn for_vm(code: *const crate::vm::Code, vm: *mut crate::vm::Vm) -> JitFunction {
        // (Its own epoch moves with the VM's from now on: see
        // `Vm::bump_code_epoch`.)
        // (Its code is made for the VM where it is: `Running::new` saw to
        // that, see `Vm::rehome`.)
        unsafe {
            (*vm).jitted.push(code);
            debug_assert_eq!((*vm).home, vm.cast_const(), "compiling for a VM that isn't running");
        }
        let root_insns = unsafe { (*vm).jit_caches.decoded(code) }.0.clone();
        let nregs = code.live().nregs as usize;
        let root_len = root_insns.len();
        let mut f = JitFunction::new_from(unsafe { &(*code).bytecode }, root_insns, nregs);
        f.tiering = None;
        f.vm = Some(Box::new(VmState {
            root: code,
            vm,
            root_len,
            props: Props::default(),
            polys: Vec::new(),
            fbs: Vec::new(),
            snap: Rc::new(Snapshot::empty()),
            inline_base: nregs,
            direct_base: usize::MAX,
            dirty: true,
            epoch: 0,
            field_epoch: 0,
            widened: HashSet::default(),
            property_exits: HashMap::default(),
            callee_exits: HashMap::default(),
            this_exits: HashMap::default(),
            bail_exits: HashMap::default(),
            inline_bails: HashMap::default(),
            no_inline: HashSet::default(),
            entries: 0,
            spent: false,
            via_calls: HashSet::default(),
            late: (0, 0),
            bails: 0,
            call_exits: 0,
            regrants: 0,
            extra: 0,
            refused: 0,
            calls_waited: 0,
            compiled: HashSet::default(),
            repeats: 0,
            epoch_moved: false,
            no_entry: HashSet::default(),
            bad_results: 0,
            cool: 0,
            settle_mark: 0,
            settles: 0,
            coolings: 0,
            tier: if unsafe { (*vm).warm_tier } { Tier::Warm } else { Tier::Hot },
            heat: Box::new(HOT_HEAT),
            classified: false,
            int_upvalues: Vec::new(),
            root_func: std::ptr::null_mut(),
        }));
        f
    }

    /// Prepare to enter compiled code for a VM frame whose registers start
    /// at `regs`, at bytecode offset `pc` (a loop header, or 0 at a call)
    /// with `acc`, compiling a version if needed: the code to run, the
    /// accumulator to give it (converted if the version expects a double),
    /// and the register count it uses. `None` if this entry isn't compiled.
    /// `epoch` and `field_epoch` are the VM's prototype and field epochs:
    /// versions compiled under others are dropped. `stack_end` bounds the
    /// registers of inlined frames.
    ///
    /// The function is lowered again ([`lower`]) after exits and epoch
    /// changes; if that gives something else, the versions are dropped.
    ///
    /// # Safety
    /// `regs` must be the frame's registers, holding values of the program
    /// whose inline caches and objects the `Feedback` points to.
    unsafe fn vm_prepare(
        &mut self,
        pc: usize,
        mut acc: Value,
        regs: *mut Value,
        stack_end: *mut Value,
        epoch: u32,
        field_epoch: u32,
    ) -> Option<(Rc<JitCode>, Value, usize)> {
        // Field types read while lowering and compiling are this function's.
        let _compiling = Compiling::of(self.vm.as_ref().expect("a VM function").root);
        self.used.set(true);
        {
            let vm = self.vm.as_mut().expect("a VM function");
            vm.late.0 += u32::from(vm.spent && pc == 0);
            vm.entries = vm.entries.wrapping_add(1);
            // The common case, entering at every call: nothing to redo, and
            // a version that fits the live values, found without allocating.
            if !vm.dirty
                && vm.epoch == epoch
                && vm.field_epoch == field_epoch
                && let Some(found) = unsafe { self.fitting_version(pc, acc, regs) }
            {
                return fits_stack(found, regs, stack_end);
            }
            // (A function too large has no versions: not on the path above.)
            let vm = self.vm.as_mut().unwrap();
            if self.too_large || vm.no_entry.contains(&pc) {
                return None;
            }
            // Out of compilations: the versions there are still run, unless
            // the epochs they assumed changed (an exit only made the function
            // `dirty`, for a lowering that won't come). Dropping them left
            // zlib's `a1` interpreted after its fourth exit.
            let spent = self.spent(pc);
            let vm = self.vm.as_mut().unwrap();
            if spent {
                let same = vm.epoch == epoch && vm.field_epoch == field_epoch;
                let found = if same { unsafe { self.fitting_version(pc, acc, regs) } } else { None };
                // A loop still hot: once in a while, one compilation more
                // (see `regrant`), compiled below.
                if found.is_some() || pc == 0 || !self.refused(LOOP_REGRANT_WEIGHT, false) {
                    // (Not while the start's reserved compilation waits for
                    // its calls: see `spent`.)
                    if same && found.is_none() && pc == 0 && self.spent_for_good() {
                        self.late_miss(false);
                    }
                    return found.and_then(|found| fits_stack(found, regs, stack_end));
                }
            }
            let vm = self.vm.as_mut().unwrap();
            // First compile: hot right away if inlining is what hot code
            // would bring (see `inlining_pays`).
            if vm.tier == Tier::Warm && !vm.classified {
                vm.classified = true;
                if unsafe { inlining_pays(vm.root) } {
                    vm.tier = Tier::Hot;
                    vm.dirty = true;
                }
            }
            // The upvalues' types, from the function this frame runs.
            if vm.int_upvalues.is_empty() {
                let n = unsafe { (&(*vm.root).upvalues).len() };
                let f = unsafe { *(regs.byte_sub(interp::FUNC_OFF) as *const *mut Object) };
                if n > 0 && !f.is_null() {
                    vm.root_func = f;
                    // (As at a direct call's lowering: see `forget_dead_root_funcs`.)
                    unsafe { (*vm.vm).heap.note(crate::object::object_value(f)) };
                    vm.int_upvalues = (0..n)
                        .map(|k| unsafe {
                            let cell = *crate::vm::Vm::upvalues(Obj::from_ptr(f)).add(k);
                            (**(cell as *const *const Value)).is_int32()
                        })
                        .collect();
                    vm.dirty = true;
                }
            }
            if vm.dirty || vm.epoch != epoch || vm.field_epoch != field_epoch {
                self.refresh(epoch, field_epoch);
            }
            // Inlined frames' registers must fit the VM stack.
            if !interp::fits(regs, self.nregs + interp::HEADER, stack_end) {
                return None;
            }
        }
        let entry = self.index_of(pc);
        #[expect(
            clippy::disallowed_methods,
            reason = "the frame's registers, in the VM stack: only this thread reads it"
        )]
        let regs = unsafe { std::slice::from_raw_parts_mut(regs, self.nregs) };
        let actual = self.entry_types(entry, acc, regs);
        let index = self.version(entry, &actual, &mut acc, regs)?;
        fits_stack((self.versions[&entry][index].1.clone(), acc, self.nregs), regs.as_mut_ptr(), stack_end)
    }

    /// Lower the function again ([`lower`]); if that gives something else,
    /// or the epochs changed, drop the versions and take the new lowering.
    fn refresh(&mut self, epoch: u32, field_epoch: u32) {
        self.stats.lowers += 1;
        let vm = self.vm.as_mut().unwrap();
        // (The caches' epoch, which says whether a prototype lookup cached
        // is still what a lookup finds; `epoch`, which the versions are
        // keyed by, moves only with prototypes compiled code relied on.)
        let low = lower(vm, unsafe { (*vm.vm).proto_epoch });
        vm.dirty = false;
        // (Not the first lowering's: the epochs it compares were never
        // the function's.)
        vm.epoch_moved = self.stats.lowers > 1 && (vm.epoch != epoch || vm.field_epoch != field_epoch);
        // With no versions left, nothing new uses the call sites: a new
        // snapshot gives new versions unbound ones, so direct calls bind to
        // the callee's current versions.
        if vm.epoch != epoch
            || vm.field_epoch != field_epoch
            || self.versions.is_empty()
            || !same_insns(&low.insns, &self.insns)
            || !same_props(&low.props, &vm.props)
            || low.polys != vm.polys
            || low.frames != vm.snap.frames
        {
            self.versions.clear();
            self.fits.get_mut().clear();
            self.live_at.clear();
            vm.epoch = epoch;
            vm.field_epoch = field_epoch;
            self.widened = low
                .insns
                .iter()
                .enumerate()
                .filter(|(_, i)| vm.widened.contains(&(low.frames[i.frame as usize].code as usize, i.pc)))
                .map(|(k, _)| k)
                .collect();
            let insns: Rc<[Insn]> = low.insns.into();
            self.insns = insns.clone();
            self.nregs = low.nregs;
            vm.direct_base = low.direct_base;
            vm.props = Props::pack(&low.props);
            vm.polys = low.polys;
            vm.fbs = low.fbs;
            let frame_regs = low.frames.iter().map(|f| (f.base, f.code.live().nregs as usize, f.parent)).collect();
            // (A stable sort: the first instruction of each place first.)
            let mut exit_at: Vec<u32> =
                (0..insns.len() as u32).filter(|&k| insns[k as usize].hoisted.get().is_none()).collect();
            exit_at.sort_by_key(|&k| (insns[k as usize].frame, insns[k as usize].pc));
            exit_at.dedup_by_key(|k| (insns[*k as usize].frame, insns[*k as usize].pc));
            // An inlined native's exits are its own, not those of the
            // argument's load before it (with the callee proven, no guard
            // there): counted as a check, they never gave the native up,
            // and the site went on exiting at each lowering until the
            // function was out of compilations.
            for k in exit_at.iter_mut() {
                let place = |i: &Insn| (i.frame, i.pc);
                let first = &insns[*k as usize];
                if first.guard == 0 && !first.bail && first.native == 0 {
                    let mut at = insns[*k as usize..].iter().take_while(|i| place(i) == place(first));
                    if let Some(n) = at.position(|i| i.inlined_native() && i.hoisted.get().is_none()) {
                        *k += n as u32;
                    }
                }
            }
            vm.snap = Rc::new(Snapshot {
                insns,
                exit_at: exit_at.into(),
                mats: low.mats,
                frames: low.frames,
                frame_regs,
                aliases: low.aliases,
                restores: low.restores,
                split: low.split,
                exit_live: RegSets::pack(&low.exit_live),
                sites: low.sites,
                caches: low.caches,
                kept: low.kept,
            });
            note_snapshot(&vm.snap);
        }
    }

    /// Whether the function is out of compilations for an entry at
    /// bytecode offset `pc`: past `max_compiles`, but for one more at its
    /// start while no version is there, once called
    /// [`Budget::reserve`] (1,000) times so. (Loops' entries had taken the last ones after a lowering
    /// dropped the start's version: TypeScript's `innerScan`, called at
    /// each token, then ran interpreted for good. Without the calls,
    /// zlib's and Mandreel's large functions, entered a few times for
    /// their loops, compiled once more for little: −2% and −4.5%.)
    fn spent(&self, pc: usize) -> bool {
        let Some(vm) = self.vm.as_ref() else {
            return false;
        };
        let max = vm.max_compiles();
        let started = || {
            self.versions.keys().any(|&e| {
                let i = &self.insns[e];
                i.pc == 0 && i.frame == 0
            })
        };
        self.stats.compiles >= max
            && (pc != 0 || self.stats.compiles > max || vm.late.0 < budget().reserve || started())
    }

    /// Whether no compilation is left, not even the start's (see `spent`).
    fn spent_for_good(&self) -> bool {
        let Some(vm) = self.vm.as_ref() else {
            return false;
        };
        let max = vm.max_compiles();
        self.stats.compiles > max
            || self.stats.compiles == max
                && self.versions.keys().any(|&e| {
                    let i = &self.insns[e];
                    i.pc == 0 && i.frame == 0
                })
    }

    /// Whether `vm_prepare` refuses the entry at instruction 0 from now on:
    /// it is refused for good, or the function is out of compilations with
    /// no version there, or with versions compiled under other `epochs`
    /// (from then on, versions are only dropped), or its code is too large.
    fn never_entered(&self, (epoch, field_epoch): (u32, u32)) -> bool {
        let Some(vm) = self.vm.as_ref() else {
            return false;
        };
        if self.too_large {
            return true;
        }
        let max = vm.max_compiles();
        let started = self.versions.keys().any(|&e| {
            let i = &self.insns[e];
            i.pc == 0 && i.frame == 0
        });
        // (The compilation kept for the start, unused: calls go on trying,
        // and count, see `spent`.)
        let reserve = self.stats.compiles == max && !started;
        vm.no_entry.contains(&0)
            || !reserve
                && self.stats.compiles >= max
                && (vm.epoch != epoch || vm.field_epoch != field_epoch || !started)
    }

    /// A version entered at instruction 0 that values of the types
    /// `make_state` gives (from which registers, and whether `acc`, are live
    /// there) fit, compiled if needed, with the register count its frame
    /// uses. Direct calls from other compiled code use it: they pick the
    /// version when compiling, from the arguments' types.
    ///
    /// Out of compilations, a version there already, as a call through
    /// the runtime would enter (`vm_prepare`): unless the epochs it was
    /// compiled under moved, even with the function `dirty` (a lowering
    /// that won't come). Without it, every call of a function out of
    /// compilations went through the runtime and its version search:
    /// jsnes's `emulate`, 77 million calls a run.
    unsafe fn entry_version(
        &mut self,
        epoch: u32,
        field_epoch: u32,
        make_state: impl Fn(&[bool], bool) -> TypeState,
    ) -> Option<(Rc<JitCode>, usize)> {
        if self.too_large {
            return None;
        }
        let spent = self.spent(0);
        let vm = self.vm.as_mut().unwrap();
        if vm.no_entry.contains(&0) {
            return None;
        }
        let fits = |a: Ty, v: Ty| a == v || a == Ty::Bot || v == Ty::Any;
        let fitting = |vs: &[(TypeState, Rc<JitCode>)], state: &TypeState| {
            vs.iter()
                .find(|(st, _)| fits(state.acc, st.acc) && state.regs.iter().all(|(r, a)| fits(a, st.regs[r])))
                .map(|(_, code)| code.clone())
        };
        if spent {
            if vm.epoch != epoch || vm.field_epoch != field_epoch {
                return None;
            }
            let entry = *self.versions.keys().find(|&&e| self.insns[e].pc == 0 && self.insns[e].frame == 0)?;
            let live = self.live_at.get(&entry)?;
            let state = make_state(&live.at_entry, live.acc_at_entry);
            return fitting(&self.versions[&entry], &state).map(|code| (code, self.nregs));
        }
        let _compiling = Compiling::of(vm.root);
        if vm.dirty || vm.epoch != epoch || vm.field_epoch != field_epoch {
            self.refresh(epoch, field_epoch);
        }
        let entry = self.index_of(0);
        let (insns, nregs) = (&self.insns, self.nregs);
        let snap = self.vm.as_ref().map(|v| v.snap.clone());
        let frames: &[FrameRegs] = snap.as_ref().map_or(&[], |s| &s.frame_regs);
        let live =
            self.live_at.entry(entry).or_insert_with(|| Rc::new(EntryLive::new(insns, entry, nregs, frames))).clone();
        let state = make_state(&live.at_entry, live.acc_at_entry);
        if let Some(code) = self.versions.get(&entry).and_then(|vs| fitting(vs, &state)) {
            return Some((code, self.nregs));
        }
        self.stats.compiles += 1;
        self.stats.compilations += 1;
        self.note_spent();
        let vm = self.vm.as_ref().unwrap();
        let exit_live = vm.snap.exit_live.unpack();
        let Some(mut code) = JitCode::compile(
            &self.insns,
            entry,
            &live,
            state.clone(),
            &self.widened,
            self.opts,
            VmCompile {
                props: &vm.props,
                polys: &vm.polys,
                feedback: Some(&vm.fbs[..]),
                inline_base: vm.inline_base,
                direct_base: vm.direct_base,
                sites: &vm.snap.sites,
                frames: &vm.snap.frame_regs,
                root: vm.root,
                mats: Some(&vm.snap.mats),
                exit_live: Some(&exit_live),
                split: &vm.snap.split,
                heat: vm.heat_addr(),
            },
        ) else {
            self.too_large = true;
            return None;
        };
        code.snap = Some(vm.snap.clone());
        code.log(vm.root, 0);
        self.note_repeat(&code, 0, &state);
        let code = code.into_rc();
        self.fits.get_mut().clear();
        self.versions.entry(entry).or_default().push((state, code.clone()));
        Some((code, self.nregs))
    }

    /// An existing version for the entry at bytecode offset `pc` that the
    /// live values in `acc` and `regs` fit exactly (no int32 → double
    /// conversion), without building their `TypeState`.
    unsafe fn fitting_version(&self, pc: usize, acc: Value, regs: *mut Value) -> Option<(Rc<JitCode>, Value, usize)> {
        let cached = self.fits.borrow().iter().find(|(p, _)| *p == pc).map(|(_, vs)| vs.clone());
        // (None there: an empty list, as the entry scan finds nothing again
        // till versions change.)
        let vs = match cached {
            Some(vs) => vs,
            None => {
                let vs = self.fits_at(pc).unwrap_or_else(|| Rc::from([]));
                self.fits.borrow_mut().push((pc, vs.clone()));
                vs
            }
        };
        unsafe { self.fitting_of(&vs, acc, regs) }
    }

    /// The first of versions `vs` whose checks the live values pass.
    ///
    /// # Safety
    /// `regs` must be a live frame of this function.
    #[inline(always)]
    unsafe fn fitting_of(&self, vs: &[Fit], acc: Value, regs: *mut Value) -> Option<(Rc<JitCode>, Value, usize)> {
        // (A plain loop: `find_map`, out of line with its closures'
        // captures laid out on the stack, took some 75 instructions an
        // entry, a third of an interpreted call of a small callback.)
        for f in vs {
            if f.acc.is_some_and(|t| !fits_value(t, acc)) {
                continue;
            }
            let mut ok = true;
            for &(r, t) in &f.regs {
                if !fits_value(t, unsafe { *regs.add(r as usize) }) {
                    ok = false;
                    break;
                }
            }
            if ok {
                return Some((f.code.clone(), acc, self.nregs));
            }
        }
        None
    }

    /// [`vm_prepare`](Self::vm_prepare)'s common case alone, small enough
    /// to inline in `vm_run_` (whose frame stays under the compiled code):
    /// nothing to redo, the entry's checks cached, a version passing them.
    /// `None` leaves the rest to `vm_prepare`.
    ///
    /// # Safety
    /// As `vm_prepare`'s.
    #[inline(always)]
    unsafe fn vm_prepare_fast(
        &mut self,
        pc: usize,
        acc: Value,
        regs: *mut Value,
        stack_end: *mut Value,
        epoch: u32,
        field_epoch: u32,
    ) -> Option<(Rc<JitCode>, Value, usize)> {
        let vm = self.vm.as_ref()?;
        // Out of compilations, the versions are entered `dirty` too (as
        // `vm_prepare` does: no lowering comes, but for an entry given up,
        // `no_entry`), so is the start (counted late, see
        // `JitFunction::spent`): a version there means it isn't waiting
        // for its reserved compilation. Through `vm_prepare`, each call
        // of jsnes's `emulate` ran `spent` and the version search, a
        // fifth of its time.
        if vm.dirty && (!vm.spent || !vm.no_entry.is_empty() && vm.no_entry.contains(&pc))
            || vm.epoch != epoch
            || vm.field_epoch != field_epoch
        {
            return None;
        }
        let found = {
            let fits = self.fits.borrow();
            let vs = &fits.iter().find(|(p, _)| *p == pc)?.1;
            unsafe { self.fitting_of(vs, acc, regs) }?
        };
        let found = fits_stack(found, regs, stack_end)?;
        self.used.set(true);
        if let Some(vm) = self.vm.as_mut() {
            vm.entries = vm.entries.wrapping_add(1);
            vm.late.0 += u32::from(vm.spent && pc == 0);
        }
        if pc != 0 {
            self.stats.osr_entries += 1;
        }
        Some(found)
    }

    /// The checks of the versions at the entry at bytecode offset `pc`
    /// (see [`Fit`]).
    fn fits_at(&self, pc: usize) -> Option<Rc<[Fit]>> {
        // The entry among those with versions (keyed by `index_of`, so
        // the first instruction at `pc`): a few, against every instruction
        // of the function.
        let entry = *self.versions.keys().find(|&&e| {
            let i = &self.insns[e];
            i.pc == pc && i.frame == 0
        })?;
        let l = self.live_at.get(&entry)?;
        let (acc_live, live, read) = (&l.acc_at_entry, &l.live_list, &l.read_at_entry);
        // As `entry_types`: not inlined frames' registers, and a live one
        // compiled code doesn't read is `Any` (a version took them so;
        // checking them sent every call of a function with inlined frames
        // live at entry through `version`, EarleyBoyer's included).
        let inline_base = self.vm.as_ref().map_or(usize::MAX, |vm| vm.inline_base);
        let checked = |r: u8| (r as usize) < inline_base && read[r as usize];
        let versions = self.versions.get(&entry)?;
        // The live registers against the version's types, both in order
        // (a live register without one is `Bot`: no fit).
        let fits = versions.iter().map(|(st, code)| {
            let regs = live.iter().filter(|&&r| checked(r)).filter_map(|&r| {
                let t = st.regs[r as usize];
                (t != Ty::Any).then_some((r, t))
            });
            Fit { code: code.clone(), acc: (*acc_live && st.acc != Ty::Any).then_some(st.acc), regs: regs.collect() }
        });
        Some(fits.collect())
    }

    /// The calls interpreted a function refused for good waits for before
    /// compiling again (`run_new_frame` counts them down), `None` if it
    /// won't: [`Budget::regrant_calls`], twice as many after each regrant,
    /// up to [`Budget::regrants`] of them.
    pub(crate) fn regrant_wait(&self) -> Option<i32> {
        let vm = self.vm.as_ref()?;
        if self.too_large || vm.regrants >= budget().regrants {
            return None;
        }
        let wait = u64::from(budget().regrant_calls) << vm.regrants.min(31);
        Some(wait.min(i32::MAX as u64) as i32)
    }

    /// The calls a start refused for good counts down before its regrant
    /// (`not_compiled`): what is left of [`regrant_wait`](Self::regrant_wait)
    /// after the loop entries and exits counted meanwhile (`refused`),
    /// `None` if no regrant is left. The calls are counted in with
    /// [`calls_refused`](Self::calls_refused) when they run out.
    pub(crate) fn regrant_calls_left(&mut self) -> Option<i32> {
        let wait = self.regrant_wait()?;
        let vm = self.vm.as_mut().unwrap();
        let left = (wait as u32).saturating_sub(vm.refused).max(1);
        vm.calls_waited = left;
        Some(left as i32)
    }

    /// A start refused for good whose calls' countdown ran out: they count
    /// towards a regrant (see `refused`), which they complete unless one
    /// came meanwhile.
    pub(crate) fn calls_refused(&mut self) -> bool {
        let n = self.vm.as_mut().map_or(0, |vm| std::mem::take(&mut vm.calls_waited));
        n > 0 && self.refused(n, true)
    }

    /// Out of compilations, calls refused at the start (`start`), a loop
    /// entry refused (`weight` [`LOOP_REGRANT_WEIGHT`]) or an exit (1):
    /// whether, with those since the last regrant, the function compiles
    /// once more (see `regrant`). One count for all three: a regrant
    /// waits for [`regrant_wait`](Self::regrant_wait) calls or their
    /// equivalent, whatever they were.
    fn refused(&mut self, weight: u32, start: bool) -> bool {
        let Some(wait) = self.regrant_wait() else {
            return false;
        };
        let vm = self.vm.as_mut().unwrap();
        vm.refused = vm.refused.saturating_add(weight);
        if vm.refused < wait as u32 {
            return false;
        }
        self.regrant(start)
    }

    /// One compilation more for a function out of compilations still hot:
    /// its start refused for good, a loop's entry refused, or its code
    /// exiting, many times (see `refused`). The calls or iterations since
    /// have let its feedback settle, and its exits are counted in the
    /// lowering. TypeScript's `preCollectTypes` spent its 32 compilations
    /// in its first 50,000 calls, then ran its 597,000 others
    /// interpreted; pdf.js's `fillRgb` and `quantizeAndInverse`, out of
    /// compilations after field-type changes, held 17% of its time
    /// interpreted. Each regrant waits twice as long as the one before,
    /// so a function whose code keeps exiting compiles a few times more
    /// over a run, not once every few calls.
    /// Only a regrant for calls refused at the start (`start`) lets the
    /// start be entered again after its bails or failed calls
    /// (`no_entry`, `late_miss`).
    fn regrant(&mut self, start: bool) -> bool {
        if self.regrant_wait().is_none() {
            return false;
        }
        let compiles = self.stats.compiles;
        let vm = self.vm.as_mut().unwrap();
        vm.regrants += 1;
        vm.extra = (compiles + 1).saturating_sub(max_compiles(vm.root_len));
        if start {
            vm.no_entry.remove(&0);
            vm.late = (0, 0);
        }
        vm.refused = 0;
        vm.calls_waited = 0;
        vm.dirty = true;
        // Calls try the start again (`run_new_frame`), not counting down
        // to a regrant of their own meanwhile.
        vm.root.live().calls_interpret.set(false);
        self.note_spent();
        true
    }

    /// `code`, just compiled for the entry at bytecode offset `pc` and the
    /// types `state` after the epochs moved (`VmState::epoch_moved`): if it
    /// is what an earlier compilation there gave for those types (the same
    /// stencils), it is a repeat, not
    /// charged against the budget, up to half as many repeats as the
    /// budget has compilations. The epochs move for the whole program
    /// (field types, prototypes or shapes some code relied on), and the
    /// function's code, dropped, is mostly compiled again as it was: 66%
    /// of pdf.js's compilations repeat an earlier one, 36% of
    /// TypeScript's; `fillRgb` spent its 32 so, alternating between two
    /// versions, then ran interpreted. A repeat after an exit is charged:
    /// the code exits again (Octane TypeScript, +1.5% instructions with
    /// those not charged). Measured (instructions): SiYuan −4.4%, pdf.js
    /// −1.4%, Sass −2.3%, PCjs −1.3%; uncapped, TiddlyWiki (whose freezes
    /// drop all compiled code 413,000 times) compiled 8,500 repeats, its
    /// JIT time 2.2 s → 3.7 s (capped: 4,400, 2.9 s).
    fn note_repeat(&mut self, code: &JitCode, pc: usize, state: &TypeState) {
        let Some(vm) = self.vm.as_mut() else {
            return;
        };
        let mut h = FxHasher::default();
        h.add(pc as u64);
        h.add(code.len as u64);
        h.write(code.stencils.as_bytes());
        state.hash(&mut h);
        let seen = !vm.compiled.insert(h.finish());
        if seen && vm.epoch_moved && vm.repeats < max_compiles(vm.root_len) / 2 {
            vm.repeats += 1;
            self.stats.compiles -= 1;
            self.stats.repeats += 1;
            code.repeat.set(true);
            REPEATS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.note_spent();
        }
    }

    /// Whether the function is out of compilations now (`VmState::spent`).
    fn note_spent(&mut self) {
        if let Some(vm) = self.vm.as_mut() {
            vm.spent = self.stats.compiles >= vm.max_compiles();
        }
    }

    /// Out of compilations, a call that failed: it found no version its
    /// arguments fit, or it exited (`exit`). When one
    /// call in four fails, and often, calls are left to the interpreter,
    /// as after bails: each failure costs about what the call does.
    /// TypeScript's `emitParensAndCommentsInPlace` exited 700,000 times at
    /// accesses no lowering will give up on, and `preAssignScopes`, its
    /// versions fitting few of the nodes it is called with, looked for one
    /// 617,000 times. (Not for exits of a large function: zlib's `bb`
    /// exits at half its calls, after its loops' work, +3% interpreted.)
    fn late_miss(&mut self, exit: bool) {
        let vm = self.vm.as_mut().unwrap();
        if exit && vm.root_len >= budget().size {
            return;
        }
        vm.late.1 += 1;
        if vm.late.1 >= MAX_LATE_EXITS && vm.late.1 * 4 >= vm.late.0 {
            vm.no_entry.insert(0);
        }
    }

    /// Account for an exit of `code` (prepared at entry `pc`): at an int32
    /// operation, the instruction is widened (as in [`JitFunction::run`]);
    /// at a property access or an inlined call's guard, the exit counts
    /// towards giving the access or the inlining up; at a bail, towards
    /// giving the entry up; at the check of a call's result, the call loses
    /// its prediction. Any exit makes the next entry lower the function
    /// again, but a call's with a good result only now and then. Returns
    /// the exit's frame and bytecode offset.
    fn vm_finish(&mut self, code: &JitCode, pc: usize, record: usize) -> (usize, usize) {
        self.stats.exits += 1;
        let after_call = record & AFTER_CALL as usize != 0;
        let bad_result = after_call && record & BAD_RESULT as usize != 0;
        let hoisted = !after_call && record & HOISTED as usize != 0;
        let (frame, exit_pc) = (record >> 24, record & (TIER_UP as usize - 1));
        let snap = code.snap.as_ref().expect("a VM function's code");
        // Warm code ran hot: compile hot (the caller enters it there).
        if record & TIER_UP as usize != 0 {
            // (Once: warm code still running, deeper in recursion say,
            // leaves the same way.)
            let vm = self.vm.as_mut().unwrap();
            if vm.tier == Tier::Warm {
                vm.tier = Tier::Hot;
                vm.dirty = true;
                self.versions.clear();
                self.fits.get_mut().clear();
            }
            return (frame, exit_pc);
        }
        // A generator's or an async function's suspension (`yield`,
        // `await`, its start): the way out of its loops' code, for the
        // interpreter to suspend the frame, not a deopt. Nothing to lower
        // again, and no bail toward giving the entry up: after three
        // calls of a generator looping then yielding, its loop was
        // entered compiled no more.
        if !after_call
            && !hoisted
            && snap
                .exit_at(frame, exit_pc)
                .is_some_and(|k| matches!(snap.insns[k].op, Op::Yield | Op::InitialYield | Op::AsyncStart))
        {
            return (frame, exit_pc);
        }
        let vm = self.vm.as_mut().unwrap();
        // The call is the last one before the instruction an after-call
        // exit resumes at whose exits resume there (a polymorphic call's
        // cases jump past the others, and past inlined ones: see
        // `after_call`). It may be in an inlined frame the instruction is
        // not in: the last of that frame, returning its result.
        let call_before = || {
            let at = snap
                .insns
                .iter()
                .position(|i| i.frame as usize == frame && i.pc == exit_pc)
                .expect("an exit's instruction");
            (0..at)
                .rev()
                .find(|&k| snap.insns[k].is_call() && self::after_call(&snap.insns, k) == at)
                .expect("the call an after-call exit follows")
        };
        // A call that found the native stack too deep: the interpreter
        // makes it. Nothing the code assumed changed, so the next entry
        // needn't lower the function again (past the limit, every frame
        // leaves at its first call).
        if after_call && std::mem::take(unsafe { &mut (*vm.vm).redo_call }) {
            let call = &snap.insns[call_before()];
            return (call.frame as usize, call.pc);
        }
        // A call that threw, or after which the code's epoch moved: lowered
        // again only at the 1st, 2nd, 4th… such exit. A moved epoch is the
        // next entry's to notice (`vm_prepare` compares the epochs, the
        // function's own in its field epoch), and an exception teaches the
        // lowering nothing; but the interpreter, finishing the frame,
        // fills caches a lowering again may use (calls bound, cases
        // added). Lowered again at each, to the same mostly (~18 µs), a
        // function a callee threw through at a third of its 20,000 calls
        // was lowered 6,656 times, 2.29 billion instructions for 56
        // million now; at none, Sass ran 0.9% more.
        if after_call && !bad_result {
            vm.call_exits = vm.call_exits.saturating_add(1);
            if vm.call_exits.is_power_of_two() {
                vm.dirty = true;
            }
            return (frame, exit_pc);
        }
        let was_dirty = std::mem::replace(&mut vm.dirty, true);
        let mut out_of_compiles = self.stats.compiles >= vm.max_compiles();
        // Out of compilations, the versions stay and exit: often enough,
        // one compilation more (see `regrant`). jsnes's `emulate` exited
        // 60 million times at two named loads its fourth and last
        // compilation had cases for. Only exits a lowering again may
        // change (below: a guard's, a property access's, an operation's
        // that widens), not a bail's or a runtime access's.
        if out_of_compiles && !after_call && Rc::ptr_eq(snap, &vm.snap) {
            let fixable = hoisted
                || snap.exit_at(frame, exit_pc).is_some_and(|k| {
                    let i = &snap.insns[k];
                    !i.bail
                        && (i.guard != 0
                            || i.native != 0
                            || if i.is_property() {
                                !matches!(vm.props.get(k), Some(Prop::Runtime))
                            } else {
                                !i.is_call()
                            })
                });
            if fixable && self.refused(1, false) {
                out_of_compiles = false;
            }
        }
        let vm = self.vm.as_mut().unwrap();
        // The function may have been lowered differently since (a nested
        // entry recompiled it): then only resume. So, while it cools, for
        // code still running from before the exit that started it: what
        // it saw counts once.
        if !Rc::ptr_eq(snap, &vm.snap) || (was_dirty && vm.cool > 0) {
            return (frame, exit_pc);
        }
        // Out of compilations: see `late_miss`.
        if out_of_compiles && pc == 0 {
            self.late_miss(true);
        }
        let vm = self.vm.as_mut().unwrap();
        if bad_result {
            // Compile the call without a prediction from now on; after a
            // second miss, every call (each miss costs a compilation:
            // Raytrace's `rayTrace` missed at 20 calls, one at a time, and
            // ran out of compilations).
            let k = call_before();
            vm.bad_results += 1;
            // (Every case of a polymorphic call: they share its offset.)
            let site = (snap.insns[k].frame, snap.insns[k].pc);
            let calls: Vec<usize> = (0..snap.insns.len())
                .filter(|&j| {
                    let c = &snap.insns[j];
                    c.is_call() && (vm.bad_results >= 2 || (c.frame, c.pc) == site)
                })
                .collect();
            for j in calls {
                let call = snap.insns[j];
                vm.widened.insert((snap.frames[call.frame as usize].code as usize, call.pc));
                self.widened.insert(j);
            }
            self.versions.clear();
            self.fits.get_mut().clear();
            return (frame, exit_pc);
        }
        // A check moved before a loop: its loads aren't compiled as
        // constants anymore (which of the checks there failed isn't told).
        if hoisted {
            let at = |i: &&Insn| i.frame as usize == frame && i.pc == exit_pc;
            for i in snap.insns.iter().filter(at) {
                if let Some((f, opc)) = i.hoisted.get() {
                    let origin = (snap.frames[f as usize].code as usize, opc as usize);
                    *vm.property_exits.entry(origin).or_insert(0) += 1;
                }
            }
            return (frame, exit_pc);
        }
        let k = snap.exit_at(frame, exit_pc).expect("an exit's instruction");
        let insn = snap.insns[k];
        let origin = (snap.frames[frame].code as usize, exit_pc);
        if insn.bail {
            // An instruction compiled code doesn't run (one it can't
            // compile, a property access given up on): lowering again
            // gives the same but for what the interpreter learned
            // meanwhile, so only at the 1st, 2nd, 4th, 8th… such exit.
            // Octane RegExp's `runBlock1` left at a regular expression
            // literal at each call, and was lowered again 474 times;
            // pdfjs's `DecodeStream_ensureBuffer`, 1,762 times, all to the
            // same. A call that hadn't run yet, though, has its cache
            // filled now: lowered again, it is compiled. (The versions are
            // still entered: a loop that leaves now and then, at a
            // recursive call inlined too deep, say, is better compiled.)
            if !insn.is_call() {
                vm.bails += 1;
                if !vm.bails.is_power_of_two() {
                    vm.dirty = was_dirty;
                }
            }
            // In an inlined frame: counted per call site and instruction,
            // not toward the entry. At `MAX_INLINE_BAILS` in a row, each
            // within `INLINE_BAIL_WINDOW` entries of the one before, the
            // site is given up, its callee called, lowered again at once.
            // (jsnes's `onFrame` inlined the headless canvas's
            // `function() { fold(id + 1, arguments) }`, which left at its
            // `arguments` at each call: after three such bails its loop was
            // refused for good, 485k entries.) Per instruction, so that
            // calls that hadn't run yet, each leaving once and compiled
            // after, don't give up the site; in a row, so that a rare path
            // doesn't: the callee called would leave there too, and after
            // a few exits be called through the runtime (a two-line `add`
            // whose rare branch left once every 6M calls ran 10 times
            // slower so). Each site is given up once, and the sites are
            // those of the function and what it inlines: bounded. Out of
            // compilations (no lowering comes), or still bailing from a
            // site given up, the entry counts it. (The cases of a
            // polymorphic call share its site: all of them are given up.)
            if frame != 0 && !out_of_compiles {
                let f = snap.frames[frame];
                let site = (snap.frames[f.parent].code as usize, f.call_pc);
                let entries = vm.entries;
                let (n, last) =
                    vm.inline_bails.entry((site.0, site.1, f.code as usize, exit_pc)).or_insert((0, entries));
                *n = if entries.wrapping_sub(*last) <= INLINE_BAIL_WINDOW { *n + 1 } else { 1 };
                *last = entries;
                if *n < MAX_INLINE_BAILS {
                    return (frame, exit_pc);
                }
                if vm.no_inline.insert(site) {
                    vm.dirty = true;
                    return (frame, exit_pc);
                }
            }
            let n = vm.bail_exits.entry(pc).or_insert(0);
            *n += 1;
            if *n >= MAX_BAIL_EXITS {
                vm.no_entry.insert(pc);
            }
        } else if insn.guard != 0 || insn.native != 0 {
            vm.cool = cooling(&mut vm.coolings, out_of_compiles);
            (vm.settle_mark, vm.settles) = (vm.root.live().ic_misses.get(), 0);
            *vm.callee_exits.entry(origin).or_insert(0) += 1;
            // The receiver's guards' own, told apart from those of the
            // cases of a call inlined there, which leave for another
            // callee: counted together, Sass's dart2js `call$0`s and
            // `accept$1`s, polymorphic, were called through the runtime
            // once not inlined, 36 million calls. (Every guard there is
            // looked at: a polymorphic call's other cases come after the
            // first one's body. Only at a call whose first guard is a
            // case's or the receiver's.)
            let place = |i: &&Insn| (i.frame as usize, i.pc) == (frame, exit_pc);
            let leaves = |i: &&Insn| i.guard != 0 && !i.next_case;
            let this_guard = |i: &Insn| i.on_shape && i.guard == THIS_GUARD;
            if (insn.next_case || this_guard(&insn))
                && snap.insns[k..].iter().filter(place).filter(leaves).all(this_guard)
            {
                *vm.this_exits.entry(origin).or_insert(0) += 1;
            }
            // A push taken to keep its array's shape (`knc`, see
            // `select_types`) that left, maybe to widen the elements:
            // lowered again, it widens them.
            if insn.native == 1 {
                vm.widened.insert(origin);
                self.widened.insert(k);
            }
        } else if insn.is_property() && matches!(vm.props.get(k), Some(Prop::Runtime)) {
            // Given up already (through the runtime, which left where only
            // the interpreter can go on: a function's property stored, a
            // primitive's read): lowering again would give the same. But
            // a load that keeps leaving (at a bytecode getter: see
            // `Lowering::via_call`) is lowered again once, made a call.
            let n = (insn.op == Op::GetNamed).then(|| {
                let n = vm.property_exits.entry(origin).or_insert(0);
                *n = n.saturating_add(1);
                *n
            });
            // (Once: past the count, which other exits there add to too.)
            if !(n.is_some_and(|n| n >= VIA_CALL_EXITS) && vm.via_calls.insert(origin)) {
                vm.dirty = was_dirty;
            }
        } else if insn.is_property() {
            vm.cool = cooling(&mut vm.coolings, out_of_compiles);
            (vm.settle_mark, vm.settles) = (vm.root.live().ic_misses.get(), 0);
            // A miss of an access whose cases filled its cache, past half
            // the function's compilations: given up at once, not after
            // more exits each costing one (TypeScript's `ast.nodeType`
            // tests, one site each, every kind of node: `preCollectTypes`
            // spent its compilations on 48 such exits). Not before: a fifth
            // shape now and then leaves a site's four (gbemu +1.5%).
            let full = matches!(vm.props.get(k), Some(Prop::Poly { n, .. })
                if *n as usize == crate::vm::IC_WAYS);
            let n = vm.property_exits.entry(origin).or_insert(0);
            *n = if full { (*n).max(MAX_PROPERTY_EXITS) } else { *n + 1 };
        } else if !insn.is_call() {
            vm.widened.insert(origin);
            self.widened.insert(k);
            // Out of compilations, the versions stay (see `vm_prepare`):
            // they exit here again, but run the rest.
            if self.stats.compiles < vm.max_compiles() {
                self.versions.clear();
                self.fits.get_mut().clear();
            }
        }
        (frame, exit_pc)
    }

    /// `CLOISON_EXITS`: what kind of exit `record` (at `frame`'s
    /// `exit_pc` in `code`) was, as a suffix of its line: after a call
    /// (`[call]`, `[result]`: its result wasn't the type predicted), a
    /// hoisted check, an instruction not compiled (`[bail]`), a guard on
    /// an inlined callee, or a property access as the cache described it
    /// (`[prop]`) or given up to the runtime, which refused (`[runtime]`;
    /// told only of the current lowering's code).
    #[cold]
    fn exit_why(&self, code: &JitCode, frame: usize, exit_pc: usize, record: usize) -> String {
        if record & AFTER_CALL as usize != 0 {
            return if record & BAD_RESULT as usize != 0 { " [result]".into() } else { " [call]".into() };
        }
        if record & HOISTED as usize != 0 {
            return " [hoisted]".into();
        }
        let (Some(snap), Some(vm)) = (code.snap.as_ref(), self.vm.as_ref()) else { return String::new() };
        let Some(k) = snap.exit_at(frame, exit_pc) else { return String::new() };
        let insn = snap.insns[k];
        // (The properties' lowering is the current one's only: an exit of
        // code lowered before, which `vm_finish` only resumes, says so.)
        let same = Rc::ptr_eq(snap, &vm.snap);
        let why = if insn.bail {
            "bail"
        } else if insn.guard != 0 || insn.native != 0 {
            "guard"
        } else if insn.is_property() && !same {
            "prop, older lowering"
        } else if insn.is_property() && matches!(vm.props.get(k), Some(Prop::Runtime)) {
            "runtime"
        } else if insn.is_property() {
            "prop"
        } else {
            "check"
        };
        format!(" [{why}]")
    }

    /// Tier up with custom thresholds (see [`Tiering`]).
    pub fn tiered(mut self, tiering: Tiering) -> JitFunction {
        self.tiering = Some(tiering);
        self.back_edges_left = tiering.back_edges;
        self
    }

    /// Compile on entry instead of starting in the interpreter.
    pub fn eager(mut self) -> JitFunction {
        self.tiering = None;
        self
    }

    /// Use only generic stencils, as milestone 1 did.
    pub fn unspecialized(mut self) -> JitFunction {
        self.opts = Options { specialize: false, register_homes: false, fusion: false, unboxed_ints: false };
        self
    }

    /// Don't use fused stencils.
    pub fn without_fusion(mut self) -> JitFunction {
        self.opts.fusion = false;
        self.opts.unboxed_ints = false;
        self
    }

    /// Keep int32 values boxed in slots.
    pub fn without_unboxed_ints(mut self) -> JitFunction {
        self.opts.unboxed_ints = false;
        self
    }

    /// Keep every VM register in memory, as milestone 2 did.
    pub fn without_register_homes(mut self) -> JitFunction {
        self.opts.register_homes = false;
        self
    }

    /// The instruction at bytecode offset `pc` of the function itself
    /// (frame 0).
    fn index_of(&self, pc: usize) -> usize {
        self.insns.iter().position(|i| i.pc == pc && i.frame == 0).expect("an instruction boundary")
    }

    /// The types at entry instruction `entry`, with values that are dead
    /// there (never read before being overwritten) as `Bot`, so they don't
    /// split versions.
    fn entry_types(&mut self, entry: usize, acc: Value, regs: &[Value]) -> TypeState {
        let (insns, nregs) = (&self.insns, self.nregs);
        let snap = self.vm.as_ref().map(|v| v.snap.clone());
        let frames: &[FrameRegs] = snap.as_ref().map_or(&[], |s| &s.frame_regs);
        let l = self.live_at.entry(entry).or_insert_with(|| Rc::new(EntryLive::new(insns, entry, nregs, frames)));
        let (acc_live, live, read) = (&l.acc_at_entry, &l.at_entry, &l.read_at_entry);
        // Only live values are looked at: dead registers may hold anything.
        // So may those live only into a bail (see `reg_read_in`): `Any`,
        // not looked at either.
        // So may inlined frames' registers, live or not: code is entered in
        // the function's own frame, before any inlined frame starts (they
        // seem live there to a bail inside one, which leaves them all to
        // the interpreter).
        let inline_base = self.vm.as_ref().map_or(usize::MAX, |vm| vm.inline_base);
        let ty = |v: Value, live: bool| if live { Ty::of(v) } else { Ty::Bot };
        // At a function's start, `this` and the parameters are objects of
        // their shapes or shapes extending them (`Ext`): what callers'
        // loads from fields give, so its own calls to itself fit (see
        // `fits_entry` in `JitCode::compile`).
        let params = match &self.vm {
            Some(vm) if entry == 0 => (vm.root.live().nparams) as usize + 1,
            _ => 0,
        };
        TypeState {
            acc: ty(acc, *acc_live),
            regs: Regs::from_dense(regs.iter().zip(live.iter()).enumerate().map(|(r, (&v, &l))| {
                let l = l && r < inline_base;
                match ty(v, l && read[r]) {
                    _ if l && !read[r] => Ty::Any,
                    Ty::Obj(s) if r < params => Ty::Ext(s),
                    t => t,
                }
            })),
            same: Copies::new(),
            acc_same: None,
        }
    }

    /// A version for `entry` fitting `actual`, compiling one if needed;
    /// returns its index. May convert int32 values (in `acc` and `regs`) to
    /// doubles, where the version expects doubles. `None` if the code is
    /// too large to compile (see [`code_limit`]): the function is
    /// `too_large`.
    fn version(&mut self, entry: usize, actual: &TypeState, acc: &mut Value, regs: &mut [Value]) -> Option<usize> {
        let fits = |a: Ty, v: Ty| {
            a == v
                || a == Ty::Bot
                || v == Ty::Any
                || (a == Ty::I32 && v == Ty::F64)
                || matches!((a, v), (Ty::Obj(x) | Ty::Ext(x), Ty::Ext(y))
                    if unsafe { extends(x as *const Shape, y as *const Shape) })
        };
        // An entry that went megamorphic before: the types it took then.
        // A start compiling again after it was refused for good: any types
        // (one compilation, for the calls the versions it spent its
        // compilations on didn't fit; see `regrant`).
        let pc = self.insns[entry].pc;
        if pc == 0 && self.vm.as_ref().is_some_and(|vm| vm.regrants > 0) && !self.wide.contains_key(&0) {
            let tys = (0..actual.regs.len()).map(|r| if actual.regs[r] == Ty::Bot { Ty::Bot } else { Ty::Any });
            let any = TypeState { acc: Ty::Any, regs: Regs::from_dense(tys), same: Copies::new(), acc_same: None };
            self.wide.insert(0, any);
        }
        let mut actual = actual.clone();
        if let Some(w) = self.wide.get(&pc) {
            actual.join(w);
            // Only the function's own registers: an inlined frame's,
            // never live at an entry (see `entry_types`), are numbered
            // anew by each lowering, and may be past this one's.
            let base = self.vm.as_ref().map_or(self.nregs, |vm| vm.inline_base.min(self.nregs));
            if actual.regs.iter().any(|(r, _)| r >= base) {
                actual.regs.map(|r, t| if r < base { t } else { Ty::Bot });
            }
        }
        let actual = &actual;
        let fits_all = |v: &TypeState| fits(actual.acc, v.acc) && actual.regs.iter().all(|(r, a)| fits(a, v.regs[r]));
        let found = self.versions.get(&entry).and_then(|vs| vs.iter().position(|(st, _)| fits_all(st)));
        let index = match found {
            Some(i) => i,
            None => {
                self.fits.get_mut().clear();
                let seen = self.versions.remove(&entry).unwrap_or_default();
                let max = self.vm.as_ref().map_or(budget().versions, |vm| max_versions(vm.root_len));
                let (state, keep) = if seen.len() >= max {
                    // Megamorphic: one version for everything seen, and so
                    // this entry's versions from now on, after lowering
                    // again too. (Typed again after each lowering,
                    // TypeScript's walker callbacks, called with every
                    // kind of node, spent their compilations on versions:
                    // `preCollectTypes` 19 for new types, 6
                    // generalizations.)
                    self.stats.generalizations += 1;
                    let mut joined = actual.clone();
                    for (st, _) in &seen {
                        joined.join(st);
                    }
                    self.wide.insert(pc, joined.clone());
                    (joined, Vec::new())
                } else {
                    (actual.clone(), seen)
                };
                self.stats.compiles += 1;
                self.stats.compilations += 1;
                self.note_spent();
                let code = {
                    let none = Props::default();
                    let (props, feedback, inline_base, direct_base, sites, root): (&Props, _, _, _, &[_], _) =
                        match &self.vm {
                            Some(vm) => {
                                (&vm.props, Some(&vm.fbs[..]), vm.inline_base, vm.direct_base, &vm.snap.sites, vm.root)
                            }
                            None => (&none, None, self.nregs, usize::MAX, &[], std::ptr::null()),
                        };
                    let frames: &[FrameRegs] = match &self.vm {
                        Some(vm) => &vm.snap.frame_regs,
                        None => &[],
                    };
                    let mats = self.vm.as_ref().map(|vm| &vm.snap.mats);
                    let exit_live = self.vm.as_ref().map(|vm| vm.snap.exit_live.unpack());
                    let split = self.vm.as_ref().map_or(&[][..], |vm| &vm.snap.split[..]);
                    let heat = self.vm.as_ref().map_or(0, |vm| vm.heat_addr());
                    JitCode::compile(
                        &self.insns,
                        entry,
                        &self.live_at[&entry].clone(),
                        state.clone(),
                        &self.widened,
                        self.opts,
                        VmCompile {
                            props,
                            polys: self.vm.as_ref().map_or(&[], |vm| &vm.polys[..]),
                            feedback,
                            inline_base,
                            direct_base,
                            sites,
                            frames,
                            root,
                            mats,
                            exit_live: exit_live.as_deref(),
                            split,
                            heat,
                        },
                    )
                };
                let Some(mut code) = code else {
                    if !keep.is_empty() {
                        self.versions.insert(entry, keep);
                    }
                    self.too_large = true;
                    return None;
                };
                if let Some(vm) = &self.vm {
                    code.snap = Some(vm.snap.clone());
                    code.log(vm.root, pc);
                    self.note_repeat(&code, pc, &state);
                }
                let vs = self.versions.entry(entry).or_insert(keep);
                vs.push((state, code.into_rc()));
                vs.len() - 1
            }
        };
        self.last = Some((entry, index));
        // Make the values match the version: int32 → double where it expects
        // a double.
        let st = &self.versions[&entry][index].0;
        let widen = |v: &mut Value, t: Ty| {
            if t == Ty::F64 && v.is_int32() {
                *v = Value::from_f64(v.as_i32_unchecked() as f64);
            }
        };
        widen(acc, st.acc);
        for (r, t) in st.regs.iter() {
            widen(&mut regs[r], t);
        }
        Some(index)
    }

    /// Run over `regs` and return the accumulator at `Return`. The
    /// accumulator starts as `undefined`.
    ///
    /// # Safety
    /// As [`crate::interp::run`]: register operands must be `< regs.len()`.
    pub unsafe fn run(&mut self, regs: &mut [Value]) -> Value {
        assert!(regs.len() >= self.nregs, "register file too small");
        let mut frame = Frame::new(regs);
        let v = unsafe { self.run_frame(&mut frame) };
        regs.copy_from_slice(frame.regs());
        v
    }

    unsafe fn run_frame(&mut self, frame: &mut Frame) -> Value {
        let (mut pc, mut acc) = (0, Value::UNDEFINED);
        self.calls += 1;
        let compiles_at_start = self.stats.compiles;
        let mut in_jit = match self.tiering {
            None => true,
            Some(t) => self.calls > t.calls || self.back_edges_left <= 0,
        };
        loop {
            if !in_jit {
                self.stats.interp_runs += 1;
                let (run, left) = unsafe { interp::run_frame(&self.code, pc, acc, frame, self.back_edges_left) };
                self.back_edges_left = left;
                match run {
                    Run::Return(v) => return v,
                    Run::Osr { pc: p, acc: a } => {
                        self.stats.osr_entries += 1;
                        (pc, acc, in_jit) = (p, a, true);
                    }
                }
            }
            // (Out of compilations, or the code too large: interpreted.)
            let mut found = None;
            if !self.too_large && self.stats.compiles - compiles_at_start < MAX_COMPILES {
                let entry = self.index_of(pc);
                let regs = &mut frame.regs()[..self.nregs];
                let actual = self.entry_types(entry, acc, regs);
                found = self.version(entry, &actual, &mut acc, regs).map(|index| (entry, index));
            }
            let Some((entry, index)) = found else {
                return unsafe { interp::run_from(&self.code, pc, acc, frame.regs()) };
            };
            let code = &self.versions[&entry][index].1;
            let outcome = unsafe { code.enter(acc, frame.regs()) };
            // (As `vm_run`: not left for a later entry to resume.)
            resume_panic();
            match outcome {
                Outcome::Return(v) => return v,
                Outcome::Exit { pc: exit_pc, acc: exit_acc } => {
                    self.stats.exits += 1;
                    // Only int32 arithmetic exits: widen it, invalidate all
                    // versions (they would exit there too), recompile.
                    let k = self.index_of(exit_pc);
                    self.widened.insert(k);
                    self.versions.clear();
                    self.fits.get_mut().clear();
                    (pc, acc) = (exit_pc, exit_acc);
                    // Resume at a preceding `ldar r` if `acc` is just `r`.
                    // Re-running it changes nothing (acc is dead before an
                    // `ldar`), and the resume point then starts a fusible
                    // group (`ldar r; add …; star r`) instead of landing
                    // inside one, where nothing could be fused.
                    if k > 0
                        && let prev = &self.insns[k - 1]
                        && prev.op == Op::Ldar
                        && frame.regs()[prev.reg as usize] == exit_acc
                    {
                        pc = prev.pc;
                    }
                }
            }
        }
    }

    /// The most recently used code.
    pub fn last_code(&self) -> Option<&JitCode> {
        let Some((entry, index)) = self.last else {
            // Only compiled for direct calls: the latest entry version.
            if self.versions.is_empty() {
                return None;
            }
            let vs = self.versions.get(&self.index_of(0))?;
            return vs.last().map(|(_, c)| &**c);
        };
        self.versions.get(&entry)?.get(index).map(|(_, c)| &**c)
    }

    /// Direct calls of a VM function's current lowering that are bound to
    /// a callee's code (for tests).
    pub fn bound_direct_calls(&self) -> usize {
        let Some(vm) = &self.vm else { return 0 };
        let bound = |s: &std::cell::UnsafeCell<CallSite>| unsafe { (*s.get()).entry != 0 };
        vm.snap.sites.iter().filter(|s| bound(s)).count()
    }

    /// The instructions of its current lowering and the bytes of the
    /// lowering's own tables (for tests): none once it is retired.
    pub fn lowering(&self) -> (usize, usize) {
        let tables = self.vm.as_ref().map_or(0, |v| {
            v.props.bytes() + v.polys.capacity() * size_of::<Cases>() + v.fbs.capacity() * size_of::<Feedback>()
        });
        (self.insns.len(), tables + self.widened.capacity())
    }

    /// Versions currently compiled, over all entry points.
    pub fn version_count(&self) -> usize {
        self.versions.values().map(Vec::len).sum()
    }
}

/// Run `code` once through a fresh [`JitFunction`] (so with the default
/// tiering: it starts in the interpreter). See [`JitFunction::run`].
///
/// # Safety
/// As [`crate::interp::run`].
pub unsafe fn run(code: &[u8], regs: &mut [Value]) -> Value {
    unsafe { JitFunction::new(code).run(regs) }
}

/// How [`vm_run`] ended.
pub(crate) enum VmRun {
    /// No compiled code for this entry: run the frame in the interpreter.
    NotCompiled,
    /// Run this call in the interpreter: the native stack is low, so its
    /// compiled code would leave at its first call anyway.
    Interpret,
    /// The function returned `acc` from compiled code; the caller finishes
    /// the return (`construct_result`, the return pc).
    Returned(Value),
    /// The code exited: the interpreter resumes there.
    Exit(interp::Resume),
}

/// Run `code`'s compiled code for its VM frame `regs` from bytecode offset
/// `pc` (a loop header, for on-stack replacement, or 0, entering a call)
/// with `acc`, compiling it if needed.
///
/// The `JitFunction` isn't borrowed while the code runs: the code may call,
/// through the runtime, functions entering compiled code, this one
/// included. The version is an `Rc`, so it outlives a recompilation by such
/// a nested entry.
///
/// An exit inside a function the code had inlined resumes in that
/// function's frame, whose registers are already in place: its header is
/// written (and the headers of the frames between), so that its `Return`
/// continues the caller.
///
/// # Safety
/// `regs` must be a live frame of `code` in `vm`.
pub(crate) unsafe fn vm_run(
    vm: &mut crate::vm::Vm,
    code: &crate::vm::Code,
    regs: *mut Value,
    pc: usize,
    acc: Value,
) -> VmRun {
    #[cfg(feature = "gc-check")]
    crate::brand::may_collect(vm);
    let r = unsafe { vm_run_(vm, code, regs, pc, acc) };
    if *EXITS_ON.get_or_init(|| std::env::var_os("CLOISON_EXITS").is_some()) {
        count_entry(code, pc, &r);
    }
    r
}

/// `CLOISON_EXITS`' count of an entry into compiled code and how it ended.
/// Out of line, as all of [`vm_run_`] but the entry itself.
#[cold]
#[inline(never)]
fn count_entry(code: &crate::vm::Code, pc: usize, r: &VmRun) {
    let how = match r {
        VmRun::Returned(_) => "returned",
        VmRun::Exit(_) => "exit",
        VmRun::Interpret => "interpret",
        VmRun::NotCompiled => "not compiled",
    };
    let key = format!("{} enter @{pc}: {how}", code.name);
    *EXITS.lock().unwrap().entry(key).or_default() += 1;
}

/// [`vm_run`]. Its frame stays on the native stack while the compiled
/// code runs, and the code's calls through the runtime enter compiled
/// code again from here, once a call deep: so all but the entry itself
/// is out of line ([`vm_prepare_entry`], [`vm_left`]), the frame small.
/// Inlined, they made it 1.6 KB, and deep calls (ECharts' force layout)
/// reached the compiled calls' native stack limit sooner, interpreted
/// past it.
unsafe fn vm_run_(vm: &mut crate::vm::Vm, code: &crate::vm::Code, regs: *mut Value, pc: usize, acc: Value) -> VmRun {
    // (A generator's or an async function's start isn't entered: its code
    // would leave at once, at `InitialYield` or `AsyncStart`. Only its
    // loops are.)
    if pc == 0 && (matches!(code.kind, 4..=6) || interp::native_stack_low(vm)) || !vm.realms.is_empty() {
        return VmRun::Interpret;
    }
    unsafe { vm_run_from(vm, code, regs, pc, acc, None) }
}

/// [`vm_run`] at a function's start, for a call from the runtime
/// (`interp::run_new_frame`): its common case, a version fitting the
/// frame entered and returning, on its own, without the loop around it;
/// all else as `vm_run`.
///
/// # Safety
/// As [`vm_run`]'s, at `pc` 0.
#[inline(never)]
pub(crate) unsafe fn vm_start(vm: &mut crate::vm::Vm, code: &crate::vm::Code, regs: *mut Value) -> VmRun {
    let acc = Value::UNDEFINED;
    if *EXITS_ON.get_or_init(|| std::env::var_os("CLOISON_EXITS").is_some()) {
        return unsafe { vm_run(vm, code, regs, 0, acc) };
    }
    #[cfg(feature = "gc-check")]
    crate::brand::may_collect(vm);
    if interp::native_stack_low(vm) || !vm.realms.is_empty() {
        return VmRun::Interpret;
    }
    let fast = code.jit.borrow_mut().as_mut().and_then(|f| unsafe {
        f.vm_prepare_fast(
            0,
            acc,
            regs,
            vm.stack_end,
            vm.jit_proto_epoch(),
            vm.field_epoch.wrapping_add(code.field_deps.get()),
        )
    });
    let Some((jit_code, entry_acc, nregs)) = fast else {
        return unsafe { vm_start_slow(vm, code, regs) };
    };
    #[expect(clippy::disallowed_methods, reason = "the frame's registers, in the VM stack: only this thread reads it")]
    let regs_slice = unsafe { std::slice::from_raw_parts_mut(regs, nregs) };
    let outcome = unsafe { jit_code.enter(entry_acc, regs_slice) };
    resume_panic();
    match outcome {
        Outcome::Return(v) => VmRun::Returned(v),
        Outcome::Exit { pc: record, acc } => unsafe { vm_start_left(vm, code, regs, jit_code, record, acc) },
    }
}

/// [`vm_start`] without a version to enter at once: as [`vm_run_`]. Out
/// of line, as [`vm_start_left`]: `vm_run_from`'s locals stay out of
/// `vm_start`'s frame, under every compiled run it enters, nested
/// through the runtime (a deeper native stack runs interpreted sooner).
#[cold]
#[inline(never)]
unsafe fn vm_start_slow(vm: &mut crate::vm::Vm, code: &crate::vm::Code, regs: *mut Value) -> VmRun {
    unsafe { vm_run_from(vm, code, regs, 0, Value::UNDEFINED, None) }
}

/// [`vm_start`] after its entry exited: on as [`vm_run_`] goes on.
#[cold]
#[inline(never)]
unsafe fn vm_start_left(
    vm: &mut crate::vm::Vm,
    code: &crate::vm::Code,
    regs: *mut Value,
    jit_code: Rc<JitCode>,
    record: usize,
    exit_acc: Value,
) -> VmRun {
    // (Taken apart before going on: the `Result` held till after the call
    // would hold the accumulator across it.)
    let (p, a, l) = match unsafe { vm_left(vm, code, regs, 0, jit_code, record, exit_acc) } {
        Ok(left) => left,
        Err(r) => return r,
    };
    unsafe { vm_run_from(vm, code, regs, p, a, Some(l)) }
}

/// [`vm_run_`]'s loop, from `pc` with `acc`; `left` after a tier-up exit
/// (where the interpreter resumes if hot code can't be entered there).
#[inline(always)]
unsafe fn vm_run_from(
    vm: &mut crate::vm::Vm,
    code: &crate::vm::Code,
    regs: *mut Value,
    pc: usize,
    acc: Value,
    left: Option<(Rc<JitCode>, usize)>,
) -> VmRun {
    let (mut pc, mut acc, mut left) = (pc, acc, left);
    loop {
        let fast = code.jit.borrow_mut().as_mut().and_then(|f| unsafe {
            f.vm_prepare_fast(
                pc,
                acc,
                regs,
                vm.stack_end,
                vm.jit_proto_epoch(),
                vm.field_epoch.wrapping_add(code.field_deps.get()),
            )
        });
        let (jit_code, entry_acc, nregs) = match fast {
            Some(p) => p,
            None => match unsafe { vm_prepare_entry(vm, code, regs, pc, acc, &mut left) } {
                Ok(p) => p,
                Err(r) => return r,
            },
        };
        #[expect(
            clippy::disallowed_methods,
            reason = "the frame's registers, in the VM stack: only this thread reads it"
        )]
        let regs_slice = unsafe { std::slice::from_raw_parts_mut(regs, nregs) };
        let outcome = unsafe { jit_code.enter(entry_acc, regs_slice) };
        // A runtime call the code made panicked: on with it, out of the
        // compiled code now (see `unwinding`; with `panic = "abort"`,
        // nothing to test).
        resume_panic();
        let (record, exit_acc) = match outcome {
            Outcome::Return(v) => return VmRun::Returned(v),
            Outcome::Exit { pc: record, acc } => (record, acc),
        };
        match unsafe { vm_left(vm, code, regs, pc, jit_code, record, exit_acc) } {
            Ok((p, a, l)) => {
                (pc, acc) = (p, a);
                left = Some(l);
            }
            Err(r) => return r,
        }
    }
}

/// [`vm_run_`]'s entry at `pc` with `acc`: the compiled code to enter, its
/// accumulator and the frame's register count, compiling it if needed; or
/// how the run ends without entering (cooling after exits, refused).
///
/// # Safety
/// As [`vm_run`]'s.
#[inline(never)]
unsafe fn vm_prepare_entry(
    vm: &mut crate::vm::Vm,
    code: &crate::vm::Code,
    regs: *mut Value,
    pc: usize,
    acc: Value,
    left: &mut Option<(Rc<JitCode>, usize)>,
) -> Result<(Rc<JitCode>, Value, usize), VmRun> {
    let vm_ptr: *mut crate::vm::Vm = vm;
    let prepared = {
        let mut slot = code.jit.borrow_mut();
        let f = slot.get_or_insert_with(|| Box::new(JitFunction::for_vm(code, vm_ptr)));
        // Cooling after an exit: calls run in the interpreter (not
        // `NotCompiled`, which would stop entering for good). Not out
        // of compilations: no lowering comes after it (TypeScript's
        // `innerScan` ran 889K calls interpreted, 1.6K compiled).
        let spent = f.vm.as_ref().is_some_and(|v| f.stats.compiles >= v.max_compiles());
        if left.is_none()
            && pc == 0
            && !spent
            && let Some(v) = f.vm.as_mut()
            && v.dirty
            && v.cool > 0
        {
            v.cool -= 1;
            // The window ends: another, longer one if the caches
            // missed meanwhile.
            let misses = code.ic_misses.get();
            if v.cool == 0 && misses != v.settle_mark && v.settles < MAX_SETTLE && v.root_len >= SETTLE_SIZE {
                v.settles += 1;
                v.cool = COOL_ENTRIES << v.settles;
                v.settle_mark = misses;
            }
            return Err(VmRun::Interpret);
        }
        let compiles = f.stats.compilations;
        let prepared = unsafe {
            f.vm_prepare(
                pc,
                acc,
                regs,
                vm.stack_end,
                vm.jit_proto_epoch(),
                vm.field_epoch.wrapping_add(code.field_deps.get()),
            )
        };
        // Debugging: `CLOISON_JIT_DUMP=<file>` writes the last compilation's
        // hot code (`CLOISON_JIT_LOG`: see `JitCode::log`), of the function
        // named `CLOISON_JIT_DUMP_FN` if set (`name`, or `name:line:col`
        // as `CLOISON_JIT_LOG` prints it); a `%n` in the name is the
        // compilation's number, for a file each.
        if f.stats.compilations != compiles
            && let Some(c) = f.last_code()
            && let Ok(path) = std::env::var("CLOISON_JIT_DUMP")
            && std::env::var("CLOISON_JIT_DUMP_FN")
                .map_or(true, |n| n == code.name || n == format!("{}:{}:{}", code.name, code.line, code.col))
        {
            let path = path.replace("%n", &f.stats.compiles.to_string());
            std::fs::write(path, c.main_code()).expect("writing CLOISON_JIT_DUMP");
        }
        if pc != 0 && prepared.is_some() {
            f.stats.osr_entries += 1;
        }
        prepared
    };
    let Some((jit_code, entry_acc, nregs)) = prepared else {
        return Err(match left.take() {
            Some((code, frame)) => VmRun::Exit(unsafe { materialize(vm, regs, &code, frame, pc, acc) }),
            None => {
                // Refused for good: calls stop trying (`run_new_frame`).
                let mut jit = code.jit.borrow_mut();
                let f = jit.as_mut().unwrap();
                f.stats.refused += 1;
                let field_epoch = vm.field_epoch.wrapping_add(code.field_deps.get());
                let epochs = (vm.jit_proto_epoch(), field_epoch);
                if pc == 0 && f.never_entered(epochs) {
                    code.calls_interpret.set(true);
                }
                VmRun::NotCompiled
            }
        });
    };
    Ok((jit_code, entry_acc, nregs))
}

/// [`vm_run_`] after the compiled code `jit_code`, entered at `pc`, exited
/// with `record` and `exit_acc`: where to go on in hotter code (a tier-up,
/// `Ok`), or the exit the interpreter resumes at.
///
/// # Safety
/// As [`vm_run`]'s.
#[inline(never)]
unsafe fn vm_left(
    vm: &mut crate::vm::Vm,
    code: &crate::vm::Code,
    regs: *mut Value,
    pc: usize,
    jit_code: Rc<JitCode>,
    record: usize,
    exit_acc: Value,
) -> Result<(usize, Value, (Rc<JitCode>, usize)), VmRun> {
    let (frame, exit_pc) = {
        let mut slot = code.jit.borrow_mut();
        slot.as_mut().unwrap().vm_finish(&jit_code, pc, record)
    };
    // Warm code ran out of heat at a loop header: continue there in hot
    // code (its registers are in the frame, as for the interpreter).
    if record & TIER_UP as usize != 0 && frame == 0 {
        return Ok((exit_pc, exit_acc, (jit_code, frame)));
    }
    if *EXITS_ON.get_or_init(|| std::env::var_os("CLOISON_EXITS").is_some()) {
        let c = unsafe { &*jit_code.snap.as_ref().unwrap().frames[frame].code };
        let op = Op::from_u8(c.bytecode[exit_pc]).map_or("?", |o| o.name());
        // (Not borrowed while something else has it: no kind said then.)
        let why =
            code.jit.try_borrow().ok().and_then(|j| j.as_ref().map(|j| j.exit_why(&jit_code, frame, exit_pc, record)));
        let why = why.unwrap_or_default();
        let key = format!("{} @{exit_pc} {op}{why}", c.name);
        *EXITS.lock().unwrap().entry(key).or_default() += 1;
    }
    Err(VmRun::Exit(unsafe { materialize(vm, regs, &jit_code, frame, exit_pc, exit_acc) }))
}

static EXITS_ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
static EXITS: std::sync::Mutex<std::collections::BTreeMap<String, u64>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// Debugging: what `CLOISON_EXITS` counted, most frequent first: exits from
/// compiled code (function, bytecode offset, instruction), entries into
/// it from the interpreter (`enter`, with how they ended) and calls
/// through the runtime (`rt_call`).
pub fn exits_report() -> String {
    let exits = EXITS.lock().unwrap();
    let mut rows: Vec<_> = exits.iter().map(|(k, n)| (*n, k)).collect();
    rows.sort_unstable_by(|a, b| b.cmp(a));
    rows.iter().map(|(n, k)| format!("{n:>10}  {k}\n")).collect()
}

/// Where the interpreter resumes after `code` (compiled for the frame
/// `regs`) exited in its frame `frame` at bytecode offset `pc` with `acc`:
/// an inlined frame gets its header written (and so do the frames between),
/// so that its `Return` continues the caller.
///
/// # Safety
/// `regs` must be the frame `code` ran over.
unsafe fn materialize(
    vm: &crate::vm::Vm,
    regs: *mut Value,
    code: &JitCode,
    frame: usize,
    exit_pc: usize,
    mut acc: Value,
) -> interp::Resume {
    let frames = &code.snap.as_ref().unwrap().frames;
    // Headers for the inlined frames from the exit's outwards.
    let mut g = frame;
    while g != 0 {
        let fr = frames[g];
        let parent = frames[fr.parent];
        unsafe {
            interp::write_frame_header(
                vm,
                regs.add(fr.base),
                fr.code,
                parent.code.live().bytecode.as_ptr().add(fr.ret_pc),
                regs.add(parent.base),
                if fr.construct { interp::CONSTRUCT } else { 0 },
            );
            // (A frame inlined by code has it there: its guard wrote it.)
            if !fr.func.is_null() {
                interp::set_frame_func(regs.add(fr.base), fr.func);
            }
        }
        g = fr.parent;
    }
    // From the outermost frame in, each frame's parameters read from their
    // arguments' registers (final in its caller by then), then registers
    // a call's setup didn't write, for a frame resuming in it (which may
    // copy a parameter).
    let snap = code.snap.as_ref().unwrap();
    // (With, for a parent, the pc of its call if the frame it called may
    // still find its arguments through its header: that reads them in its
    // frame, as the call does, renamed or not; see `interp_live`.)
    let mut chain = vec![(frame, exit_pc, exit_pc)];
    while chain.last().unwrap().0 != 0 {
        let (g, at, _) = *chain.last().unwrap();
        let ret = frames[g].ret_pc;
        let call = if frames[g].frame_args.is_some_and(|upto| at <= upto) { ret - Op::Call.size() } else { ret };
        chain.push((frames[g].parent, ret, call));
    }
    for &(g, pc, call) in chain.iter().rev() {
        for &(_, p, a) in snap.aliases.iter().filter(|a| a.0 as usize == g && g != 0) {
            unsafe { *regs.add(p as usize) = *regs.add(a as usize) };
        }
        for r in snap.restores.iter().filter(|r| r.frame as usize == g) {
            if r.after < pc && pc <= r.upto || r.after < call && call <= r.upto {
                let v = match r.value {
                    Restored::Reg(x) => unsafe { *regs.add(x as usize) },
                    Restored::Const(bits) => Value::from_bits(bits),
                };
                unsafe { *regs.add(r.reg as usize) = v };
            }
        }
    }
    // An inlined frame's `arguments` kept an array (`InlineFrame::array_args`):
    // an arguments object for the interpreter, in the registers it reads
    // there (the others may hold anything) and `acc`. (Nothing collects
    // here; its function is in the frame's header, written above.)
    for &(g, pc, _) in &chain {
        let fr = frames[g];
        let Some(a) = fr.array_args else { continue };
        let lives = unsafe { (*crate::interp::current_vm()).jit_caches.pc_live(fr.code) };
        let Some(live) = lives.get(pc) else { continue };
        let at = unsafe { regs.add(fr.base) };
        let regs_of = || a.regs[..a.n as usize].iter().map(|&r| r as usize);
        let Some(array) = regs_of()
            .filter(|&r| rs_has(&live, r))
            .map(|r| unsafe { *at.add(r) })
            .find(|v| v.is_cell() && Obj::of(*v).class() == crate::object::Class::Array)
        else {
            continue;
        };
        let object = unsafe {
            let o = crate::object::as_object(array);
            crate::builtins::arguments_object_of(
                &mut *crate::interp::current_vm(),
                Object::elems(o),
                interp::frame_callee(at),
            )
        };
        for r in regs_of() {
            unsafe {
                if *at.add(r) == array {
                    *at.add(r) = object;
                }
            }
        }
        if g == frame && acc == array {
            acc = object;
        }
    }
    let fr = frames[frame];
    interp::Resume {
        regs: unsafe { regs.add(fr.base) },
        pc: unsafe { fr.code.live().bytecode.as_ptr().add(exit_pc) },
        acc,
    }
}

/// `call_direct` stencils, once their checks passed: call the compiled
/// entry of the callee of `site` (a `CallSite`), whose frame the compiled
/// frame `regs` has set up (see `Lowering::direct_setup`). `EMPTY` on an
/// error.
///
/// Compiled code doesn't call this function: a region's wrapper for it
/// does the same inline, more cheaply (`arch::enter_wrapper`). This one
/// serves `cloison_rt_construct`, a Rust caller.
///
/// Its region's wrapper saves the slot registers the region uses, as for
/// any runtime call. The callee's code uses every register freely, so this
/// trampoline saves the C ABI's callee-saved ones. It sets up what the code
/// expects (`acc` = `undefined`, the frame, the tag, an exit cell on its
/// stack; the slots start with garbage, as the code's entry loads those it
/// uses from the frame) and calls the entry. If the code exited,
/// [`cloison_direct_exit`] finishes the call. In asm, it costs about a third of
/// a Rust function doing the same through inline asm, which had to align the
/// stack and step over the red zone around the call.
#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
extern "C" fn cloison_rt_enter(regs: Value, site: Value) -> Value {
    core::arch::naked_asm!(
        // Too deep in native calls: through the runtime (a tail call).
        "mov rax, [rsi + {limit}]",
        "cmp rsp, [rax]",
        "jb {call}",
        "push rbp",
        "push rbx",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        // Aligned again: [rsp] the exit cell, then `regs` and `site`.
        "sub rsp, 24",
        "mov [rsp + 8], rdi",
        "mov [rsp + 16], rsi",
        "mov dword ptr [rsp], {no_exit}",
        "mov rax, [rsi + {frame}]",
        "lea r13, [rdi + rax * 8]",
        // The frame's flags: not a `new` frame (its header isn't written
        // otherwise; see `check_tail_callee`). For `new`, either:
        // `cloison_rt_construct` makes the result from its own `this`.
        "mov qword ptr [r13 - {flags}], 0",
        "movabs r14, {tag}",
        "mov r15, rsp",
        "mov r12d, {undefined}",
        "call qword ptr [rsi]",
        "cmp dword ptr [rsp], {no_exit}",
        "jne 3f",
        "2:",
        "add rsp, 24",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbx",
        "pop rbp",
        "ret",
        "3:",
        "mov rcx, rax",
        "mov edx, [rsp]",
        "mov rsi, [rsp + 16]",
        "mov rdi, [rsp + 8]",
        "call {exit}",
        "jmp 2b",
        no_exit = const NO_EXIT as i32,
        flags = const 8 * interp::FLAGS,
        limit = const std::mem::offset_of!(CallSite, native_limit),
        call = sym cloison_rt_call,
        frame = const std::mem::offset_of!(CallSite, frame),
        tag = const Value::NUMBER_TAG,
        undefined = const Value::UNDEFINED.to_bits(),
        exit = sym cloison_direct_exit,
    )
}

/// The arm64 `cloison_rt_enter`. The too-deep branch goes to `cloison_rt_call`
/// through a local `b` placed after the cold tail: a conditional branch
/// reaches 1 MiB, which the linker doesn't extend (ELF `CONDBR19`; Mach-O
/// can't relocate one to another function at all), and the two functions
/// can be further apart (they were, in the library's test binary); a `b`
/// reaches 128 MiB, and the linker adds a veneer past that.
#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
extern "C" fn cloison_rt_enter(regs: Value, site: Value) -> Value {
    core::arch::naked_asm!(
        // Too deep in native calls: through the runtime (a tail call).
        "ldr x9, [x1, #{limit}]",
        "ldr x9, [x9]",
        "mov x10, sp",
        "cmp x10, x9",
        "b.lo 4f",
        "stp x29, x30, [sp, #-192]!",
        "mov x29, sp",
        "stp x19, x20, [sp, #16]",
        "stp x21, x22, [sp, #32]",
        "stp x23, x24, [sp, #48]",
        "stp x25, x26, [sp, #64]",
        "stp x27, x28, [sp, #80]",
        "stp d8, d9, [sp, #96]",
        "stp d10, d11, [sp, #112]",
        "stp d12, d13, [sp, #128]",
        "stp d14, d15, [sp, #144]",
        // `regs` and `site`, then the exit cell.
        "stp x0, x1, [sp, #160]",
        "mov w9, #-1",
        "str w9, [sp, #176]",
        "ldr x9, [x1, #{frame}]",
        "add x21, x0, x9, lsl #3",
        // The frame's flags: not a `new` frame (its header isn't written
        // otherwise; see `check_tail_callee`). For `new`, either:
        // `cloison_rt_construct` makes the result from its own `this`.
        "stur xzr, [x21, #-{flags}]",
        "mov x22, #{tag_hi}",
        "lsl x22, x22, #48",
        "add x23, sp, #176",
        "mov x20, #{undefined}",
        "ldr x9, [x1]",
        "blr x9",
        "ldr w9, [sp, #176]",
        "cmn w9, #1",
        "b.ne 3f",
        "2:",
        "ldp d14, d15, [sp, #144]",
        "ldp d12, d13, [sp, #128]",
        "ldp d10, d11, [sp, #112]",
        "ldp d8, d9, [sp, #96]",
        "ldp x27, x28, [sp, #80]",
        "ldp x25, x26, [sp, #64]",
        "ldp x23, x24, [sp, #48]",
        "ldp x21, x22, [sp, #32]",
        "ldp x19, x20, [sp, #16]",
        "ldp x29, x30, [sp], #192",
        "ret",
        "3:",
        "mov x3, x0",
        "mov w2, w9",
        "ldp x0, x1, [sp, #160]",
        "bl {exit}",
        "b 2b",
        "4:",
        "b {call}",
        limit = const std::mem::offset_of!(CallSite, native_limit),
        call = sym cloison_rt_call,
        flags = const 8 * interp::FLAGS,
        frame = const std::mem::offset_of!(CallSite, frame),
        tag_hi = const Value::NUMBER_TAG >> 48,
        undefined = const Value::UNDEFINED.to_bits(),
        exit = sym cloison_direct_exit,
    )
}

/// What the inline version of [`cloison_rt_enter`] in a region's wrapper for
/// it (`arch::enter_wrapper`) needs: `CallSite` offsets, constants and
/// the functions it calls.
/// The slot registers to keep across call `i`, as (GPRs, xmm registers):
/// those of registers live after it, to compiled code (`live`) or to the
/// interpreter after an exit there (`exit_live`, and the fields of objects
/// an exit there allocates), and those whose slots an exit or a `Return`
/// after it writes back (`share`, the live sets slot sharing goes by: with
/// `this` live into the frame's `Return`s, which write it back for `new`'s
/// result; without them, every slot is written back). All of them: the
/// callee's code preserves no slot register, unlike a C function. (A
/// constructor entered compiled, `this` in a slot and read last before a
/// direct call, kept it there unsaved: the callee's code reused the
/// register, and an exit after the call wrote what it held as `this`,
/// which `new` returned: snap's `RingMorph`.)
fn live_slots(
    exit_live: &[RegSet],
    mats: Option<&HashMap<usize, Vec<Rc<Mat>>>>,
    live: &[RegSet],
    share: Option<&[RegSet]>,
    homes: &[Home],
    i: usize,
    n: usize,
) -> (Vec<u8>, Vec<u8>) {
    let mut set = [0; 4];
    match share {
        Some(l) => {
            for k in [i, i + 1].into_iter().filter(|&k| k < n) {
                rs_or(&mut set, &l[k]);
            }
        }
        None => (0..homes.len().min(256)).for_each(|r| rs_add(&mut set, r)),
    }
    for k in [i, i + 1].into_iter().filter(|&k| k < n) {
        rs_or(&mut set, &exit_live[k]);
        for m in mats.and_then(|m| m.get(&k)).into_iter().flatten() {
            for &f in &m.fields {
                rs_add(&mut set, f as usize);
            }
        }
    }
    if i + 1 < n {
        rs_or(&mut set, &live[i + 1]);
    }
    let (mut g, mut f): (Vec<u8>, Vec<u8>) = (Vec::new(), Vec::new());
    for r in rs_iter(&set).filter(|&r| r < homes.len()) {
        match homes[r] {
            Home::Gpr(k) | Home::Int(k) => g.push(arch::slot_gpr(k)),
            Home::Fpr(k) => f.push(k + 1),
            Home::Mem => {}
        }
    }
    g.sort_unstable();
    g.dedup();
    f.sort_unstable();
    f.dedup();
    (g, f)
}

/// [`arch::direct_call`]'s code: the hot part, a piece of its own, and
/// the cold part, a stub; and the jumps to link once they're placed, each
/// as (where in its part, as [`arch::link_raw`] takes it, offset in the
/// other part).
struct RawCall {
    hot: Vec<u8>,
    cold: Vec<u8>,
    hot_to_cold: Vec<(usize, usize)>,
    cold_to_hot: Vec<(usize, usize)>,
}

/// What [`arch::direct_call`] needs: offsets in a `CallSite`, the frame
/// header's flags slot, `undefined`, and the runtime functions it calls.
struct DirectConsts {
    closure: usize,
    table: usize,
    end_off: usize,
    stack_end: usize,
    limit: usize,
    flags: usize,
    undefined: u64,
    call: u64,
    exit: u64,
}

impl DirectConsts {
    fn new() -> Self {
        const { assert!(NO_EXIT == u32::MAX) };
        DirectConsts {
            closure: std::mem::offset_of!(CallSite, closure),
            table: std::mem::offset_of!(CallSite, table),
            end_off: std::mem::offset_of!(CallSite, end_off),
            stack_end: std::mem::offset_of!(CallSite, stack_end),
            limit: std::mem::offset_of!(CallSite, native_limit),
            flags: 8 * interp::FLAGS,
            undefined: Value::UNDEFINED.to_bits(),
            call: cloison_rt_call as *const () as u64,
            exit: cloison_direct_exit as *const () as u64,
        }
    }
}

struct EnterConsts {
    limit: usize,
    frame: usize,
    flags: usize,
    undefined: u64,
    call: u64,
    exit: u64,
}

impl EnterConsts {
    fn new() -> Self {
        const { assert!(NO_EXIT == u32::MAX) };
        EnterConsts {
            limit: std::mem::offset_of!(CallSite, native_limit),
            frame: std::mem::offset_of!(CallSite, frame),
            flags: 8 * interp::FLAGS,
            undefined: Value::UNDEFINED.to_bits(),
            call: cloison_rt_call as *const () as u64,
            exit: cloison_direct_exit as *const () as u64,
        }
    }
}

/// `construct_direct` stencils, once their checks passed, when they can't
/// allocate `this` themselves (see [`CtorSite`]): `new` of the
/// callee of `site` (a `CallSite`), whose frame the compiled frame `regs`
/// has set up but for `this`. Allocate `this`, and if it has the shape the
/// callee's version was bound for, enter that (`cloison_rt_enter`); otherwise
/// (the constructor's root changed: its prototype, or its objects' size)
/// go through the runtime, from now on. The result is the constructor's,
/// if an object, else `this`. `EMPTY` on an error.
///
/// The frame isn't marked as a `new` one: this function (or the stencil)
/// keeps `this` and makes the result, also after an exit (the interpreter
/// finishes the frame as a plain call) and after a self tail call reused
/// the frame (whose `this` is then the tail call's).
extern "C" fn cloison_rt_construct(a: Value, b: Value) -> Value {
    unwinding(Value::EMPTY, || rt_construct(a, b))
}

fn rt_construct(regs: Value, site: Value) -> Value {
    unsafe {
        let s = site.to_bits() as *mut CallSite;
        let vm = &mut *(*s).vm;
        vm.safepoint(regs.to_bits() as *mut Value);
        let this = vm.construct_this(Obj::from_ptr((*s).closure as *mut Object));
        let o = Obj::of(this);
        if (*s).this_shape != 0 && o.shape() as u64 != (*s).this_shape {
            (*s).entry = 0;
            return cloison_rt_call(regs, site);
        }
        // A collection at the safepoint or the allocation may have unbound
        // the site (`age_functions`, `retire_functions`): no code to enter
        // (#321). As for a shape that differs, the `this` allocated is
        // dropped and the runtime allocates another: rare, a collection
        // there unbinding this very site.
        if (*s).entry == 0 {
            return cloison_rt_call(regs, site);
        }
        *(regs.to_bits() as *mut Value).add((*s).frame) = this;
        let v = RunMark::run(|| cloison_rt_enter(regs, site));
        if v.to_bits() == 0 || crate::props::is_object(v) {
            // An error, or an object: the constructor's, or (through the
            // runtime, the native stack being low) `new`'s already. (Not a
            // string: a primitive, though a cell.)
            v
        } else {
            crate::vm::Vm::construct_done(&*(*s).callee, o);
            this
        }
    }
}

/// `super_direct` stencils: `super(…)` at `site` (a `CallSite` whose
/// callee is the parent constructor, `new.target` and `this` in the two
/// registers after its, see `Insn::superc`), whose frame the compiled
/// frame `regs` has set up but for `this`. If the parent is the closure
/// the site was bound for, `this` (before the call) still the hole, the
/// VM stack has room and (for a base class's) `new.target` is a bytecode
/// function, whose `prototype` no code reads: `this` made for the parent
/// (the hole for a derived class's, else an object of that `prototype`),
/// `new.target` left for its prologue, and its code entered. The result
/// is the parent's if an object (always, for a derived class's), else
/// `this`. Otherwise through `rt_call` (which binds the site again, as
/// for any call, and constructs as `super_call_n` does). `EMPTY` on an
/// error.
///
/// As for `cloison_rt_construct`, the frame isn't marked as a `new` one.
extern "C" fn cloison_rt_super(a: Value, b: Value) -> Value {
    unwinding(Value::EMPTY, || rt_super(a, b))
}

fn rt_super(regs: Value, site: Value) -> Value {
    unsafe {
        let s = site.to_bits() as *mut CallSite;
        let vm = &mut *(*s).vm;
        let r = regs.to_bits() as *mut Value;
        vm.safepoint(r);
        let f = (*s).f;
        if (*r.add(f)).to_bits() != (*s).closure
            || (*s).entry == 0
            || *r.add(f + 2) != Value::HOLE
            || r as u64 + (*s).end_off > (*s).stack_end
        {
            return rt_call(regs, site);
        }
        let (derived, uses_new_target) = ((*s).callee.live().kind == 3, (*s).callee.live().uses_new_target);
        let parent = Obj::from_ptr((*s).closure as *mut Object);
        // `this`: the hole for a derived class's constructor, else an
        // object of `new.target`'s `prototype`, read from its slot when it
        // is a bytecode function's (no code runs). Another `new.target`
        // (a proxy, a bound function), whose `prototype` may run code,
        // through the runtime. (May collect: `new.target` read again
        // after.)
        let nt = *r.add(f + 1);
        if !derived && crate::intrinsics::function_prototype(nt).is_none() {
            return rt_call(regs, site);
        }
        let this = match crate::intrinsics::this_for(vm, parent, nt) {
            Ok(v) => v,
            Err(e) => {
                vm.error = Some(e);
                return Value::EMPTY;
            }
        };
        *r.add((*s).frame) = this;
        if uses_new_target {
            vm.new_target = *r.add(f + 1);
        }
        // (`this`, read after the call: rooted.)
        let held = crate::brand::Scope::new(vm);
        let this = held.root(this);
        let v = RunMark::run(|| cloison_rt_enter(regs, site));
        if v.to_bits() == 0 || derived || crate::props::is_object(v) { v } else { this.peek() }
    }
}

/// `materialize` stencils, in an exit: allocate the object `mat` (a
/// [`Mat`]) describes, its fields from the frame `regs` (spilled), and
/// put it in its registers.
extern "C" fn cloison_rt_materialize(a: Value, b: Value) -> u64 {
    unwinding(0, || rt_materialize(a, b))
}

fn rt_materialize(regs: Value, mat: Value) -> u64 {
    // (An exit after a runtime call that panicked, never resumed: its
    // registers needn't hold the objects, and the heap may be mid-way
    // through a collection the panic left. See `unwinding`.)
    if panic_pending() {
        return 0;
    }
    unsafe {
        let m = &*(mat.to_bits() as *const Mat);
        let regs = regs.to_bits() as *mut Value;
        let vm = &mut *crate::interp::current_vm();
        let o = vm.heap.alloc_object(m.shape.live());
        for (k, &r) in m.fields.iter().enumerate() {
            vm.store_field(Obj::from_ptr(o), k as u32, *regs.add(r as usize));
        }
        for &r in &m.regs {
            *regs.add(r as usize) = crate::object::object_value(o);
        }
        0
    }
}

/// `array_push` stencils, when the value doesn't fit the elements' type or
/// the elements are full: `Array.prototype.push` of `v` onto `a` (an
/// array), its new length. (Not for an array with flags, which the
/// interpreter's push takes through the generic stores: they throw, or
/// call an inherited setter. The stencils leave for it first.)
/// Room in object `o`'s out-of-line slots for slot `i` (an int32), for a
/// transition's store there (`set_tro` stencils): 1.
extern "C" fn cloison_rt_props_room(a: Value, b: Value) -> u64 {
    unwinding(0, || rt_props_room(a, b))
}

fn rt_props_room(o: Value, i: Value) -> u64 {
    let vm = unsafe { &mut *crate::interp::current_vm() };
    vm.reserve_props(unsafe { Obj::from_ptr(crate::object::as_object(o)) }, i.as_i32_unchecked() as u32);
    1
}

/// `s.charCodeAt(k)` for `char_code_at` stencils: the unit, boxed (a cons
/// string flattened), or 0 to leave where there is none or `s` is no
/// string (the interpreter calls it).
extern "C" fn cloison_rt_char_code_at(a: Value, b: Value) -> u64 {
    unwinding(0, || rt_char_code_at(a, b))
}

fn rt_char_code_at(s: Value, k: Value) -> u64 {
    match (crate::vm::string_units(s), k.is_int32()) {
        (Some(u), true) => {
            u.get(k.as_i32_unchecked() as u32 as usize).map_or(0, |&c| Value::from_i32(c as i32).to_bits())
        }
        _ => 0,
    }
}

/// Whether function object `f` is a leaf native (`Code::leaf`) of realm
/// `realm` (the calling code's), which compiled code may call directly
/// (`call_leaf`). (The interpreter's `leaf_call` checks the realm as it
/// calls; compiled code's realm is its code's, so the lowering does.)
fn leaf_native(f: *mut crate::object::Object, realm: u32) -> bool {
    if f.is_null() {
        return false;
    }
    let o = Obj::of(crate::object::object_value(f));
    if o.class() != crate::object::Class::Native {
        return false;
    }
    let code = o.code().live();
    code.leaf && code.native.is_some() && code.realm == realm
}

/// Leaf native `f` (a function object `leaf_native` took) called with `x`
/// for `call_leaf` stencils: its result, boxed, called as the
/// interpreter's `leaf_call` calls one (no frame, safepoint or callee
/// record: it runs no JS, allocates nothing and throws nothing on a
/// non-cell argument; `vm.callee` is `f`). Or with a string, which they
/// convert to a number running no JS either (`isNaN(s)`: Univer's 57
/// million calls). 0, to leave before the call, if `x` is another cell,
/// whose conversion may run code.
extern "C" fn cloison_rt_leaf(x: Value, f: Value) -> u64 {
    unwinding(0, || {
        if x.is_cell() && !crate::vm::is_string(x) {
            return 0;
        }
        let o = Obj::of(f);
        let native = o.code().live().native.unwrap();
        let vm = unsafe { &mut *crate::interp::current_vm() };
        vm.constructing = false;
        vm.callee = o.ptr();
        let args = [x];
        // SAFETY: `x` is no cell, or a string, which nothing collecting
        // while the native runs (it allocates no cell) keeps where it is.
        let args = unsafe { crate::brand::Args::rooted(&args) };
        native(vm, Value::UNDEFINED, args).map_or(0, |v| v.to_bits())
    })
}

/// Whether function object `f` is a native of realm `realm` with a
/// receiver and one argument that compiled code may call directly
/// (`Code::leaf_this`, `call_leaf_this`).
fn leaf_this_native(f: *mut crate::object::Object, realm: u32) -> bool {
    if f.is_null() {
        return false;
    }
    let o = Obj::of(crate::object::object_value(f));
    if o.class() != crate::object::Class::Native {
        return false;
    }
    let code = o.code().live();
    code.leaf_this != 0 && code.native.is_some() && code.realm == realm
}

/// Whether native function object `f` (a `leaf_native`'s) is `native`'s.
fn is_native(f: *mut crate::object::Object, native: crate::vm::NativeFn) -> bool {
    let o = Obj::of(crate::object::object_value(f));
    o.code().live().native.is_some_and(|g| g as usize == native as usize)
}

/// Leaf native `vm.callee` (stored there by `call_leaf2` stencils) called
/// with `x` and `y`, as `cloison_rt_leaf` calls one of one argument: its
/// result, boxed, or 0 to leave before the call where either is a cell
/// other than a string (as `cloison_rt_leaf`). (0 is a way out, never a result: the only value whose bits are 0 is
/// `EMPTY`, which no native returns; so for `cloison_rt_leaf_this`.)
extern "C" fn cloison_rt_leaf2(x: Value, y: Value) -> u64 {
    unwinding(0, || {
        if [x, y].iter().any(|&v| v.is_cell() && !crate::vm::is_string(v)) {
            return 0;
        }
        let vm = unsafe { &mut *crate::interp::current_vm() };
        let native = Obj::of(crate::object::object_value(vm.callee)).code().live().native.unwrap();
        vm.constructing = false;
        let args = [x, y];
        // SAFETY: neither is a cell, or a string, which nothing collecting
        // while the native runs (it allocates no cell) keeps where it is.
        let args = unsafe { crate::brand::Args::rooted(&args) };
        native(vm, Value::UNDEFINED, args).map_or(0, |v| v.to_bits())
    })
}

/// Native `vm.callee` (stored there by `call_leaf_this` stencils, its
/// `Code::leaf_this` not 0) called with receiver `this` and argument
/// `x`: its result, boxed, or 0 to leave before the call where its kind
/// doesn't admit them (converting them may run code) or it fails (the
/// interpreter throws the error).
extern "C" fn cloison_rt_leaf_this(this: Value, x: Value) -> u64 {
    unwinding(0, || {
        let vm = unsafe { &mut *crate::interp::current_vm() };
        let code = Obj::of(crate::object::object_value(vm.callee)).code().live();
        let admitted = match code.leaf_this {
            crate::vm::LEAF_THIS_ANY => true,
            crate::vm::LEAF_THIS_STRING => crate::vm::is_string(this) && !x.is_cell(),
            _ => false,
        };
        if !admitted {
            return 0;
        }
        let native = code.native.unwrap();
        vm.constructing = false;
        let args = [x];
        // SAFETY: nothing collects while the native runs (see
        // `Code::leaf_this`), so `x`, even a cell, stays where it is.
        let args = unsafe { crate::brand::Args::rooted(&args) };
        native(vm, this, args).map_or(0, |v| v.to_bits())
    })
}

/// Whether function object `f` is a native of realm `realm` with a
/// receiver and at most one argument that compiled code may call
/// directly with `argc` arguments, allocating (`Code::alloc_this`,
/// `call_alloc_this`).
fn alloc_this_native(f: *mut crate::object::Object, realm: u32, argc: i32) -> bool {
    if f.is_null() {
        return false;
    }
    let o = Obj::of(crate::object::object_value(f));
    if o.class() != crate::object::Class::Native {
        return false;
    }
    let code = o.code().live();
    let kind = code.alloc_this;
    kind != 0 && (argc == 1 || kind != crate::vm::ALLOC_THIS_ARG) && code.native.is_some() && code.realm == realm
}

/// Native `vm.callee` (stored there by `call_alloc_this` stencils, its
/// `Code::alloc_this` not 0) called with receiver `this` and argument `x`
/// (`undefined` for none) from compiled frame `regs`, after a safepoint
/// (it may allocate: a loop of `set.add(k)` collects as one through
/// `cloison_rt_call` did): its result, boxed, or 0 to leave before the
/// call where its kind doesn't admit them (converting them may run
/// code), it fails (the interpreter throws the error), or it changed
/// something compiled code may rely on (`Vm::code_epoch`: an elements
/// transition of a collection's entries, say), which the call made
/// again by the interpreter, doing nothing more (see `Code::alloc_this`),
/// finds.
extern "C" fn cloison_rt_alloc_this(this: Value, x: Value, regs: *mut Value) -> u64 {
    unwinding(0, || {
        let vm = unsafe { &mut *crate::interp::current_vm() };
        let code = Obj::of(crate::object::object_value(vm.callee)).code().live();
        let admitted = match code.alloc_this {
            crate::vm::ALLOC_THIS_ANY => true,
            crate::vm::ALLOC_THIS_STRING => crate::vm::is_string(this) && (!x.is_cell() || crate::vm::is_string(x)),
            crate::vm::ALLOC_THIS_ARG => !x.is_cell() || crate::vm::is_string(x),
            _ => false,
        };
        if !admitted {
            return 0;
        }
        let native = code.native.unwrap();
        // (`this` and `x` held in this frame, newer than the compiled
        // code's: the collection keeps and pins them, as `rt_array_push`'s.)
        vm.safepoint(regs);
        let epoch = vm.code_epoch;
        vm.constructing = false;
        let args = [x];
        // SAFETY: nothing collects while the native runs (it runs no JS
        // and has no safepoint: allocation never collects), so `x` stays
        // where it is.
        let args = unsafe { crate::brand::Args::rooted(&args) };
        let r = native(vm, this, args).map_or(0, |v| v.to_bits());
        // (`code_epoch` alone: every move of `field_epoch` and of the
        // prototypes, which `rt_set_keyed` also compares, moves it too.)
        if vm.code_epoch != epoch { 0 } else { r }
    })
}

/// `Math.pow(x, y)` for `math_pow` stencils: the double, boxed, or 0 to
/// leave where `x` or `y` isn't a number (converting it may run code).
extern "C" fn cloison_rt_pow(x: Value, y: Value) -> u64 {
    // (Nothing known to panic in it; its tables are indexed, and it has
    // a way to leave.)
    unwinding(0, || match (x.as_number(), y.as_number()) {
        (Some(x), Some(y)) => Value::from_f64(crate::math::pow(x, y)).to_bits(),
        _ => 0,
    })
}

/// `String.fromCharCode(c)` for `from_char_code` stencils, `c` an int32 or
/// (`from_char_code`) any value: the string, or 0 to leave where `c` isn't
/// a number (converting it may run code).
extern "C" fn cloison_rt_from_char_code(a: Value, b: Value, regs: *mut Value) -> u64 {
    unwinding(0, || rt_from_char_code(a, b, regs))
}

fn rt_from_char_code(c: Value, _: Value, regs: *mut Value) -> u64 {
    let vm = unsafe { &mut *crate::interp::current_vm() };
    let Some(d) = c.as_number() else { return 0 };
    vm.safepoint(regs);
    vm.single_char(crate::interp::to_int32(d) as u16).to_bits()
}

extern "C" fn cloison_rt_array_push(a: Value, b: Value, regs: *mut Value) -> Value {
    unwinding(Value::EMPTY, || rt_array_push(a, b, regs))
}

fn rt_array_push(a: Value, v: Value, regs: *mut Value) -> Value {
    let vm = unsafe { &mut *crate::interp::current_vm() };
    vm.safepoint(regs);
    crate::vm::array_push(vm, a, &[v]).expect("a push onto an array")
}

/// `construct_direct` stencils, after a constructor they allocated `this`
/// for returned it: `Vm::construct_done`. If that will have nothing to
/// do for objects of `this`'s shape from now on (their keys fit the
/// capacity, which only grows, and the constructor's result is that
/// shape or already several), the stencil skips the call for that shape.
///
/// `this`, the stencil's result; 0 (`EMPTY`) if it panicked, which the
/// stencil leaves on as on the constructor's error.
extern "C" fn cloison_rt_construct_done(site: Value, this: Value) -> u64 {
    unwinding(0, || unsafe {
        failpoint!(ConstructDone);
        let s = &mut *(site.to_bits() as *mut CallSite);
        let o = Obj::of(this);
        let code = s.callee.live();
        crate::vm::Vm::construct_done(code, o);
        let shape = o.shape();
        let seen = code.ctor_result.get();
        if code.ctor_settled.get()
            && shape.live().keys().len() as u32
                <= crate::vm::Vm::shared_proto(code, o).map_or(code.ctor_capacity.get(), |e| e.cap.get())
            && (seen == shape || seen == crate::vm::MANY_SHAPES)
        {
            crate::object::pin_shape(shape);
            s.ctor.as_mut().unwrap().done_shape = shape as u64;
        }
        this.to_bits()
    })
}

/// [`cloison_rt_enter`]: the callee's code exited with `record` and `acc`.
extern "C" fn cloison_direct_exit(regs: *mut Value, site: *mut CallSite, record: u32, acc: Value) -> Value {
    unwinding(Value::EMPTY, || unsafe { direct_exit(&mut *(*site).vm, regs, &mut *site, record, acc) })
}

/// A direct call's callee code exited with `record` and `acc`. Account for
/// the exit, as an entry through the driver would, write the callee frame's
/// header (it returns to native code), and finish the call in the
/// interpreter. `EMPTY` on an error.
///
/// # Safety
/// `caller` must be the frame making the call at `site`, whose callee's
/// code just exited.
unsafe fn direct_exit(
    vm: &mut crate::vm::Vm,
    caller: *mut Value,
    site: &mut CallSite,
    record: u32,
    acc: Value,
) -> Value {
    unsafe {
        // (A panic left the code: on to the caller's, which leaves too,
        // nothing done here: see `unwinding`.)
        if panic_pending() {
            return Value::EMPTY;
        }
        // (Its frame ends with the exception, never an interpreted one
        // that would unwind: closures of its registers keep their values,
        // else their upvalues stay open on the stack past it.) But for a
        // callee with handlers, which unwinds from where its code left,
        // in the interpreter.
        let thrown = vm.error.is_some();
        if thrown && site.callee.live().handlers.is_empty() {
            interp::close_frame_upvalues(vm, caller.add(site.frame));
            return Value::EMPTY;
        }
        // Through the runtime from now on, or for a site claimed by types,
        // until the next call binds it again: the exit makes the callee
        // lower its code again, and maybe compile another version (a call
        // that hadn't run has run now). An exit to make a call the native
        // stack had no room for says nothing about the callee's code.
        // A warm callee tiering up says nothing either: the next call binds
        // its hot code.
        if !vm.redo_call && !thrown {
            if record & TIER_UP as u32 == 0 {
                site.exits += 1;
            }
            site.entry = 0;
            site.pending = site.claim.is_some() && site.exits < MAX_DIRECT_EXITS;
            if site.exits == MAX_DIRECT_EXITS {
                site.retry = callee_compiles(site.callee);
                site.waits = 0;
            }
        }
        let callee_regs = caller.add(site.frame);
        // The version that ran, which the exit wrote (see
        // `layout::EXIT_CODE_OFF`): the one bound, or one bound before
        // that this call entered, rebound since from inside it (its code
        // retired, kept alive). A call to the code itself: that code is
        // running (it made the call), so it is alive.
        let ran = interp::exit_code(callee_regs);
        let code: &JitCode = match &site.target {
            Some(code) if code.mem.ptr as u64 == ran => code,
            None if !site.self_code.is_null() && (*site.self_code).mem.ptr as u64 == ran => &*site.self_code,
            _ => vm
                .jit_caches
                .retired
                .iter()
                .find(|c| c.mem.ptr as u64 == ran)
                .inspect(|_| vm.jit_caches.retired_exits.set(vm.jit_caches.retired_exits.get() + 1))
                .expect("the code a direct call's exit left"),
        };
        let (frame, exit_pc) = {
            let mut slot = site.callee.live().jit.borrow_mut();
            slot.as_mut().unwrap().vm_finish(code, 0, record as usize)
        };
        // Not a `new` frame, even for `new`: `cloison_rt_construct` makes the
        // result. (Marked to close upvalues if its code made closures of
        // its registers.)
        let captured = interp::captured_flag(callee_regs);
        // (No `CALLER`: compiled code's frame, whose header isn't written;
        // see `interp::active_frame_of`.)
        interp::write_frame_header(vm, callee_regs, site.callee, std::ptr::null(), std::ptr::null_mut(), captured);
        // Its function too, which a frame the interpreter runs has (see
        // `interp::calling_function`): a call bound by code wrote it.
        if !site.by_code {
            interp::set_frame_func(callee_regs, site.closure as *mut crate::object::Object);
        }
        let r = materialize(vm, callee_regs, code, frame, exit_pc, acc);
        if thrown {
            return interp::drive_from(vm, r.pc, r.acc, r.regs, true);
        }
        interp::drive(vm, r.pc, r.acc, r.regs)
    }
}

/// `call` stencils: run the call `site` (a `CallSite`) describes, over the
/// compiled frame `regs`. `EMPTY` on an error.
extern "C" fn cloison_rt_call(a: Value, b: Value) -> Value {
    unwinding(Value::EMPTY, || rt_call(a, b))
}

fn rt_call(regs: Value, site: Value) -> Value {
    unsafe {
        let site = &mut *(site.to_bits() as *mut CallSite);
        // (The `new.target` a direct `new` left for its callee, which the
        // runtime makes this call to instead: the frame it makes says it.)
        (*site.vm).new_target = Value::EMPTY;
        (*site.vm).safepoint(regs.to_bits() as *mut Value);
        // `CLOISON_EXITS`: also the calls through the runtime, by callee and why.
        if *EXITS_ON.get_or_init(|| std::env::var_os("CLOISON_EXITS").is_some()) {
            count_rt_call(site, *(regs.to_bits() as *const Value).add(site.f));
        }
        // The native the site's cache saw (see `CallSite::native`).
        let fv = *(regs.to_bits() as *const Value).add(site.f);
        if site.native
            && fv.is_cell()
            && Obj::of(fv).class() == crate::object::Class::Native
            && Obj::of(fv).code() == site.cached
        {
            let (op, w, argc, frame) = (site.op, site.w, site.argc, site.frame);
            return interp::call_native_from_jit(&mut *site.vm, regs.to_bits() as *mut Value, op, w, argc, frame, fv);
        }
        // A direct call of another bytecode function than the one bound,
        // often: its own site, which the call looks for in the table from
        // now on (see `Dispatch`).
        let site = if site.bound
            && site.claim.is_some()
            && matches!(site.op, Op::Call | Op::CallUndefined)
            && !site.self_call
            && fv.is_cell()
            && Obj::of(fv).class() == crate::object::Class::Function
            && site.closure
                != if site.by_code { Obj::of(fv).code() as u64 } else { fv.to_bits() }
            // (A site bound to a closure writes that one to the callee's
            // frame header, if any: a callee with upvalues reads it.)
            && (site.by_code || !reads_func(Obj::of(fv).code()))
        {
            site.misses += 1;
            if site.misses >= DISPATCH_AFTER { site.dispatched(fv) } else { site }
        } else {
            site
        };
        // A site that stopped calling directly after its callee's exits:
        // bind it again once the callee compiled since. (Warm-up exits, at
        // stores to a constructor's `this` whose shapes differ by subclass,
        // say, made constructors run in the interpreter for good.)
        // Or after `REBIND_WAIT` calls, as a callee out of compilations
        // won't compile again (but for a regrant): its exits are no more
        // than calls through the runtime would take, entering the same
        // code (jsnes's `emulate`, out of compilations, left at one call
        // in 2,300: its 77 million calls went through the runtime after
        // the first four exits).
        if site.claim.is_some() && !site.pending && site.exits >= MAX_DIRECT_EXITS {
            site.waits += 1;
            if callee_compiles(site.callee) != site.retry || site.waits >= REBIND_WAIT {
                site.exits = 0;
                site.pending = true;
            }
        }
        // A direct call whose callee was being compiled: bind it now, for
        // the next calls.
        if site.pending {
            site.bind_pending();
        }
        // `super(…)` through the runtime, as `super_call_n` makes it, its
        // arguments those of the site's window (frames it runs past them
        // and the compiled code's registers, as an intrinsic's: see
        // `rt_intrinsic`).
        if site.superc {
            let (vm, r) = (&mut *site.vm, regs.to_bits() as *mut Value);
            let saved = vm.native_top;
            vm.native_top = r.add(site.frame.max(site.w + site.argc + 1));
            let replays = std::mem::replace(&mut vm.conv_replays, false);
            let (f, w, argc) = (site.f, site.w, site.argc);
            let res = vm.run_native(|vm| {
                let args = std::slice::from_raw_parts(r.add(w), argc);
                crate::intrinsics::super_construct(vm, *r.add(f), *r.add(f + 1), *r.add(f + 2), args)
            });
            let res = if vm.conv_thrown { Err(vm.take_conv_error()) } else { res };
            vm.conv_replays = replays;
            vm.native_top = saved;
            return res.unwrap_or_else(|e| {
                vm.error = Some(e);
                Value::EMPTY
            });
        }
        interp::call_from_jit(
            &mut *site.vm,
            regs.to_bits() as *mut Value,
            site.op,
            site.f,
            site.w,
            site.argc,
            site.frame,
        )
    }
}

/// `CLOISON_EXITS`' count of a call through the runtime at `site` of
/// `fv`, keyed by the function called (marked `*` if not the site's
/// callee, which the counts were keyed by before: a lead, not an
/// attribution), its caller, why the lowering made it through the runtime
/// (`why`, empty if it didn't), and the site's state. Out of line:
/// inlined, its key's formatting widened `cloison_rt_call`'s frame, which
/// compiled code calling compiled code through the runtime stacks once a
/// call, toward the compiled calls' native stack limit.
#[cold]
#[inline(never)]
fn count_rt_call(site: &CallSite, fv: Value) {
    use crate::object::Class;
    let called = if fv.is_cell() && matches!(Obj::of(fv).class(), Class::Function | Class::Native) {
        let c = Obj::of(fv).code();
        let other = !site.callee.is_null() && c != site.callee;
        format!("{}{}", c.live().name, if other { "*" } else { "" })
    } else {
        "?".to_string()
    };
    let key = format!(
        "rt_call {called} <- {} why={} wait_hot={} misses={} dispatch={} entry={} pending={} exits={} claim={} \
         bound={} self={}",
        site.caller.live().name,
        site.why,
        site.wait_hot,
        site.misses.min(DISPATCH_AFTER),
        site.dispatch.as_ref().map_or(0, |d| d.sites.len()),
        site.entry != 0,
        site.pending,
        site.exits,
        site.claim.is_some(),
        site.bound,
        site.self_call
    );
    *EXITS.lock().unwrap().entry(key).or_default() += 1;
}

/// What the JIT keeps (`CLOISON_SIZES`): the functions it lowered, their
/// compiled versions and those retired (counts), and the bytes of its
/// tables by kind: per function its lowering's (instructions, the exits'
/// instruction and liveness, property accesses, ...), per compiled
/// version its own and its machine code, the VM's caches of bytecode
/// facts.
pub fn census(vm: &crate::vm::Vm) -> (Vec<(&'static str, usize)>, Vec<(&'static str, usize)>) {
    use std::mem::size_of;
    fn map<K, V, S>(m: &std::collections::HashMap<K, V, S>) -> usize {
        m.capacity() * (size_of::<(K, V)>() + 1)
    }
    fn set<K, S>(m: &std::collections::HashSet<K, S>) -> usize {
        m.capacity() * (size_of::<K>() + 1)
    }
    fn vec<T>(v: &[T]) -> usize {
        std::mem::size_of_val(v)
    }
    let mut seen: HashSet<usize> = HashSet::default();
    let mut once = |p: usize| seen.insert(p);
    let (mut insns, mut snap, mut exit_at, mut exit_live, mut lowered, mut props) = (0, 0, 0, 0, 0, 0);
    let (mut versions, mut names, mut machine, mut entry, mut fits, mut funcs, mut codes) = (0, 0, 0, 0, 0, 0, 0);
    let mut vtables = 0;
    let mut jit_code = |c: &Rc<JitCode>, once: &mut dyn FnMut(usize) -> bool| {
        if !once(Rc::as_ptr(c) as usize) {
            return;
        }
        codes += 1;
        names += c.stencils.len();
        versions += size_of::<JitCode>() + vec(&c.homes) + vec(&c.self_sites) + c.forks.len() * size_of::<CallSite>();
        machine += c.mem.len;
    };
    for code in &vm.codes {
        let jit = code.jit.borrow();
        let Some(f) = jit.as_ref() else { continue };
        funcs += 1;
        let mut snaps = Vec::new();
        if once(f.insns.as_ptr() as usize) {
            insns += vec(&f.insns);
        }
        lowered += f.code.capacity() + set(&f.widened) + map(&f.wide);
        for vs in f.versions.values() {
            vtables += vec(vs);
            for (_, c) in vs {
                jit_code(c, &mut once);
                snaps.extend(c.snap.clone());
            }
        }
        for l in f.live_at.values() {
            if once(Rc::as_ptr(l) as usize) {
                entry += vec(&l.reach)
                    + l.regs.bytes()
                    + vec(&l.acc)
                    + vec(&l.at_entry)
                    + vec(&l.live_list)
                    + vec(&l.read_at_entry);
            }
        }
        entry += map(&f.live_at);
        for (_, fit) in f.fits.borrow().iter() {
            fits += vec(fit);
            for x in fit.iter() {
                jit_code(&x.code, &mut once);
                fits += vec(&x.regs);
            }
        }
        if let Some(v) = f.vm.as_ref() {
            props += v.props.bytes();
            lowered += vec(&v.polys)
                + vec(&v.fbs)
                + set(&v.widened)
                + map(&v.property_exits)
                + map(&v.callee_exits)
                + map(&v.this_exits)
                + map(&v.bail_exits)
                + map(&v.inline_bails)
                + set(&v.no_inline)
                + set(&v.no_entry)
                + vec(&v.int_upvalues)
                + size_of::<VmState>();
            snaps.push(v.snap.clone());
        }
        for s in snaps {
            if !once(Rc::as_ptr(&s) as usize) {
                continue;
            }
            if once(s.insns.as_ptr() as usize) {
                insns += vec(&s.insns);
            }
            exit_at += vec(&s.exit_at);
            exit_live += s.exit_live.bytes();
            snap += size_of::<Snapshot>()
                + map(&s.mats)
                + s.mats.values().map(|m| vec(m) + m.len() * size_of::<Mat>()).sum::<usize>()
                + vec(&s.frames)
                + vec(&s.frame_regs)
                + vec(&s.aliases)
                + vec(&s.restores)
                + vec(&s.split)
                + s.sites.len() * size_of::<CallSite>()
                + s.caches.len() * size_of::<InstanceOfCache>();
        }
    }
    let c = &vm.jit_caches;
    for r in &c.retired {
        jit_code(r, &mut once);
    }
    let decoded = (map(&c.decoded) + map(&c.decoded_old))
        + (c.decoded.values().chain(c.decoded_old.values())).map(|d| vec(&d.0) + vec(&d.1) + vec(&d.2)).sum::<usize>();
    let pc_live = map(&c.pc_live) + c.pc_live.values().map(|m| vec(&m.pcs) + m.sets.bytes()).sum::<usize>();
    let reg_live = map(&c.reg_live) + c.reg_live.values().map(|v| v.bytes()).sum::<usize>();
    let other = map(&c.entry_live)
        + c.entry_live.values().map(|v| vec(v)).sum::<usize>()
        + map(&c.assigned)
        + map(&c.facts)
        + map(&c.lazy_writes)
        + map(&c.smis)
        + c.smis.values().map(|v| vec(v)).sum::<usize>();
    let counts = vec![("funcs", funcs), ("versions", codes), ("retired", c.retired.len())];
    let bytes = vec![
        ("insns", insns),
        ("exit_at", exit_at),
        ("exit_live", exit_live),
        ("snap", snap),
        ("props", props),
        ("lowered", lowered),
        ("version", versions),
        ("names", names),
        ("machine", machine),
        ("entry_live", entry),
        ("fits", fits),
        ("vtables", vtables),
        ("decoded", decoded),
        ("pc_live", pc_live),
        ("reg_live", reg_live),
        ("caches", other),
    ];
    (counts, bytes)
}

/// After a full marking: forget each function's `VmState::root_func`
/// that the marking didn't find live (`live`). Read by address and kept
/// by no collection (a young one is noted when recorded, `Heap::note`, so
/// that the next minor collection keeps it, old after it), it would be
/// read from freed memory (`Lowering::constant_upvalue` folds its
/// upvalues): a constant taken from a dead cell, or a crash.
pub(crate) fn forget_dead_root_funcs(vm: &crate::vm::Vm, live: &dyn Fn(usize) -> bool) {
    for code in vm.codes.iter().chain(&vm.condemned) {
        // (Borrowed: being lowered, its root closure a root till the
        // lowering ends, see `lower`. A collection can run under a lowering:
        // `jit::compiling`.)
        let Ok(mut jit) = code.jit.try_borrow_mut() else { continue };
        if let Some(v) = jit.as_mut().and_then(|f| f.vm.as_mut())
            && !v.root_func.is_null()
            && !live(v.root_func as usize)
        {
            v.root_func = std::ptr::null_mut();
        }
    }
}

/// Every word the JIT keeps that may be a shape's address, to `out` (see
/// `Vm::free_zombies`, which frees no shape one is): per function its
/// lowering's instructions, properties and cases, its versions' entry
/// types and those they widened to; per compiled version its return type
/// and its snapshot's, whatever version still refers to it (a call site
/// bound to it, the retired, a frame running it): scalar-replaced
/// objects, call sites (`this` shapes, claimed types, dispatch tables),
/// `instanceof` caches. And the
/// cells it compares or reads by address that it doesn't keep
/// (`instanceof` caches' prototypes, `VmState::root_func`, the prototype
/// slots and inlined functions' upvalue cells its lowering loads from),
/// which a collection moving cells pins (`gc::Evacuation`). False if a function's
/// state is borrowed (being compiled): none is freed then.
pub(crate) fn shape_words(vm: &crate::vm::Vm, out: &mut dyn FnMut(u64)) -> bool {
    jit_words(vm, out, false, &mut |_| {})
}

/// For `CLOISON_GC_SLOTS`, which checks after an evacuation that none
/// is in a cell moved: [`shape_words`]', and the other addresses the
/// lowerings' properties hold (upvalue cells, functions; what is kept or
/// pinned on another account), to `out`; and every compiled version's
/// code, the addresses its immediates embed in it, to `code`. False as
/// `shape_words`.
pub(crate) fn held_words(vm: &crate::vm::Vm, out: &mut dyn FnMut(u64), code: &mut dyn FnMut(&[u8])) -> bool {
    jit_words(vm, out, true, &mut |c| code(c.code()))
}

/// [`shape_words`], and with `all` [`held_words`]' other addresses; each
/// compiled version reached to `code`.
fn jit_words(vm: &crate::vm::Vm, out: &mut dyn FnMut(u64), all: bool, code: &mut dyn FnMut(&JitCode)) -> bool {
    fn ty(t: Ty, out: &mut dyn FnMut(u64)) {
        if let Ty::Obj(s) | Ty::Ext(s) = t {
            out(s);
        }
    }
    fn ft(t: FieldType, out: &mut dyn FnMut(u64)) {
        if let FieldType::Obj(s) = t {
            out(s as u64);
        }
    }
    fn state(st: &TypeState, out: &mut dyn FnMut(u64)) {
        ty(st.acc, out);
        for (_, t) in st.regs.iter() {
            ty(t, out);
        }
    }
    fn insns(is: &[Insn], out: &mut dyn FnMut(u64)) {
        for i in is {
            for w in [i.guard, i.assume, i.exit_const] {
                out(w);
            }
        }
    }
    fn prop(p: &Prop, out: &mut dyn FnMut(u64)) {
        match *p {
            // (An inlined function's upvalue cell, whose function the
            // lowering keeps: it must not move while a version compiled
            // later may embed it, as a prototype's slot.)
            Prop::Upvalue { cell, .. } => out(cell),
            Prop::None
            | Prop::Runtime
            | Prop::UpvalueAt { .. }
            | Prop::Delete { .. }
            | Prop::Intrinsic { .. }
            | Prop::NewTarget { .. }
            | Prop::ClosureLocal { .. }
            | Prop::ArgumentsOf { .. }
            | Prop::Closure { .. }
            | Prop::Typed { .. }
            | Prop::Length
            | Prop::TypedLength
            | Prop::Append
            | Prop::InstanceOf { .. }
            | Prop::Poly { .. }
            | Prop::Call { .. } => {}
            // (A native's function object, as a guard's callee: it must
            // not move while a version compiled later may embed it.)
            Prop::Leaf { func } => out(func),
            Prop::Own { shape, ft: f, .. } | Prop::Oop { shape, ft: f, .. } => {
                out(shape);
                ft(f, out);
            }
            Prop::Proto { shape, addr, ft: f } => {
                out(shape);
                // (A prototype's slot: its cell must not move while a
                // version compiled later may embed it.)
                out(addr);
                ft(f, out);
            }
            Prop::Transition { shape, new_shape, ft: f, .. } => {
                out(shape);
                out(new_shape);
                ft(f, out);
            }
            Prop::Const { value, expect, ft: f, .. } => {
                out(value);
                out(expect);
                ft(f, out);
            }
            Prop::Global { shape, ft: f, .. } => {
                out(shape);
                ft(f, out);
            }
            Prop::Keyed { shape, elems } => {
                out(shape);
                ft(elems, out);
            }
        }
    }
    fn case(c: &Case, out: &mut dyn FnMut(u64)) {
        out(c.shape & !FAMILY);
        match c.loc {
            CaseLoc::Transition { new_shape, .. } => out(new_shape),
            // (A prototype's slot, as `Prop::Proto`'s.)
            CaseLoc::Proto(addr) => out(addr),
            CaseLoc::Own(_) | CaseLoc::Oop(_) => {}
        }
        ft(c.ft, out);
    }
    // (Every address a property holds, those `prop` gives too: a check
    // of what `prop` gives that doesn't rely on it. No `_` arm: a new kind
    // says what it holds.)
    fn other(p: &Prop, out: &mut dyn FnMut(u64)) {
        match *p {
            Prop::None
            | Prop::Runtime
            | Prop::UpvalueAt { .. }
            | Prop::Typed { .. }
            | Prop::Own { .. }
            | Prop::Oop { .. }
            | Prop::Transition { .. }
            | Prop::Keyed { .. }
            | Prop::Length
            | Prop::TypedLength
            | Prop::Append
            | Prop::Poly { .. }
            | Prop::Call { .. } => {}
            // (A code's, a cache's, a Rust function: not in the heap.)
            Prop::ClosureLocal { .. } | Prop::InstanceOf { .. } => {}
            Prop::Leaf { func } => out(func),
            Prop::Upvalue { cell, .. } => out(cell),
            Prop::Delete { addr, .. } | Prop::Intrinsic { addr, .. } => out(addr),
            Prop::NewTarget { at } => out(at),
            Prop::ArgumentsOf { func, .. } | Prop::Closure { func, .. } => out(func),
            Prop::Proto { addr, .. } => out(addr),
            Prop::Const { value, at, expect, obj, .. } => {
                for w in [value, at, expect, obj] {
                    out(w);
                }
            }
            Prop::Global { global, .. } => out(global),
        }
    }
    struct Walk<'a> {
        seen: HashSet<usize>,
        out: &'a mut dyn FnMut(u64),
        code: &'a mut dyn FnMut(&JitCode),
    }
    impl Walk<'_> {
        fn code(&mut self, c: &JitCode) {
            if !self.seen.insert(c as *const JitCode as usize) {
                return;
            }
            (self.code)(c);
            ty(c.ret, self.out);
            for s in &c.forks {
                self.site(unsafe { &*s.get() });
            }
            if let Some(s) = &c.snap {
                self.snap(s);
            }
        }
        fn snap(&mut self, s: &Rc<Snapshot>) {
            if !self.seen.insert(Rc::as_ptr(s) as usize) {
                return;
            }
            if self.seen.insert(s.insns.as_ptr() as usize) {
                insns(&s.insns, self.out);
            }
            for m in s.mats.values().flatten() {
                (self.out)(m.shape as u64);
            }
            for site in &s.sites {
                self.site(unsafe { &*site.get() });
            }
            for c in &s.caches {
                for e in c.iter() {
                    (self.out)(e.get().shape);
                    // (A cell: compared by address, so it must not move.)
                    (self.out)(e.get().proto);
                }
            }
        }
        fn site(&mut self, s: &CallSite) {
            (self.out)(s.this_shape);
            if let Some(c) = &s.ctor {
                (self.out)(c.done_shape);
                (self.out)(c.header[0]);
            }
            if let Some((this, args)) = &s.claim {
                ty(*this, self.out);
                for &t in args {
                    ty(t, self.out);
                }
            }
            if let Some(t) = &s.target {
                self.code(t);
            }
            if let Some(d) = &s.dispatch {
                for site in d.sites.values() {
                    self.site(unsafe { &*site.get() });
                }
            }
        }
    }
    let mut w = Walk { seen: HashSet::default(), out, code };
    for code in vm.codes.iter().chain(&vm.condemned) {
        ty(code.ret_hint.get(), w.out);
        let Ok(jit) = code.jit.try_borrow() else { return false };
        let Some(f) = jit.as_ref() else { continue };
        if w.seen.insert(f.insns.as_ptr() as usize) {
            insns(&f.insns, w.out);
        }
        for vs in f.versions.values() {
            for (st, c) in vs {
                state(st, w.out);
                w.code(c);
            }
        }
        for st in f.wide.values() {
            state(st, w.out);
        }
        let Ok(fits) = f.fits.try_borrow() else { return false };
        for fit in fits.iter().flat_map(|(_, f)| f.iter()) {
            if let Some(t) = fit.acc {
                ty(t, w.out);
            }
            for &(_, t) in &fit.regs {
                ty(t, w.out);
            }
            w.code(&fit.code);
        }
        if let Some(v) = f.vm.as_ref() {
            // (A cell, read by address: it must not move.)
            (w.out)(v.root_func as u64);
            for p in v.props.some.iter() {
                prop(p, w.out);
                if all {
                    other(p, w.out);
                }
            }
            for c in v.polys.iter().flatten() {
                case(c, w.out);
                if all && let CaseLoc::Proto(addr) = c.loc {
                    (w.out)(addr);
                }
            }
            w.snap(&v.snap);
        }
    }
    for r in &vm.jit_caches.retired {
        w.code(r);
    }
    // And the versions no longer listed that a frame still runs, held by
    // its `Rc` alone: dropped from their function's versions while running
    // (a lowering refreshed, an exit widening, a tier-up, a bad result),
    // their snapshot's `instanceof` caches and call sites still compared
    // with (a dead receiver's shape freed, the next one made at its
    // address passed for it). (`ALIVE` is the thread's: another VM's
    // versions give words this one neither holds nor pins.)
    ALIVE.with(|a| {
        for &c in &a.borrow().1 {
            w.code(unsafe { &*c });
        }
    });
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An iterator descriptor keeps its `top` whole, from one register to
    /// 256, and isn't made past that (the instruction is `rt_intrinsic`'s,
    /// whose 16 bits hold it): cut to a byte, frames the runtime runs would
    /// start inside the compiled frame's registers.
    #[test]
    fn iterator_descriptors_keep_their_top_or_are_not_made() {
        let guard = crate::layout::IterGuard { fast: 1, family: 0 };
        let g = &guard as *const crate::layout::IterGuard;
        for top in [interp::HEADER + 1, interp::HEADER + 100, interp::HEADER + 256] {
            for kind in 0..3 {
                let d = iter_desc(g, kind, 7, top).expect("a top that fits");
                assert_eq!(iter_desc_parts(d), (kind, 7, top));
                assert_eq!(d & 0x0000_FFFF_FFFF_FFF8, g as u64);
            }
        }
        for top in [interp::HEADER, interp::HEADER + 257, 267 + interp::HEADER, 1000] {
            assert_eq!(iter_desc(g, 0, 7, top), None, "top {top}");
        }
        let d = rt_intrinsic_desc(RT_ITERATOR_OPEN, 7, 1, 1000);
        assert_eq!(d >> 32, 1000);
    }

    /// The stencils given an iterator descriptor read all its 64 bits (its
    /// first register and `top` are above bit 47): on arm64, each part
    /// `imm64`'s hole has in them is followed by its fourth (`imm64_full`),
    /// else patching them fails, the first time a loop over an array is
    /// compiled.
    #[test]
    fn iterator_descriptors_are_read_in_full() {
        let guard = crate::layout::IterGuard { fast: 1, family: 0 };
        let d = iter_desc(&guard, 0, 7, interp::HEADER + 14).expect("a top that fits");
        assert_ne!(d >> 48, 0, "a descriptor past 48 bits");
        let names = ["iter_open", "iter_close"];
        let mut seen = 0;
        for s in STENCILS.iter().filter(|s| names.iter().any(|n| s.name.starts_with(n))) {
            seen += 1;
            if cfg!(target_arch = "aarch64") {
                for r in s.relocs.iter().filter(|r| r.1 == 268 && r.2 == Sym::HoleImm64) {
                    let g3 = s.relocs.iter().any(|q| q.0 == r.0 + 4 && q.1 == 269 && q.2 == r.2);
                    assert!(g3, "{}: the descriptor cut to 48 bits at {:#x}", s.name, r.0);
                }
            }
        }
        assert!(seen >= names.len(), "the iterator stencils");
    }

    fn fnv1a(bytes: &[u8]) -> u64 {
        bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3))
    }

    /// Register sets packed (`RegSets`, `PcLive`) read back as they were,
    /// whatever the highest register in them; properties packed (`Props`)
    /// too, `None` where an instruction has none.
    #[test]
    fn packed_tables_read_back() {
        for top in [0usize, 5, 63, 64, 130, 255] {
            let sets: Vec<RegSet> = (0..7)
                .map(|k| {
                    let mut s = [0; 4];
                    (k % 3 != 0).then(|| rs_add(&mut s, top * k / 6));
                    (k == 4).then(|| rs_add(&mut s, top));
                    s
                })
                .collect();
            let packed = RegSets::pack(&sets);
            assert_eq!(packed.words, if top == 0 { 1 } else { top / 64 + 1 });
            assert_eq!(packed.unpack(), sets);
            assert_eq!(packed.get(7), None);
            let live = PcLive { pcs: (0..7).map(|k| 3 * k).collect(), sets: packed };
            assert_eq!(live.get(12), Some(sets[4]));
            assert_eq!(live.get(13), None);
            assert_eq!(live.pcs().collect::<Vec<_>>(), [0, 3, 6, 9, 12, 15, 18]);
        }
        assert_eq!(RegSets::pack(&[[0; 4]; 3]).unpack(), [[0; 4]; 3]);
        let props = [Prop::None, Prop::Length, Prop::None, Prop::Typed { kind: 2 }];
        let packed = Props::pack(&props);
        assert_eq!(
            (0..5).map(|k| packed.get(k).copied()).collect::<Vec<_>>(),
            [Some(Prop::None), Some(Prop::Length), Some(Prop::None), Some(Prop::Typed { kind: 2 }), None]
        );
        assert!(same_props(&props, &packed) && !same_props(&props[..3], &packed));
        assert!(Props::default().is_empty() && !packed.is_empty());
    }

    /// Code too large for its branches to reach across, even through
    /// veneers ([`code_limit`], 128 MiB on arm64), isn't compiled: the
    /// function runs interpreted, to the same result, and isn't compiled
    /// again. Under a limit lowered for this thread, as small as any code.
    #[test]
    fn code_past_the_branch_reach_runs_interpreted() {
        let src = "function f(o, n) {
                var s = 0;
                for (var i = 0; i < n; i++) { o.a = i; o.b = i + 1; s += o.a * o.b; }
                return s;
            }
            var t = 0;
            for (var k = 0; k < 50; k++) t += f({a: 0, b: 0}, 100 + k);
            t";
        let m = crate::js::compile(src).unwrap();
        let run = |limit: Option<usize>| {
            CODE_LIMIT.set(limit);
            let mut vm = crate::vm::Vm::new();
            vm.set_tier_back_edges(1);
            let v = vm.run_raw(&m).unwrap().as_number();
            CODE_LIMIT.set(None);
            let code = vm.codes.iter().find(|c| c.name == "f").unwrap();
            let jit = code.jit.borrow();
            let f = jit.as_ref().expect("f prepared for the JIT");
            (v, f.too_large, f.versions.values().map(Vec::len).sum::<usize>(), f.stats.compiles)
        };
        let (v, too_large, versions, _) = run(None);
        assert!(!too_large && versions > 0, "f not compiled");
        let (w, too_large, versions, compiles) = run(Some(64));
        assert_eq!(w, v);
        assert!(v.is_some());
        assert!(too_large && versions == 0 && compiles == 1, "{too_large} {versions} {compiles}");
    }

    /// Islands put a veneer within reach of each short branch far from its
    /// target, and leave the others in reach: under a reach of 1 KiB, code
    /// of 16-byte pieces, each with a branch to the end and one to the
    /// piece after the next. Code within the reach gets none.
    #[test]
    fn islands_keep_short_branches_in_reach() {
        let reach = 1024;
        SHORT_REACH.set(Some(reach));
        let len = 64 << 10;
        let starts: Vec<usize> = (0..len).step_by(16).collect();
        let branches: Vec<(usize, usize)> =
            starts.iter().flat_map(|&s| [(s + 4, len - 16), (s + 8, (s + 32).min(len - 16))]).collect();
        assert_eq!(Islands::plan(reach, &starts, &branches).extra(), 0);
        let isl = Islands::plan(len, &starts, &branches);
        SHORT_REACH.set(None);
        assert!(isl.extra() > 0 && isl.veneers() >= len / 16 - reach / 16);
        for &(f, t) in &branches {
            let to = isl.veneer(f).unwrap_or_else(|| isl.map(t));
            assert!(isl.map(f).abs_diff(to) < reach, "{f} -> {t}: {} -> {to}", isl.map(f));
        }
        for (i, ts) in isl.targets.iter().enumerate() {
            let at = isl.start(i);
            assert!(at.is_multiple_of(arch::CODE_ALIGN) && isl.map(isl.at[i]) == at + Islands::size(ts.len()));
            for &t in ts {
                assert!((at + arch::JUMP_LEN).abs_diff(isl.map(t)) < 1 << 27);
            }
        }
        assert!(starts.windows(2).all(|w| isl.map(w[0]) + 16 <= isl.map(w[1])));
    }

    /// Code larger than its short branches reach runs compiled, through
    /// veneers (arm64: `b.cond` and `cbz` to exits, helpers, direct calls'
    /// cold parts, a pattern's failure piece), to the same results as
    /// without: under a reach lowered to 256 bytes for this thread, islands
    /// in nearly every gap between pieces. (No short branches on x86-64:
    /// the same code there.)
    #[test]
    fn code_with_islands_runs_compiled() {
        let src = "function h(x) { return x * 2 + 1; }
            function f(o, n) {
                var s = 0;
                for (var i = 0; i < n; i++) {
                    o.a = i; o.b = h(i);
                    s += o.a * o.b;
                    if (o.a % 7 == 3) s += /a+b[cd]*e/.test('xx' + 'a'.repeat(i % 5) + 'bdde') ? 1 : 0;
                }
                return s;
            }
            var t = 0;
            for (var k = 0; k < 60; k++) t += f({a: 0, b: 0}, 100 + k);
            for (var k = 0; k < 5; k++) t += f({b: 0.5, a: 0, c: 1}, 50 + k);
            t += f({a: 0, b: 0}, 70000);
            t";
        let m = crate::js::compile(src).unwrap();
        let run = |reach: Option<usize>| {
            SHORT_REACH.set(reach);
            VENEERS.set(0);
            let mut vm = crate::vm::Vm::new();
            vm.set_tier_back_edges(1);
            let v = vm.run_raw(&m).unwrap().as_number();
            SHORT_REACH.set(None);
            let code = vm.codes.iter().find(|c| c.name == "f").unwrap();
            let jit = code.jit.borrow();
            let f = jit.as_ref().expect("f prepared for the JIT");
            // Its bytes: hot, out-of-line (veneers included) and exits, all
            // but the alignment before the cold part and the wrappers.
            for (_, c) in f.versions.values().flatten() {
                let parts = c.main_len + c.ool_len + c.exit_len;
                assert!(parts <= c.len && c.len < parts + 2 * arch::CODE_ALIGN, "{parts} of {}", c.len);
                assert!(c.main_len <= c.main_end && c.main_code().len() == c.main_end);
            }
            (v, f.too_large, f.versions.values().map(Vec::len).sum::<usize>(), VENEERS.get())
        };
        let (v, too_large, versions, veneers) = run(None);
        assert!(v.is_some() && !too_large && versions > 0 && veneers == 0);
        let (w, too_large, versions, veneers) = run(Some(256));
        assert_eq!(w, v);
        assert!(!too_large && versions > 0, "f not compiled");
        assert_eq!(veneers > 0, cfg!(target_arch = "aarch64"), "{veneers} veneers");
    }

    /// A pc-relative field out of its reach is told, not patched with a
    /// panic: the compilation is dropped then (see `code_limit`).
    #[test]
    fn branches_out_of_reach_are_told() {
        #[cfg(target_arch = "aarch64")]
        {
            // b.eq at 0x1000: 19 bits of instructions, ±1 MiB.
            let mut b = 0x5400_0000u32.to_le_bytes();
            assert!(arch::patch(&mut b, 280, 0x1000 + (1 << 20) - 4, 0, 0x1000));
            assert!(!arch::patch(&mut b, 280, 0x1000 + (1 << 20), 0, 0x1000));
            let mut b = 0x5400_0000u32.to_le_bytes();
            assert!(arch::link_raw(&mut b, 0, (1 << 20) - 4));
            assert!(!arch::link_raw(&mut b, 0, 1 << 20));
        }
        #[cfg(target_arch = "x86_64")]
        {
            // rel32, from the field's address.
            let mut b = [0u8; 4];
            assert!(arch::patch(&mut b, 2, 0x1000 + i32::MAX as u64, 0, 0x1000));
            assert!(!arch::patch(&mut b, 2, 0x1000 + i32::MAX as u64 + 1, 0, 0x1000));
        }
    }

    /// `build.rs` reruns, and recompiles the stencils, when any runtime
    /// source they take with `#[path]` changes: else they keep a layout's
    /// old offsets (#74). Cargo keeps the script's output next to `OUT_DIR`:
    /// `run/stdout` in its newer build directory layout, `output` before.
    #[test]
    fn stencils_rebuild_when_their_sources_change() {
        use std::path::Path;
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let resolve = |p: &Path| root.join(p).canonicalize().unwrap();
        let build = Path::new(env!("OUT_DIR")).parent().unwrap();
        let output = ["run/stdout", "output"]
            .iter()
            .find_map(|p| std::fs::read_to_string(build.join(p)).ok())
            .expect("no build script output next to OUT_DIR");
        let watched: Vec<_> = output
            .lines()
            .filter_map(|l| l.strip_prefix("cargo:rerun-if-changed="))
            .map(|p| resolve(Path::new(p)))
            .collect();
        let source = std::fs::read_to_string(root.join("stencils/stencils.rs")).unwrap();
        let included: Vec<_> = source
            .lines()
            .filter_map(|l| l.trim().strip_prefix("#[path = \"")?.strip_suffix("\"]"))
            .map(|p| resolve(&Path::new("stencils").join(p)))
            .collect();
        assert!(included.len() >= 2, "no #[path] modules found in stencils/stencils.rs");
        for path in included {
            assert!(watched.contains(&path), "build.rs doesn't rerun when {} changes", path.display());
        }
    }

    /// A `push` onto an array literal's array ([`Insn::own_push`]) reads
    /// that register alone, its element in `acc`; a call reads its callee
    /// and its window, the receiver and the arguments, though its callee
    /// and receiver share a register (as a literal's push's do: that is
    /// not what tells them apart).
    #[test]
    fn a_literals_push_reads_its_array_alone() {
        let mut code = vec![Op::PushLiteral as u8, 5];
        code.extend([Op::Call as u8, 5, 5, 1, 0, 0, 0, 0]);
        code.extend([Op::Call as u8, 3, 7, 1, 0, 0, 0, 0]);
        assert_eq!(code.len(), Op::PushLiteral.size() + 2 * Op::Call.size());
        let insns = decode(&code, true);
        let reads = |i: &Insn| i.call_reads().collect::<Vec<_>>();
        let (lit, call, other) = (&insns[0], &insns[1], &insns[2]);
        assert!(lit.op == Op::Call && lit.native == 1 && lit.own_push && lit.takes_acc());
        assert_eq!(reads(lit), [5]);
        assert!(call.op == Op::Call && !call.own_push && call.native == 0);
        assert_eq!(reads(call), [5, 5, 6]);
        assert_eq!(reads(other), [3, 7, 8]);
    }

    /// `mod_magic`'s quotients are exact for every dividend below 2^31:
    /// checked for every divisor up to 5000 and some larger ones, at the
    /// dividends around each multiple near the ends, and a spread between.
    #[test]
    fn mod_magic_is_exact() {
        let big = [65535, 65537, 1 << 20 | 1, 1_000_000_007, (1 << 30) + 1, i32::MAX];
        for d in (3..5000).chain(big).filter(|d| d & (d - 1) != 0) {
            let (s, m) = mod_magic(d);
            assert!(m < 1 << 32, "{d}");
            let d64 = d as u64;
            let top = (1u64 << 31) - 1;
            let near = |q: u64| [q * d64, q * d64 + d64 - 1, q * d64 + 1];
            let ends = (0..4).flat_map(near).chain(((top / d64).saturating_sub(2)..=top / d64).flat_map(near));
            let spread = (0..2000u64).map(|k| k * 1_073_741 % (top + 1));
            for a in ends.chain(spread).filter(|&a| a <= top) {
                assert_eq!((a * m) >> s, a / d64, "{a} / {d}");
            }
        }
    }

    /// The x86-64 code the JIT assembles itself (runtime-call wrappers,
    /// `cloison_rt_enter`'s, direct calls): it decodes, its branches land
    /// on its instructions, every call is made with rsp aligned to 16
    /// (entered with rsp ≡ 8, as from a call), every path reaches an
    /// instruction with one stack depth, and it returns, or reaches the
    /// code that follows it (`next`), with the stack as on entry.
    #[cfg(target_arch = "x86_64")]
    fn check_x86_stack(code: &[u8], next: Option<usize>) -> Result<(), String> {
        use iced_x86::{Decoder, DecoderOptions, FlowControl, Mnemonic, OpKind, Register};
        let mut d = Decoder::with_ip(64, code, 0, DecoderOptions::NONE);
        let insns: Vec<_> = std::iter::from_fn(|| d.can_decode().then(|| d.decode())).collect();
        let at = |ip: u64| insns.binary_search_by_key(&ip, |i| i.ip()).ok();
        // (instruction, bytes pushed since entry) to visit.
        let mut work = vec![(0usize, 0i64)];
        let mut depth: Vec<Option<i64>> = vec![None; insns.len()];
        while let Some((k, pushed)) = work.pop() {
            let i = &insns[k];
            if i.is_invalid() {
                return Err(format!("no instruction at {:#x}", i.ip()));
            }
            match depth[k] {
                Some(p) if p == pushed => continue,
                Some(p) => return Err(format!("{:#x} reached with {p} and {pushed} bytes pushed", i.ip())),
                None => depth[k] = Some(pushed),
            }
            let mut after = pushed;
            if matches!(i.mnemonic(), Mnemonic::Sub | Mnemonic::Add)
                && i.op0_register() == Register::RSP
                && matches!(i.op1_kind(), OpKind::Immediate8to64 | OpKind::Immediate32to64)
            {
                let n = i.immediate(1) as i64;
                after += if i.mnemonic() == Mnemonic::Sub { n } else { -n };
            }
            let flow = i.flow_control();
            match flow {
                FlowControl::Call | FlowControl::IndirectCall => {
                    if pushed % 16 != 8 {
                        return Err(format!("call at {:#x} with rsp unaligned ({pushed} pushed)", i.ip()));
                    }
                }
                FlowControl::Return => {
                    if pushed != 0 {
                        return Err(format!("ret at {:#x} with {pushed} bytes pushed", i.ip()));
                    }
                    continue;
                }
                _ => after -= i.stack_pointer_increment() as i64,
            }
            let mut to = Vec::new();
            if matches!(flow, FlowControl::UnconditionalBranch | FlowControl::ConditionalBranch) {
                to.push(i.near_branch_target());
            }
            if flow != FlowControl::UnconditionalBranch {
                to.push(i.next_ip());
            }
            for t in to {
                if Some(t as usize) == next {
                    if after != 0 {
                        return Err(format!("{:#x} leaves with {after} bytes pushed", i.ip()));
                    }
                } else if let Some(j) = at(t) {
                    work.push((j, after));
                } else {
                    return Err(format!("{:#x} goes to {t:#x}, no instruction", i.ip()));
                }
            }
        }
        Ok(())
    }

    /// [`check_x86_stack`] for every set of registers the code may save.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn assembled_x86_code_decodes_and_keeps_the_stack() {
        let gpr_slots: Vec<u8> = (0..6).filter_map(arch::caller_saved_gpr_slot).collect();
        let xmms: Vec<u8> = (0..8).collect();
        let subset = |all: &[u8], m: u32| -> Vec<u8> {
            all.iter().enumerate().filter(|(k, _)| m >> k & 1 != 0).map(|(_, &r)| r).collect()
        };
        let (enter, direct) = (EnterConsts::new(), DirectConsts::new());
        for gm in 0..1 << gpr_slots.len() {
            for fm in 0..1 << xmms.len() {
                let (gprs, fprs) = (subset(&gpr_slots, gm), subset(&xmms, fm));
                let what = format!("gprs {gprs:?}, fprs {fprs:?}");
                for frame in [false, true] {
                    let w = arch::runtime_wrapper(0x1234_5678_9abc, frame, &gprs, &fprs);
                    check_x86_stack(&w, None).unwrap_or_else(|e| panic!("runtime wrapper, {what}, frame {frame}: {e}"));
                }
                let w = arch::enter_wrapper(&gprs, &fprs, &enter);
                check_x86_stack(&w, None).unwrap_or_else(|e| panic!("enter wrapper, {what}: {e}"));
                for f_off in [None, Some(0x40)] {
                    // The hot part, a gap, the cold part, linked as placed.
                    let call = arch::direct_call(&gprs, &fprs, 0x1234_5678, f_off, 0x100, &direct);
                    let cold = call.hot.len() + 16;
                    let mut code = call.hot.clone();
                    code.resize(cold, 0xCC);
                    code.extend(&call.cold);
                    for &(f, to) in &call.hot_to_cold {
                        assert!(arch::link_raw(&mut code, f, cold + to));
                    }
                    for &(f, to) in &call.cold_to_hot {
                        assert!(arch::link_raw(&mut code, cold + f, to));
                    }
                    check_x86_stack(&code, Some(call.hot.len()))
                        .unwrap_or_else(|e| panic!("direct call, {what}, f_off {f_off:?}: {e}"));
                }
            }
        }
    }

    /// One instruction of the arm64 code the JIT assembles itself, as
    /// [`check_arm64_stack`] needs it: only the forms that code uses
    /// decode, so a mistyped encoding is no instruction.
    #[cfg(target_arch = "aarch64")]
    #[derive(Default)]
    struct A64 {
        /// `sp` after it, by this much (bytes, positive: popped).
        sp: i64,
        /// It accesses memory at `sp` (before any writeback).
        sp_access: bool,
        /// A conditional branch's or `cbz`'s target, or a `b`'s.
        branch: Option<i64>,
        /// Nothing follows it: `b`, `ret`.
        ends: bool,
        call: bool,
        ret: bool,
        /// `stp x29, x30, [sp, #-16]!` (saves the link register) or `ldp
        /// x29, x30, [sp], #16` (restores it).
        lr: Option<bool>,
        /// An `ldr` (literal)'s target.
        literal: Option<i64>,
    }

    #[cfg(target_arch = "aarch64")]
    fn decode_a64(i: u32) -> Option<A64> {
        let sext = |v: u32, bits: u32| ((v as i64) << (64 - bits)) >> (64 - bits);
        let rn = i >> 5 & 31;
        let rd = i & 31;
        let on_sp = rn == 31;
        let mut d = A64::default();
        match i {
            0xA9BF_7BFD => (d.sp, d.sp_access, d.lr) = (-16, true, Some(true)),
            0xA8C1_7BFD => (d.sp, d.sp_access, d.lr) = (16, true, Some(false)),
            0xD65F_03C0 => (d.ends, d.ret) = (true, true),
            _ if i & 0xFFFF_FC1F == 0xD63F_0000 => d.call = true, // blr
            _ if i & 0xFC00_0000 == 0x1400_0000 => (d.branch, d.ends) = (Some(4 * sext(i & 0x3FF_FFFF, 26)), true),
            _ if i & 0xFF00_0010 == 0x5400_0000 || i & 0xFF00_0000 == 0xB400_0000 => {
                d.branch = Some(4 * sext(i >> 5 & 0x7_FFFF, 19)) // b.cond, cbz x
            }
            _ if i & 0xFF00_001F == 0x5800_0010 => d.literal = Some(4 * sext(i >> 5 & 0x7_FFFF, 19)), // ldr x16, lit
            // add / sub (immediate), 64-bit, unshifted: sp when rd is.
            _ if i & 0xFFC0_0000 == 0x9100_0000 || i & 0xFFC0_0000 == 0xD100_0000 => {
                if rd == 31 {
                    assert!(on_sp, "sp from another register");
                    let n = (i >> 10 & 0xFFF) as i64;
                    d.sp = if i >> 30 & 1 == 0 { n } else { -n };
                }
            }
            // Loads and stores, unsigned offset: x, w, d; and pairs of x or d
            // at a signed offset.
            _ if [0xF900_0000, 0xF940_0000, 0xB900_0000, 0xB940_0000, 0xFD00_0000, 0xFD40_0000]
                .contains(&(i & 0xFFC0_0000))
                || [0xA900_0000, 0xA940_0000, 0x6D00_0000, 0x6D40_0000].contains(&(i & 0xFFC0_0000)) =>
            {
                d.sp_access = on_sp
            }
            // str x pre-index, ldr x post-index: sp by the offset.
            _ if i & 0xFFE0_0C00 == 0xF800_0C00 || i & 0xFFE0_0C00 == 0xF840_0400 => {
                assert!(on_sp, "writeback to another register");
                (d.sp, d.sp_access) = (sext(i >> 12 & 0x1FF, 9), true)
            }
            // stur x (unscaled), ldr x (register offset).
            _ if i & 0xFFE0_0C00 == 0xF800_0000 || i & 0xFFE0_FC00 == 0xF860_7800 => d.sp_access = on_sp,
            // mov (orr, x or w), add / subs / adds (shifted register): no sp.
            _ if i & 0xFFE0_FFE0 == 0xAA00_03E0
                || i & 0xFFE0_FFE0 == 0x2A00_03E0
                || i & 0xFF20_0000 == 0x8B00_0000
                || i & 0xFF20_001F == 0xEB00_001F => {}
            // cmn w (adds immediate), movz / movk x, movn w, ubfx x.
            _ if i & 0xFF80_001F == 0x3100_001F
                || i & 0xFF80_0000 == 0xD280_0000
                || i & 0xFF80_0000 == 0xF280_0000
                || i & 0xFF80_0000 == 0x1280_0000
                || i & 0xFFC0_0000 == 0xD340_0000 => {}
            _ => return None,
        }
        Some(d)
    }

    /// The arm64 code the JIT assembles itself (runtime-call wrappers,
    /// `cloison_rt_enter`'s, direct calls), walked from its start: every
    /// instruction reached decodes ([`decode_a64`]) and isn't a literal,
    /// branches and literals stay in the code, `sp` is 16-byte aligned at
    /// every access through it and every call (the hardware checks the
    /// former), each instruction is reached with one `sp` and one state of
    /// the link register, a call is made only while x29 and x30 are saved,
    /// and it returns, or reaches the code that follows it (`next`), with
    /// them restored and `sp` as on entry.
    #[cfg(target_arch = "aarch64")]
    fn check_arm64_stack(code: &[u8], next: Option<usize>) -> Result<(), String> {
        let word = |at: usize| u32::from_le_bytes(code[at..at + 4].try_into().unwrap());
        let mut literals = std::collections::HashSet::new();
        let mut state: std::collections::HashMap<usize, (i64, bool)> = Default::default();
        // (address, bytes pushed, link register saved) to visit.
        let mut work = vec![(0usize, 0i64, false)];
        while let Some((at, pushed, lr)) = work.pop() {
            if Some(at) == next {
                if pushed != 0 || lr {
                    return Err(format!("falls through with {pushed} bytes pushed, lr saved: {lr}"));
                }
                continue;
            }
            if at + 4 > code.len() {
                return Err(format!("runs off the code at {at:#x}"));
            }
            match state.insert(at, (pushed, lr)) {
                Some(s) if s == (pushed, lr) => continue,
                Some(s) => return Err(format!("{at:#x} reached as {s:?} and {:?}", (pushed, lr))),
                None => {}
            }
            let i = word(at);
            let d = decode_a64(i).ok_or_else(|| format!("{i:#010x} at {at:#x} is no instruction expected"))?;
            if d.sp_access && pushed % 16 != 0 {
                return Err(format!("{at:#x} accesses memory through an unaligned sp"));
            }
            if d.call && (pushed % 16 != 0 || !lr) {
                return Err(format!("call at {at:#x} with {pushed} bytes pushed, lr saved: {lr}"));
            }
            if d.ret {
                if pushed != 0 || lr {
                    return Err(format!("ret at {at:#x} with {pushed} bytes pushed, lr saved: {lr}"));
                }
                continue;
            }
            if let Some(l) = d.literal {
                let l = at as i64 + l;
                if l < 0 || l as usize + 8 > code.len() {
                    return Err(format!("literal of {at:#x} outside the code"));
                }
                literals.insert(l as usize);
                literals.insert(l as usize + 4);
            }
            let (after, lr) = (pushed - d.sp, d.lr.unwrap_or(lr));
            if let Some(b) = d.branch {
                let t = at as i64 + b;
                if t < 0 {
                    return Err(format!("branch at {at:#x} before the code"));
                }
                work.push((t as usize, after, lr));
            }
            if !d.ends {
                work.push((at + 4, after, lr));
            }
        }
        if let Some(&l) = literals.iter().find(|l| state.contains_key(l)) {
            return Err(format!("the literal at {l:#x} is executed"));
        }
        Ok(())
    }

    /// [`check_arm64_stack`] for every set of registers the code may save.
    #[cfg(target_arch = "aarch64")]
    #[test]
    fn assembled_arm64_code_decodes_and_keeps_the_stack() {
        let gpr_slots: Vec<u8> = (0..12).filter_map(arch::caller_saved_gpr_slot).collect();
        let fp_regs: Vec<u8> = (0..8).collect();
        let subset = |all: &[u8], m: u32| -> Vec<u8> {
            all.iter().enumerate().filter(|(k, _)| m >> k & 1 != 0).map(|(_, &r)| r).collect()
        };
        let (enter, direct) = (EnterConsts::new(), DirectConsts::new());
        for gm in 0..1 << gpr_slots.len() {
            for fm in 0..1 << fp_regs.len() {
                let (gprs, fprs) = (subset(&gpr_slots, gm), subset(&fp_regs, fm));
                let what = format!("gprs {gprs:?}, fprs {fprs:?}");
                for frame in [false, true] {
                    let w = arch::runtime_wrapper(0x1234_5678_9abc, frame, &gprs, &fprs);
                    check_arm64_stack(&w, None)
                        .unwrap_or_else(|e| panic!("runtime wrapper, {what}, frame {frame}: {e}"));
                }
                let w = arch::enter_wrapper(&gprs, &fprs, &enter);
                check_arm64_stack(&w, None).unwrap_or_else(|e| panic!("enter wrapper, {what}: {e}"));
                // (Direct calls save the slot registers live after them, FP
                // ones d1–d7.)
                let fprs: Vec<u8> = fprs.into_iter().filter(|&r| r > 0).collect();
                for f_off in [None, Some(0x40)] {
                    // The hot part, a gap, the cold part, linked as placed.
                    let call = arch::direct_call(&gprs, &fprs, 0x1234_5678, f_off, 0x100, &direct);
                    let cold = call.hot.len() + 16;
                    let mut code = call.hot.clone();
                    code.resize(cold, 0);
                    code.extend(&call.cold);
                    for &(at, to) in &call.hot_to_cold {
                        assert!(arch::link_raw(&mut code, at, cold + to));
                    }
                    for &(at, to) in &call.cold_to_hot {
                        assert!(arch::link_raw(&mut code, cold + at, to));
                    }
                    check_arm64_stack(&code, Some(call.hot.len()))
                        .unwrap_or_else(|e| panic!("direct call, {what}, f_off {f_off:?}: {e}"));
                }
            }
        }
    }

    /// Every stencil variant LLVM compiled is reproduced exactly by the JIT's
    /// lookup and copy, including those rebuilt from a family template by
    /// patching register fields; and so is its `__slow` helper, as a piece
    /// finds it (an explicit stencil's may come from a template, a
    /// template's may be explicit).
    #[test]
    fn every_stencil_instance_matches_its_compiled_bytes() {
        let copy = |inst: Instance| {
            let len = inst.stencil().code.len();
            let mut buf = vec![0; len];
            inst.copy_to(&mut buf, len);
            fnv1a(&buf)
        };
        let hashes: HashMap<&str, u64> = STENCIL_HASHES.iter().copied().collect();
        for &(name, hash) in STENCIL_HASHES {
            let inst = Instance::get(name);
            assert_eq!(copy(inst), hash, "{name} (from {})", inst.stencil().name);
            if name.ends_with("__slow") {
                continue;
            }
            let helper = hashes.get(format!("{name}__slow").as_str());
            let piece = Piece::new(name, 0);
            assert_eq!(piece.slow.is_some(), helper.is_some(), "{name}'s helper");
            if let (Some(slow), Some(&h)) = (piece.slow, helper) {
                assert_eq!(copy(slow), h, "{name}'s helper (from {})", slow.stencil().name);
            }
        }
    }
}
