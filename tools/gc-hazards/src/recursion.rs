//! Recursion with no native stack check: the call graph's cycles
//! on which no call is preceded by a check of the native stack.
//!
//! A JavaScript value can be as deep as memory lets it be (an array in
//! an array, a proxy of a proxy, a bound function of a bound function),
//! and a Rust function recursing over one overflows the native stack,
//! which aborts the process. Each such recursion must check the stack
//! (`interp::check_native_stack`, or `stack::low` for the front end) and
//! throw, or be bounded otherwise (a depth counter, a structure the
//! engine makes of bounded depth).
//!
//! The graph: an edge from a function to each it calls (resolved as
//! `BodyAn::resolve` does), to each closure it makes (most are called
//! by a generic helper it calls, `Vm::rooted`, which the graph can't
//! resolve) but those it passes to a thread's spawning, to each function
//! item it passes as a value (`map(depth)`, `each(f)`), and through a
//! function pointer, to each function or closure made a pointer of that
//! type (its safety and ABI aside) anywhere: in a function, a constant,
//! a static, a promoted constant (so through a native's `NativeFn`, to
//! every native, which `define_natives` gets in promoted slices). An
//! edge is *checked* if in its function's MIR, every path from the entry
//! to the call (or to the closure's making) calls one of [`CHECKS`]
//! first, or, for a probe of [`PROBES`] that returns whether the stack
//! is low, or a check returning a `Result`, goes through the branch
//! where its result said not low, or `Ok` (tested in a local that holds
//! it on every path to the test, [`guarded_edges`]). A cycle with a
//! checked edge is checked. The cycles left are the strongly connected
//! components of the graph of the unchecked edges (the functions of
//! `CHECKS` taken out) with a call that keeps its frame (one of tail
//! calls only, `become`, as the interpreter's handlers dispatch, doesn't
//! grow the stack): written one per line, sorted, with a fingerprint
//! of their unchecked edges (a new edge in a reviewed component is a new
//! cycle, which its review didn't cover; a function's closures told
//! apart, [`ranked`]), for
//! `scripts/gc-hazards.sh` to compare with the reviewed ones,
//! `tools/gc-hazards/recursion.txt`.
//!
//! Not seen: calls through `dyn` and trait methods of generic code (a
//! cycle through one is missed), a function pointer made otherwise than
//! by a cast (a transmute), a check's `Result` tested through a
//! reference (`is_ok()`: taken as untested, a cycle found), and
//! recursion in other crates.

use rustc_data_structures::fx::{FxHashMap, FxHashSet};
use rustc_hir::def::DefKind;
use rustc_hir::def_id::DefId;
use rustc_middle::mir::*;
use rustc_middle::ty::{self, Instance, InstanceKind, Ty, TyCtxt};

/// The functions that check the native stack, and those that check on
/// every path that returns normally (`*` stands for an impl's generics):
/// the calls into JavaScript (each checks before it calls, a native or a
/// bytecode function), a proxy's trap lookup, a module graph's, the
/// front end's `deep`, and the parser's `unary`, which calls it first.
const CHECKS: &[&str] = &[
    "interp::check_native_stack",
    "interp::native_stack_exhausted",
    "interp::native_stack_low",
    "stack::low",
    "stack::low_by",
    "interp::call_function",
    "brand::<impl vm::Vm>::call_b",
    "vm::Vm::call_own",
    "vm::Vm::construct_own",
    "vm::Vm::call_other",
    "vm::Vm::construct_other",
    "module::check_stack",
    "proxy::trap",
    "proxy::trap_of",
    "proxy::forward",
    "js::parse::Parser::*::deep",
    "js::parse::Parser::*::unary",
    "js::codegen::deep",
];

/// The checks of [`CHECKS`] that only answer whether the stack is low
/// (`true`: low), and check nothing unless their result is tested: only
/// the branch where it is not low is checked.
const PROBES: &[&str] = &["interp::native_stack_exhausted", "interp::native_stack_low", "stack::low", "stack::low_by"];

/// What a local holds, of a check's result: a probe's (whether the stack
/// is low, negated or not), or a check's `Result` (or the `ControlFlow`
/// `?` makes of it: `Ok` and `Continue` are both variant 0).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Held {
    Low(bool),
    Res,
}

/// What the call of `func` into `dest` starts holding: a probe's result,
/// or the `Result` of a check of [`CHECKS`] that returns one, which
/// checks only where it was `Ok` (an error ignored, or recursed on,
/// checks nothing). `None` for other calls, and for a check returning no
/// `Result`, which checks what follows its call.
fn starts<'tcx>(
    tcx: TyCtxt<'tcx>,
    body: &Body<'tcx>,
    func: &Operand<'tcx>,
    dest: Place<'tcx>,
    checks: &FxHashSet<DefId>,
    probes: &FxHashSet<DefId>,
) -> Option<Held> {
    let Some(To::Def(d)) = callee(tcx, body, func) else { return None };
    if probes.contains(&d) {
        Some(Held::Low(false))
    } else if checks.contains(&d) && dest.ty(body, tcx).ty.ty_adt_def().is_some_and(|a| a.is_enum()) {
        Some(Held::Res)
    } else {
        None
    }
}

/// The edges of `body`'s graph past which a check said the stack is not
/// low: from a block that tests a local holding a probe's result (its
/// copies, negated or not), or the discriminant of a check's `Result`
/// (moved, or through `?`'s `Try::branch`), on every path from the
/// entry, to the branch taken when it is false, or `Ok`. A forward
/// dataflow: a local holds a check's result at a block if it does at the
/// end of each of its predecessors, with the same sense, so a path that
/// bypasses the check and assigns the local otherwise, joining before
/// the test, guards nothing. A result not tested so guards
/// nothing either, nor one tested through a reference (`is_err()`).
fn guarded_edges<'tcx>(
    tcx: TyCtxt<'tcx>,
    body: &Body<'tcx>,
    checks: &FxHashSet<DefId>,
    probes: &FxHashSet<DefId>,
) -> FxHashSet<(BasicBlock, BasicBlock)> {
    let mut out = FxHashSet::default();
    let start = |func: &Operand<'tcx>, dest: Place<'tcx>| starts(tcx, body, func, dest, checks, probes);
    if !body.basic_blocks.iter().any(
        |d| matches!(&d.terminator().kind, TerminatorKind::Call { func, destination, .. } if start(func, *destination).is_some()),
    ) {
        return out;
    }
    // `?`'s `Try::branch`, whose `ControlFlow` continues where its
    // `Result` was `Ok`.
    let branch = |func: &Operand<'tcx>| match func.ty(body, tcx).kind() {
        ty::FnDef(d, _) => tcx.lang_items().branch_fn() == Some(*d),
        _ => false,
    };
    // (A local whose address is taken may be written through it: never
    // taken to hold a result.)
    let mut addressed: FxHashSet<Local> = FxHashSet::default();
    for data in body.basic_blocks.iter() {
        for s in &data.statements {
            if let StatementKind::Assign(b) = &s.kind
                && let Rvalue::Ref(_, _, p) | Rvalue::RawPtr(_, p) = &b.1
            {
                addressed.insert(p.local);
            }
        }
    }
    // The locals holding a check's result: at each block's entry (`None`:
    // not reached yet).
    type Vals = FxHashMap<Local, Held>;
    let mut ins: Vec<Option<Vals>> = vec![None; body.basic_blocks.len()];
    ins[START_BLOCK.index()] = Some(Vals::default());
    let mut work = vec![START_BLOCK];
    // The state a block's statements leave.
    let after = |bb: BasicBlock, mut vals: Vals| -> Vals {
        for s in &body.basic_blocks[bb].statements {
            match &s.kind {
                StatementKind::Assign(b) => {
                    let l = b.0.local;
                    let from = |o: &Operand<'tcx>, vals: &Vals| {
                        o.place().and_then(|p| p.as_local()).and_then(|p| vals.get(&p).copied())
                    };
                    let v = match (&b.1, b.0.projection.is_empty()) {
                        (Rvalue::Use(o, ..), true) => from(o, &vals),
                        (Rvalue::UnaryOp(UnOp::Not, o), true) => match from(o, &vals) {
                            Some(Held::Low(n)) => Some(Held::Low(!n)),
                            _ => None,
                        },
                        // (`Ok`, `Continue`: 0, as a probe's `false`.)
                        (Rvalue::Discriminant(p), true) => match p.as_local().and_then(|p| vals.get(&p)) {
                            Some(Held::Res) => Some(Held::Low(false)),
                            _ => None,
                        },
                        _ => None,
                    };
                    match v {
                        Some(n) if !addressed.contains(&l) => vals.insert(l, n),
                        _ => vals.remove(&l),
                    };
                }
                StatementKind::StorageLive(l) | StatementKind::StorageDead(l) => {
                    vals.remove(l);
                }
                StatementKind::SetDiscriminant { place, .. } => {
                    vals.remove(&place.local);
                }
                _ => {}
            }
        }
        vals
    };
    while let Some(bb) = work.pop() {
        let Some(vals) = ins[bb.index()].clone() else { continue };
        let mut vals = after(bb, vals);
        let data = &body.basic_blocks[bb];
        // What flows to each successor (a call's result is the target's).
        let mut to_target = None;
        match &data.terminator().kind {
            TerminatorKind::Call { func, args, destination, target, .. } => {
                let passed = match args.first().map(|a| &a.node) {
                    Some(o) if branch(func) && args.len() == 1 => {
                        o.place().and_then(|p| p.as_local()).and_then(|p| vals.get(&p).copied())
                    }
                    _ => None,
                };
                vals.remove(&destination.local);
                let held = start(func, *destination).or(passed.filter(|&h| h == Held::Res));
                if let (Some(t), Some(d), Some(h)) = (target, destination.as_local(), held)
                    && !addressed.contains(&d)
                {
                    let mut v = vals.clone();
                    v.insert(d, h);
                    to_target = Some((*t, v));
                }
            }
            TerminatorKind::Yield { resume_arg, .. } => {
                vals.remove(&resume_arg.local);
            }
            TerminatorKind::InlineAsm { .. } => vals.clear(),
            _ => {}
        }
        for s in data.terminator().successors() {
            let v = match &to_target {
                Some((t, v)) if *t == s => v,
                _ => &vals,
            };
            let changed = match &mut ins[s.index()] {
                slot @ None => {
                    *slot = Some(v.clone());
                    true
                }
                Some(have) => {
                    let n = have.len();
                    have.retain(|l, neg| v.get(l) == Some(neg));
                    have.len() != n
                }
            };
            if changed {
                work.push(s);
            }
        }
    }
    for (bb, data) in body.basic_blocks.iter_enumerated() {
        let TerminatorKind::SwitchInt { discr, targets } = &data.terminator().kind else { continue };
        let Some(vals) = ins[bb.index()].clone() else { continue };
        let vals = after(bb, vals);
        if let Some(&Held::Low(negated)) = discr.place().and_then(|p| p.as_local()).and_then(|l| vals.get(&l)) {
            let (zero, other) = (targets.target_for_value(0), targets.otherwise());
            let not_low = if negated { other } else { zero };
            if zero != other {
                out.insert((bb, not_low));
            }
        }
    }
    out
}

/// Whether `path` is `pattern`'s (see [`CHECKS`]).
fn matches(pattern: &str, path: &str) -> bool {
    match pattern.split_once('*') {
        Some((pre, post)) => path.len() >= pre.len() + post.len() && path.starts_with(pre) && path.ends_with(post),
        None => pattern == path,
    }
}

/// An edge's callee: a function, or what a function pointer type is
/// made of.
enum To<'tcx> {
    Def(DefId),
    Ptr(Ty<'tcx>),
}

/// The function `func`'s call calls, if it can tell.
fn callee<'tcx>(tcx: TyCtxt<'tcx>, body: &Body<'tcx>, func: &Operand<'tcx>) -> Option<To<'tcx>> {
    let typing_env = body.typing_env(tcx);
    let fty = func.ty(body, tcx);
    match fty.kind() {
        ty::FnDef(d, args) => {
            let args = args.skip_binder();
            match Instance::try_resolve(tcx, typing_env, *d, args).ok().flatten() {
                Some(i) => match i.def {
                    InstanceKind::Item(id) => Some(To::Def(id)),
                    InstanceKind::Virtual(..) => None,
                    // (A closure called through `Fn*`, a pointer's `call`:
                    // its closure, or its pointer's type.)
                    _ => match args.types().next().map(|t| t.peel_refs()) {
                        Some(t) if t.is_fn_ptr() => Some(To::Ptr(ptr_key(tcx, t))),
                        Some(t) => match t.kind() {
                            ty::Closure(c, _) | ty::FnDef(c, _) => Some(To::Def(*c)),
                            _ => None,
                        },
                        None => None,
                    },
                },
                None => Some(To::Def(*d)),
            }
        }
        ty::FnPtr(..) => Some(To::Ptr(ptr_key(tcx, fty))),
        _ => None,
    }
}

/// Function pointer type `t` as [`To::Ptr`] and the pointers made know
/// it: its regions erased, and safe, of Rust's ABI, as a safe function's
/// pointer cast to an `unsafe fn` (or made of another ABI) calls the
/// same functions.
pub fn ptr_key<'tcx>(tcx: TyCtxt<'tcx>, t: Ty<'tcx>) -> Ty<'tcx> {
    let t = tcx.erase_and_anonymize_regions(t);
    if !t.is_fn_ptr() {
        return t;
    }
    let sig = t.fn_sig(tcx).map_bound(|s| ty::FnSig {
        fn_sig_kind: s.fn_sig_kind.set_safety(rustc_hir::Safety::Safe).set_abi(rustc_abi::ExternAbi::Rust),
        ..s
    });
    tcx.erase_and_anonymize_regions(Ty::new_fn_ptr(tcx, sig))
}

/// The function a function item's type `t` names, resolved if it can
/// be: what a pointer made of it, or the item passed, calls.
fn item<'tcx>(tcx: TyCtxt<'tcx>, typing_env: ty::TypingEnv<'tcx>, t: Ty<'tcx>) -> Option<DefId> {
    match t.kind() {
        ty::FnDef(d, _) if ty::TypeVisitableExt::has_escaping_bound_vars(&t) => Some(*d),
        ty::FnDef(d, args) => match Instance::try_resolve(tcx, typing_env, *d, args.skip_binder()).ok().flatten() {
            Some(Instance { def: InstanceKind::Item(id), .. }) => Some(id),
            _ => Some(*d),
        },
        _ => None,
    }
}

/// The bodies to look at: `defs`' (with their index), and, for the
/// pointers they make, consts' and statics' bodies and functions'
/// promoted constants (a table of natives is one, `[NativeFn; 7]`, and
/// most are a promoted slice, `define_natives(o, &[("for", symbol_for as
/// NativeFn, 1), …])`).
fn bodies<'tcx>(
    tcx: TyCtxt<'tcx>,
    defs: &[DefId],
    index: &FxHashMap<DefId, usize>,
) -> Vec<(Option<usize>, &'tcx Body<'tcx>)> {
    let mut bodies: Vec<(Option<usize>, &Body<'tcx>)> =
        defs.iter().map(|&d| (index.get(&d).copied(), tcx.optimized_mir(d))).collect();
    for &d in tcx.mir_keys(()).iter() {
        let d = d.to_def_id();
        if matches!(tcx.def_kind(d), DefKind::Const | DefKind::AssocConst | DefKind::Static { .. })
            && tcx.is_mir_available(d)
        {
            bodies.push((None, tcx.mir_for_ctfe(d)));
        }
    }
    for &d in defs {
        bodies.extend(tcx.promoted_mir(d).iter().map(|p| (None, p)));
    }
    bodies
}

/// What each function pointer type (as [`ptr_key`] makes it) is made of
/// in the crate: the functions of `defs` and closures cast to it.
pub fn pointees<'tcx>(tcx: TyCtxt<'tcx>, defs: &[DefId]) -> FxHashMap<Ty<'tcx>, Vec<DefId>> {
    let index: FxHashMap<DefId, usize> = defs.iter().enumerate().map(|(i, &d)| (d, i)).collect();
    let mut out: FxHashMap<Ty<'tcx>, Vec<DefId>> = FxHashMap::default();
    for (_, body) in bodies(tcx, defs, &index) {
        let typing_env = body.typing_env(tcx);
        for data in body.basic_blocks.iter() {
            for s in &data.statements {
                if let StatementKind::Assign(b) = &s.kind
                    && let Rvalue::Cast(_, o, to) = &b.1
                    && to.is_fn_ptr()
                {
                    let ot = o.ty(body, tcx);
                    let made = match ot.kind() {
                        ty::Closure(c, _) => Some(*c),
                        _ => item(tcx, typing_env, ot),
                    };
                    if let Some(m) = made.filter(|m| index.contains_key(m)) {
                        let v = out.entry(ptr_key(tcx, *to)).or_default();
                        if !v.contains(&m) {
                            v.push(m);
                        }
                    }
                }
            }
        }
    }
    out
}

/// The unchecked cycles of `defs`' call graph, a line each: its
/// functions, sorted, separated by ` | `, and the fingerprint of its
/// unchecked edges in brackets (the key a review names), then a tab, one
/// of its shortest cycles, a tab and its edges (for the review).
pub fn cycles<'tcx>(tcx: TyCtxt<'tcx>, defs: &[DefId], path: &dyn Fn(DefId) -> String) -> Vec<String> {
    let index: FxHashMap<DefId, usize> = defs.iter().enumerate().map(|(i, &d)| (d, i)).collect();
    let checks: FxHashSet<DefId> =
        defs.iter().copied().filter(|&d| CHECKS.iter().any(|c| matches(c, &path(d)))).collect();
    let probes: FxHashSet<DefId> = checks.iter().copied().filter(|&d| PROBES.contains(&path(d).as_str())).collect();
    // What each function pointer type is made of.
    let mut reified: FxHashMap<Ty<'tcx>, Vec<usize>> = FxHashMap::default();
    // Each function's unchecked edges.
    let mut edges: Vec<Vec<To<'tcx>>> = (0..defs.len()).map(|_| Vec::new()).collect();
    // Each function's unchecked tail calls (`become`), which reuse its
    // frame: a cycle of them only doesn't grow the stack (the
    // interpreter's handlers dispatch so).
    let mut tails: Vec<Vec<To<'tcx>>> = (0..defs.len()).map(|_| Vec::new()).collect();
    for (at, body) in bodies(tcx, defs, &index) {
        let typing_env = body.typing_env(tcx);
        // The blocks reached from the entry with no check on the way (a
        // block ending in a check's call is reached, not what follows; a
        // probe's result tested, the branch where the stack is not low
        // is not): a call or closure in one of them unchecked, elsewhere
        // checked.
        // (One returning a `Result` checks where it was `Ok`: `guarded`.)
        let ends_in_check = |b: &BasicBlockData<'tcx>| match &b.terminator().kind {
            TerminatorKind::Call { func, destination, .. } => {
                matches!(callee(tcx, body, func), Some(To::Def(d)) if checks.contains(&d))
                    && starts(tcx, body, func, *destination, &checks, &probes).is_none()
            }
            _ => false,
        };
        let guarded = guarded_edges(tcx, body, &checks, &probes);
        let mut unchecked = vec![false; body.basic_blocks.len()];
        let mut work = vec![START_BLOCK];
        while let Some(bb) = work.pop() {
            if std::mem::replace(&mut unchecked[bb.index()], true) {
                continue;
            }
            let data = &body.basic_blocks[bb];
            if !ends_in_check(data) {
                work.extend(data.terminator().successors().filter(|&s| !guarded.contains(&(bb, s))));
            }
        }
        let checked = |bb: BasicBlock| !unchecked[bb.index()];
        // The closures passed to std's thread spawning: they run on a stack
        // of their own, no edge (an agent's thread runs a VM of its own).
        let spawns = |func: &Operand<'tcx>| match func.ty(body, tcx).kind() {
            ty::FnDef(d, _) => {
                let p = tcx.def_path_str(*d);
                p.starts_with("std::thread::") && p.rsplit("::").next().is_some_and(|f| f.starts_with("spawn"))
            }
            _ => false,
        };
        let spawned: FxHashSet<DefId> = body
            .basic_blocks
            .iter()
            .filter_map(|data| match &data.terminator().kind {
                TerminatorKind::Call { func, args, .. } if spawns(func) => Some(args),
                _ => None,
            })
            .flat_map(|args| args.iter().flat_map(|a| a.node.ty(body, tcx).walk().filter_map(|g| g.as_type())))
            .filter_map(|t| match t.kind() {
                ty::Closure(c, _) => Some(*c),
                _ => None,
            })
            .collect();
        for (bb, data) in body.basic_blocks.iter_enumerated() {
            if data.is_cleanup {
                continue;
            }
            for s in &data.statements {
                let StatementKind::Assign(b) = &s.kind else { continue };
                match &b.1 {
                    Rvalue::Aggregate(k, _) => {
                        if let (Some(at), AggregateKind::Closure(c, _)) = (at, &**k)
                            && !checked(bb)
                            && !spawned.contains(c)
                        {
                            edges[at].push(To::Def(*c));
                        }
                    }
                    Rvalue::Cast(_, o, to) if to.is_fn_ptr() => {
                        let ot = o.ty(body, tcx);
                        let made = match ot.kind() {
                            ty::Closure(c, _) => Some(*c),
                            _ => item(tcx, typing_env, ot),
                        };
                        if let Some(&m) = made.as_ref().and_then(|m| index.get(m)) {
                            reified.entry(ptr_key(tcx, *to)).or_default().push(m);
                        }
                    }
                    _ => {}
                }
            }
            let Some(at) = at else { continue };
            let (func, args) = match &data.terminator().kind {
                TerminatorKind::Call { func, args, .. } | TerminatorKind::TailCall { func, args, .. } => (func, args),
                _ => continue,
            };
            // A function item passed as a value: the callee may call it,
            // as `map(depth)` and `and_then(f)` do, or a generic function
            // of the crate's (whose `F::call` resolves to nothing), so the
            // passer does. Also when wrapped in the type of what is
            // passed (an iterator adapter's). (Not to a thread's spawning.)
            if !checked(bb) && !spawns(func) {
                for a in args.iter() {
                    for t in a.node.ty(body, tcx).walk().filter_map(|g| g.as_type()) {
                        if let Some(m) = item(tcx, typing_env, t) {
                            edges[at].push(To::Def(m));
                        }
                    }
                }
            }
            if let Some(to) = callee(tcx, body, func)
                && !checked(bb)
            {
                if matches!(data.terminator().kind, TerminatorKind::TailCall { .. }) {
                    tails[at].push(to);
                } else {
                    edges[at].push(to);
                }
            }
        }
    }
    let out_of: Vec<bool> = defs.iter().map(|d| checks.contains(d)).collect();
    let resolve = |edges: &[Vec<To<'tcx>>]| -> Vec<Vec<usize>> {
        edges
            .iter()
            .enumerate()
            .map(|(i, es)| {
                let mut cs: Vec<usize> = Vec::new();
                if !out_of[i] {
                    for e in es {
                        match e {
                            To::Def(d) => cs.extend(index.get(d)),
                            To::Ptr(t) => cs.extend(reified.get(t).into_iter().flatten()),
                        }
                    }
                }
                cs.retain(|&c| !out_of[c]);
                cs.sort_unstable();
                cs.dedup();
                cs
            })
            .collect()
    };
    // The calls that keep their caller's frame, and all.
    let grows = resolve(&edges);
    let calls: Vec<Vec<usize>> = grows
        .iter()
        .zip(resolve(&tails))
        .map(|(g, t)| {
            let mut cs: Vec<usize> = g.iter().copied().chain(t).collect();
            cs.sort_unstable();
            cs.dedup();
            cs
        })
        .collect();
    let mut out: Vec<String> = sccs(&calls)
        .into_iter()
        // (A component with a call keeping its frame has a cycle through
        // it, which grows the stack; one of tail calls only has none.)
        .filter(|s| {
            let within: FxHashSet<usize> = s.iter().copied().collect();
            s.iter().any(|&i| grows[i].iter().any(|c| within.contains(c)))
        })
        .map(|s| {
            // (A closure's number left out: it changes as its function does.)
            let mut names: Vec<String> = s.iter().map(|&i| unnumbered(&path(defs[i]))).collect();
            names.sort();
            names.dedup();
            // Its unchecked edges: a new one is a new cycle in it, maybe
            // unbounded, which its review didn't see. Its closures
            // told apart, by their rank among their parent's.
            let label: FxHashMap<usize, String> =
                s.iter().copied().zip(ranked(&s.iter().map(|&i| path(defs[i])).collect::<Vec<_>>())).collect();
            let mut inner: Vec<String> = s
                .iter()
                .flat_map(|&i| {
                    let label = &label;
                    calls[i]
                        .iter()
                        .filter(|c| label.contains_key(c))
                        .map(move |&c| format!("{} → {}", label[&i], label[&c]))
                })
                .collect();
            inner.sort();
            inner.dedup();
            let example: Vec<String> = example(&calls, &s).iter().map(|&i| path(defs[i])).collect();
            format!(
                "{} [{:08x}]\t{}\t{}",
                names.join(" | "),
                fingerprint(&inner),
                example.join(" → "),
                inner.join(", ")
            )
        })
        .collect();
    out.sort();
    out
}

/// A component's unchecked edges, hashed (FNV-1a, folded to 32 bits):
/// the same on every run and toolchain.
fn fingerprint(edges: &[String]) -> u32 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for e in edges {
        for b in e.bytes().chain([b'\n']) {
            h = (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    (h ^ (h >> 32)) as u32
}

/// `path` without its closures' numbers (`{closure#3}`: `{closure}`).
fn unnumbered(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    let mut rest = path;
    while let Some(k) = rest.find("{closure#") {
        out.push_str(&rest[..k]);
        out.push_str("{closure}");
        rest = &rest[k..];
        rest = &rest[rest.find('}').map_or(rest.len(), |e| e + 1)..];
    }
    out.push_str(rest);
    out
}

/// A component's `paths`, each closure's number replaced by its rank
/// among the closures of its parent (the path before it) in the
/// component, `{closure~0}`, `{closure~1}`, or left out if it is its
/// parent's only one there (`{closure}`). So two closures of a function
/// are told apart (`a → b` and `a → a` differ), but not by their
/// numbers, which change when a closure outside the component comes or
/// goes before them: a component's key changes when its closures' edges
/// do, or when its closures change order.
fn ranked(paths: &[String]) -> Vec<String> {
    // Each path's pieces: the text before a closure, and its number.
    let split = |p: &str| -> Vec<(usize, u32)> {
        let mut out = Vec::new();
        let mut at = 0;
        while let Some(k) = p[at..].find("{closure#") {
            let k = at + k;
            let digits = &p[k + "{closure#".len()..];
            let end = digits.find('}').unwrap_or(digits.len());
            if let Ok(n) = digits[..end].parse::<u32>() {
                out.push((k, n));
            }
            at = k + 1;
        }
        out
    };
    let mut siblings: FxHashMap<&str, Vec<u32>> = FxHashMap::default();
    for p in paths {
        for (k, n) in split(p) {
            siblings.entry(&p[..k]).or_default().push(n);
        }
    }
    for ns in siblings.values_mut() {
        ns.sort_unstable();
        ns.dedup();
    }
    paths
        .iter()
        .map(|p| {
            let mut out = String::with_capacity(p.len());
            let mut from = 0;
            for (k, n) in split(p) {
                out.push_str(&p[from..k]);
                let ns = &siblings[&p[..k]];
                if ns.len() == 1 {
                    out.push_str("{closure}");
                } else {
                    out.push_str(&format!("{{closure~{}}}", ns.binary_search(&n).unwrap_or(0)));
                }
                from = k + p[k..].find('}').map_or(p.len() - k, |e| e + 1);
            }
            out.push_str(&p[from..]);
            out
        })
        .collect()
}

/// A shortest cycle through the first node of component `s`, the node
/// again at its end (breadth first, within `s`).
fn example(calls: &[Vec<usize>], s: &[usize]) -> Vec<usize> {
    let within: FxHashSet<usize> = s.iter().copied().collect();
    let v = s[0];
    let mut from: FxHashMap<usize, usize> = FxHashMap::default();
    let mut queue = std::collections::VecDeque::from([v]);
    while let Some(u) = queue.pop_front() {
        for &w in &calls[u] {
            if !within.contains(&w) {
                continue;
            }
            if w == v {
                let mut path = vec![v];
                let mut at = u;
                while at != v {
                    path.push(at);
                    at = from[&at];
                }
                path.push(v);
                path.reverse();
                return path;
            }
            if let std::collections::hash_map::Entry::Vacant(e) = from.entry(w) {
                e.insert(u);
                queue.push_back(w);
            }
        }
    }
    vec![v]
}

/// The strongly connected components of graph `calls` (Tarjan's, with an
/// explicit stack: a component of thousands of functions would recurse
/// as deep).
fn sccs(calls: &[Vec<usize>]) -> Vec<Vec<usize>> {
    let n = calls.len();
    let (mut index, mut low) = (vec![usize::MAX; n], vec![0; n]);
    let mut on = vec![false; n];
    let (mut stack, mut out, mut next) = (Vec::new(), Vec::new(), 0);
    for root in 0..n {
        if index[root] != usize::MAX {
            continue;
        }
        // (A node and the next of its edges to follow.)
        let mut work = vec![(root, 0)];
        index[root] = next;
        low[root] = next;
        next += 1;
        stack.push(root);
        on[root] = true;
        while let Some(&mut (v, ref mut e)) = work.last_mut() {
            if let Some(&w) = calls[v].get(*e) {
                *e += 1;
                if index[w] == usize::MAX {
                    index[w] = next;
                    low[w] = next;
                    next += 1;
                    stack.push(w);
                    on[w] = true;
                    work.push((w, 0));
                } else if on[w] {
                    low[v] = low[v].min(index[w]);
                }
                continue;
            }
            work.pop();
            if let Some(&(u, _)) = work.last() {
                low[u] = low[u].min(low[v]);
            }
            if low[v] == index[v] {
                let mut s = Vec::new();
                loop {
                    let w = stack.pop().unwrap();
                    on[w] = false;
                    s.push(w);
                    if w == v {
                        break;
                    }
                }
                out.push(s);
            }
        }
    }
    out
}
