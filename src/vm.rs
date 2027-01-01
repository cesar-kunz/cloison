//! The VM: loaded code, intrinsics, and the runtime behind the interpreter's
//! slow paths (inline-cache misses, allocation, calls to natives).
//!
//! The interpreter reaches it through each frame's header (see
//! `src/interp.rs`), which holds the frame's [`Code`] and the `Vm`.

use crate::brand::{Args, Fresh};
use crate::object::Obj;
use crate::raw::{Live, ObjectPtr};
use std::cell::{Cell, RefCell, UnsafeCell};
// FxHash: interning the builtins' names at startup was mostly SipHash.
use crate::jit::{HashMap, HashSet};
use std::fmt;
use std::sync::{
    Arc,
    atomic::{AtomicU32, Ordering},
};

/// Requests coalesce until the VM thread polls. Termination takes priority.
pub mod interrupt {
    /// Ask the owner thread to run its interrupt callback.
    pub const INTERRUPT: u32 = 1;
    /// Stop execution, including a cleanup already in progress.
    pub const TERMINATE: u32 = 2;
}

/// Per-VM exit record and thread-safe interrupt word, kept adjacent in one
/// 8-byte aligned cell so direct calls check both with a single 64-bit compare
/// against `-1` (`NO_EXIT` and no bits requested) and compiled back edges poll
/// `bits` at `[ctx + 4]` without loading an immediate.
#[derive(Debug)]
#[repr(C, align(8))]
pub(crate) struct InterruptCell {
    /// Exit record written by compiled code on the VM's owner thread.
    /// `AtomicU32` so [`InterruptHandle`] is `Send + Sync` without `unsafe`.
    pub(crate) exit: AtomicU32,
    /// Inverted coalesced request bits: `u32::MAX` when idle; requesting bits
    /// clears them (`fetch_and(!bits)`).
    pub(crate) bits: AtomicU32,
}

const _: () = {
    assert!(std::mem::align_of::<InterruptCell>() >= 8);
    assert!(std::mem::offset_of!(InterruptCell, exit) == 0);
    assert!(std::mem::offset_of!(InterruptCell, bits) == 4);
};

/// A thread-safe handle to request an interrupt or termination on a [`Vm`].
///
/// Obtained from [`Vm::interrupt_handle`]. Holds only atomic words (no heap
/// cells), so it is `Send + Sync + Clone` and harmless to call after the VM
/// has been dropped.
///
/// Interrupts are observed at JavaScript execution entries, loop back edges,
/// proper tail calls, promise job draining, and blocking waits (`Atomics.wait`,
/// `$262.agent.sleep`, and async-waiter idling poll at a 10 ms wakeup cadence).
/// Native loops with no JavaScript back edge (such as regular-expression
/// backtracking or large built-ins) are not interruptible mid-operation.
#[derive(Clone, Debug)]
pub struct InterruptHandle(pub(crate) Arc<InterruptCell>);

impl InterruptHandle {
    pub(crate) fn new() -> Self {
        Self(Arc::new(InterruptCell { exit: AtomicU32::new(u32::MAX), bits: AtomicU32::new(u32::MAX) }))
    }

    /// Request one or both [`interrupt`] actions.
    pub fn request(&self, bits: u32) {
        self.0.bits.fetch_and(!(bits & (interrupt::INTERRUPT | interrupt::TERMINATE)), Ordering::Release);
    }

    /// Request uncatchable termination of execution on the VM.
    pub fn terminate(&self) {
        self.request(interrupt::TERMINATE);
    }

    /// Clear any pending interrupt or termination request that has not yet
    /// been observed by the VM thread.
    pub fn clear(&self) {
        self.0.bits.store(u32::MAX, Ordering::Release);
    }
}

impl Vm {
    /// A thread-safe handle that can request an interrupt or termination on
    /// this VM from another thread.
    ///
    /// Interrupts are observed at JavaScript execution entries, loop back
    /// edges, proper tail calls, promise job draining, and blocking waits
    /// (`Atomics.wait` and idle waits wake every 10 ms to poll). Native loops
    /// with no JavaScript back edge (such as regular-expression backtracking
    /// or large built-ins) are not interruptible mid-operation.
    pub fn interrupt_handle(&self) -> InterruptHandle {
        self.interrupt.clone()
    }

    /// Run on the VM thread for a soft interrupt (`interrupt::INTERRUPT`).
    /// Return `true` to continue execution, or `false` to terminate it.
    /// Without a callback, a soft interrupt terminates execution too.
    pub fn set_interrupt_callback(&mut self, callback: impl FnMut() -> bool + 'static) {
        self.interrupt_callback = Some(Box::new(callback));
    }

    /// Remove any callback installed with
    /// [`set_interrupt_callback`](Self::set_interrupt_callback).
    pub fn clear_interrupt_callback(&mut self) {
        self.interrupt_callback = None;
    }

    /// Clear any pending interrupt or termination request that has not yet
    /// been observed by the VM thread. Does not clear an already-active
    /// termination (see [`clear_termination`](Self::clear_termination)).
    pub fn clear_interrupt(&mut self) {
        self.interrupt.clear();
    }

    /// Whether execution has been terminated. Sticky until
    /// [`clear_termination`](Self::clear_termination) is called; teardown
    /// operations such as [`collect_garbage`](Self::collect_garbage) and
    /// host-data inspection remain available.
    pub fn terminated(&self) -> bool {
        self.terminating
    }

    /// Clear a sticky termination state so this VM can execute new scripts and
    /// host operations again.
    ///
    /// Fails if the VM is [`poisoned`](Self::poisoned) or if JavaScript or
    /// promise job execution is currently active (for example, from a host
    /// callback running inside a `finally` cleanup). Clears any pending
    /// interrupt request bits, stale error state, queued promise jobs, and
    /// outstanding `Atomics.waitAsync` waiters.
    pub fn clear_termination(&mut self) -> Result<()> {
        assert_eq!(self.heap.gc.in_finalize, 0, "VM operation inside a host finalizer");
        self.check_poisoned()?;
        if self.running() || self.in_js || self.draining_jobs {
            return Err(Error::type_error("Cannot clear termination while JavaScript is running"));
        }
        self.terminating = false;
        self.interrupt.clear();
        self.error = None;
        self.host_error = None;
        self.cleanup_frames.clear();
        crate::promise::clear_jobs(self);
        crate::shared::clear_waiters(self);
        Ok(())
    }

    pub(crate) fn poll_interrupt(&mut self) -> Result<()> {
        if self.interrupt.0.bits.load(Ordering::Relaxed) != u32::MAX {
            let bits = !self.interrupt.0.bits.swap(u32::MAX, Ordering::Acquire);
            if bits == 0 {
                return Ok(());
            }
            if bits & interrupt::TERMINATE != 0 || !self.interrupt_callback.as_mut().is_some_and(|f| f()) {
                self.terminating = true;
                self.termination_epoch = self.termination_epoch.wrapping_add(1);
                return Err(Error::termination());
            }
        }
        Ok(())
    }

    pub(crate) fn cleanup_handler(&self, regs: *mut Value) -> Option<u32> {
        let key = regs as usize;
        self.cleanup_frames.iter().rev().find_map(|&(f, h)| (f == key).then_some(h))
    }

    pub(crate) fn set_cleanup_handler(&mut self, regs: *mut Value, target: u32) {
        let key = regs as usize;
        if let Some(last) = self.cleanup_frames.last_mut().filter(|e| e.0 == key) {
            last.1 = target;
        } else {
            self.cleanup_frames.push((key, target));
        }
    }

    pub(crate) fn pop_cleanup_handler(&mut self, regs: *mut Value) {
        let key = regs as usize;
        if let Some(pos) = self.cleanup_frames.iter().rposition(|&(f, _)| f == key) {
            self.cleanup_frames.remove(pos);
        }
    }

    pub(crate) fn is_cleanup_handler(&self, handler: u32) -> bool {
        let top = self.interp_top;
        !top.is_null() && self.cleanup_handler(top) == Some(handler)
    }
}

use crate::asm::Module;
use crate::heap::Heap;
use crate::object::{
    ACCESSOR, Atom, Class, DELETED, DONT_DELETE, DONT_ENUM, FieldCell, FieldType, Object, PROTOTYPE, READ_ONLY, Shape,
    Slots, as_object, field_fits, object_value,
};
use crate::value::Value;

/// How the host answers the engine's module requests
/// ([`Vm::set_module_loader`]): where a specifier points, and what is
/// there.
///
/// Neither method is given the VM, and that is the point: resolving and
/// reading happen while the engine is building a module graph, and a
/// host that could run JavaScript there would be mutating the graph
/// under the algorithms walking it. A host that must do real work --
/// fetch over a network, await a cache -- does it before the engine
/// asks, and answers from what it has.
///
/// ```
/// use std::{collections::HashMap, rc::Rc};
/// struct InMemory(HashMap<String, String>);
/// impl cloison::vm::ModuleLoader for InMemory {
///     fn resolve(&self, _: &str, specifier: &str) -> Result<String, String> {
///         if self.0.contains_key(specifier) {
///             Ok(specifier.to_string())
///         } else {
///             Err(format!("no module named {specifier}"))
///         }
///     }
///     fn load(&self, key: &str) -> Result<Vec<u8>, String> {
///         Ok(self.0[key].clone().into_bytes())
///     }
/// }
///
/// let mut vm = cloison::vm::Vm::new();
/// let mut files = HashMap::new();
/// files.insert("main.js".to_string(), "import { n } from 'dep.js'; globalThis.out = n".to_string());
/// files.insert("dep.js".to_string(), "export const n = 7".to_string());
/// vm.set_module_loader(Rc::new(InMemory(files)));
/// vm.run_module("main.js").expect("the graph");
/// let got = vm.with_handles(|s| {
///     let g = s.global_object();
///     let k = s.intern("out");
///     let v = s.get(g, k).expect("out");
///     s.display(v)
/// });
/// assert_eq!(got, "7");
/// ```
pub trait ModuleLoader {
    /// The key `specifier` names, as written in `referrer` (the key of
    /// the module importing it, or the script's path). The key is the
    /// host's own: a URL, a path, anything it can read back. Returning
    /// an error refuses the import, which is how a host confines
    /// `import()` to a tree of its choosing.
    fn resolve(&self, referrer: &str, specifier: &str) -> std::result::Result<String, String>;

    /// The bytes at `key`, which [`ModuleLoader::resolve`] gave. A
    /// JavaScript or JSON module's are read as UTF-8, lossily, as the
    /// filesystem loader reads a file.
    fn load(&self, key: &str) -> std::result::Result<Vec<u8>, String>;
}

/// A JS exception, unsupported feature or termination. Only a thrown
/// exception carries a JavaScript value. See [`Error::is_terminated`].
///
/// The value is raw: no operation takes it. [`Vm::uncaught_message`] is
/// what reads it, and only for the error of the VM's last run or
/// operation, which the third field tells: the VM's tag as it handed the
/// error to the host (see [`Local`]), 0 within the VM.
#[derive(Clone, Debug)]
pub struct Error(pub String, pub Option<Value>, pub(crate) u64);

impl PartialEq for Error {
    /// The same message and value thrown, whichever run threw it.
    fn eq(&self, other: &Error) -> bool {
        self.0 == other.0 && self.1 == other.1
    }
}

impl Eq for Error {}

/// How running a module failed (see [`Vm::run_module`]).
#[derive(Debug)]
pub enum ModuleError {
    /// Before it ran: a syntax error, an import that can't be resolved.
    Early(String),
    /// What it threw.
    Thrown(Error),
}

impl Error {
    pub(crate) fn termination() -> Self {
        Self("Execution terminated".into(), None, u64::MAX)
    }

    /// Execution stopped without throwing a JavaScript value.
    pub fn is_terminated(&self) -> bool {
        self.2 == u64::MAX && self.1.is_none()
    }

    pub fn type_error(m: impl fmt::Display) -> Error {
        Error(format!("TypeError: {m}"), None, 0)
    }
    pub fn reference_error(m: impl fmt::Display) -> Error {
        Error(format!("ReferenceError: {m}"), None, 0)
    }
    pub fn new_syntax(m: impl fmt::Display) -> Error {
        Error(format!("SyntaxError: {m}"), None, 0)
    }
    pub fn range_error(m: impl fmt::Display) -> Error {
        Error(format!("RangeError: {m}"), None, 0)
    }
    pub fn unsupported(m: impl fmt::Display) -> Error {
        Error(format!("unsupported: {m}"), None, 0)
    }
    /// `throw v`. (No heap object moves or is freed while it's held.) Its
    /// message is [`shown`]: a long string thrown isn't flattened nor
    /// copied whole for a `catch` that needs only the value
    /// ([`Vm::uncaught_message`] shows it whole).
    pub(crate) fn thrown(v: Value) -> Error {
        Error(shown(v), Some(v), 0)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

pub use crate::layout::Upvalue;

/// A [`Vm::lookup`] result for receivers of shape `shape` and property
/// `name`: the receiver's own slot `slot` (`holder` null), which its shape
/// alone fixes; or, while no prototype changes (`epoch`, the VM's
/// `proto_epoch` then), prototype `holder`'s slot, or none (`holder`
/// `PROTO_NONE`). Shapes never change their keys (a change is a new shape)
/// nor go away, so an entry is never another shape's. (V8's megamorphic
/// stub cache, for the runtime's lookups: TypeScript's syntax tree nodes,
/// of many shapes, read by name through it.)
#[derive(Clone, Copy)]
pub(crate) struct LookupEntry {
    shape: *const crate::object::Shape,
    name: u32,
    epoch: u32,
    holder: *mut Object,
    slot: u32,
}

impl LookupEntry {
    const EMPTY: LookupEntry =
        LookupEntry { shape: std::ptr::null(), name: 0, epoch: 0, holder: std::ptr::null_mut(), slot: 0 };
}

use crate::layout::{MEGAS, MegaEntry, MegaStore, mega_index, mega_pair};

/// [`LookupEntry::holder`] of a property no object on the chain has.
const PROTO_NONE: *mut Object = std::ptr::dangling_mut::<Object>();
/// Entries of `Vm::lookups` (a power of two).
const LOOKUPS: usize = 4096;

#[inline(always)]
fn lookup_index(shape: *const crate::object::Shape, name: Atom) -> usize {
    ((shape as usize >> 4) ^ (name.0 as usize).wrapping_mul(0x9E37_79B1)) & (LOOKUPS - 1)
}

/// The TypeError of a call or `new` of `f`, which isn't `what`. Out of
/// line (see `Vm::call_in_realm`).
#[cold]
#[inline(never)]
fn not_callable(f: Value, what: &str) -> Error {
    Error::type_error(format!("{} is not {what}", shown(f)))
}

/// A function implemented in Rust: `(vm, this, args)`.
pub type NativeFn = fn(&mut Vm, Value, crate::brand::Args<'_>) -> Result<Value>;

/// One way of an inline-cache slot. A load hits when the receiver's shape is `shape`:
/// the value is at `loc` in the receiver, or, if `holder` is set, in that
/// prototype, provided no prototype has changed shape since (`epoch`). A
/// store hits on `shape` too, and moves the object to `new_shape` first if
/// set (a cached transition, always to an in-object slot), provided no
/// prototype has changed shape since (`epoch`: one may have gained a setter
/// or a read-only property of that name). For a store,
/// `holder` is instead the field's type, encoded by [`FieldType::encode`]:
/// the stored value must fit it, or the store takes the slow path, which
/// generalizes it. 32 bytes, so
/// indexing is a shift; the property name is kept apart, in
/// [`Code::ic_names`], as only misses need it.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct Ic {
    pub shape: *const Shape,
    pub holder: *mut Object,
    pub new_shape: *const Shape,
    pub loc: i32,
    pub epoch: u32,
}

const _: () = assert!(size_of::<Ic>() == 32);

/// Ways per inline-cache slot: a property access caches up to this many
/// receiver shapes (it is polymorphic), the first in way 0, which the
/// interpreter's hit path checks; a miss there checks the others before
/// the lookup. Other instructions use way 0 only. 128 bytes, so indexing
/// is a shift.
pub const IC_WAYS: usize = 4;

/// What a [`MegaEntry`] of a property its receivers lack points at:
/// `undefined`, read as a prototype's slot is (while the epoch holds).
static ABSENT: u64 = Value::UNDEFINED.to_bits();

/// An entry of [`Vm::interp_megas`]: receivers of `shape` have own data
/// property `name` at `loc`.
#[derive(Clone, Copy)]
pub(crate) struct InterpMega {
    pub(crate) shape: *const Shape,
    pub(crate) name: u32,
    pub(crate) loc: i32,
}

impl InterpMega {
    const EMPTY: InterpMega = InterpMega { shape: std::ptr::null(), name: 0, loc: 0 };
}

pub(crate) const INTERP_MEGAS: usize = 4096;

/// An entry of [`Vm::typed_lengths`]: typed arrays of `shape` have no own
/// `length`, and their prototypes reach %TypedArray%.prototype's builtin
/// getter in `holder` with no slotless `length` before it (no proxy
/// either), while the prototype epoch is `epoch`. Each prototype on the
/// way is one (`make_prototype`), so a change to its properties bumps the
/// epoch; the getter's slot is relied on (`relied_slots`), so redefining
/// it does too. As `symbol::protector`.
#[derive(Clone, Copy)]
struct TypedLength {
    shape: *const Shape,
    holder: *mut Object,
    epoch: u32,
}

impl TypedLength {
    const EMPTY: TypedLength = TypedLength { shape: std::ptr::null(), holder: std::ptr::null_mut(), epoch: 0 };
}

const TYPED_LENGTHS: usize = 16;

#[inline(always)]
fn typed_length_index(s: *const Shape) -> usize {
    let a = s as usize;
    (a >> 6 ^ a >> 12) % TYPED_LENGTHS
}

/// [`Vm::interp_megas`]' entry for `shape` and `name`.
#[inline(always)]
pub(crate) fn interp_mega_index(shape: *const Shape, name: u32) -> usize {
    ((shape as u64 ^ (name as u64) << 32).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - INTERP_MEGAS.trailing_zeros()))
        as usize
}

/// An elements' type code (`Shape::elems_code`) that no value fits.
pub use crate::layout::NO_ELEMENTS;

/// Record in keyed-access cache `ic` that it met `o`'s bytes (a string's,
/// a typed array's or a buffer's: `BYTES_LOC`), and for the JIT a typed
/// array's element kind plus one in `epoch` (`u32::MAX` once two kinds or
/// anything else came). A cache holding a shape keeps it.
/// (`ic`, a cache slot of a live code's, and `o` trusted live, see `raw`.)
pub(crate) fn note_bytes(ic: *mut Ic, o: Obj) {
    unsafe {
        // (A BigInt kind's as anything else's: its loads allocate.)
        let kind = if o.class() == Class::TypedArray && crate::object::TypedKind::from_u8(o.kind()).compiled() {
            o.kind() as u32 + 1
        } else {
            u32::MAX
        };
        if (*ic).shape.is_null() && ((*ic).loc != BYTES_LOC || (*ic).epoch != kind) {
            let epoch = if (*ic).loc != BYTES_LOC { kind } else { u32::MAX };
            *ic = Ic { loc: BYTES_LOC, epoch, ..Ic::EMPTY };
        }
    }
}

/// A property key: an element index or a name.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum Key {
    Index(u32),
    Name(Atom),
}

/// `Ic::loc` of a call's cache whose callees are what `f.call(…)` called,
/// `f` being `Function.prototype.call` (see `interp::unwrap_call`): the JIT
/// compiles such a call as a call of them.
pub const VIA_CALL: i32 = 1;

/// `Ic::loc` of a `GetNamed` that read an array's `length`.
pub const LENGTH_LOC: i32 = i32::MIN;
/// The most elements an array keeps dense: past it, it is far (see
/// `far`).
pub(crate) const MAX_ELEMENTS: usize = 1 << 28;

/// An atom's `Vm::atom_used` once `Vm::intern` gave it: kept for good.
const PINNED_ATOM: u32 = u32::MAX;

/// The most object keys `Vm::key_cache` holds.
pub(crate) const KEY_CACHE: usize = 32;

/// How far past twice its elements' length an integer key of an object
/// that isn't an array makes it sparse (see `object::SPARSE`).
pub(crate) const SPARSE_GAP: usize = 1024;
/// `Ic::loc` of a `GetKeyed` that read a typed array's, a buffer's or a
/// string's elements (no shape: the interpreter's hit path never takes it;
/// compiled code reads them through the runtime).
pub const BYTES_LOC: i32 = i32::MIN + 1;
/// `Ic::loc` of a `SetKeyed` that stored at an array's length, growing it
/// (`a[a.length] = v`): the JIT compiles it to append (`jit::Prop::Append`).
pub const APPEND_LOC: i32 = i32::MIN + 2;
/// `Ic::loc` of a named access that found an accessor property in a
/// prototype, `holder`: each way's `new_shape` is a receiver's shape (way
/// 0's null once more came than there are ways), `epoch` the prototype
/// epoch. No shape, so the interpreter's hit path never takes it; the JIT
/// inlines the getter or setter (`jit::Lowering::accessor`).
pub const ACCESSOR_LOC: i32 = i32::MIN + 3;
const _: fn(u64, Value) -> bool = field_fits;

/// The first `new` of `code` returned: shrink the capacity of its objects'
/// shapes, all reached from its private root, to the most properties one
/// has (at least 1), and give later objects that. Every
/// slot of those objects is in the object (they had room for more), below
/// that count, so it stays where it is.
fn settle(code: &Code) {
    let root = code.ctor_shape.get();
    if root.is_null() {
        return;
    }
    // Exactly the most properties any has: objects that get more later
    // keep those out of line, but every object is smaller (with no
    // collector, memory is fresh pages the kernel zeroes).
    code.ctor_capacity.set(shrink_root(root));
}

/// Objects a shared constructor (`Code::ctor_shared`) makes with a
/// prototype before their capacity settles (see [`CtorProto`]).
const SLACK_OBJECTS: u32 = 8;

/// Entries of [`Vm::ctor_cache`] (a power of two).
const CTOR_CACHE: usize = 64;

/// Slack tracking for the objects a shared constructor makes with one
/// prototype: as `Code`'s (see [`settle`]), but settled once
/// [`SLACK_OBJECTS`] have been made, so it counts the properties they got
/// after their constructor too (Raytrace's `IntersectionInfo`, whose
/// `intersect` adds five).
pub(crate) struct CtorProto {
    /// The capacity to give objects ([`MAX_INLINE_CAPACITY`] until settled).
    pub(crate) cap: Cell<u32>,
    /// The root shape last used.
    root: Cell<*const Shape>,
    /// Objects made, up to [`SLACK_OBJECTS`].
    made: Cell<u32>,
}

impl CtorProto {
    pub(crate) fn settled(&self) -> bool {
        self.made.get() >= SLACK_OBJECTS
    }
}

/// Shrink the capacity of the shapes reached from `root` to the most
/// properties one has (at least 1); that capacity.
fn shrink_root(root: *const Shape) -> u32 {
    // (By a worklist, not a call a shape: a constructor adding a property
    // a statement makes a chain of transitions as long as its body, past
    // the native stack. `f`'s order doesn't matter.)
    fn walk(root: *const Shape, f: &mut dyn FnMut(&Shape)) {
        let mut work = vec![root];
        while let Some(s) = work.pop() {
            let s = s.live();
            f(s);
            work.extend(s.transitions.borrow().iter().map(|&(_, _, t)| t));
            work.extend(s.elem_transitions.borrow().iter().map(|&(_, t)| t));
        }
    }
    let mut most = 1;
    walk(root, &mut |s| most = most.max(s.keys().len() as u32));
    if most < root.live().capacity.get() {
        walk(root, &mut |s| s.capacity.set(most));
    }
    root.live().capacity.get()
}

/// `v` as stored in a field of type `ft`: in one typed `Num`, an int32 as
/// a double (see `FieldType::Num`).
#[inline(always)]
pub(crate) fn as_field(ft: FieldType, v: Value) -> Value {
    if ft == FieldType::Num && v.is_int32() { Value::from_f64(v.as_i32_unchecked() as f64) } else { v }
}

/// Cache `e` in the slot whose way 0 is at `ic`: in the way caching its
/// shape if one does (it may be stale: a field generalized since, or a
/// prototype changed), else in the first free way. With every way taken
/// (the site is megamorphic), `e` replaces way 0, and the result is true.
#[inline(always)]
unsafe fn install(ic: *mut Ic, e: Ic) -> bool {
    unsafe {
        // (Nor a dictionary shape, changed in place: see `Shape::dictionary`.)
        if !e.shape.is_null() && e.shape.live().dictionary {
            return false;
        }
        for k in 0..IC_WAYS {
            let w = &mut *ic.add(k);
            if w.shape.is_null() || w.shape == e.shape {
                *w = e;
                return false;
            }
        }
        *ic = e;
        true
    }
}

/// Record in named-access cache `ic` that a receiver of shape `shape` found
/// an accessor in prototype `holder` (see [`ACCESSOR_LOC`]), unless the
/// cache holds shapes.
/// (`ic`, a cache slot of a live code's, trusted live, see `raw`.)
fn note_accessor(ic: *mut Ic, shape: *const Shape, holder: Obj, epoch: u32) {
    unsafe {
        let ours = |w: &Ic| w.loc == ACCESSOR_LOC && w.epoch == epoch && w.holder == holder.ptr();
        if (*shape).dictionary || !(*ic).shape.is_null() || ours(&*ic) && (*ic).new_shape.is_null() {
            return;
        }
        let e = Ic { holder: holder.ptr(), new_shape: shape, loc: ACCESSOR_LOC, epoch, ..Ic::EMPTY };
        if !ours(&*ic) {
            for k in 0..IC_WAYS {
                *ic.add(k) = Ic::EMPTY;
            }
            *ic = e;
            return;
        }
        for k in 0..IC_WAYS {
            let w = &mut *ic.add(k);
            if w.new_shape == shape && ours(w) {
                return;
            }
            if !ours(w) {
                *w = e;
                return;
            }
        }
        (*ic).new_shape = std::ptr::null();
    }
}

/// Before a global load's miss: its cache's first way made free, where
/// `install` then puts the global object's current shape. The interpreter's
/// hit path and the JIT read only that way (there is one global object);
/// left holding a shape the global had before, it sent the shape it has now
/// to the second way, and every load after that missed.
unsafe fn global_way(code: &Code, ic: u32) {
    unsafe { (*code.ic(ic).0).shape = std::ptr::null() }
}

impl Ic {
    pub(crate) const EMPTY: Ic =
        Ic { shape: std::ptr::null(), holder: std::ptr::null_mut(), new_shape: std::ptr::null(), loc: 0, epoch: 0 };
}

/// Over the process: functions loaded with bytecode (compiled up front or
/// at their first call), their bytecode's bytes, and functions loaded as
/// stubs not compiled yet (`cloison` prints them with `CLOISON_SIZES` set).
pub static FUNCTIONS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static BYTECODE_BYTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static STUBS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Entries of [`Vm::short_strings`], and the longest string kept there.
const SHORT_STRINGS: usize = 1024;
const SHORT_STRING_UNITS: usize = 32;

/// Entries of [`Vm::split_cache`], and the most pieces kept in one.
pub(crate) const SPLIT_CACHE: usize = 64;
pub(crate) const SPLIT_CACHE_PIECES: usize = 256;

/// Maximum interpreter back edges between interrupt polls. When the
/// configured tiering threshold (`Vm::frame_budget`) exceeds this slice,
/// `Code::osr_remaining` tracks the rest so OSR still triggers at the
/// configured threshold.
pub(crate) const POLL_BACK_EDGES: i64 = 4096;

/// A function's code, shared by its closures.
pub struct Code {
    pub(crate) osr_enabled: bool,
    pub name: String,
    /// Where it starts in its source, 1-based line and column, for
    /// `CLOISON_JIT_LOG` (see `asm::FunctionDef::line`).
    pub line: u32,
    pub col: u32,
    pub bytecode: Vec<u8>,
    pub nparams: u32,
    /// Its `length` property.
    pub length: u32,
    /// 0: an ordinary function; 1: an arrow function or a method (no
    /// constructor); 2: a class constructor (which only `new` calls); 3:
    /// a derived class's; 4: a generator function; 5: an async function;
    /// 6: an async generator function.
    pub kind: u8,
    /// Its code starts with `LdaNewTarget`.
    pub uses_new_target: bool,
    /// Its code has `LdaCallee` (a named function expression's own name):
    /// compiled, it reads its function from its frame's header (see
    /// `jit::reads_func`).
    pub(crate) uses_callee: bool,
    /// Its code finds its arguments through its frame's header
    /// (`interp::frame_args`, from the caller's call instruction): it makes
    /// `arguments` or a rest parameter, or passes its arguments on (see
    /// `interp::tail_callee`).
    pub frame_args: bool,
    /// It passes its arguments on (`CallApplyArguments`).
    pub forwards_args: bool,
    /// Its source text (see `asm::FunctionDef::text`, [`Code::text_units`]).
    pub(crate) text: Option<(std::rc::Rc<str>, u32, u32)>,
    /// Register count, `r0` (`this`) and the parameters included.
    pub nregs: u32,
    /// Its inline caches, one slot per `ic_names` entry, made when first
    /// asked for (see [`Code::ics`]): most functions loaded never run. A
    /// script's are dropped once it has run (see [`Code::release`]).
    // gc: via ics_cell, made_ics; root mark_ic_holders, each_root_slot; cleared weak_kept, release; kept
    //     free_zombies
    ics: UnsafeCell<std::cell::OnceCell<Box<[UnsafeCell<[Ic; IC_WAYS]>]>>>,
    /// The property name of each inline-cache slot.
    // gc: kept prune_atoms
    pub ic_names: Box<[Atom]>,
    /// The `SetNamed` slots that define their property, an object
    /// literal's: what a prototype's setter or read-only property of the
    /// name doesn't change (see `Vm::set_named_miss`).
    pub define_ics: Box<[u32]>,
    /// The nested functions, by `CreateClosure` operand.
    // gc: pruned condemn_codes
    pub closures: Vec<*const Code>,
    /// `LdaConstant`'s values.
    // gc: root mark_code_refs, each_root_slot
    pub constants: Box<[Value]>,
    /// Exception handlers (see `FunctionDef::handlers`). A function with
    /// any runs only in the interpreter, which unwinds into them
    /// (`interp::unwind`): it isn't compiled, inlined or called directly.
    pub handlers: Box<[(u32, u32, u32)]>,
    /// See `FunctionDef::compound_keys`.
    pub compound_keys: Box<[(u32, u32)]>,
    /// Where its upvalues come from (see `FunctionDef::upvalues`).
    pub upvalues: Box<[(bool, u32)]>,
    /// Runs only in the interpreter: it has exception handlers or variables
    /// its nested functions use (frames the interpreter manages: unwinding,
    /// closing upvalues). (One with upvalues is compiled: see
    /// `jit::Prop::Upvalue`.)
    pub interpreted: bool,
    /// Interpreted only for its exception handlers: compiled code may
    /// still call it directly, an exception in its code unwinding from
    /// where it left, its handlers included (see `jit::direct_exit`).
    pub catches_only: bool,
    /// The function's own epoch: bumped when a field type its compiled
    /// code took generalizes (see `object::FieldCell`), or anything all
    /// compiled code may rely on changes (`Vm::bump_code_epoch`). Added to
    /// `Vm::field_epoch` for its entries; its code checks it after calls.
    pub field_deps: Cell<u32>,
    /// Inline-cache misses in this function's interpreted frames: the
    /// JIT waits for its feedback to settle before compiling it again
    /// (see `jit::VmState::cool`).
    pub ic_misses: Cell<u32>,
    // gc: rust (a Rust function)
    pub native: Option<NativeFn>,
    /// The host's callback, for a function the host made
    /// ([`Vm::host_function`]): `native` is then the trampoline that
    /// reads it here, through `Vm::callee`, and calls it with a context
    /// (see [`crate::cx`]).
    // gc: rust (a Rust function)
    pub(crate) host: Option<crate::cx::HostFn>,
    /// The data the host put on the function
    /// ([`Vm::host_function_with`]), which its callback reads through
    /// the function it was called as (`crate::cx::HostCall::callee`).
    /// It lives here, and not in a box of `Vm::host_data`, because a
    /// host function's `Code` is its own and is freed once no object
    /// calls it (see [`Code::pinned`]): nothing of the collector's is
    /// needed to end its life. `condemn_codes` condemns the code and the
    /// next full collection frees it, so the payload's `Drop` runs in a
    /// pause too, under the rule
    /// [`crate::handles::HandleScope::host_object`] lays down.
    // gc: rust (the host's own data)
    pub(crate) host_data: Option<std::rc::Rc<dyn std::any::Any>>,
    /// A native that `new` may call (`Array`, `Object`): it makes its own
    /// object.
    pub constructs: bool,
    /// A native that only reads, which a conversion may run twice (see
    /// `interp::reads_only`).
    pub(crate) reads_only: bool,
    /// The native of test262's `$262.IsHTMLDDA`: its object has the
    /// [[IsHTMLDDA]] internal slot (see `js::set_html_dda`).
    pub(crate) html_dda: bool,
    /// A native that, given arguments none of which is a cell but strings,
    /// runs no JS, allocates no cell (a string made flat aside), throws
    /// nothing and doesn't recurse: the interpreter calls it directly (see
    /// `interp::leaf_call`).
    pub(crate) leaf: bool,
    /// A native of a receiver and one argument that, for the values its
    /// kind admits ([`LEAF_THIS_ANY`], [`LEAF_THIS_STRING`]; 0: none), runs
    /// no JS, allocates no cell (a string made flat aside), recurses not
    /// and changes nothing but its result: compiled code calls it
    /// directly (`jit`'s `call_leaf_this`), the interpreter if it fails.
    pub(crate) leaf_this: u8,
    /// A native of a receiver and at most one argument that, for the
    /// values its kind admits ([`ALLOC_THIS_ANY`], [`ALLOC_THIS_STRING`];
    /// 0: none), runs no JS, recurses not, changes nothing JS can see
    /// but its own collection and its result, and does the same if
    /// called again with the same values (a second `set.add(k)` adds
    /// nothing): compiled code calls it directly with a safepoint before
    /// (`jit`'s `call_alloc_this`), the interpreter if it fails. It may
    /// allocate; a missing argument is passed as `undefined`, which it
    /// takes as missing.
    pub(crate) alloc_this: u8,
    /// Its `arguments` object may be reachable once it has returned (see
    /// `asm::FunctionDef::arguments_escape`, `Vm::release_mapped`).
    pub(crate) arguments_escape: bool,
    /// Strict mode code: its `this` is the receiver as is, `undefined`
    /// for a plain call (see `interp::push_frame`).
    pub strict: bool,
    /// Its parameter list is simple (see `asm::FunctionDef::simple_parameters`).
    pub simple_parameters: bool,
    /// For `new`: the in-object capacity to give new objects, and the root
    /// shape last used. Slack tracking: until the first `new` returns (the
    /// capacity is not `ctor_settled`), objects get a root of their own
    /// with ample room ([`MAX_INLINE_CAPACITY`]), whose shapes then shrink
    /// in place to the most properties any has (at least 1), so later
    /// objects share them (see
    /// [`Vm::construct_done`]). The capacity grows afterwards if a
    /// constructed object outgrows it, with a new root.
    pub ctor_capacity: Cell<u32>,
    // gc: kept free_zombies
    pub(crate) ctor_shape: Cell<*const Shape>,
    pub ctor_settled: Cell<bool>,
    /// The shape of the objects `new` has given, once constructed: null if
    /// none yet, [`MANY_SHAPES`] if not always the same. Compiled code
    /// predicts it for the result of a `new` through the runtime.
    // gc: kept free_zombies
    pub(crate) ctor_result: Cell<*const Shape>,
    /// The prototype of the objects the first `new` made, and whether a
    /// later one made objects with another: one code for several classes
    /// (Prototype's `Class.create` constructors), whose slack tracking is
    /// then each prototype's ([`CtorProto`]): else every class's objects
    /// had room for the largest one's fields (Raytrace's `Color`, 3, for 7).
    // gc: pinned ctor_protos_keys; compared (the first prototype `new` met: one made where a dead
    //     one was is taken for it, which only picks the capacity tracked)
    pub(crate) ctor_proto: Cell<u64>,
    pub(crate) ctor_shared: Cell<bool>,
    /// Compiled code, once a loop or the function got hot (see
    /// `jit::vm_run`).
    // gc: pruned condemn_codes, rehome, release
    pub(crate) jit: RefCell<Option<Box<crate::jit::JitFunction>>>,
    /// Calls left before calls enter compiled code (below zero: they do;
    /// `i32::MAX`: never).
    pub(crate) calls_left: Cell<i32>,
    /// Calls from the runtime (a native's callback, a getter it runs, a
    /// compiled call site not inlined) left before they compile the
    /// function, for a loop-free one too small for `calls_left` to count
    /// but not under `RUNTIME_ENTRY_SIZE` instructions (`i32::MAX` for
    /// others): such calls go through a driver either way, entering
    /// compiled code or the interpreter, while the interpreter's own calls
    /// would leave it for compiled code and back. Zero once out: calls
    /// from the runtime enter its compiled code while it has some.
    pub(crate) runtime_calls_left: Cell<i32>,
    /// Calls never enter compiled code, although loops may: its start is
    /// refused for good (see `jit::vm_run`).
    pub(crate) calls_interpret: Cell<bool>,
    /// Closures made of it, up to 2: past one, it is made anew (by each
    /// call of the function making it), and calls bind to the code, not a
    /// closure (see `jit::CallSite::by_code`).
    pub(crate) closures_made: Cell<u8>,
    /// Compiled code of it took the upvalues of its only closure as
    /// constants (`jit::Lowering::constant_upvalue`), or jumps to its start
    /// for a self tail call while reading its function from its frame
    /// (`LdaCallee`; `jit::Lowering::tail_call`): a second closure drops
    /// that code.
    pub(crate) upvalues_folded: Cell<bool>,
    /// Loop back edges left before the interpreter tiers up: a frame of
    /// the function starts with it and gives back what it didn't use when
    /// it returns, so loops tier up after that many back edges over all
    /// calls, however few each call runs.
    pub(crate) loop_budget: Cell<i64>,
    /// Remaining OSR/tiering back edges beyond the current `loop_budget`
    /// interrupt-polling slice (see [`POLL_BACK_EDGES`]).
    pub(crate) osr_remaining: Cell<i64>,
    /// Times left that `calls_left` running out may start it again for
    /// loops that hardly turned (see [`COLD_LOOP_TURNS`]).
    pub(crate) cold_looks: Cell<u8>,
    /// What calls to the function are predicted to give, by its latest
    /// compilation, or the one in progress: a direct call to it from a
    /// function compiled meanwhile (mutual recursion) has no version of it
    /// to predict from (see `jit::JitCode::compile`).
    // gc: kept jit_words
    pub(crate) ret_hint: Cell<crate::jit::Ty>,
    /// The collection epoch (`gc::CODE_EPOCH`) it was last found live in:
    /// a closure of it traced or made, it on a stack, loaded or the
    /// nested function of a live one. One not found live in a full
    /// marking is freed (see `Vm::sweep_codes`); the marker thread writes
    /// it too.
    pub(crate) mark: std::sync::atomic::AtomicU32,
    /// Never freed: the crate's own natives', which are a fixed set made
    /// at startup. Not a host function's, which is kept by the function
    /// objects that call it (`gc::mark_function_code`) so that an
    /// embedding registering many does not grow without bound. (One the
    /// JIT took, compiled, inlined or bound to a call site, is live while
    /// compiled code alive refers to it: `jit::mark_referenced_codes`.)
    pub(crate) pinned: Cell<bool>,
    /// Not compiled yet: its bytecode is `CompileLazy`, which compiles
    /// it from this (see `Vm::compile_lazy`).
    // gc: none (source text and names)
    pub(crate) lazy: Option<Box<crate::asm::LazyFn>>,
    /// The realm it was made in (see `realm`): its calls run there.
    /// `realm::NONE` for code that runs in its caller's (a proxy's).
    pub(crate) realm: u32,
}

impl Code {
    /// Its source text's code units (`Function.prototype.toString`'s), if
    /// it has one.
    pub fn text_units(&self) -> Option<Vec<u16>> {
        crate::asm::text_units(&self.text)
    }

    /// Whether `new` may call it.
    pub fn constructor(&self) -> bool {
        !matches!(self.kind, 1 | 4 | 5 | 6)
    }

    /// The inline-cache slot `i` (its way 0, the others following), and
    /// the name it looks up.
    pub(crate) fn ic(&self, i: u32) -> (*mut Ic, Atom) {
        (self.ics()[i as usize].get().cast(), self.ic_names[i as usize])
    }

    /// Its inline caches if [`Code::ics`] made them already (unlike
    /// [`Code::made_ics`], also when it has none).
    #[inline(always)]
    pub(crate) fn ics_if_made(&self) -> Option<*const UnsafeCell<[Ic; IC_WAYS]>> {
        self.ics_cell().get().map(|b| b.as_ptr())
    }

    /// Its inline caches, made (empty) the first time.
    pub(crate) fn ics(&self) -> &[UnsafeCell<[Ic; IC_WAYS]>] {
        self.ics_cell().get_or_init(|| {
            crate::gc::code_bytes(self.ic_names.len() * size_of::<[Ic; IC_WAYS]>());
            (0..self.ic_names.len()).map(|_| UnsafeCell::new([Ic::EMPTY; IC_WAYS])).collect()
        })
    }

    #[inline(always)]
    fn ics_cell(&self) -> &std::cell::OnceCell<Box<[UnsafeCell<[Ic; IC_WAYS]>]>> {
        unsafe { &*self.ics.get() }
    }

    /// About the bytes it takes, but for compiled code: the collector
    /// starts a full marking, which frees dead code, when code grows (see
    /// `gc::code_bytes`).
    pub(crate) fn footprint(&self) -> usize {
        // (A native's never dies, so it isn't room for code that may.)
        if self.native.is_some() {
            return 0;
        }
        size_of::<Code>()
            + self.bytecode.len()
            + self.ic_names.len() * size_of::<Atom>()
            + self.made_ics().len() * size_of::<[Ic; IC_WAYS]>()
            + self.constants.len() * size_of::<Value>()
            + self.closures.len() * size_of::<*const Code>()
    }

    /// Drop its inline caches and compiled code: a script's, which has run
    /// and won't again (each `eval` loads its code anew; no function
    /// inlines a script). CodeLoad's evaluated scripts' caches took 20 MiB.
    ///
    /// # Safety
    /// No frame of it may be running, nor anything hold its caches'
    /// addresses but `heap`'s log (its own compiled code's are dropped
    /// with it).
    pub(crate) unsafe fn release(&self, heap: &mut crate::heap::Heap) {
        let ics = self.made_ics();
        let from = ics.as_ptr() as usize;
        heap.forget_slots(from, from + size_of_val(ics));
        drop(unsafe { (*self.ics.get()).take() });
        drop(self.jit.borrow_mut().take());
    }

    /// Its inline caches if it has made them (for the collector: those it
    /// hasn't hold nothing).
    pub(crate) fn made_ics(&self) -> &[UnsafeCell<[Ic; IC_WAYS]>] {
        self.ics_cell().get().map_or(&[], |b| b)
    }
}

/// Where an `eval`'s code runs: what compiling it depends on but its
/// source (see `Vm::eval_cache`).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum EvalPlace {
    /// A direct one's, in a function (see `intrinsics::direct_eval`):
    /// whether the caller is strict and has a `new.target`, the scopes
    /// around it, whether it is a script's (its scope object the global
    /// object), whether the caller has a home object (a method's, for
    /// `super.x`), and whether its code reads the caller's `this` binding
    /// (`ast::EVAL_LIVE_THIS`), and whether it is in a class field's
    /// initializer (`ast::EVAL_FIELD`).
    Direct { strict: bool, new_target: bool, chain: EvalChain, global: bool, home: bool, live_this: bool, field: bool },
    /// A direct one's compiled for its site's bindings (see
    /// `intrinsics::direct_eval_bound`): as `Direct`, the site (a number
    /// of its own: its bindings' names, kinds and upvalues are the code's,
    /// and whether it has a `new.target`)
    /// and whether it is in parameters' defaults.
    Bound { strict: bool, chain: EvalChain, site: u64, params: bool },
    /// In the global scope (see `builtins::eval_fn`): an indirect one's,
    /// or a strict script's own direct one's (`strict`, see
    /// `intrinsics::strict_eval`).
    Global { strict: bool },
}

/// The scopes around a direct `eval`, outermost first, as its code is
/// compiled for them (see `parse::parse_pass`): how many, and which are
/// `with`s' objects (`w`) and scope objects (`s`), by bit (the other one,
/// `d`, the function's scope object).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct EvalChain {
    pub(crate) len: u8,
    pub(crate) withs: u128,
    pub(crate) scopes: u128,
}

impl std::hash::Hash for EvalChain {
    /// (One word: its bits folded, at each `eval`'s cache lookup.)
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        let fold = |b: u128| b as u64 ^ ((b >> 64) as u64).rotate_left(32);
        state.write_u64(fold(self.withs) ^ fold(self.scopes).rotate_left(16) ^ self.len as u64);
    }
}

impl EvalChain {
    /// The chain `shape` describes (`wsd…`), if not past 128 scopes.
    pub(crate) fn of(shape: &[u16]) -> Option<EvalChain> {
        let mut c = EvalChain { len: u8::try_from(shape.len()).ok().filter(|&n| n <= 128)?, withs: 0, scopes: 0 };
        for (i, &k) in shape.iter().enumerate() {
            match k {
                0x77 => c.withs |= 1 << i,
                0x73 => c.scopes |= 1 << i,
                _ => {}
            }
        }
        Some(c)
    }

    /// The chain a short shape's number describes: after a leading 1, two
    /// bits a scope, outermost first (1 `w`, 2 `s`, 3 `d`).
    pub(crate) fn of_number(n: u32) -> EvalChain {
        let len = (31 - n.leading_zeros()) / 2;
        let mut c = EvalChain { len: len as u8, withs: 0, scopes: 0 };
        for i in 0..len {
            match n >> (2 * (len - 1 - i)) & 3 {
                1 => c.withs |= 1 << i,
                2 => c.scopes |= 1 << i,
                _ => {}
            }
        }
        c
    }

    /// Scope `i`'s kind: `w`, `s` or `d`.
    pub(crate) fn kind(&self, i: usize) -> char {
        if self.withs >> i & 1 != 0 {
            'w'
        } else if self.scopes >> i & 1 != 0 {
            's'
        } else {
            'd'
        }
    }

    /// Its shape (`wsd…`).
    pub(crate) fn text(&self) -> String {
        (0..self.len as usize).map(|i| self.kind(i)).collect()
    }

    /// It with a scope object of bindings (`s`) before each of `places`
    /// (sorted, distinct; `len` the place after all).
    pub(crate) fn with_scopes(&self, places: &[usize]) -> Option<EvalChain> {
        let mut shape = Vec::new();
        for i in 0..=self.len as usize {
            if places.contains(&i) {
                shape.push(0x73);
            }
            if i < self.len as usize {
                shape.push(self.kind(i) as u16);
            }
        }
        EvalChain::of(&shape)
    }
}

/// An `eval`'s code, kept to run again (see `Vm::eval_cache`).
pub(crate) struct EvalCode {
    /// Its source, and where it runs.
    pub(crate) source: Box<[u16]>,
    pub(crate) place: EvalPlace,
    pub(crate) code: *const Code,
    /// Its code is strict of its own (a `"use strict"` of its own, or the
    /// caller's): a direct one's `var`s are in a scope object of its own.
    pub(crate) own_strict: bool,
    /// Its `var`s and functions (sloppy code's): a direct one's made in
    /// the caller's scope object at each run, as `Module::declared`.
    pub(crate) declared: std::rc::Rc<[Atom]>,
    /// Non-Annex-B `var` and top-level function occurrences in source order
    /// (as `Module::plain_declared`), for exotic global validation in direct
    /// `eval`.
    pub(crate) plain_declared: std::rc::Rc<[Atom]>,
    /// Deduplicated top-level function declarations (as `Module::function_names`),
    /// for exotic global validation in direct `eval`.
    pub(crate) function_names: std::rc::Rc<[Atom]>,
    /// Which of those only Annex B's functions in blocks declare (see
    /// `Module::annex_b`).
    pub(crate) annex_b: std::rc::Rc<[Atom]>,
    /// Top-level Annex B block-function declarations in exact source order
    /// (as `Module::annex_b_decls`), for exotic global direct `eval`.
    pub(crate) annex_b_decls: std::rc::Rc<[Atom]>,
    /// A global one's declarations (`Module::declared`, `function_names`;
    /// no functions): made globals at each run (see
    /// `Vm::global_declarations`).
    pub(crate) globals: Option<std::rc::Rc<Module>>,
    /// `Vm::eval_uses` at its last run.
    pub(crate) used: u64,
    /// Run since the last full marking began.
    pub(crate) recent: bool,
}

/// Direct `eval`s' code kept (see `Vm::eval_cache`).
pub(crate) const EVAL_CACHE_MAX: usize = 64;

/// The longest source of an `eval` whose code is kept (UTF-16 units).
pub(crate) const EVAL_CACHE_TEXT_MAX: usize = 1 << 16;

/// `eval`s' keys remembered as compiled once (see `Vm::eval_seen`).
const EVAL_SEEN_MAX: usize = 1 << 12;

/// Element transitions of a shape to elements of objects of one shape
/// (`FieldType::Obj`) at most: one for each shape stored in arrays of
/// it would make every store search them all, and keep each one.
const MAX_ELEM_SHAPES: usize = 8;

/// Transitions a shape has before they are also kept in a table (see
/// `Vm::wide_transitions`).
const WIDE_TRANSITIONS: usize = 16;

/// Buried slots a dictionary shape keeps whatever its size (see
/// `Vm::dict_remove`).
const DICTIONARY_HOLES: u32 = 8;

/// Properties from which a plain object given one more by a computed key,
/// one no object of its shape got before, goes to dictionary mode (see
/// `Vm::add_property_keyed`). `CLOISON_DICTIONARY_AT` sets it (0: never),
/// to compare.
const DICTIONARY_AT: usize = 128;

fn dictionary_at() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| match std::env::var("CLOISON_DICTIONARY_AT").ok().and_then(|s| s.parse().ok()) {
        Some(0) => usize::MAX,
        Some(n) => n,
        None => DICTIONARY_AT,
    })
}

/// Functions from which a module loaded has the allocator give back what
/// its compilation and loading freed (see [`release_freed`]): a small
/// script's is not worth the call.
const RELEASE_FUNCTIONS: usize = 1000;

/// Give the memory the allocator holds free back to the system. The front
/// end's (tokens, the syntax tree, the code generator's tables, the
/// module once loaded) is freed all at once when a script starts, in
/// pieces glibc's `malloc` keeps for the next allocations, between ones
/// still in use: `malloc_trim` returns their whole pages. Elsewhere it
/// does nothing: musl's `malloc` unmaps what it frees on its own, and
/// macOS's has no such call.
pub fn release_freed() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        libc::malloc_trim(0);
    }
}

/// Zombie shapes kept before a sweep looks for those it can free (see
/// `Vm::free_zombies`): about 6 MB.
const ZOMBIES_MIN: usize = 1 << 14;

const INITIAL_CTOR_CAPACITY: u32 = 4;
/// `Vm::regexp_fns`: `exec`, the five `Symbol` methods, the getters of
/// `flags` and of the eight flags.
pub(crate) const REGEXP_FNS: usize = 15;
/// `Code::ctor_result` when constructed objects have had several shapes.
pub(crate) const MANY_SHAPES: *const Shape = std::ptr::dangling::<Shape>();
/// Loop back edges before a frame tiers up, and calls before a function's
/// calls enter compiled code (as `jit::Tiering::default`).
pub(crate) const TIER_BACK_EDGES: i64 = 1000;
pub(crate) const TIER_CALLS: i32 = 10;
/// Turns a function's loops must have made by [`TIER_CALLS`] calls for the
/// next to enter compiled code. One whose loops turned less is looked at
/// again every `TIER_CALLS` calls, [`COLD_LOOP_LOOKS`] times at most, then
/// compiled whatever they did (see `interp::loops_cold`).
///
/// A page's scripts call many functions some ten to a hundred times, with
/// loops over a few elements: compiled at the tenth call, they never paid
/// it back. Measured 2027-01-01 (instructions, `CLOISON_GC_STW=1`) over 375
/// web-platform-tests pages with a DOM in JavaScript: the JIT cost 14%
/// more than none, and 4.6% so. Octane and the microbenchmarks stayed
/// within their noise, as did most web applications: Sass runs up to 0.9%
/// more, MathJax 0.3 to 0.4%. More calls for every function
/// with a loop gave the pages as much, but the microbenchmarks whose
/// functions run long loops a few hundred times (61, 66, 80, 82) lost 6 to
/// 14% at 20 calls and 12 to 28% at 30. Any number of turns from 50 to
/// 1,000 did the same for the pages; from 200, microbenchmark 63 lost 3%
/// and more. Nine looks gave the pages 3.0%, and Sass +3.3%.
pub(crate) const COLD_LOOP_TURNS: i64 = 100;
/// See [`COLD_LOOP_TURNS`].
pub(crate) const COLD_LOOP_LOOKS: u8 = 2;
pub const MAX_INLINE_CAPACITY: u32 = 64;

/// The global object's room for properties in itself (the builtins take
/// about 70; Octane's emscripten benchmarks define thousands).
const GLOBAL_CAPACITY: u32 = 1024;
/// [`Vm::global_lexicals`]' room in itself, for the same reasons.
const LEXICAL_CAPACITY: u32 = 256;
/// Every closure's room for properties in itself (`prototype` and one
/// more; the rest out of line), its shapes' whatever its kind: its upvalues
/// come after, at a fixed offset (see [`Vm::upvalues`]).
pub(crate) const FUNCTION_CAPACITY: u32 = 2;
/// The byte offset of a closure's upvalues.
pub(crate) const UPVALUES_OFF: usize = crate::layout::slots_offset(Class::Function) + 8 * FUNCTION_CAPACITY as usize;
/// The byte offset of a flat string's units, after its `code` (see
/// `layout::Class::String`).
const STRING_UNITS: usize = crate::layout::slots_offset(Class::String);
/// Stack size in values (frame headers included).
const STACK_VALUES: usize = 1 << 18;

/// The VM stack's slots past `Vm::stack_end`, which frames don't reach: a
/// frame may end at `stack_end`, and `interp::with_top_acc` keeps `acc` in
/// the slot above its registers (a root there: the collector scans the
/// stack to its real end, [`Vm::stack_limit`]).
pub(crate) const STACK_SPARE: usize = 1;

/// A JavaScript VM: its heap, its realms and what runs in them.
///
/// # Threads
///
/// A VM is used on the thread that made it, and nowhere else.
///
/// It is not `Sync`: its operations take `&mut Vm`, or read state a run
/// changes, with no lock. It is not `Send` either, not even between
/// runs: the VMs of a thread share state of the thread's, which a VM
/// moved would leave behind, or share with the VMs of the thread it went
/// to. That state is the shapes' slab and the field cells left unused
/// (`object.rs`), the code bytes put in since the last full marking
/// (`gc.rs`), the compiled versions not dropped (`jit.rs`), and the
/// stack's bound (`stack.rs`).
///
/// Nor is a [`Value`]: a cell's is its address in the heap of a VM of
/// the thread, which only that VM may read, and which its collector
/// frees or moves. So neither is what holds one: a [`Local`], a
/// [`Global`], an [`Error`], a [`ScopedLocal`](crate::handles::ScopedLocal).
/// What crosses threads is made of owned data, atomics and `Arc`s (a
/// shared buffer's block, a number), with no `unsafe impl Send`.
///
/// Each case below fails with E0277 ("cannot be sent between threads
/// safely", "cannot be shared between threads safely"):
///
/// ```compile_fail,E0277
/// fn send<T: Send>(_: T) {}
/// send(cloison::vm::Vm::new());
/// ```
///
/// ```compile_fail,E0277
/// fn share<T: Sync>(_: &T) {}
/// share(&cloison::vm::Vm::new());
/// ```
///
/// ```compile_fail,E0277
/// fn send<T: Send>(_: T) {}
/// send(cloison::value::Value::UNDEFINED);
/// ```
///
/// ```compile_fail,E0277
/// fn share<T: Sync>(_: &T) {}
/// share(&cloison::value::Value::UNDEFINED);
/// ```
///
/// ```compile_fail,E0277
/// fn send<T: Send>(_: T) {}
/// send(cloison::vm::Local::UNDEFINED);
/// ```
///
/// ```compile_fail,E0277
/// let mut vm = cloison::vm::Vm::new();
/// let g = cloison::vm::Global::new(&vm, cloison::vm::Local::UNDEFINED);
/// std::thread::spawn(move || drop(g));
/// ```
///
/// ```compile_fail,E0277
/// let mut vm = cloison::vm::Vm::new();
/// let e = vm.run(&cloison::js::compile("throw 1").unwrap()).unwrap_err();
/// std::thread::spawn(move || drop(e));
/// ```
///
/// ```compile_fail,E0277
/// let mut vm = cloison::vm::Vm::new();
/// vm.with_handles(|s| {
///     let g = s.global_object();
///     std::thread::scope(|t| {
///         t.spawn(move || drop(g));
///     });
/// });
/// ```
///
/// A number, or a message, goes where a value can't:
///
/// ```
/// let mut vm = cloison::vm::Vm::new();
/// let n = vm.run(&cloison::js::compile("6 * 7").unwrap()).unwrap();
/// let n = n.value().as_number().unwrap();
/// let e = vm.run(&cloison::js::compile("throw new Error('no')").unwrap()).unwrap_err();
/// let message = e.0.clone();
/// std::thread::spawn(move || assert!(n == 42.0 && message.contains("no"))).join().unwrap();
/// ```
// Shapes (in slabs: `object::ShapeBox`) and code are boxed so their
// addresses stay put as the vectors grow.
#[allow(clippy::vec_box)]
pub struct Vm {
    // gc: rust (shared atomic words)
    pub(crate) interrupt: InterruptHandle,
    // gc: rust (host closure with no access to the VM)
    interrupt_callback: Option<Box<dyn FnMut() -> bool>>,
    terminating: bool,
    // gc: none (a counter)
    pub(crate) termination_epoch: u64,
    // gc: rust (VM stack frame addresses and bytecode offsets)
    cleanup_frames: Vec<(usize, u32)>,
    // gc: rust (the heap: its tables are the collector's own, see gc.rs)
    pub(crate) heap: Heap,
    // gc: pruned sweep_shapes
    shapes: Vec<crate::object::ShapeBox>,
    /// Shapes a full marking found dead (see [`Vm::sweep_shapes`]) that a
    /// cache or the JIT may still compare with or read: kept, so that
    /// their addresses aren't reused (see [`Vm::free_zombies`]).
    // gc: pruned free_zombies
    pub(crate) zombies: Vec<crate::object::ShapeBox>,
    /// Zombies nothing held at a full marking's end, freed once the sweep
    /// that frees their objects is done (as `condemned` codes).
    // gc: pruned free_condemned_shapes
    pub(crate) condemned_shapes: Vec<crate::object::ShapeBox>,
    /// Shapes made since a full marking last collected them.
    // gc: none (a count)
    shapes_made: usize,
    /// Field cells made since then.
    // gc: none (a count)
    cells_made: usize,
    /// The field cells, each of the slot tables that have it (see
    /// `free_condemned_shapes`). (After the shapes: dropped after their
    /// tables.)
    // gc: rust (field cells are Rust memory: freed once no slot table has them,
    //     free_condemned_shapes)
    field_cells: crate::object::CellSlab,
    /// The field cell of every dictionary shape's slots (`Any`, mutable,
    /// held for good: see `Shape::dictionary`); null till the first.
    // gc: rust (a field cell, held for good)
    dictionary_cell: *const FieldCell,
    // gc: pinned address_keyed_cells; pruned sweep_shapes
    roots: HashMap<(Class, u8, u64, u32), *const Shape>,
    /// The transitions of shapes with [`WIDE_TRANSITIONS`] or more, by
    /// shape, property and attributes, as their `transitions` lists them
    /// (see `Vm::find_transition`): an object given each of many names
    /// in turn (`o["p" + i] = 1`) made adding one search them all.
    // gc: pruned sweep_shapes
    wide_transitions: crate::jit::HashMap<(usize, u32, u8), *const Shape>,
    /// Each atom's name, once (the map's key shares it); `None` once freed
    /// (see `Vm::prune_atoms`), its index then on `atoms_free`.
    pub(crate) atoms: Vec<Option<std::rc::Rc<str>>>,
    // gc: pruned prune_atoms
    pub(crate) atom_ids: HashMap<std::rc::Rc<str>, Atom>,
    /// Each atom's last use (`intern_name`), by the code epoch then, or
    /// `PINNED_ATOM` once `intern` gave it: one a full
    /// marking finds no table naming, unused since the marking before, is
    /// freed (Rust code holds an atom across a collection: see
    /// `Vm::prune_atoms`).
    pub(crate) atom_used: Vec<u32>,
    /// Each atom's name as a string value once asked for (`atom_string`),
    /// `EMPTY` till then: a string constant, forgotten with them when a
    /// full marking doesn't find it (`prune_strings`).
    // gc: pruned prune_strings, prune_atoms; moved string_constant_slots
    pub(crate) atom_strings: Vec<Value>,
    pub(crate) atoms_free: Vec<u32>,
    /// The atoms the natives running took (`intern_name`, a key list, a
    /// string's or symbol's atom: `hold_atom`), each kept until the native
    /// that took it returns (`run_native`): it may hold one across user
    /// code that collects more than once, which `atom_used`'s grace doesn't
    /// cover (Codex on #40: `JSON.parse`'s keys across its reviver,
    /// `defineProperty`'s key across its descriptor's getters). Taken only
    /// while a native is the innermost activation (`holding`, false in
    /// what it calls back: `run_js`), so a callback's own names aren't.
    // gc: kept prune_atoms
    pub(crate) held_atoms: Vec<Atom>,
    /// Atoms rooted by open [`crate::handles::HandleScope`]s (truncated on
    /// scope drop, matching `Vm::handles` LIFO nesting).
    // gc: kept prune_atoms
    pub(crate) handle_atoms: Vec<Atom>,
    pub(crate) holding: bool,
    /// Whether an execution of JavaScript is running: a run of the host's,
    /// or a call the runtime or the host makes into JavaScript from a
    /// native (`Vm::run_js`, which every entry from native code into
    /// bytecode or compiled code goes through). False is "no JavaScript is
    /// suspended below", the boundary a promise job is a checkpoint of
    /// (see `Vm::js_finished`). Nested entries put back what they found,
    /// so it is the outermost that clears it.
    pub(crate) in_js: bool,
    /// Whether a microtask checkpoint is running: the promise jobs
    /// (`promise::run_jobs`), and an event loop's poll of the async
    /// waiters, which settles their promises. A job runs a native of the
    /// host's with no JavaScript below it (a promise handler, a
    /// thenable's `then`), and without this a run that native makes would
    /// reach a checkpoint of its own -- nothing is suspended below it, so
    /// `Vm::in_js` is false -- and drain the queue from the front under
    /// the drain already running it: the jobs it has taken are blanked
    /// there and skipped, the ones it hasn't run before the job running
    /// them has returned, and `promise::run_jobs` ends by emptying the
    /// queue, which drops what the outer drain's jobs queue after that.
    /// Nested drains put back what they found, as `Vm::in_js` does (see
    /// `Vm::draining`).
    pub(crate) draining_jobs: bool,
    // gc: none (checkpoint policy)
    job_policy: JobPolicy,
    // gc: none (word offset into the shared job queue)
    pub(crate) job_head: usize,
    /// Who to ask for the incumbent global when a job is made
    /// ([`Vm::set_job_host`]). What it hands back is a `Global`, a slot
    /// of this VM's that a collection rewrites, and the value goes into
    /// the job's record, which is a JavaScript array.
    // gc: none (the host's own state, holding no address of ours)
    job_host: Option<std::rc::Rc<dyn JobHost>>,
    /// The running native's activation, and each atom's last to take it
    /// (one takes it once).
    // gc: none (a serial number)
    held_serial: u64,
    // gc: none (a serial number)
    held_next: u64,
    // gc: none (serial numbers, by atom)
    held_by: Vec<u64>,
    /// The strings that keep their atom (`Object::string_atom`), the young
    /// ones from `keyed_young` on: a full marking keeps the live ones'
    /// atoms (see `gc::prune_collections`).
    // gc: pruned prune_collections; moved evacuate_from
    pub(crate) keyed_strings: Vec<*mut Object>,
    // gc: none (an index into `keyed_strings`)
    pub(crate) keyed_young: usize,
    /// The atoms made with the VM (its builtins' names, its fields'): for
    /// good.
    // gc: none (a count of atoms)
    pub(crate) atoms_fixed: usize,
    /// `CLOISON_GC_ATOMS_POISON`: a freed atom's index isn't used again, and
    /// its name read panics (for finding what still names one).
    pub(crate) atoms_poison: bool,
    // gc: pruned condemn_codes
    pub(crate) codes: Vec<Box<Code>>,
    /// Fields that went from `Int` to `Num` whose int32s haven't become
    /// doubles yet (see `int_fields_to_doubles`).
    // gc: pruned free_condemned_shapes
    int_fields: Vec<*const FieldCell>,
    /// The addresses of `codes`, to find them among a stack's words.
    // gc: pruned condemn_codes
    pub(crate) code_set: crate::jit::HashSet<usize>,
    /// What the realms share of their builtins, and the state of making
    /// them (see `install`).
    // gc: fixed (the codes are pinned), compared (the atoms' text is), transient (the shapes: cleared once the realm is made)
    pub(crate) builtins: crate::install::Builtins,
    /// Codes found dead, freed once the sweep that frees their closures
    /// (which `heap::cell_size` reads them for) is done.
    // gc: pruned collect_from
    pub(crate) condemned: Vec<Box<Code>>,
    // gc: realm
    pub(crate) global: *mut Object,
    /// Global environment this-value, or EMPTY to use the global object.
    // gc: realm
    pub(crate) global_receiver: crate::realm::GlobalReceiver,
    /// The global scope's block-scoped bindings (scripts' top-level
    /// `let`s, `const`s and classes: see `codegen::global_lexical`), which
    /// global names find before the global object's properties: an object
    /// no code sees, with a property of each (read-only for a `const`),
    /// `HOLE` until initialized (see [`Vm::get_global_lexical`]).
    // gc: realm
    pub(crate) global_lexicals: *mut Object,
    // gc: realm
    pub(crate) object_prototype: *mut Object,
    // gc: realm
    pub(crate) function_prototype: *mut Object,
    // gc: realm
    pub(crate) array_prototype: *mut Object,
    // gc: realm
    pub(crate) string_prototype: *mut Object,
    /// An object whose one slot always holds `undefined`: a cached miss
    /// (a property found nowhere on the chain) is a prototype load from it.
    // gc: root named_roots, named_root_slots
    pub(crate) missing_holder: *mut Object,
    // gc: kept fixed_shapes
    pub(crate) string_shape: *const Shape,
    /// String constants by contents, so equal literals are one string,
    /// and keys' strings (`key_string`): while live (see
    /// `Vm::prune_strings`), a code's kept by its constants.
    // gc: pruned prune_strings; moved string_constant_slots
    strings: HashMap<Vec<u16>, Value>,
    /// Bumped whenever a prototype changes shape; see [`Ic`].
    pub(crate) proto_epoch: u32,
    /// [`Vm::lookup`]'s results, by the receiver's shape and the name (see
    /// [`LookupEntry`]).
    // gc: cleared forget_lookups; pruned sweep_shapes; kept free_zombies
    lookups: Box<[std::cell::Cell<LookupEntry>]>,
    /// See [`MegaEntry`].
    // gc: cleared forget_lookups; pruned sweep_shapes; kept free_zombies
    megas: Box<[MegaEntry]>,
    /// By `megas`' entry, the (shape, name) key (`mega_key`) the runtime's
    /// keyed loads last missed there: noted on a second miss in a row (see
    /// [`Vm::mega_note_keyed`]). Keys, not addresses: one left stale only
    /// notes an entry early.
    // gc: compared (keys of (shape, name), never followed: one a reused shape address matches only
    //     notes an entry early, as `mega_note` does from scratch)
    mega_misses: Box<[u64]>,
    /// See [`MegaStore`].
    // gc: pruned sweep_shapes; kept free_zombies
    mega_stores: Box<[MegaStore]>,
    /// Named-access cache slots (way 0's address) that met more receiver
    /// shapes than they have ways: compiled through `megas`, not a
    /// dispatch on the shapes the ways hold at the time.
    // gc: pruned forget_megamorphic; compared (a cache's address, asked for live code's caches: one
    //     of freed code's left would only make a new cache at its address megamorphic)
    pub(crate) megamorphic: crate::jit::HashSet<usize>,
    /// The interpreter's megamorphic named-load cache: where receivers of
    /// a shape have an own data property, by (shape, name), for loads
    /// whose four ways are taken (`interp::poly_get_named`). Cleared when
    /// shapes are freed (their addresses then others').
    // gc: cleared sweep_shapes
    pub(crate) interp_megas: Box<[InterpMega]>,
    /// Typed array shapes whose `length` is %TypedArray%.prototype's
    /// builtin getter's (see [`TypedLength`]). Cleared when shapes are
    /// freed, as `interp_megas`, and when cells move (`forget_lookups`):
    /// it holds its holders by address.
    // gc: cleared forget_lookups, sweep_shapes
    typed_lengths: [TypedLength; TYPED_LENGTHS],
    /// Some typed array's shape has had an own `length` (a transition
    /// adding it), or some typed array a prototype other than its kind's
    /// (with no `length` of its own and %TypedArray%.prototype for
    /// prototype when it got its first typed array: see
    /// `typed::note_proto`), or one was made while another realm was:
    /// compiled code no longer reads a typed array's `length` from its
    /// header on its class alone (`jit::typed_lengths_standard`), nor
    /// takes a typed array's shape made from a known one to have no
    /// `length` (`jit::typed_length_known`).
    pub(crate) typed_length_unusual: bool,
    /// `jit_proto_epoch` plus one when compiled code last took every typed
    /// array's `length` to be the builtin getter's
    /// (`jit::typed_lengths_standard`), 0 for never: while it holds, a
    /// typed array kind's prototype becoming one is relied on from then
    /// (see `Vm::make_prototype`).
    pub(crate) typed_lengths_relied: u32,
    /// Prototype slots whose values compiled code folded (`jit::rely_on_slot`):
    /// a store of another value to one bumps `proto_epoch`; to another
    /// prototype slot, nothing (compiled code reads those when it runs).
    /// Cleared with each bump, which drops all compiled code anyway.
    // gc: pinned evacuate_from; compared (a slot's address, which stores compare theirs with: a
    //     dead cell's only costs a needless epoch bump)
    pub(crate) relied_slots: crate::jit::HashSet<usize>,
    /// The prototype epoch compiled code is keyed by: bumped with
    /// `proto_epoch` when a prototype compiled code relied on changes
    /// (`Shape::proto_relied`), or with any change no list tracks. A change to
    /// another prototype (a class being set up, say) bumps `proto_epoch`
    /// alone, which the interpreter's caches and the JIT's lowering of them
    /// check, and keeps compiled code (see `Vm::prototype_reshaped`).
    /// Moved by [`Vm::prototypes_changed`] alone, which drops all compiled
    /// code with it: a bump voids every mark, so code still running that
    /// relied on one would no longer be dropped by a change to it.
    jit_proto_epoch: u32,
    /// The functions the JIT has state for (see `bump_code_epoch`).
    // gc: pruned condemn_codes, rehome
    pub(crate) jitted: Vec<*const Code>,
    /// Where the VM was when the JIT last made code for it: that code and
    /// the JIT's tables hold addresses of its fields. A run starting
    /// elsewhere (the VM moved between runs, as safe code may: returned,
    /// boxed, swapped) drops them first (see `Vm::rehome`, #330).
    // gc: rust (where the VM was: compared with where it is, rehome)
    pub(crate) home: *const Vm,
    /// The runs that dropped compiled code so (see [`Vm::jit_rehomes`]).
    pub(crate) rehomes: u32,
    /// Where the VM was as the run going on entered it (`interp::Running`),
    /// null between runs: see [`Vm::entered`].
    // gc: rust (where the VM was as the run began)
    pub(crate) entered_at: *const Vm,
    /// Which VM this is, of all those the process made: what a native's
    /// return compares, a swap moving it with the VM (see
    /// [`Vm::run_native`]). Not an address: a VM made where one was
    /// dropped has the same.
    // gc: none (a serial number, not an address)
    pub(crate) serial: u64,
    /// By field cell (its address), the functions whose compiled code took
    /// its type (see `object::FieldCell::relied`).
    // gc: pruned condemn_codes, free_condemned_shapes
    pub(crate) field_deps: HashMap<usize, Vec<usize>>,
    /// By function, the field cells in `field_deps` it is listed for.
    // gc: pruned condemn_codes, free_condemned_shapes
    pub(crate) relied_cells: HashMap<usize, Vec<usize>>,
    /// By field cell, the functions whose compiled code calls straight
    /// into one listed for it in `field_deps`, with that callee (see
    /// [`Vm::rely_through`]).
    // gc: pruned condemn_codes, free_condemned_shapes
    pub(crate) through_deps: HashMap<usize, Vec<(usize, usize)>>,
    /// Bumped whenever a field's type generalizes (see [`FieldType`]).
    pub(crate) field_epoch: u32,
    /// Bumped with anything compiled code may rely on changing (see
    /// `bump_code_epoch`), and with a field type it took generalizing
    /// (`field_generalized`): stores through the runtime check it, as one
    /// may have invalidated what the code storing assumes.
    pub(crate) code_epoch: u32,
    /// Some prototype has an indexed accessor or a read-only element, or is
    /// a proxy (see `protect_indices`).
    pub(crate) indices_protected: bool,
    /// When arrays go far, and back (see `far::Density`).
    // gc: none (shares and byte counts)
    pub(crate) density: crate::far::Density,
    /// The far keys `far::next_key` searched last.
    // gc: cleared evacuate_from
    pub(crate) far_keys: crate::far::SortedKeys,
    /// A fixed-length buffer has been detached (see `typed::detach`): its
    /// views' lengths, which nothing brought up to date, may be stale.
    pub(crate) views_detached: bool,
    /// Some typed array or `DataView` tracks a growable shared buffer's
    /// length, or some typed array is longer than `i32::MAX`
    /// (`object::RUNTIME_LENGTH`): compiled code reads no typed array's
    /// length unchecked.
    pub(crate) checked_length_views: bool,
    /// Some typed array has had another kind's prototype (see
    /// `typed::note_proto`): a shape no longer says the kind of its typed
    /// arrays' elements.
    pub(crate) typed_protos_crossed: bool,
    /// A proxy has been made: property operations look for them on
    /// prototype chains (see `proxy`).
    pub(crate) proxies_exist: bool,
    /// A proxy has been made a prototype (`make_prototype`): until then
    /// no prototype chain has one past its first object, and an object
    /// that isn't a proxy has none on its chain (`proxy::chain_has_proxy`,
    /// the megamorphic tables). The bundlers' `require` proxy, made by
    /// every web app as it starts, is never one.
    pub(crate) proxy_protos: bool,
    /// Where `function_shape` keeps `prototype`.
    pub(crate) function_prototype_loc: i32,
    /// The codes of callable proxies (a non-constructor's, a
    /// constructor's) and of a revocable proxy's `revoke`.
    // gc: fixed (natives' codes, pinned: never freed)
    pub(crate) proxy_codes: [*const Code; 3],
    /// The `WeakMap`s and `WeakSet`s, live or not yet found dead by a
    /// collection (not roots: see `Vm::ephemerons`).
    // gc: pruned ephemerons; moved evacuate_from
    pub(crate) weak_tables: Vec<*mut Object>,
    /// The collections whose keys are hashed by address, maybe (`Map`,
    /// `Set`, the weak ones, `FinalizationRegistry`): a collection that
    /// moves cells pins their keys (`gc::Evacuation`). Not roots: those
    /// not live go at each collection.
    // gc: pruned prune_collections; moved evacuate_from
    pub(crate) collections: Vec<*mut Object>,
    /// Where the collections made since the last collection start in
    /// [`Vm::collections`]: a minor collection frees no other.
    // gc: none (an index into `collections`)
    pub(crate) collections_young: usize,
    /// The targets of the `WeakRef`s made or dereferenced in the current
    /// job, kept alive until it ends (the spec's KeepDuringJob).
    // gc: root mark_roots, each_root_slot
    pub(crate) kept_alive: Vec<Value>,
    // gc: root named_roots, named_root_slots
    pub(crate) error: Option<Error>,
    // gc: root mark_roots, each_root_slot
    pub(crate) stack: Box<[Value]>,
    // gc: rust (the VM stack's end)
    pub(crate) stack_end: *mut Value,
    /// Loop back edges a new frame runs in the interpreter before tiering
    /// up into the JIT: `CLOISON_TIER` if set, `i64::MAX` (never) with
    /// `CLOISON_NO_JIT` set.
    pub(crate) frame_budget: i64,
    /// Functions are compiled warm first (see `jit::Tier`): off by
    /// default.
    pub(crate) warm_tier: bool,
    /// Calls of a function before calls to it enter compiled code (see
    /// `Code::calls_left`); `i32::MAX` with `CLOISON_NO_JIT`.
    pub(crate) tier_calls: i32,
    /// The frame that left the interpreter to tier up.
    // gc: rust (a frame's registers, on the VM stack)
    pub(crate) osr_regs: *mut Value,
    /// The interpreter's frame whose runtime call runs now, if no JS ran
    /// since it began (see `interp::with_top_acc` and `Vm::run_js`; null
    /// otherwise), for the legacy `f.caller` (`interp::active_frame_of`).
    // gc: rust (a frame's registers, on the VM stack)
    pub(crate) interp_top: *mut Value,
    /// The native stack address below which compiled code makes no more
    /// calls on the native stack (see `interp::native_stack_low`).
    // gc: rust (a native stack address)
    pub(crate) native_limit: usize,
    /// A call from compiled code found no room for another nested native
    /// call: the code leaves, and the interpreter makes the call instead
    /// (see `interp::call_from_jit`).
    pub(crate) redo_call: bool,
    /// A conversion (ToPrimitive) needed a bytecode `valueOf` or
    /// `toString` where nothing could call it (`native_top` null): the
    /// operation is redone where something can (see
    /// `interp::to_primitive_hint`).
    pub(crate) conv_redo: bool,
    /// An operation that is redone when a conversion sets `conv_redo` is
    /// on its first try, with no frame top (the interpreter's `conv!`,
    /// `jit::converting`): its conversions run only natives that read (see
    /// `interp::replays`), else the redo would run again what one wrote.
    /// So is a runtime call compiled code makes that may run a native (a
    /// getter, a proxy's trap: `jit::reading`): it runs only natives that
    /// read, the others left to the redo before they write (#129).
    pub(crate) conv_replays: bool,
    /// What a `valueOf` or `toString` a conversion called threw, for the
    /// operation converting to throw (conversions can't fail themselves);
    /// `conv_thrown` says there is one (a flag: cheaper to test).
    // gc: root named_roots, named_root_slots
    pub(crate) conv_error: Option<Error>,
    pub(crate) conv_thrown: bool,
    /// A store just did nothing, as it can't happen (to a read-only
    /// property, a non-extensible object, a primitive, an accessor without
    /// a setter): strict code's store throws then (see
    /// `interp::strict_store_check`). Cleared before the stores that check.
    pub(crate) store_failed: bool,
    /// The open upvalues (see [`Upvalue`]), by the address of the register
    /// they point to, lowest first.
    // gc: root mark_roots, each_root_slot
    pub(crate) open_upvalues: Vec<*mut Upvalue>,
    /// `typeof`'s results, once made (see [`Vm::type_of_own`]), then the
    /// strings of `true`, `false` and `null` (`undefined`'s is `typeof`'s;
    /// see [`Vm::primitive_string`]): string constants, forgotten with
    /// them (`Vm::prune_strings`).
    // gc: pruned prune_strings; moved evacuate_from
    pub(crate) type_names: [Option<Value>; 11],
    /// Values Rust code holds in heap containers across a call into JS
    /// (see [`Vm::handle_scope`]): roots.
    // gc: root mark_roots, each_root_slot
    pub(crate) handles: Vec<Value>,
    /// (The `gc-check` feature: how many of `handles` live Scopes rooted, for their
    /// check that nothing else was pushed above them; see `brand::Scope`.)
    // gc: none (a count)
    #[cfg(feature = "gc-check")]
    pub(crate) scope_roots: usize,
    /// (`gc-check`: how many `Mu`s' work, where no point may collect, is
    /// under way; see `brand::may_collect`.)
    #[cfg(feature = "gc-check")]
    pub(crate) no_collect: u32,
    /// The arrays `join` and `toLocaleString` are working on, outermost
    /// first, for the cycle check an array holding itself needs
    /// (`array::joining`). As deep as those nest, so the check costs
    /// nothing a host can make large: it used to scan the runtime's
    /// handles from a watermark, which a host callback's scope rooting
    /// above that watermark made linear in what the host held (#371).
    // gc: none (each is rooted in `handles` for as long as it is here,
    //     and a join holds `unmovable`, so nothing here can move)
    pub(crate) joins: Vec<Value>,
    /// How many handle scopes of the host's (`crate::handles`) are open,
    /// the innermost one's number. A scope roots only while it is the
    /// innermost, so that none roots under a scope opened in it, whose
    /// end would cut the root (an inner scope truncates `handles` to its
    /// own watermark). The scopes nest by construction, each being a
    /// closure's; a callback the VM calls may open one in a scope of an
    /// outer frame's, which is why the count is the VM's and not a borrow.
    // gc: none (a count of scopes)
    pub(crate) host_scopes: usize,
    /// The data the host put on its objects (`Vm::host_object`), one box
    /// per object, which that object's `code` word points to: a full
    /// marking drops the ones it doesn't reach, and the host's `Drop`
    /// runs then (`Vm::prune_host_data`, as `Vm::prune_regexps`).
    // gc: pruned prune_host_data
    pub(crate) host_data: Vec<Box<crate::cx::HostData>>,
    /// The values the host keeps as [`Global`]s: roots.
    // gc: root mark_roots, each_root_slot
    pub(crate) globals: std::rc::Rc<Globals>,
    /// The value thrown by the last run or operation, if a cell, for
    /// [`Vm::uncaught_message`]: the only one an [`Error`] may hold that
    /// is still what it was.
    // gc: cleared host_enter; transient (compared with an error's value only; cleared as each run
    //     or operation begins, before anything collects. `message_of`'s call between runs takes
    //     `unmovable` with `Vm::host`, and in a run pins its value on the native stack instead,
    //     the frame being inside the scan: it moves no cell either way)
    host_error: Option<(Value, u64)>,
    /// Scopes open in which Rust code holds values in copies of its own (a
    /// handle scope's `Vec`s), which a collection can neither find nor
    /// update: no cell may move while there are any (see
    /// `interp::with_args_on_stack`).
    pub(crate) unmovable: u32,
    /// The most values a frame spans from its registers: its own and, for
    /// compiled code, its inlined frames' (the collector scans the VM stack
    /// that far past the deepest frame's registers).
    // gc: none (a count of values)
    pub(crate) max_frame: usize,
    // gc: realm
    pub(crate) function_shape: *const Shape,
    /// The shape of closures that aren't constructors (arrows, methods):
    /// `function_shape` without `prototype`.
    // gc: realm
    pub(crate) method_shape: *const Shape,
    /// Generator functions' (`function_shape` from `%GeneratorFunction.
    /// prototype%`) and async functions' (`method_shape` from
    /// `%AsyncFunction.prototype%`), once made (see `generator::install`).
    // gc: realm
    pub(crate) generator_function_shape: *const Shape,
    // gc: realm
    pub(crate) async_function_shape: *const Shape,
    // gc: realm
    pub(crate) async_generator_function_shape: *const Shape,
    /// The root shape of arrays (cached: `root_shape` hashes).
    // gc: realm
    pub(crate) array_shape: *const Shape,
    // gc: realm
    pub(crate) proto_object_shape: *const Shape,
    /// `Function.prototype.call`: a call through it is a call of its
    /// receiver (see `interp::unwrap_call`).
    // gc: realm
    pub(crate) function_call_fn: *mut Object,
    /// `Function.prototype.apply` (see `interp::unwrap_apply`).
    // gc: realm
    pub(crate) function_apply_fn: *mut Object,
    /// The arguments of a call the runtime makes from compiled code, for
    /// the callee's `CreateArguments` (its frame has no call instruction to
    /// find them by).
    // gc: root mark_roots, each_root_slot
    pub(crate) pending_args: (*const Value, usize),
    /// Arguments the runtime copied out of the VM stack for a call it
    /// makes (`interp::call_from_jit`), held until the call returns:
    /// `pending_args` points at them only until a call the callee makes
    /// replaces it, and `f.apply(x, arguments)` reads them after.
    // gc: root mark_roots, each_root_slot
    pub(crate) held_args: Vec<(*const Value, usize)>,
    /// The VM stack's free top while runtime code that may call a
    /// function runs (null elsewhere): see `interp::call_function`.
    // gc: rust (the VM stack's free top)
    pub(crate) native_top: *mut Value,
    /// The native being called is called by `new` (see
    /// [`Vm::construct_other`]): a constructor takes it at entry
    /// ([`Vm::is_construct`]).
    pub(crate) constructing: bool,
    /// The native being called (set by every call of one): a native with
    /// hidden slots of its own reads them through it, first thing (see
    /// `promise::closure`).
    // gc: moved evacuate_from; transient (the native being called, which its caller holds)
    pub(crate) callee: *mut Object,
    /// The `Array` constructor: compiled code makes `new Array()` itself.
    // gc: realm
    pub(crate) array_fn: *mut Object,
    // gc: realm
    pub(crate) date_prototype: *mut Object,
    // gc: realm
    pub(crate) number_prototype: *mut Object,
    // gc: realm
    pub(crate) bigint_prototype: *mut Object,
    /// Each typed array kind's prototype (`TypedKind` order), and
    /// `ArrayBuffer.prototype`.
    // gc: realm
    pub(crate) typed_prototypes: Vec<Obj>,
    /// The typed array kinds' constructors, then `ArrayBuffer` (see `typed`).
    // gc: realm
    pub(crate) typed_constructors: Vec<Obj>,
    /// `Map.prototype`, `Set.prototype`, `WeakMap.prototype`,
    /// `WeakSet.prototype`, `DataView.prototype`, then the map and set
    /// iterator prototypes (see `collections::Proto`).
    // gc: realm
    pub(crate) collection_prototypes: Vec<Obj>,
    /// `Promise.prototype`, `Promise`, the job queue, … (see
    /// `promise::Root`).
    // gc: realm
    pub(crate) promise_roots: Vec<*mut Object>,
    /// `Iterator`, `%IteratorHelperPrototype%` and
    /// `%WrapForValidIteratorPrototype%` (see `iterator`).
    // gc: realm
    pub(crate) iterator_roots: Vec<Obj>,
    /// The builtin constructor a subclass's constructor constructs
    /// through (`new.target` another), while it runs (see
    /// `intrinsics::construct_with`); `undefined` otherwise.
    // gc: moved evacuate_from; transient (the constructor a subclass's constructor constructs
    //     through, which its frame holds)
    pub(crate) derived_construct: Value,
    /// Tagged templates' strings arrays, by site (see
    /// `intrinsics::template_object`), with the codes whose site it is
    /// (more than one when a module runs again: its codes are loaded
    /// again, with the same sites). Roots while one of those codes lives;
    /// once all are freed (`gc::condemn_codes`), kept while the array is
    /// (a full marking finds it), so that the module run again gives it
    /// again, then forgotten (`Vm::prune_templates`).
    // gc: root mark_roots, each_root_slot; pinned evacuate_from; pruned prune_templates,
    //     condemn_codes
    pub(crate) template_cache: crate::jit::HashMap<u64, (*mut Object, Vec<*const Code>)>,
    /// The code of the frame running an intrinsic (`interp::op_intrinsic`).
    // gc: transient (the code of the frame calling an intrinsic, set before the call)
    pub(crate) intrinsic_code: *const Code,
    /// Symbols, by their key atoms (see `symbol`).
    // gc: root mark_roots, each_root_slot; pinned evacuate_from; pruned prune_symbols
    pub(crate) symbols: crate::jit::HashMap<Atom, *mut Object>,
    /// `Symbol.for`'s registry, the agent's (every realm's): its symbols
    /// never die (see `registered_symbols`).
    // gc: root registered_symbols, each_root_slot
    pub(crate) symbol_registry: crate::jit::HashMap<Vec<u16>, *mut Object>,
    // gc: none (a count)
    pub(crate) symbol_count: u64,
    /// `Symbol.prototype`, the iterator prototypes, … (see `symbol::Root`).
    // gc: realm
    pub(crate) symbol_roots: Vec<Obj>,
    // gc: fixed (interned as the VM is made, before `atoms_fixed`: never pruned)
    pub(crate) a_sym_iterator: Atom,
    /// The key of a dictionary shape's buried slots (`Slots::bury`): a
    /// private name's atom, of no symbol.
    // gc: fixed (interned as the VM is made, before `atoms_fixed`: never pruned)
    pub(crate) a_hole: Atom,
    // gc: fixed (interned as the VM is made, before `atoms_fixed`: never pruned)
    pub(crate) a_sym_species: Atom,
    // gc: fixed (interned as the VM is made, before `atoms_fixed`: never pruned)
    pub(crate) a_sym_spreadable: Atom,
    // gc: fixed (interned as the VM is made, before `atoms_fixed`: never pruned)
    pub(crate) a_sym_to_string_tag: Atom,
    // gc: fixed (interned as the VM is made, before `atoms_fixed`: never pruned)
    pub(crate) a_sym_to_primitive: Atom,
    /// Some object has had a `Symbol.toPrimitive` property, or a proxy
    /// became a prototype, which conversions then look for (see
    /// `interp::to_primitive_hint`).
    pub(crate) to_primitive_defined: bool,
    /// Some object but `Function.prototype` has had a `Symbol.hasInstance`
    /// property, or a proxy became a prototype, which `instance_of` then
    /// looks for.
    pub(crate) has_instance_defined: bool,
    // gc: fixed (interned as the VM is made, before `atoms_fixed`: never pruned)
    pub(crate) a_sym_has_instance: Atom,
    /// `Function.prototype[Symbol.hasInstance]` (see `instance_of`).
    // gc: realm
    pub(crate) has_instance_fn: *mut Object,
    /// The `new.target` of the frame about to start (set by
    /// `intrinsics::construct_with` for a function whose first instruction
    /// is `LdaNewTarget`, which takes it); `EMPTY` otherwise.
    // gc: moved evacuate_from; transient (the `new.target` of the frame about to start, which its
    //     caller holds)
    pub(crate) new_target: Value,
    /// A native constructor called with another `new.target` from the
    /// runtime (`Reflect.construct`, `super()`), and that target: for a
    /// constructor that reads its prototype itself, before allocating
    /// (see [`Vm::take_new_target`]).
    // gc: moved evacuate_from; transient (a native constructor's `new.target`, which its caller
    //     holds)
    pub(crate) native_new_target: (Value, Value),
    /// The scope objects of the direct `eval`s running (see
    /// `intrinsics::direct_eval`), innermost last: the caller's, the
    /// eval's own, then the `with` objects around it. Roots.
    // gc: root mark_roots, each_root_slot
    pub(crate) eval_envs: Vec<Vec<Value>>,
    /// Those of `eval_envs` in use (the rest kept for their room).
    // gc: none (a count)
    pub(crate) eval_depth: usize,
    /// In parameter expressions, the parameters' names (and `arguments`)
    /// the running direct `eval`'s code may not declare: none of its
    /// Annex B functions in blocks has a `var` by them (see
    /// `intrinsics::eval_annex_b`), and its own `eval`s outside its
    /// functions get them (`intrinsics::eval_param_names`).
    // gc: none (atoms)
    pub(crate) eval_params_blocked: Vec<crate::object::Atom>,
    /// `eval`s' code, by their source and where they run: what it
    /// compiles to depends on nothing else (see `Vm::cached_eval`). By
    /// their hash ([`Vm::eval_hash`]: found from the source string's
    /// units, with nothing made). At most `EVAL_CACHE_MAX` (`eval_kept`),
    /// the least recently used out; those unused since the last full
    /// marking go at the next (see `Vm::age_eval_cache`).
    // gc: kept age_eval_cache; pruned age_eval_cache
    pub(crate) eval_cache: crate::jit::HashMap<u64, Vec<EvalCode>>,
    // gc: none (a count)
    pub(crate) eval_kept: usize,
    /// `eval`s run from the cache: its clock.
    // gc: none (a clock)
    pub(crate) eval_uses: u64,
    /// The keys of `eval`s compiled once, hashed: code is kept for one seen
    /// again only (most texts run once; code-load's, made unique, all do).
    /// Cleared past `EVAL_SEEN_MAX`.
    // gc: rust (hashes of sources)
    pub(crate) eval_seen: crate::jit::HashSet<u64>,
    /// `%ThrowTypeError%`.
    // gc: realm
    pub(crate) thrower: *mut Object,
    /// The mapped `arguments` objects of the frames running, innermost
    /// last: each index mapped to its parameter's register (see
    /// `Vm::mapped_get`), until the frame ends.
    // gc: root named_roots, named_root_slots
    pub(crate) mapped_args: Vec<MappedArgs>,
    /// The atom of `builtins::ARGUMENTS_MARK` (pinned), once a mapped
    /// `arguments` object that may outlive its frame got a mark other
    /// than `true` at its end (see `Vm::keep_mapped`): until then none
    /// has, and `Vm::mapped_get` looks no further than `mapped_args`.
    // gc: fixed (interned with `Vm::intern`: pinned, never pruned)
    pub(crate) released_mark: Option<Atom>,
    /// Sloppy functions' `arguments` objects' shape (see
    /// `builtins::arguments_object_of`).
    // gc: realm
    pub(crate) arguments_shape: *const Shape,
    /// The shape of this realm's `{value, done}` iterator results, once
    /// one is made (see `symbol::iter_result`).
    // gc: realm
    pub(crate) iter_result_shape: *const Shape,
    /// The `callee` accessor pair of the first strict function's
    /// `arguments` object made: the others get it and its shape (with
    /// elements of any type, `strict_arguments_shape`) (see
    /// `builtins::arguments_object_of`).
    // gc: realm
    pub(crate) strict_arguments_callee: Value,
    // gc: realm
    pub(crate) strict_arguments_shape: *const Shape,
    /// Their shape when mapped (see `builtins::mapped_arguments_object`).
    // gc: realm
    pub(crate) mapped_arguments_shape: *const Shape,
    /// The object keys read-modify-writes' `GetKeyed`s converted, what to,
    /// in which frame (its registers) and for the `SetKeyed` at which offset
    /// (`Code::compound_keys`): that one takes its key instead of converting
    /// it again (see `interp::slow_set_keyed`), no other. One per such
    /// assignment under way (nested in calls in another's value); one an
    /// exception left goes once there are `KEY_CACHE` more.
    // gc: root named_roots, named_root_slots; pinned address_keyed_cells; cleared prune_atoms
    pub(crate) key_cache: Vec<(Value, Value, *mut Value, u32)>,
    /// The global `eval` (what a direct `eval` calls: see
    /// `intrinsics::direct_eval`).
    // gc: realm
    pub(crate) eval_function: *mut Object,
    // gc: realm
    pub(crate) regexp_prototype: *mut Object,
    /// `RegExp.prototype.exec` and `[Symbol.match]`, `[Symbol.matchAll]`,
    /// `[Symbol.replace]`, `[Symbol.search]`, `[Symbol.split]` as made,
    /// then the getters of `flags` and of the flags it reads (see
    /// `builtins::pristine`).
    // gc: realm
    pub(crate) regexp_fns: [*mut Object; REGEXP_FNS],
    /// Their keys: `exec`, `Symbol.match`, … (as `regexp_fns`).
    // gc: fixed (interned as the VM is made, before `atoms_fixed`: never pruned)
    pub(crate) regexp_atoms: [Atom; REGEXP_FNS],
    /// `RegExp.prototype`'s shape when `regexp_fns` were last all found
    /// its properties, their slots' locations there (as `regexp_fns`),
    /// and `jit_proto_epoch` when those slots were last put in
    /// `relied_slots` (which only a move of it clears), with the checks
    /// passed since they were cleared (see `builtins::pristine`). The
    /// current realm's.
    // gc: realm
    pub(crate) regexp_proto_shape: *const crate::object::Shape,
    pub(crate) regexp_slots: [i32; REGEXP_FNS],
    pub(crate) regexp_relied: (u32, u32),
    /// `RegExp.prototype`'s and `RegExp`'s shapes when the first's
    /// `constructor` and the second's `@@species` were last found the
    /// builtin ones, their slots' locations there and that getter (see
    /// `builtins::species_pristine`).
    // gc: realm
    pub(crate) regexp_species_shapes: (*const crate::object::Shape, *const crate::object::Shape),
    pub(crate) regexp_species_slots: [i32; 2],
    // gc: realm
    pub(crate) regexp_species_getter: Value,
    // gc: realm
    pub(crate) boolean_prototype: *mut Object,
    /// Loaded scripts' `var` and function names (see `Module::declared`).
    // gc: kept prune_atoms
    pub(crate) declared: crate::jit::HashSet<Atom>,
    /// Loaded scripts' block-scoped names (see `Module::lexical`).
    // gc: kept prune_atoms
    pub(crate) lexical_declared: crate::jit::HashSet<Atom>,
    /// Scripts' (not `eval`s') `var` and function names: their globals
    /// can't be deleted.
    // gc: kept prune_atoms
    pub(crate) script_declared: crate::jit::HashSet<Atom>,
    /// Per-invocation stack of skipped Annex B declaration slot indices
    /// computed during exotic-global declaration instantiation (`None` for
    /// ordinary globals).
    pub(crate) exotic_annex_b_skipped: Vec<Option<Vec<u32>>>,
    /// Bound functions' templates, once made: one that calls only, one
    /// that constructs too (see `builtins::function_bind`).
    // gc: realm
    pub(crate) bound_fns: [*mut Object; 2],
    /// `Array.fromAsync`'s JS helper, once made.
    // gc: realm
    pub(crate) from_async_helper: Value,
    /// `dispose`'s prototypes and helpers (see `dispose::Root`).
    // gc: realm
    pub(crate) dispose_roots: Vec<Value>,
    /// The modules loaded (see `module`).
    // gc: root named_roots, named_root_slots
    pub(crate) modules: crate::module::Modules,
    /// Compiled regular expressions, by pattern and flags (a literal makes
    /// a new object each time it runs, sharing one), while a `RegExp` uses
    /// one: a full marking drops the others (`Vm::prune_regexps`).
    // gc: pruned prune_regexps
    pub(crate) regexps: HashMap<(Vec<u16>, String), Box<crate::regexp::Regex>>,
    /// The same, by a literal's pattern and flags constants (a `Value`'s
    /// bits each, kept by its `Code::constants`), while both are live and
    /// the pattern is in `regexps`.
    // gc: pinned address_keyed_cells; pruned prune_regexps
    pub(crate) regexp_literals: HashMap<(u64, u64), *const crate::regexp::Regex>,
    /// Captures for `exec`, `test`, `match` and `replace` to match into
    /// (taken while in use).
    // gc: rust (capture offsets)
    pub(crate) caps_buf: crate::regexp::Captures,
    /// `exec` arrays' shapes, by their elements' type (a few): a new
    /// array's with elements of it, then with `index` and with `input`
    /// added.
    // gc: realm
    pub(crate) match_shapes: Vec<(FieldType, *const Shape, *const Shape, *const Shape, *const Shape)>,
    /// A `RegExp` object's shape when made, and with its two properties
    /// (see `builtins::regexp_object`).
    // gc: realm
    pub(crate) regexp_shapes: (*const Shape, *const Shape),
    /// Names of `RegExp` objects' and `exec` results' properties.
    // gc: fixed (interned as the VM is made, before `atoms_fixed`: never pruned)
    pub(crate) a_last_index: Atom,
    /// A bound function's target, a hidden key (see `function_bind`).
    // gc: fixed (interned as the VM is made, before `atoms_fixed`: never pruned)
    pub(crate) a_source: Atom,
    /// A `RegExp`'s source, a hidden key (its `source` is the prototype's
    /// accessor).
    // gc: fixed (interned as the VM is made, before `atoms_fixed`: never pruned)
    pub(crate) a_regexp_source: Atom,
    // gc: fixed (interned as the VM is made, before `atoms_fixed`: never pruned)
    pub(crate) a_index: Atom,
    // gc: fixed (interned as the VM is made, before `atoms_fixed`: never pruned)
    pub(crate) a_input: Atom,
    // gc: realm
    pub(crate) array_buffer_prototype: *mut Object,
    /// The legacy static properties of `RegExp` (`RegExp.$1`, …): the last
    /// match's input and groups, `input` (set apart), and whether they are
    /// valid (not after a subclass's match). See `builtins::note_legacy`.
    // gc: realm
    pub(crate) legacy_match: (Value, crate::regexp::Captures),
    // gc: realm
    pub(crate) legacy_input: Value,
    pub(crate) legacy_valid: bool,
    /// `%RegExp%`.
    // gc: realm
    pub(crate) regexp_constructor: *mut Object,
    /// The shared memory's state: `SharedArrayBuffer`s' blocks, async
    /// waiters (see `shared`).
    // gc: root named_roots, named_root_slots
    pub(crate) shared: crate::shared::State,
    // gc: realm
    pub(crate) shared_atomics: *mut Object,
    /// Whether `Atomics.wait` may block this agent.
    pub(crate) can_block: bool,
    /// Temporal's state: its prototypes, the time zones in use.
    // gc: root named_roots, named_root_slots
    pub(crate) temporal: crate::temporal::State,
    /// `Intl`'s prototypes and the like (empty without the `intl`
    /// feature: see `intl::Root`).
    // gc: realm
    pub(crate) intl_roots: Vec<*mut Object>,
    /// `Intl`'s state: its collators (see `intl`).
    // gc: rust (ICU4X's collators and segmenters: no cells)
    #[cfg(feature = "intl")]
    pub(crate) intl: crate::intl::State,
    /// The agent's part, if it is one (see `agent`).
    // gc: root named_roots, named_root_slots
    pub(crate) agent: crate::agent::State,
    /// `Error.prototype` and its kinds' (see `builtins::ERROR_KINDS`).
    // gc: realm
    pub(crate) error_prototypes: Vec<Obj>,
    /// Strings of one code unit below 256, made on first use.
    // gc: root named_roots, named_root_slots
    single_chars: Vec<Value>,
    /// Short strings substrings made, by a hash of their units, to give
    /// an equal one again (see [`Vm::short_string`]). Emptied as each
    /// collection starts, so it holds no string the collector has found
    /// dead nor one a concurrent marking hasn't seen.
    // gc: cleared collect_from
    pub(crate) short_strings: Vec<Value>,
    /// What `split` last made of a string by a separator (a string, or a
    /// regular expression's program), by a hash of the two: the subject's
    /// and the separator's bits, and an array of the pieces no code has
    /// (empty after the first split; see `builtins::split_fast`). Emptied as each collection starts, as
    /// [`Vm::short_strings`]: the keys are addresses.
    // gc: cleared collect_from
    pub(crate) split_cache: Vec<(u64, u64, Value)>,
    // gc: fixed (interned as the VM is made, before `atoms_fixed`: never pruned)
    pub(crate) a_to_string: Atom,
    // gc: fixed (interned as the VM is made, before `atoms_fixed`: never pruned)
    pub(crate) a_value_of: Atom,
    /// `Array.prototype.push` and `pop`, which the JIT compiles inline.
    // gc: realm
    pub(crate) array_push_fn: *mut Object,
    /// %TypedArray%.prototype (see `jit::typed_lengths_standard`).
    // gc: realm
    pub(crate) typed_array_prototype: *mut Object,
    // gc: realm
    pub(crate) array_pop_fn: *mut Object,
    /// The native compiled code calls for a load the runtime's path kept
    /// leaving at (see [`get_named_via`]).
    // gc: realm
    pub(crate) get_named_via_fn: *mut Object,
    /// Loads made calls that the runtime's path answered (see
    /// [`Vm::via_loads`]).
    // gc: none (a count)
    pub(crate) via_loads: u64,
    /// The name it loads (see [`get_named_via`]).
    // gc: none (an atom's number)
    pub(crate) via_name: Atom,
    /// `String.prototype.charCodeAt` and `String.fromCharCode`, which
    /// compiled code inlines (see `jit::Insn::native`).
    // gc: realm
    pub(crate) char_code_at_fn: *mut Object,
    // gc: realm
    pub(crate) from_char_code_fn: *mut Object,
    /// `Math.sqrt`, `Math.pow`, `Math.max`, `Math.min` and `Math.abs`,
    /// which compiled code computes itself.
    // gc: realm
    pub(crate) math_sqrt_fn: *mut Object,
    // gc: realm
    pub(crate) math_pow_fn: *mut Object,
    // gc: realm
    pub(crate) math_max_fn: *mut Object,
    // gc: realm
    pub(crate) math_min_fn: *mut Object,
    // gc: realm
    pub(crate) math_abs_fn: *mut Object,
    /// The slack tracking of `new` for each prototype, for constructors
    /// that have made objects with several (see `Code::ctor_shared`).
    // gc: pinned ctor_protos_keys; pruned sweep_ctor_protos
    ctor_protos: HashMap<u64, Box<CtorProto>>,
    /// The entries of `ctor_protos` found last, by their prototype's
    /// address: each `new` of a shared constructor (Prototype's
    /// `Class.create`) looks its own up twice, which the map made 100
    /// instructions. Its pointers are valid while their entries are in
    /// the map: entries leave only in `sweep_ctor_protos`, which clears
    /// this first, and any other removal must too.
    // gc: cleared sweep_ctor_protos
    ctor_cache: Box<[(u64, *const CtorProto); CTOR_CACHE]>,
    // gc: fixed (interned as the VM is made, before `atoms_fixed`: never pruned)
    pub(crate) a_prototype: Atom,
    // gc: fixed (interned as the VM is made, before `atoms_fixed`: never pruned)
    pub(crate) a_constructor: Atom,
    // gc: fixed (interned as the VM is made, before `atoms_fixed`: never pruned)
    pub(crate) a_length: Atom,
    // gc: fixed (interned as the VM is made, before `atoms_fixed`: never pruned)
    pub(crate) a_name: Atom,
    // gc: fixed (interned as the VM is made, before `atoms_fixed`: never pruned)
    pub(crate) a_value: Atom,
    /// `done` and `then`, for iterator results and promises.
    // gc: fixed (interned as the VM is made, before `atoms_fixed`: never pruned)
    pub(crate) a_done: Atom,
    // gc: fixed (interned as the VM is made, before `atoms_fixed`: never pruned)
    pub(crate) a_then: Atom,
    /// `next` and `return`, for iterators (pinned: see `Vm::intern`).
    // gc: fixed (interned as the VM is made, before `atoms_fixed`: never pruned)
    pub(crate) a_next: Atom,
    // gc: fixed (interned as the VM is made, before `atoms_fixed`: never pruned)
    pub(crate) a_return: Atom,
    /// The iteration protector (see `symbol::protector`): its bits, as
    /// of prototype epoch `iter_epoch` (`None`: not computed yet). The
    /// current realm's: each realm has its own (`realm::Realm`), as its
    /// prototypes, which entering it swaps in without bumping the epoch.
    pub(crate) iter_bits: u8,
    pub(crate) iter_epoch: Option<u32>,
    /// The protector's bits for arrays, as compiled code checks them (see
    /// `layout::IterGuard`): boxed, at an address the code embeds.
    /// Its family is the current realm's `array_shape`'s, which the realm
    /// keeps; entering another realm clears the guard.
    // gc: compared (compiled code compares an array's family with it, never follows it)
    pub(crate) iter_guard: Box<crate::layout::IterGuard>,
    // gc: fixed (interned as the VM is made, before `atoms_fixed`: never pruned)
    pub(crate) a_writable: Atom,
    // gc: fixed (interned as the VM is made, before `atoms_fixed`: never pruned)
    pub(crate) a_enumerable: Atom,
    // gc: fixed (interned as the VM is made, before `atoms_fixed`: never pruned)
    pub(crate) a_configurable: Atom,
    // gc: fixed (interned as the VM is made, before `atoms_fixed`: never pruned)
    pub(crate) a_get: Atom,
    // gc: fixed (interned as the VM is made, before `atoms_fixed`: never pruned)
    pub(crate) a_set: Atom,
    /// What the JIT worked out about functions' bytecode, for every
    /// function's compilations.
    // gc: pruned condemn_codes
    pub(crate) jit_caches: crate::jit::Caches,
    /// The current realm (see `realm`), and every realm's intrinsics but
    /// the current's (whose slot is blank): empty until a second realm is
    /// made.
    pub(crate) realm: u32,
    // gc: root named_roots, named_root_slots
    pub(crate) realms: Vec<Box<crate::realm::Realm>>,
    /// The promise job queue, which the realms share.
    // gc: root named_roots, named_root_slots
    pub(crate) job_queue: *mut Object,
    /// `ShadowRealm.prototype`, … (see `shadow::Root`).
    // gc: realm
    pub(crate) shadow_roots: Vec<Obj>,
    /// Active `(host_data_addr, key)` pairs currently inside a host
    /// `resolve` hook, to prevent reentrant recursion.
    // gc: rust (`Box<HostData>` addresses and held `Key`s: no GC cell addresses)
    pub(crate) resolving: Vec<(usize, Key)>,
    /// Active `host_data_addr`s currently inside a host `enumerate` hook.
    // gc: rust (`Box<HostData>` addresses: no GC cell addresses)
    pub(crate) enumerating: Vec<usize>,
}

// See `Vm`'s "Threads" for why neither is `Send` or `Sync`.
impl !Send for Vm {}
impl !Sync for Vm {}
impl !Send for Value {}
impl !Sync for Value {}

impl Vm {
    /// The VM stack's real end: `stack_end` and its spare slots.
    pub(crate) fn stack_limit(&self) -> usize {
        self.stack_end as usize + STACK_SPARE * std::mem::size_of::<Value>()
    }
}

impl Default for Vm {
    fn default() -> Self {
        Self::new()
    }
}

/// Values rooted until it drops (see [`Vm::root_scope`]): `handles` cut
/// back to where it was. It must not outlive the `Vm`, which it doesn't
/// borrow (the VM is used meanwhile).
#[must_use]
pub(crate) struct RootScope {
    vm: *mut Vm,
    depth: usize,
}

impl Drop for RootScope {
    #[inline(always)]
    fn drop(&mut self) {
        unsafe { (*self.vm).handles.truncate(self.depth) };
    }
}

impl Vm {
    /// A VM; panics if no heap is free (see [`Vm::try_new`]).
    pub fn new() -> Vm {
        Self::try_new().unwrap_or_else(|| panic!("more than {} heaps alive at once", crate::heap::HEAPS))
    }

    /// A VM, or `None` if no heap is free: [`crate::heap::HEAPS`] can be
    /// alive at once in a process.
    pub fn try_new() -> Option<Vm> {
        Heap::try_new().map(Vm::with_heap)
    }

    /// A VM on `heap`.
    #[allow(clippy::disallowed_methods)] // (The VM's core: it roots what it makes itself.)
    pub(crate) fn with_heap(heap: Heap) -> Vm {
        // Zeroed, so fresh pages from the kernel, touched only as frames
        // reach them (a frame sets its registers when pushed); filling it
        // faulted in all 2 MiB at startup.
        let mut stack = vec![Value::from_bits(0); STACK_VALUES].into_boxed_slice();
        // (Frames end by `stack_end`, the slot past them kept: the one
        // `interp::with_top_acc` puts `acc` in above a frame.)
        let stack_end = unsafe { stack.as_mut_ptr().add(stack.len() - STACK_SPARE) };
        let mut vm = Vm {
            heap,
            shapes: Vec::new(),
            zombies: Vec::new(),
            condemned_shapes: Vec::new(),
            shapes_made: 0,
            cells_made: 0,
            field_cells: Default::default(),
            dictionary_cell: std::ptr::null(),
            roots: HashMap::default(),
            wide_transitions: Default::default(),
            atoms: Vec::new(),
            atom_ids: HashMap::default(),
            atom_used: Vec::new(),
            atom_strings: Vec::new(),
            atoms_free: Vec::new(),
            held_atoms: Vec::new(),
            handle_atoms: Vec::new(),
            holding: false,
            in_js: false,
            draining_jobs: false,
            job_policy: JobPolicy::Automatic,
            job_head: 0,
            job_host: None,
            held_serial: 0,
            held_next: 0,
            held_by: Vec::new(),
            keyed_strings: Vec::new(),
            keyed_young: 0,
            atoms_fixed: usize::MAX,
            atoms_poison: std::env::var_os("CLOISON_GC_ATOMS_POISON").is_some(),
            codes: Vec::new(),
            int_fields: Vec::new(),
            code_set: Default::default(),
            builtins: Default::default(),
            condemned: Vec::new(),
            jit_caches: Default::default(),
            global: std::ptr::null_mut(),
            global_receiver: crate::realm::GlobalReceiver(Value::EMPTY),
            global_lexicals: std::ptr::null_mut(),
            object_prototype: std::ptr::null_mut(),
            function_prototype: std::ptr::null_mut(),
            array_prototype: std::ptr::null_mut(),
            string_prototype: std::ptr::null_mut(),
            missing_holder: std::ptr::null_mut(),
            string_shape: std::ptr::null(),
            strings: HashMap::default(),
            proto_epoch: 0,
            lookups: vec![std::cell::Cell::new(LookupEntry::EMPTY); LOOKUPS].into_boxed_slice(),
            megas: vec![MegaEntry::EMPTY; 1 + MEGAS].into_boxed_slice(),
            mega_misses: vec![0; 1 + MEGAS].into_boxed_slice(),
            mega_stores: vec![MegaStore::EMPTY; 1 + MEGAS].into_boxed_slice(),
            megamorphic: Default::default(),
            interp_megas: vec![InterpMega::EMPTY; INTERP_MEGAS].into_boxed_slice(),
            typed_lengths: [TypedLength::EMPTY; TYPED_LENGTHS],
            typed_length_unusual: false,
            typed_lengths_relied: 0,
            relied_slots: Default::default(),
            jit_proto_epoch: 0,
            jitted: Vec::new(),
            home: std::ptr::null(),
            rehomes: 0,
            entered_at: std::ptr::null(),
            serial: {
                static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            },
            field_deps: HashMap::default(),
            relied_cells: HashMap::default(),
            through_deps: HashMap::default(),
            field_epoch: 0,
            code_epoch: 0,
            indices_protected: false,
            density: crate::far::Density::from_env(),
            far_keys: Default::default(),
            views_detached: false,
            checked_length_views: false,
            typed_protos_crossed: false,
            proxies_exist: false,
            proxy_protos: false,
            function_prototype_loc: 0,
            proxy_codes: [std::ptr::null(); 3],
            weak_tables: Vec::new(),
            collections: Vec::new(),
            collections_young: 0,
            kept_alive: Vec::new(),
            error: None,
            stack,
            stack_end,
            warm_tier: std::env::var_os("CLOISON_WARM").is_some(),
            interrupt: InterruptHandle::new(),
            interrupt_callback: None,
            terminating: false,
            termination_epoch: 0,
            cleanup_frames: Vec::new(),
            frame_budget: if std::env::var_os("CLOISON_NO_JIT").is_some() {
                i64::MAX
            } else {
                std::env::var("CLOISON_TIER")
                    .ok()
                    .and_then(|n| n.parse::<i64>().ok())
                    .map_or(TIER_BACK_EDGES, |n| n.max(1))
            },
            tier_calls: 0,
            osr_regs: std::ptr::null_mut(),
            interp_top: std::ptr::null_mut(),
            native_limit: 0,
            redo_call: false,
            conv_redo: false,
            conv_replays: false,
            conv_error: None,
            conv_thrown: false,
            store_failed: false,
            open_upvalues: Vec::new(),
            type_names: [None; 11],
            handles: Vec::new(),
            #[cfg(feature = "gc-check")]
            scope_roots: 0,
            #[cfg(feature = "gc-check")]
            no_collect: 0,
            joins: Vec::new(),
            host_scopes: 0,
            host_data: Vec::new(),
            globals: Default::default(),
            host_error: None,
            unmovable: 0,
            max_frame: crate::interp::HEADER,
            function_shape: std::ptr::null(),
            method_shape: std::ptr::null(),
            generator_function_shape: std::ptr::null(),
            async_function_shape: std::ptr::null(),
            async_generator_function_shape: std::ptr::null(),
            array_shape: std::ptr::null(),
            proto_object_shape: std::ptr::null(),
            function_call_fn: std::ptr::null_mut(),
            function_apply_fn: std::ptr::null_mut(),
            pending_args: (std::ptr::null(), 0),
            held_args: Vec::new(),
            native_top: std::ptr::null_mut(),
            constructing: false,
            callee: std::ptr::null_mut(),
            array_fn: std::ptr::null_mut(),
            date_prototype: std::ptr::null_mut(),
            number_prototype: std::ptr::null_mut(),
            bigint_prototype: std::ptr::null_mut(),
            error_prototypes: Vec::new(),
            typed_prototypes: Vec::new(),
            typed_constructors: Vec::new(),
            collection_prototypes: Vec::new(),
            promise_roots: Vec::new(),
            iterator_roots: Vec::new(),
            derived_construct: Value::UNDEFINED,
            template_cache: Default::default(),
            intrinsic_code: std::ptr::null(),
            symbols: Default::default(),
            symbol_registry: Default::default(),
            symbol_count: 0,
            symbol_roots: Vec::new(),
            a_sym_iterator: Atom(0),
            a_hole: Atom(0),
            a_sym_species: Atom(0),
            a_sym_spreadable: Atom(0),
            a_sym_to_string_tag: Atom(0),
            a_sym_to_primitive: Atom(0),
            to_primitive_defined: false,
            has_instance_defined: false,
            a_sym_has_instance: Atom(0),
            has_instance_fn: std::ptr::null_mut(),
            new_target: Value::EMPTY,
            native_new_target: (Value::EMPTY, Value::EMPTY),
            eval_envs: Vec::new(),
            eval_depth: 0,
            eval_params_blocked: Vec::new(),
            eval_cache: Default::default(),
            eval_kept: 0,
            eval_uses: 0,
            eval_seen: Default::default(),
            thrower: std::ptr::null_mut(),
            mapped_args: Vec::new(),
            released_mark: None,
            arguments_shape: std::ptr::null(),
            iter_result_shape: std::ptr::null(),
            strict_arguments_callee: Value::UNDEFINED,
            strict_arguments_shape: std::ptr::null(),
            mapped_arguments_shape: std::ptr::null(),
            key_cache: Vec::new(),
            eval_function: std::ptr::null_mut(),
            regexp_prototype: std::ptr::null_mut(),
            regexp_fns: [std::ptr::null_mut(); REGEXP_FNS],
            regexp_atoms: [Atom(0); REGEXP_FNS],
            regexp_proto_shape: std::ptr::null(),
            regexp_slots: [0; REGEXP_FNS],
            regexp_relied: (0, 0),
            regexp_species_shapes: (std::ptr::null(), std::ptr::null()),
            regexp_species_slots: [0; 2],
            regexp_species_getter: Value::UNDEFINED,
            boolean_prototype: std::ptr::null_mut(),
            bound_fns: [std::ptr::null_mut(); 2],
            from_async_helper: Value::UNDEFINED,
            dispose_roots: Vec::new(),
            modules: Default::default(),
            declared: Default::default(),
            lexical_declared: Default::default(),
            script_declared: Default::default(),
            exotic_annex_b_skipped: Vec::new(),
            regexps: HashMap::default(),
            regexp_literals: HashMap::default(),
            caps_buf: Vec::new(),
            match_shapes: Vec::new(),
            regexp_shapes: (std::ptr::null(), std::ptr::null()),
            a_last_index: Atom(0),
            a_source: Atom(0),
            a_regexp_source: Atom(0),
            a_index: Atom(0),
            a_input: Atom(0),
            array_buffer_prototype: std::ptr::null_mut(),
            legacy_match: (Value::EMPTY, Vec::new()),
            legacy_input: Value::EMPTY,
            legacy_valid: true,
            regexp_constructor: std::ptr::null_mut(),
            shared: crate::shared::State::default(),
            shared_atomics: std::ptr::null_mut(),
            can_block: true,
            agent: crate::agent::State::default(),
            temporal: crate::temporal::State::default(),
            intl_roots: Vec::new(),
            #[cfg(feature = "intl")]
            intl: crate::intl::State::default(),
            single_chars: vec![Value::EMPTY; 256],
            short_strings: vec![Value::EMPTY; SHORT_STRINGS],
            split_cache: vec![(0, 0, Value::EMPTY); SPLIT_CACHE],
            a_to_string: Atom(0),
            a_value_of: Atom(0),
            array_push_fn: std::ptr::null_mut(),
            typed_array_prototype: std::ptr::null_mut(),
            array_pop_fn: std::ptr::null_mut(),
            get_named_via_fn: std::ptr::null_mut(),
            via_loads: 0,
            via_name: Atom(0),
            char_code_at_fn: std::ptr::null_mut(),
            from_char_code_fn: std::ptr::null_mut(),
            math_sqrt_fn: std::ptr::null_mut(),
            math_pow_fn: std::ptr::null_mut(),
            math_max_fn: std::ptr::null_mut(),
            math_min_fn: std::ptr::null_mut(),
            math_abs_fn: std::ptr::null_mut(),
            ctor_protos: HashMap::default(),
            ctor_cache: Box::new([(0, std::ptr::null()); CTOR_CACHE]),
            a_prototype: Atom(0),
            a_constructor: Atom(0),
            a_length: Atom(0),
            a_name: Atom(0),
            a_value: Atom(0),
            a_done: Atom(0),
            a_then: Atom(0),
            a_next: Atom(0),
            a_return: Atom(0),
            iter_bits: 0,
            iter_epoch: None,
            iter_guard: Box::new(crate::layout::IterGuard { fast: 0, family: 0 }),
            a_writable: Atom(0),
            a_enumerable: Atom(0),
            a_configurable: Atom(0),
            a_get: Atom(0),
            a_set: Atom(0),
            realm: 0,
            realms: Vec::new(),
            job_queue: std::ptr::null_mut(),
            shadow_roots: Vec::new(),
            resolving: Vec::new(),
            enumerating: Vec::new(),
        };
        let budget = vm.frame_budget;
        vm.set_tier_back_edges(budget);
        vm.a_prototype = vm.intern_name("prototype");
        vm.a_constructor = vm.intern_name("constructor");
        vm.a_length = vm.intern_name("length");
        vm.a_name = vm.intern_name("name");
        vm.a_value = vm.intern_name("value");
        vm.a_done = vm.intern_name("done");
        vm.a_then = vm.intern_name("then");
        vm.a_next = vm.intern("next");
        vm.a_return = vm.intern("return");
        vm.a_writable = vm.intern_name("writable");
        vm.a_enumerable = vm.intern_name("enumerable");
        vm.a_configurable = vm.intern_name("configurable");
        vm.a_get = vm.intern_name("get");
        vm.a_set = vm.intern_name("set");
        vm.a_to_string = vm.intern_name("toString");
        vm.a_value_of = vm.intern_name("valueOf");
        vm.a_last_index = vm.intern_name("lastIndex");
        vm.a_source = vm.intern_name("source");
        vm.a_regexp_source = vm.intern_name("\u{FDD0}Source");
        vm.a_index = vm.intern_name("index");
        vm.a_input = vm.intern_name("input");
        vm.missing_holder = vm.new_object_with(Class::Plain, Value::NULL, 1).ptr();
        vm.init_realm();
        vm.atoms_fixed = vm.atoms.len();
        vm
    }

    /// Make the current realm's intrinsics: its global object, the
    /// builtins.
    #[allow(clippy::disallowed_methods)] // (The VM's core: it roots what it makes itself.)
    pub(crate) fn init_realm(&mut self) {
        self.init_realm_with(None);
    }

    #[allow(clippy::disallowed_methods)] // (The VM's core: it roots what it makes itself.)
    pub(crate) fn init_realm_with(
        &mut self,
        host_global: Option<(std::rc::Rc<crate::cx::HostClassInner>, std::rc::Rc<dyn std::any::Any>)>,
    ) {
        let vm = self;
        vm.start_builtins();
        vm.object_prototype = vm.new_object_with(Class::Plain, Value::NULL, 4).ptr();
        let op = object_value(vm.object_prototype);
        // `Function.prototype` is itself a function (returning `undefined`).
        let fp = vm.new_object_with(Class::Native, op, 0);
        let code = vm.native_code("", function_prototype_fn, 0, crate::jit::Ty::Any, false);
        unsafe { crate::realm::init_native(fp.ptr(), code, vm.realm) };
        vm.function_prototype = fp.ptr();
        vm.array_prototype = vm.new_object_with(Class::Array, op, 4).ptr();
        // `String.prototype` is a string object (of `""`, set below) and
        // `Number.prototype` a number object (of 0).
        vm.string_prototype = vm.new_object_with(Class::Wrapper, op, 4).ptr();
        // Room for the builtins and the script's globals in the object
        // itself: out-of-line globals cost compiled code a load each, and
        // aren't folded as constants. (64 slots, the builtins took them
        // all: DeltaBlue +20% instructions.)
        let global_exotic = if let Some((cls, data)) = host_global {
            let proto = if cls.traps.get_prototype.is_some() {
                Value::NULL
            } else {
                match &cls.proto {
                    crate::cx::ProtoPolicy::ObjectPrototype => op,
                    crate::cx::ProtoPolicy::Null => Value::NULL,
                    crate::cx::ProtoPolicy::Fixed(g) => g.raw_value(),
                    // Replaced by `realm::create_with_host_global` once the
                    // realm's intrinsics exist.
                    crate::cx::ProtoPolicy::FromRealm(_) => op,
                }
            };
            let exotic = cls.shape_exotic;
            let o = vm.alloc_host_object(proto, GLOBAL_CAPACITY, data, cls.slots, cls.finalize, Some(cls), 0);
            vm.global = o.ptr();
            exotic
        } else {
            vm.global = vm.new_object_with(Class::Plain, op, GLOBAL_CAPACITY).ptr();
            0
        };
        vm.global_lexicals = vm.new_object_with(Class::Plain, Value::NULL, LEXICAL_CAPACITY).ptr();

        let fp = object_value(vm.function_prototype);
        let root = vm.root_shape(Class::Function, fp, FUNCTION_CAPACITY);
        // Functions' `prototype` isn't enumerable nor configurable;
        // prototypes' `constructor` isn't enumerable.
        vm.function_shape = vm.transition_with(root, vm.a_prototype, DONT_ENUM | DONT_DELETE);
        {
            let s = vm.function_shape.live();
            vm.function_prototype_loc = s.location(s.lookup(vm.a_prototype).expect("functions' prototype"));
        }
        // (Arrows' and methods': no `prototype`, the same capacity, so
        // upvalues are where compiled code reads them.)
        vm.method_shape = root;
        let root = vm.root_shape(Class::Plain, op, INITIAL_CTOR_CAPACITY);
        vm.proto_object_shape = vm.transition_with(root, vm.a_constructor, DONT_ENUM);

        vm.array_shape = vm.root_shape(Class::Array, object_value(vm.array_prototype), 0);
        // (Strings, primitives, share the first realm's shape: property
        // reads on one find the current realm's `String.prototype`.)
        if vm.string_shape.is_null() {
            vm.string_shape = vm.root_shape(Class::String, object_value(vm.string_prototype), 0);
            // No value fits a string's "elements" (its code units): element
            // stores' fast paths never take one.
            vm.string_shape.live().elems_code.set(NO_ELEMENTS);
        }
        let empty = vm.new_string(&[]);
        unsafe { (*vm.string_prototype).code.init(empty.to_bits() as *const Code) };
        let ap = vm.array_prototype_obj();
        vm.array_push_fn = vm.define_native(ap, "push", array_push_method, 1, crate::jit::Ty::I32, false).ptr();
        vm.array_pop_fn = vm.define_native(ap, "pop", crate::array::array_pop, 0, crate::jit::Ty::Any, false).ptr();
        vm.get_named_via_fn = vm.native_function("get", get_named_via, 1, crate::jit::Ty::Any, false).ptr();
        let fp = vm.function_prototype_obj();
        let call = vm.define_native(fp, "call", function_call, 1, crate::jit::Ty::Any, false);
        vm.function_call_fn = call.ptr();
        // The constructors, with `prototype` and `constructor` links.
        let g = vm.global_obj();
        for (name, v) in [
            ("NaN", Value::from_f64(f64::NAN)),
            ("Infinity", Value::from_f64(f64::INFINITY)),
            ("undefined", Value::UNDEFINED),
        ] {
            let a = vm.intern_name(name);
            vm.add_property_with(g, a, v, READ_ONLY | DONT_ENUM | DONT_DELETE);
        }
        vm.number_prototype = vm.new_object_with(Class::Wrapper, op, 4).ptr();
        unsafe { (*vm.number_prototype).code.init(Value::from_i32(0).to_bits() as *const Code) };
        let np = vm.number_prototype_obj();
        vm.define_native(np, "toFixed", number_to_fixed, 1, crate::jit::Ty::Any, false);
        vm.define_native(np, "toPrecision", number_to_precision, 1, crate::jit::Ty::Any, false);
        vm.define_native(np, "toString", number_to_string_method, 1, crate::jit::Ty::Any, false);
        vm.define_native(ap, "indexOf", crate::array::array_index_of, 1, crate::jit::Ty::I32, false);
        let math = vm.new_object_with(Class::Plain, op, 16);
        let a = vm.intern_name("Math");
        vm.add_property_with(g, a, object_value(math.ptr()), DONT_ENUM);
        for (name, v) in [
            ("E", std::f64::consts::E),
            ("PI", std::f64::consts::PI),
            ("LN2", std::f64::consts::LN_2),
            ("LN10", std::f64::consts::LN_10),
            ("LOG2E", std::f64::consts::LOG2_E),
            ("LOG10E", std::f64::consts::LOG10_E),
            ("SQRT2", std::f64::consts::SQRT_2),
        ] {
            let a = vm.intern_name(name);
            vm.add_property_with(math, a, Value::from_f64(v), READ_ONLY | DONT_ENUM | DONT_DELETE);
        }
        // Results compiled code takes for doubles (checked, and unboxed:
        // `1 / Math.sqrt(x)` divides doubles), for int32s (`Math.floor`'s
        // and the like: as doubles they would make the fields and elements
        // they go to doubles, Crypto's digits; a call giving another is
        // predicted no more), or of any type (`abs`, `min`, `max`, as
        // often of doubles).
        use crate::jit::Ty::{Any, F64, I32};
        for (name, f, n, ty) in [
            ("log", math_log as NativeFn, 1, F64),
            ("exp", math_exp, 1, F64),
            ("sqrt", math_sqrt, 1, F64),
            ("abs", math_abs, 1, Any),
            ("floor", math_floor, 1, I32),
            ("ceil", math_ceil, 1, I32),
            ("round", math_round, 1, I32),
            ("sin", math_sin, 1, F64),
            ("cos", math_cos, 1, F64),
            ("pow", math_pow, 2, F64),
            ("min", math_min, 2, Any),
            ("max", math_max, 2, Any),
            ("random", math_random, 0, F64),
        ] {
            let fo = vm.define_native(math, name, f, n, ty, false);
            match name {
                "sqrt" => vm.math_sqrt_fn = fo.ptr(),
                "pow" => vm.math_pow_fn = fo.ptr(),
                "max" => vm.math_max_fn = fo.ptr(),
                "min" => vm.math_min_fn = fo.ptr(),
                "abs" => vm.math_abs_fn = fo.ptr(),
                _ => {}
            }
        }
        vm.date_prototype = vm.new_plain(op).ptr();
        for (name, f, proto) in [
            ("Array", array_constructor as NativeFn, vm.array_prototype),
            ("Object", object_constructor as NativeFn, vm.object_prototype),
        ] {
            let c = vm.define_native(g, name, f, 1, crate::jit::Ty::Any, true);
            if name == "Array" {
                vm.array_fn = c.ptr();
            }
            let (a_p, a_c) = (vm.a_prototype, vm.a_constructor);
            vm.add_property_with(c, a_p, object_value(proto), READ_ONLY | DONT_ENUM | DONT_DELETE);
            // Not enumerable, as the builtins' properties.
            vm.add_property_with(unsafe { Obj::from_ptr(proto) }, a_c, object_value(c.ptr()), DONT_ENUM);
        }
        crate::builtins::install(vm);
        vm.finish_builtins();
        // Activate exotic / resolve flags on a host global after standard
        // intrinsics have been installed so bootstrapping does not trigger
        // resolve or define traps.
        if global_exotic != 0 {
            let g = vm.global_obj();
            let s = g.shape().live();
            let proto_exotic = if s.proto.is_cell()
                && Obj::of(s.proto).shape().live().exotic.get() & crate::object::SHAPE_EXOTIC_MOP != 0
            {
                crate::object::SHAPE_EXOTIC_PROTO
            } else {
                0
            };
            let full = global_exotic | proto_exotic;
            let u = vm.add_shape(Shape {
                class: s.class,
                proto: s.proto,
                capacity: Cell::new(s.capacity.get()),
                slots: s.slots.clone().into(),
                elems: s.elems,
                elems_code: Cell::new(if full & crate::object::SHAPE_EXOTIC_MOP != 0 {
                    NO_ELEMENTS
                } else {
                    s.elems_code.get()
                }),
                family: std::ptr::null(),
                push: Cell::new(std::ptr::null_mut()),
                unique: true,
                fixed: false,
                transitions: Default::default(),
                elem_transitions: Default::default(),
                relied: Cell::new(false),
                left: Cell::new(false),
                lineage_relied: Cell::new(false),
                parent: std::ptr::null(),
                mark: Default::default(),
                traced: Cell::new(0),
                pinned: Cell::new(false),
                dictionary: false,
                proto_relied: Cell::new(0),
                proto_lineage: Cell::new(false),
                ext_store_relied: Cell::new(false),
                from_delete: false,
                exotic: Cell::new(full),
            });
            crate::object::set_shape(g.ptr(), u);
        }
    }

    // ---- Names ----

    /// The global object.
    ///
    /// Safe code can't make a cell `Value` out of a pointer (#71), nor
    /// point the VM's own at another place:
    ///
    /// ```compile_fail,E0603
    /// let v = cloison::object::object_value(0x1000 as *mut _);
    /// ```
    ///
    /// ```compile_fail,E0616
    /// let mut vm = cloison::vm::Vm::new();
    /// vm.global = 0x1000 as *mut _;
    /// ```
    ///
    /// ```compile_fail,E0616
    /// let mut vm = cloison::vm::Vm::new();
    /// vm.proto_epoch = 0;
    /// ```
    ///
    /// ```compile_fail,E0616
    /// let mut a = cloison::vm::Vm::new();
    /// let mut b = cloison::vm::Vm::new();
    /// std::mem::swap(&mut a.heap, &mut b.heap);
    /// ```
    ///
    /// ```compile_fail,E0603
    /// cloison::heap::barrier_young(0x1000 as *const u8, 0x1008 as *const u64);
    /// ```
    pub fn global_object(&self) -> Local {
        self.local(object_value(self.global))
    }

    /// Bytes of heap blocks in use (see `Heap::allocated`).
    pub fn heap_allocated(&self) -> usize {
        self.heap.allocated()
    }

    /// Let the heap use no more than `bytes` of blocks (as
    /// `CLOISON_HEAP_LIMIT`, which is in MiB; clamped to between 8 MiB and
    /// the heap's address space). Near it collections are full ones; past
    /// it, what the builtins know is too big throws a RangeError (see
    /// [`Vm::check_array_room`]), and any other allocation panics with a
    /// message starting with [`crate::heap::OUT_OF_MEMORY`], which leaves
    /// the VM as between runs to a `catch_unwind` (or poisoned, if a
    /// collection reached the limit).
    pub fn set_heap_limit(&mut self, bytes: usize) {
        self.heap.set_limit(bytes);
    }

    /// A RangeError if an array of `len` elements, a word each, is more
    /// than the heap may hold (see [`Vm::set_heap_limit`]): for builtins
    /// that know how long what they make will be (`toReversed`, `with`,
    /// `Array.from`), to throw before filling it, not reach the limit.
    pub(crate) fn check_array_room(&self, len: f64) -> Result<()> {
        if len * 8.0 > self.heap.limit() as f64 {
            return Err(Error::range_error("Invalid array length"));
        }
        Ok(())
    }

    /// [`Vm::check_array_room`] for a string of `len` code units, two
    /// bytes each.
    pub(crate) fn check_string_room(&self, len: f64) -> Result<()> {
        if len * 2.0 > self.heap.limit() as f64 {
            return Err(Error::range_error("Invalid string length"));
        }
        Ok(())
    }

    /// Check every cell of the heap (see `Heap::verify`), for tests: the
    /// cells walked.
    pub fn verify_heap(&mut self) -> usize {
        self.heap.verify()
    }

    /// The atom of name `s`, for good: a caller outside the VM may hold it
    /// across any collection (Codex on #40; the VM's own use `intern_name`,
    /// which the collector frees once nothing names: see `prune_atoms`).
    ///
    /// Any string is a name here, an index-like one (`"0"`) included:
    /// [`Local::get`] and [`Local::set`] read that as the element of the
    /// index, as JavaScript does, so a host needs no rule of its own for
    /// which of the two doors a key wants.
    pub fn intern(&mut self, s: &str) -> Atom {
        let a = self.intern_name(s);
        self.atom_used[a.0 as usize] = PINNED_ATOM;
        a
    }

    /// The atom of name `s`, used now: freed once nothing names it and it
    /// went unused since the marking before (see `prune_atoms`).
    pub(crate) fn intern_name(&mut self, s: &str) -> Atom {
        if self.builtins.installing {
            return self.intern_builtin_name(s);
        }
        self.intern_hashed(s)
    }

    /// Whether atom `a` is name `s`.
    #[inline(always)]
    pub(crate) fn atom_is(&self, a: Atom, s: &str) -> bool {
        self.atoms[a.0 as usize].as_deref() == Some(s)
    }

    /// Atom `a` is used now (see [`Vm::intern_name`]).
    #[inline(always)]
    pub(crate) fn use_atom(&mut self, a: Atom) {
        let used = &mut self.atom_used[a.0 as usize];
        if *used != PINNED_ATOM {
            *used = crate::gc::code_epoch();
        }
        self.hold_atom(a);
    }

    /// [`Vm::intern_name`] by hashing it.
    pub(crate) fn intern_hashed(&mut self, s: &str) -> Atom {
        let epoch = crate::gc::code_epoch();
        if let Some(&a) = self.atom_ids.get(s) {
            self.use_atom(a);
            return a;
        }
        let name: std::rc::Rc<str> = s.into();
        let a = match self.atoms_free.pop() {
            Some(i) => {
                self.atoms[i as usize] = Some(name.clone());
                if let Some(v) = self.atom_strings.get_mut(i as usize) {
                    *v = Value::EMPTY;
                }
                self.atom_used[i as usize] = epoch;
                self.held_by[i as usize] = 0;
                Atom(i)
            }
            None => {
                self.atoms.push(Some(name.clone()));
                self.atom_used.push(epoch);
                self.held_by.push(0);
                Atom(self.atoms.len() as u32 - 1)
            }
        };
        self.hold_atom(a);
        self.atom_ids.insert(name, a);
        a
    }

    /// Keep `a` alive in `handle_atoms` for the enclosing `HandleScope`
    /// unless it is already permanently pinned (`PINNED_ATOM`).
    #[inline]
    pub(crate) fn root_handle_atom(&mut self, a: Atom) {
        if self.atom_used.get(a.0 as usize).copied() != Some(PINNED_ATOM) {
            self.handle_atoms.push(a);
        }
    }

    /// `a`, which a native took: kept while that native runs (see
    /// `held_atoms`).
    #[inline]
    pub(crate) fn hold_atom(&mut self, a: Atom) {
        if self.holding
            && let Some(by) = self.held_by.get_mut(a.0 as usize)
            && *by != self.held_serial
        {
            *by = self.held_serial;
            self.held_atoms.push(a);
        }
    }

    /// Run `f`, atom `a` kept till it returns, whoever runs (see
    /// `held_atoms`): for an atom the runtime holds across user code
    /// outside a native, one an opcode interned. (Unwinding, the run's
    /// `RunState` or the native's caller drops it.) Only `a` is dropped
    /// after: what the running native took meanwhile (`hold_atom`, which
    /// takes an atom once) it keeps till it returns.
    #[inline(always)]
    pub(crate) fn holding_atom<R>(&mut self, a: Atom, f: impl FnOnce(&mut Vm) -> R) -> R {
        let n = self.hold_atom_now(a);
        let r = f(self);
        self.unhold_atom(n);
        r
    }

    /// Run `f` while keeping every atom in `atoms` live across GC
    /// (`prune_atoms`), releasing them on return or unwind without disturbing
    /// atoms held by enclosing natives or frames.
    pub(crate) fn holding_atoms<R>(
        &mut self,
        atoms: impl IntoIterator<Item = Atom>,
        f: impl FnOnce(&mut Vm) -> R,
    ) -> R {
        struct Guard<'a> {
            vm: &'a mut Vm,
            base: usize,
            count: usize,
        }
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                for i in (self.base..self.base + self.count).rev() {
                    self.vm.unhold_atom(i);
                }
            }
        }
        let base = self.held_atoms.len();
        self.held_atoms.extend(atoms);
        let count = self.held_atoms.len() - base;
        let guard = Guard { vm: self, base, count };
        f(guard.vm)
    }

    /// Keep atom `a` till [`Vm::unhold_atom`] is given the place returned
    /// (see [`Vm::holding_atom`]).
    #[inline(always)]
    pub(crate) fn hold_atom_now(&mut self, a: Atom) -> usize {
        self.held_atoms.push(a);
        self.held_atoms.len() - 1
    }

    /// Drop the atom [`Vm::hold_atom_now`] kept at place `n`.
    #[inline(always)]
    pub(crate) fn unhold_atom(&mut self, n: usize) {
        // (Those past `n` the running native's, which drops them all:
        // their order doesn't matter.)
        if n < self.held_atoms.len() {
            self.held_atoms.swap_remove(n);
        }
    }

    /// Run a native (`f`): the atoms it takes are kept until it returns
    /// (see `held_atoms`).
    ///
    /// The native has the VM as a `&mut Vm`, which safe code can swap with
    /// another VM's or replace (`std::mem::swap`, `replace`). Dropped so
    /// while the native runs, the VM aborts the process at once (see
    /// `Drop for Vm`). Kept alive, on the native's return, or its
    /// unwinding, the VM here must be the one it was given
    /// (its `serial`), else the process aborts (see [`Vm::entered`],
    /// #357). Not that some VM entered here is: the native of a VM
    /// swapped in, called by a getter of it that the first native's
    /// operation ran, can swap the first VM back under its own frames.
    /// (The VM given was entered here, and is so still if it is here: it
    /// isn't entered anywhere else, see `interp::Running`.) The natives
    /// not run through here are the built-in ones `interp::leaf_call`
    /// calls (`vm::is_leaf`: `Math`'s and the like), which swap nothing.
    #[inline(always)]
    pub(crate) fn run_native<R>(&mut self, f: impl FnOnce(&mut Vm) -> Result<R>) -> Result<R> {
        /// The check, on unwinding too: what unwinding puts back
        /// (`RunState`, `interp::Running`), it writes to the VM here.
        struct Given<'a>(&'a mut Vm, u64);
        impl Drop for Given<'_> {
            #[inline(always)]
            fn drop(&mut self) {
                if self.0.serial != self.1 {
                    moved_running("a native")
                }
                debug_assert!(self.0.entered());
            }
        }
        let saved = (self.held_atoms.len(), self.holding, self.held_serial);
        let epoch = self.termination_epoch;
        self.held_next += 1;
        (self.holding, self.held_serial) = (true, self.held_next);
        let serial = self.serial;
        let given = Given(self, serial);
        let r = f(&mut *given.0);
        drop(given);
        self.held_atoms.truncate(saved.0);
        (self.holding, self.held_serial) = (saved.1, saved.2);
        if self.termination_epoch != epoch {
            self.conv_thrown = false;
            self.conv_error = None;
            return Err(Error::termination());
        }
        r
    }

    /// Run JS from the runtime (`f`): what it takes isn't the native's
    /// calling it (see `held_atoms`).
    #[inline(always)]
    pub(crate) fn run_js<R>(&mut self, f: impl FnOnce(&mut Vm) -> R) -> R {
        let was = std::mem::replace(&mut self.holding, false);
        // (Nor is the interpreter's runtime call running: see
        // `interp::active_frame_of`.)
        let top = std::mem::replace(&mut self.interp_top, std::ptr::null_mut());
        // (JavaScript is running: what is below it is suspended until it
        // ends. See `Vm::in_js`. Put back as it was, so that the
        // outermost entry is the one that clears it and a panic unwinding
        // out of a run or a host entry leaves it right -- `RunState` and
        // `Vm::host` put theirs back too.)
        let js = std::mem::replace(&mut self.in_js, true);
        let r = f(self);
        (self.holding, self.interp_top, self.in_js) = (was, top, js);
        r
    }

    pub fn atom_name(&self, a: Atom) -> &str {
        self.atoms[a.0 as usize].as_deref().expect("the name of an atom freed")
    }

    /// The key value for `name` if it spells a canonical array index, and
    /// `None` -- allocating nothing -- for every other name. For the
    /// host's named operations: an `Atom` is a name, and the engine's own
    /// code reaches an element through the keyed paths alone, its bytecode
    /// knowing at compile time which door a property access wants. A host
    /// doesn't, so `Local::get` and `Local::set` send an index-like name
    /// through the keyed door rather than past the element it names.
    pub(crate) fn index_key_of(&mut self, name: Atom) -> Option<Value> {
        let i = crate::props::index_of_name(self.atom_name(name))?;
        // The index as a number, not the name's own string:
        // `Vm::property_key` reads `Key::Index` straight out of either, and
        // a number is a value and not a cell, so a named operation makes
        // nothing in the heap -- which matters because it makes the key
        // before its guards have run (`Local::get`).
        Some(Value::number(f64::from(i)))
    }

    // ---- Shapes ----

    /// Shapes made so far and the bytes they take with their slot vectors,
    /// transitions and field cells; codes, the bytes they take, and those
    /// of them pinned; zombie shapes (`CLOISON_SIZES`).
    pub fn memory_stats(&self) -> [usize; 6] {
        // (Each slot table once.)
        let mut tables: crate::jit::HashSet<usize> = Default::default();
        let shape_bytes: usize = self
            .shapes
            .iter()
            .map(|s| {
                let t = s.slots.table();
                size_of::<Shape>()
                    + if tables.insert(t as *const _ as usize) { t.bytes() } else { 0 }
                    + s.transitions.bytes()
                    + s.elem_transitions.bytes()
            })
            .sum::<usize>()
            + self.field_cells.len() * size_of::<FieldCell>();
        let code_bytes = self.codes.iter().map(|c| c.footprint()).sum();
        let pinned = self.codes.iter().filter(|c| c.pinned.get()).count();
        [self.shapes.len(), shape_bytes, self.codes.len(), code_bytes, pinned, self.zombies.len()]
    }

    /// The shapes the VM's tables hold: each realm's intrinsics'.
    pub(crate) fn fixed_shapes(&self) -> Vec<*const Shape> {
        let mut out = vec![self.string_shape];
        crate::realm::current_shapes(self, &mut out);
        for r in &self.realms {
            r.shapes(&mut out);
        }
        out.retain(|s| !s.is_null());
        out
    }

    /// The keys of the shapes `which` takes, each table once: a unique
    /// shape's successors share its keys' table, each its longer prefix
    /// (an object given 5,000 properties made 5,000 shapes, whose keys
    /// walked one by one were 12 million).
    pub(crate) fn shape_keys(&self, which: impl Fn(&Shape) -> bool, mut f: impl FnMut(Atom)) {
        let mut tables: crate::jit::HashMap<*const Atom, &[Atom]> = Default::default();
        for s in self.shapes.iter().filter(|s| which(s)) {
            let keys = s.keys();
            let t = tables.entry(keys.as_ptr()).or_insert(keys);
            if keys.len() > t.len() {
                *t = keys;
            }
        }
        for keys in tables.values() {
            keys.iter().for_each(|&a| f(a));
        }
    }

    /// After a full marking, its codes condemned: free the atoms nothing
    /// names any more (#33: a property name, a symbol, was kept for good).
    /// One is named by a live shape's keys or transitions, a code's inline caches' names (which the JIT's code
    /// takes its names from), a live symbol (`symbols`, its cell's atom),
    /// a registered symbol, a realm's declarations or a cached `eval`'s,
    /// a running native (`held_atoms`); one used since the marking before (`intern_name`) stays, as Rust
    /// code may hold it, and the VM's own, and one `intern` gave (for good). The tables keyed by atoms forget.
    /// `since`: the code epoch this heap's marking before began in (not
    /// the marking's own less one: other heaps' markings bump it too, #222).
    pub(crate) fn prune_atoms(&mut self, since: u32) {
        let n = self.atoms.len();
        let fixed = self.atoms_fixed.min(n);
        let mut live = vec![false; n];
        live[..fixed].fill(true);
        for i in fixed..n {
            live[i] = self.atoms[i].is_none() || self.atom_used[i] >= since;
        }
        let mut keep = |a: Atom| {
            if let Some(l) = live.get_mut(a.0 as usize) {
                *l = true;
            }
        };
        // (A dead shape's keys aren't read: no object has it.)
        self.shape_keys(|_| true, &mut keep);
        for s in self.shapes.iter() {
            s.transitions.borrow().iter().for_each(|&(a, _, _)| keep(a));
        }
        self.wide_transitions.keys().for_each(|&(_, a, _)| keep(Atom(a)));
        for c in self.codes.iter().chain(self.condemned.iter()) {
            c.ic_names.iter().for_each(|&a| keep(a));
        }
        self.symbols.keys().for_each(|&a| keep(a));
        for &o in self.symbol_registry.values() {
            let a = unsafe { Obj::from_ptr(o) }.elems_len();
            if a != crate::symbol::NO_ATOM {
                keep(Atom(a));
            }
        }
        for set in [&self.declared, &self.lexical_declared, &self.script_declared] {
            set.iter().for_each(|&a| keep(a));
        }
        for r in &self.realms {
            r.declared_atoms(&mut keep);
        }
        self.eval_cache.values().flatten().for_each(|e| {
            e.declared.iter().for_each(|&a| keep(a));
            e.plain_declared.iter().for_each(|&a| keep(a));
            e.function_names.iter().for_each(|&a| keep(a));
            e.annex_b.iter().for_each(|&a| keep(a));
            e.annex_b_decls.iter().for_each(|&a| keep(a));
        });
        self.held_atoms.iter().for_each(|&a| keep(a));
        self.handle_atoms.iter().for_each(|&a| keep(a));
        let mut freed = 0;
        for (i, &l) in live.iter().enumerate().skip(fixed) {
            if !l && let Some(name) = self.atoms[i].take() {
                self.atom_ids.remove(&*name);
                if let Some(v) = self.atom_strings.get_mut(i) {
                    *v = Value::EMPTY;
                }
                if !self.atoms_poison {
                    self.atoms_free.push(i as u32);
                }
                freed += 1;
            }
        }
        if freed > 0 {
            self.forget_lookups();
            for e in self.mega_stores[1..].iter_mut() {
                *e = MegaStore::EMPTY;
            }
            self.key_cache.clear();
        }
    }

    /// The shapes made, by index (for the collector).
    pub(crate) fn shape_at(&self, i: usize) -> &Shape {
        &self.shapes[i]
    }

    pub(crate) fn shape_count(&self) -> usize {
        self.shapes.len()
    }

    /// Shapes made since a full marking last collected them (see
    /// `gc::SHAPE_SWEEP_MIN`).
    pub(crate) fn shapes_made(&self) -> usize {
        self.shapes_made
    }

    pub(crate) fn reset_shapes_made(&mut self) {
        self.shapes_made = 0;
        self.cells_made = 0;
        self.builtins.shapes_unswept = false;
    }

    /// Field cells made since a full marking last collected shapes.
    pub(crate) fn cells_made(&self) -> usize {
        self.cells_made
    }

    pub(crate) fn cell_count(&self) -> usize {
        self.field_cells.len()
    }

    /// A new field cell, for a slot table to have.
    pub(crate) fn new_field_cell(&mut self) -> *const FieldCell {
        let p = self.field_cells.alloc();
        self.cells_made += 1;
        if self.cells_made.is_multiple_of(4096) {
            self.shapes_made_check();
        }
        p
    }

    /// Shapes and cells are outside the heap: a program that makes them
    /// and little else would rarely collect. Once enough are made, a
    /// collection at the next safepoint (see `gc::SHAPE_FULL_MIN`); a
    /// minor one, if the last full marking condemned shapes, which it frees
    /// once the sweep is over (else they wait for the next marking, while
    /// as many more are made: del.js's peak).
    fn shapes_made_check(&mut self) {
        if self.shapes_full() || !self.condemned_shapes.is_empty() && !self.heap.gc.marking {
            self.heap.requested.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// After a full marking: the constructor tracking for prototypes it
    /// left unmarked goes (their addresses may be reused), the others'
    /// root shapes are live.
    pub(crate) fn sweep_ctor_protos(&mut self, live: impl Fn(usize) -> bool) {
        let epoch = crate::gc::code_epoch();
        self.ctor_cache.fill((0, std::ptr::null()));
        self.ctor_protos.retain(|&p, e| {
            if !live(p as usize) {
                return false;
            }
            let s = e.root.get();
            if !s.is_null() {
                s.live().mark.store(epoch, std::sync::atomic::Ordering::Relaxed);
            }
            true
        });
    }

    /// After a full marking, the shapes it didn't find live, nor were made
    /// or given to an object since it began, nor are pinned: no object has
    /// one or can be given one (no live shape has a transition to it, no
    /// cache or table holds it, compiled code doesn't make it). Each becomes
    /// a zombie: its transitions, push cache and prototype dropped (the
    /// prototype may die), its capacity impossible, kept so that its
    /// address isn't reused while compiled code, caches or the JIT's
    /// records may still compare a shape with it (never equal now) or read
    /// its slots: then freed (`free_zombies`).
    pub(crate) fn sweep_shapes(&mut self, from: u32) {
        use std::sync::atomic::Ordering::Relaxed;
        let mut t = std::time::Instant::now();
        let live = |s: *const Shape| s.live().pinned.get() || s.live().mark.load(Relaxed) >= from;
        let (keep, dead): (Vec<_>, Vec<_>) = std::mem::take(&mut self.shapes).into_iter().partition(|s| live(&**s));
        self.shapes = keep;
        if !dead.is_empty() {
            self.interp_megas.fill(InterpMega::EMPTY);
            self.typed_lengths = [TypedLength::EMPTY; TYPED_LENGTHS];
        }
        let ph = &mut self.heap.gc.shape_phases;
        (ph.dead, ph.shapes_left, ph.any) = (dead.len(), self.shapes.len(), true);
        if dead.is_empty() {
            self.heap.gc.shape_phases.sweep = crate::gc::lap(&mut t);
            self.free_zombies();
            return;
        }
        for s in &self.shapes {
            s.transitions.retain(|&(_, _, t)| live(t));
            s.elem_transitions.retain(|&(_, t)| live(t));
            // Compiled code moves arrays to the shapes a push cache names
            // (a zombie's prototype is null): those of the dead go, as do
            // the entries of dead keys.
            let p = s.push.get();
            if !p.is_null() {
                let c = unsafe { &mut *p };
                for e in c.to.iter_mut() {
                    let key_dead = e.0 > crate::layout::FIELD_NUM && !live(e.0 as *const Shape);
                    if e.1 != 0 && (key_dead || !live(e.1 as *const Shape)) {
                        *e = (0, 0);
                    }
                }
                if c.any != 0 && !live(c.any as *const Shape) {
                    c.any = 0;
                }
            }
        }
        // And the megamorphic store table's transitions (entry 0 holds the
        // prototype epoch's address).
        for e in self.mega_stores[1..].iter_mut() {
            if e.shape != 0
                && (!live(e.shape as *const Shape) || e.new_shape != 0 && !live(e.new_shape as *const Shape))
            {
                *e = MegaStore::EMPTY;
            }
        }
        // And the runtime's lookups (`Vm::lookup`) and compiled code's
        // megamorphic loads (`megas`, entry 0 the prototype epoch's
        // address): an entry of a dead shape never matches again, and kept
        // it a zombie. (Compiled code reading objects of a prototype made
        // at each step left 750 there, and as many more they held.)
        for e in self.lookups.iter() {
            let s = e.get().shape;
            if !s.is_null() && !live(s) {
                e.set(LookupEntry::EMPTY);
            }
        }
        for e in self.megas[1..].iter_mut() {
            if e.shape != 0 && !live(e.shape as *const Shape) {
                *e = MegaEntry::EMPTY;
            }
        }
        // (A dead shape is a zombie still: its address may be read.)
        self.wide_transitions.retain(|&(s, _, _), t| live(s as *const Shape) && live(*t));
        self.roots.retain(|_, s| live(*s));
        for mut z in dead {
            z.proto = Value::NULL;
            // (`Shape::is_zombie`.)
            z.capacity.set(u32::MAX);
            z.transitions.clear();
            z.elem_transitions.clear();
            let p = z.push.replace(std::ptr::null_mut());
            if !p.is_null() {
                drop(unsafe { Box::from_raw(p) });
            }
            self.zombies.push(z);
        }
        self.heap.gc.shape_phases.sweep = crate::gc::lap(&mut t);
        self.free_zombies();
    }

    /// Condemn the zombies nothing may read or compare a shape with any
    /// more (see `condemned_shapes`): those no inline cache, lookup table,
    /// push cache, live shape's field or elements, constructor tracking or
    /// state of the JIT holds (`jit::shape_words`), nor compiled code
    /// (pinned: see `jit`'s relocations), nor a zombie kept (its parent,
    /// family, fields: the JIT reads a kept one's).
    fn free_zombies(&mut self) {
        // (Its scan of the caches and the JIT's state, once for many: at
        // every sweep, it took code-load 0.75% more instructions.)
        if self.zombies.len() < ZOMBIES_MIN {
            return;
        }
        let mut t = std::time::Instant::now();
        /// The zombies found held, those whose own references are still to
        /// be followed, and the slot tables whose fields were (each once,
        /// all of them: a lineage's shapes share one).
        struct Held {
            held: crate::jit::HashSet<usize>,
            work: Vec<usize>,
            tables: crate::jit::HashSet<usize>,
        }
        impl Held {
            fn hold(&mut self, w: u64) {
                let a = w as usize;
                let zombie = || crate::object::is_shape_address(a) && unsafe { (*(a as *const Shape)).is_zombie() };
                if a != 0 && zombie() && self.held.insert(a) {
                    self.work.push(a);
                }
            }
            fn refs(&mut self, s: &Shape) {
                self.hold(s.parent as u64);
                self.hold(s.family as u64);
                let t = s.slots.table();
                if self.tables.insert(t as *const _ as usize) {
                    for &c in t.all_fields() {
                        if let FieldType::Obj(t) = unsafe { (*c).get() } {
                            self.hold(t as u64);
                        }
                    }
                }
                if let FieldType::Obj(t) = s.elems {
                    self.hold(t as u64);
                }
                for &(k, _) in s.elem_transitions.borrow().iter() {
                    if let FieldType::Obj(t) = k {
                        self.hold(t as u64);
                    }
                }
                let p = s.push.get();
                if !p.is_null() {
                    let c = unsafe { &*p };
                    for &(k, t) in &c.to {
                        self.hold(k);
                        self.hold(t);
                    }
                    self.hold(c.any);
                }
            }
        }
        let mut h = Held { held: Default::default(), work: Vec::new(), tables: Default::default() };
        if !crate::jit::shape_words(self, &mut |w| h.hold(w)) {
            self.heap.gc.shape_phases.zombies = crate::gc::lap(&mut t);
            return;
        }
        for z in &self.zombies {
            if z.pinned.get() {
                h.hold(&**z as *const Shape as u64);
            }
        }
        for c in self.codes.iter().chain(&self.condemned) {
            for ways in c.made_ics() {
                for ic in unsafe { &*ways.get() } {
                    h.hold(ic.shape as u64);
                    h.hold(ic.new_shape as u64);
                }
            }
            h.hold(c.ctor_shape.get() as u64);
            h.hold(c.ctor_result.get() as u64);
        }
        for e in self.lookups.iter() {
            h.hold(e.get().shape as u64);
        }
        for e in self.megas.iter() {
            h.hold(e.shape);
        }
        for e in self.mega_stores.iter() {
            h.hold(e.shape);
            h.hold(e.ft);
            h.hold(e.new_shape);
        }
        for e in self.ctor_protos.values() {
            h.hold(e.root.get() as u64);
        }
        for s in &self.shapes {
            h.refs(s);
        }
        while let Some(a) = h.work.pop() {
            h.refs(unsafe { &*(a as *const Shape) });
        }
        let held = h.held;
        let (keep, free): (Vec<_>, Vec<_>) = std::mem::take(&mut self.zombies)
            .into_iter()
            .partition(|z| held.contains(&(&**z as *const Shape as usize)));
        self.zombies = keep;
        let ph = &mut self.heap.gc.shape_phases;
        (ph.condemned, ph.zombies_left) = (free.len(), self.zombies.len());
        self.condemned_shapes.extend(free);
        self.heap.gc.shape_phases.zombies = crate::gc::lap(&mut t);
    }

    /// The hash of an `eval` of `source` in `place`, for [`Vm::cached_eval`]
    /// and [`Vm::keep_eval`] (`None`: a long source's, not kept): of its
    /// length and its first and last 64 units, as entries are told apart
    /// by their whole source. (Hashing it all took 0.7% of code-load, whose
    /// 1,700 sources of 9 KB are all distinct.)
    pub(crate) fn eval_hash(source: &[u16], place: EvalPlace) -> Option<u64> {
        use std::hash::{BuildHasher, BuildHasherDefault};
        let n = source.len();
        let ends = (&source[..n.min(64)], &source[n.saturating_sub(64)..]);
        (n <= EVAL_CACHE_TEXT_MAX)
            .then(|| BuildHasherDefault::<crate::jit::FxHasher>::default().hash_one((n, ends, place)))
    }

    /// Run `f`, a direct `eval`'s code, with its scope objects on
    /// `eval_envs` (see `intrinsics::eval_env`), in the room one before
    /// left. They are roots while there, so they are taken off on return
    /// and on unwinding alike, as a `handle_scope`'s handles: a panic in
    /// `f` caught by a native would else keep them for the VM's life.
    pub(crate) fn with_eval_envs<T>(
        &mut self,
        envs: impl IntoIterator<Item = Value>,
        f: impl FnOnce(&mut Vm) -> T,
    ) -> T {
        /// The scope objects' place, left as it drops.
        struct Pushed {
            vm: *mut Vm,
            depth: usize,
        }
        impl Drop for Pushed {
            fn drop(&mut self) {
                unsafe { (*self.vm).eval_depth = self.depth };
            }
        }
        if self.eval_depth == self.eval_envs.len() {
            self.eval_envs.push(Vec::new());
        }
        let e = &mut self.eval_envs[self.eval_depth];
        e.clear();
        e.extend(envs);
        let pushed = Pushed { vm: self, depth: self.eval_depth };
        let vm = unsafe { &mut *pushed.vm };
        vm.eval_depth += 1;
        f(vm)
    }

    /// The kept code of an `eval` of `source` in `place` (`hash` their
    /// hash), now used. (Not another realm's: code runs in the realm it was
    /// loaded in.)
    pub(crate) fn cached_eval(&mut self, source: &[u16], place: EvalPlace, hash: Option<u64>) -> Option<&EvalCode> {
        // (One not seen is not kept: no lookup.)
        if !self.eval_seen.contains(&hash?) {
            return None;
        }
        self.eval_uses += 1;
        let (uses, realm) = (self.eval_uses, self.realm);
        let e = self
            .eval_cache
            .get_mut(&hash?)?
            .iter_mut()
            .find(|e| e.place == place && *e.source == *source && e.code.live().realm == realm)?;
        e.used = uses;
        e.recent = true;
        Some(e)
    }

    /// Keep `code` (`hash` its source's and place's hash), an `eval`'s, for
    /// it to run again: whether it is kept. Not the first time (see
    /// `Vm::eval_seen`), nor a long one's (run once, likely), nor one with
    /// a template, whose tagged templates' strings arrays are each
    /// evaluation's own (a new parse of it: `template_object`'s sites are
    /// the code's).
    pub(crate) fn keep_eval(&mut self, hash: Option<u64>, code: EvalCode) -> bool {
        let Some(hash) = hash.filter(|_| !code.source.contains(&(b'`' as u16))) else {
            return false;
        };
        if self.eval_seen.len() >= EVAL_SEEN_MAX {
            self.eval_seen.clear();
        }
        if self.eval_seen.insert(hash) {
            return false;
        }
        if self.eval_kept >= EVAL_CACHE_MAX
            && let Some((h, i)) = self
                .eval_cache
                .iter()
                .flat_map(|(&h, es)| es.iter().enumerate().map(move |(i, e)| (h, i, e.used)))
                .min_by_key(|&(_, _, used)| used)
                .map(|(h, i, _)| (h, i))
        {
            let es = self.eval_cache.get_mut(&h).unwrap();
            es.swap_remove(i);
            if es.is_empty() {
                self.eval_cache.remove(&h);
            }
            self.eval_kept -= 1;
        }
        // (The same source and place of another realm's: replaced.)
        let es = self.eval_cache.entry(hash).or_default();
        if let Some(i) = es.iter().position(|e| e.place == code.place && e.source == code.source) {
            es.swap_remove(i);
            self.eval_kept -= 1;
        }
        let used = self.eval_uses;
        es.push(EvalCode { used, recent: true, ..code });
        self.eval_kept += 1;
        true
    }

    /// As a full marking begins: the `eval`s' code run since the
    /// last one began is live (kept), the rest goes, to be freed if
    /// nothing else has it.
    pub(crate) fn age_eval_cache(&mut self) {
        for es in self.eval_cache.values_mut() {
            es.retain_mut(|e| std::mem::take(&mut e.recent));
        }
        self.eval_cache.retain(|_, es| !es.is_empty());
        self.eval_kept = self.eval_cache.values().map(Vec::len).sum();
        for e in self.eval_cache.values().flatten() {
            crate::gc::mark_code(e.code);
        }
    }

    /// Drop the condemned shapes, and free the field cells no slot table
    /// has any more (a unique shape's, `delete`'s, and a direct `eval`'s
    /// scopes' made a cell for each field): those of the tables of shapes
    /// no live shape descends from, left unused as they drop. The
    /// functions whose code relied on a cell's type are forgotten with it,
    /// its address then another's.
    pub(crate) fn free_condemned_shapes(&mut self) {
        if self.condemned_shapes.is_empty() {
            return;
        }
        let mut t = std::time::Instant::now();
        let ph = &mut self.heap.gc.shape_phases;
        (ph.dropped, ph.any) = (self.condemned_shapes.len(), true);
        let condemned = &mut self.condemned_shapes;
        let freed = crate::object::cells_left_unused(|| condemned.clear());
        self.heap.gc.shape_phases.drop = crate::gc::lap(&mut t);
        if !freed.is_empty() {
            // (The cells these hold are not freed yet: those unused are
            // being freed. Far fewer than those freed, not hashed.)
            let unused = |c: usize| unsafe { (*(c as *const FieldCell)).unused() };
            self.field_deps.retain(|&c, _| !unused(c));
            self.through_deps.retain(|&c, _| !unused(c));
            self.int_fields.retain(|&c| !unused(c as usize));
            for cells in self.relied_cells.values_mut() {
                cells.retain(|&c| !unused(c));
            }
            for &c in &freed {
                unsafe { self.field_cells.free(c) };
            }
        }
        let ph = &mut self.heap.gc.shape_phases;
        (ph.cells_freed, ph.cells_left) = (freed.len(), self.field_cells.len());
        self.heap.gc.shape_phases.cells = crate::gc::lap(&mut t);
    }

    pub(crate) fn add_shape(&mut self, s: Shape) -> *const Shape {
        // (A Rust structure: its prototype is logged if young.)
        self.heap.note(s.proto);
        let mut b = crate::object::ShapeBox::new(s);
        let p = b.as_ptr();
        if b.family.is_null() {
            b.family = p;
        }
        // (Live in a full marking under way: no object it finds has it yet.)
        b.mark.store(crate::gc::code_epoch(), std::sync::atomic::Ordering::Relaxed);
        // The slot's initialization, `family` and `mark` before any later
        // store of `p` by this thread (`set_shape`'s, compiled code's): the
        // marker reads an old object's header (Acquire) and follows the
        // shape's `mark`, `proto` and `parent`. (A `dmb ish` on arm64, a
        // compiler barrier on x86-64.)
        std::sync::atomic::fence(std::sync::atomic::Ordering::Release);
        self.shapes.push(b);
        self.shapes_made += 1;
        if self.shapes_made.is_multiple_of(4096) {
            self.shapes_made_check();
        }
        p
    }

    /// The shared root shape for `class`, `proto` and `capacity`. Marks
    /// `proto` as a prototype.
    pub(crate) fn root_shape(&mut self, class: Class, proto: Value, capacity: u32) -> *const Shape {
        self.root_shape_with_exotic(class, 0, proto, capacity)
    }

    /// Like [`Vm::root_shape`], with host exotic flags `own_exotic`
    /// (`SHAPE_HOST_*`). Non-zero `own_exotic` gets its own root shapes so
    /// exotic and plain `Class::Host` objects never share shapes or caches.
    pub(crate) fn root_shape_with_exotic(
        &mut self,
        class: Class,
        own_exotic: u8,
        proto: Value,
        capacity: u32,
    ) -> *const Shape {
        let key = (class, own_exotic, proto.to_bits(), capacity);
        if let Some(&s) = self.roots.get(&key) {
            // (Live in a full marking under way: it may go to a cache, not
            // an object, as `CreateObject`'s.)
            crate::object::mark_shape(s);
            return s;
        }
        if proto.is_cell() {
            self.make_prototype(Obj::of(proto));
        }
        let proto_exotic =
            if proto.is_cell() && Obj::of(proto).shape().live().exotic.get() & crate::object::SHAPE_EXOTIC_MOP != 0 {
                crate::object::SHAPE_EXOTIC_PROTO
            } else {
                0
            };
        let exotic = own_exotic | proto_exotic;
        let primitive = matches!(class, Class::BigInt | Class::Symbol);
        let s = self.add_shape(Shape {
            class,
            proto,
            capacity: Cell::new(capacity),
            slots: Slots::empty().into(),
            // (BigInts and symbols are made not extensible, sharing this
            // shape: elements of any type, so that no store generalizes
            // them, as `Vm::unique_shape`'s with `no_elements`.)
            elems: if primitive { FieldType::Any } else { FieldType::None },
            // (No value fits a typed array's or buffer's bytes, so stores'
            // fast paths never take them.)
            elems_code: Cell::new(
                if exotic & crate::object::SHAPE_EXOTIC_MOP != 0
                    || primitive
                    || matches!(class, Class::Array | Class::TypedArray)
                    || class.no_elements()
                {
                    NO_ELEMENTS
                } else {
                    0
                },
            ),
            family: std::ptr::null(),
            push: Cell::new(std::ptr::null_mut()),
            unique: false,
            fixed: false,
            transitions: Default::default(),
            elem_transitions: Default::default(),
            relied: Cell::new(false),
            left: Cell::new(false),
            lineage_relied: Cell::new(false),
            parent: std::ptr::null(),
            mark: Default::default(),
            traced: Cell::new(0),
            pinned: Cell::new(false),
            dictionary: false,
            proto_relied: Cell::new(0),
            proto_lineage: Cell::new(false),
            ext_store_relied: Cell::new(false),
            from_delete: false,
            exotic: Cell::new(exotic),
        });
        self.roots.insert(key, s);
        s
    }

    /// A root shape for `proto` and `capacity` that no other gets (see
    /// `Code::ctor_settled`). Marks `proto` as a prototype.
    fn private_root(&mut self, proto: Value, capacity: u32) -> *const Shape {
        if proto.is_cell() {
            self.make_prototype(Obj::of(proto));
        }
        let proto_exotic =
            if proto.is_cell() && Obj::of(proto).shape().live().exotic.get() & crate::object::SHAPE_EXOTIC_MOP != 0 {
                crate::object::SHAPE_EXOTIC_PROTO
            } else {
                0
            };
        self.add_shape(Shape {
            class: Class::Plain,
            proto,
            capacity: Cell::new(capacity),
            slots: Slots::empty().into(),
            elems: FieldType::None,
            elems_code: Cell::new(if proto_exotic != 0 { NO_ELEMENTS } else { 0 }),
            family: std::ptr::null(),
            push: Cell::new(std::ptr::null_mut()),
            unique: false,
            fixed: false,
            transitions: Default::default(),
            elem_transitions: Default::default(),
            relied: Cell::new(false),
            left: Cell::new(false),
            lineage_relied: Cell::new(false),
            parent: std::ptr::null(),
            mark: Default::default(),
            traced: Cell::new(0),
            pinned: Cell::new(false),
            dictionary: false,
            proto_relied: Cell::new(0),
            proto_lineage: Cell::new(false),
            ext_store_relied: Cell::new(false),
            from_delete: false,
            exotic: Cell::new(proto_exotic),
        })
    }

    /// `shape` plus property `name` with attributes `attrs`. Shared shapes
    /// share transitions; unique shapes get a fresh unique successor. Its
    /// slots extend `shape`'s table in place if `shape` has all of it (see
    /// `Slots::with`).
    pub(crate) fn transition_with(&mut self, shape: *const Shape, name: Atom, attrs: u8) -> *const Shape {
        let s = shape.live();
        if !s.unique
            && !s.fixed
            && let Some(t) = self.find_transition(s, name, attrs)
        {
            return t;
        }
        self.note_property(s, name);
        // A dictionary shape gets the property in place.
        if s.dictionary {
            let cell = self.dictionary_cell();
            let slots = s.slots.with(name, attrs, cell);
            // SAFETY: a dictionary's, and no reference into them is used
            // past here.
            unsafe { s.slots.set(slots) };
            return shape;
        }
        let cell = self.new_field_cell();
        let slots = s.slots.with(name, attrs, cell);
        self.unique_left(s);
        let t = self.add_shape(Self::successor(s, slots));
        if !s.unique {
            self.shape_left_stable(s);
            if !s.fixed {
                self.add_transition(s, name, attrs, t);
            }
        }
        t
    }

    /// The shape an object of shape `s` moves to with one property more,
    /// `slots` those of `s` and that one's.
    pub(crate) fn successor(s: &Shape, slots: Slots) -> Shape {
        Shape {
            class: s.class,
            proto: s.proto,
            capacity: Cell::new(s.capacity.get()),
            slots: slots.into(),
            elems: s.elems,
            elems_code: Cell::new(s.elems_code.get()),
            family: std::ptr::null(),
            push: Cell::new(std::ptr::null_mut()),
            // (A fixed shape's successors are unique: see `Shape::fixed`.)
            unique: s.unique || s.fixed,
            fixed: false,
            transitions: Default::default(),
            elem_transitions: Default::default(),
            relied: Cell::new(false),
            left: Cell::new(false),
            lineage_relied: Cell::new(false),
            parent: Self::lineage_parent(s),
            mark: Default::default(),
            traced: Cell::new(0),
            pinned: Cell::new(false),
            dictionary: false,
            proto_relied: Cell::new(0),
            proto_lineage: Cell::new(false),
            ext_store_relied: Cell::new(false),
            from_delete: {
                let p = Self::lineage_parent(s);
                !p.is_null() && p.live().from_delete
            },
            exotic: Cell::new(s.exotic.get()),
        }
    }

    /// An object of shape `s` gets property `name`: what the VM assumes of
    /// objects without it.
    #[inline(always)]
    pub(crate) fn note_property(&mut self, s: &Shape, name: Atom) {
        if name == self.a_sym_to_primitive {
            self.to_primitive_defined = true;
        }
        if name == self.a_sym_has_instance {
            self.has_instance_defined = true;
        }
        if name == self.a_length && s.class == Class::TypedArray {
            self.typed_length_unusual();
        }
    }

    /// Shared shape `s`'s transition for property `name` with attributes
    /// `attrs`, if it has one: from [`Vm::wide_transitions`] if it has
    /// many.
    pub(crate) fn find_transition(&self, s: &Shape, name: Atom, attrs: u8) -> Option<*const Shape> {
        let ts = s.transitions.borrow();
        if ts.len() < WIDE_TRANSITIONS {
            ts.iter().find(|&&(n, a, _)| n == name && a == attrs).map(|&(_, _, t)| t)
        } else {
            self.wide_transitions.get(&(s as *const Shape as usize, name.0, attrs)).copied()
        }
    }

    /// Record shared shape `s`'s transition to `t` (see `find_transition`).
    pub(crate) fn add_transition(&mut self, s: &Shape, name: Atom, attrs: u8, t: *const Shape) {
        let mut ts = s.transitions.borrow_mut();
        ts.push((name, attrs, t));
        let key = s as *const Shape as usize;
        if ts.len() == WIDE_TRANSITIONS {
            for &(n, a, t) in ts.iter() {
                self.wide_transitions.insert((key, n.0, a), t);
            }
        } else if ts.len() > WIDE_TRANSITIONS {
            self.wide_transitions.insert((key, name.0, attrs), t);
        }
    }

    /// Flag `o` as a prototype and give it a unique shape, so that no
    /// inline cache can treat a property added to it as an ordinary
    /// transition (which would skip the epoch bump).
    pub(crate) fn make_prototype(&mut self, o: Obj) {
        if o.flags() & PROTOTYPE != 0 {
            return;
        }
        // (V8 makes a prototype fast again: `ReoptimizeIfPrototype`.)
        self.leave_dictionary(o);
        // SAFETY: the prototype mark, after the object left dictionary mode (as it implies).
        unsafe { o.set_flags(o.flags() | PROTOTYPE) };
        // (A proxy's traps may take any new element's store, and give
        // any symbol's method.)
        if self.proxies_exist && crate::proxy::is_proxy(self, o) {
            self.protect_indices();
            self.to_primitive_defined = true;
            self.has_instance_defined = true;
            // (What was cached of chains with no proxy may not hold of
            // those that now reach one: the interpreter's caches look again,
            // and compiled code goes.)
            if !self.proxy_protos {
                self.proxy_protos = true;
                self.prototypes_changed();
            }
        } else {
            self.protect_prototype_indices(o);
        }
        let s = o.shape().live();
        // The object leaves `s` for a copy of its own, with the same slots,
        // and is now a prototype, whose slots compiled code may fold: every
        // store to one must go through `store_field`, which drops that
        // code. Code that takes an object of at least `s` (`Ty::Ext`) not
        // to be one stores into them unseen: dropped, and no code takes
        // that again (`Shape::proto_lineage`).
        self.shape_left_stable(s);
        self.unique_left(s);
        self.prototype_made_from(s);
        let u = Shape {
            class: s.class,
            proto: s.proto,
            capacity: Cell::new(s.capacity.get()),
            slots: s.slots.clone().into(),
            elems: s.elems,
            elems_code: Cell::new(s.elems_code.get()),
            family: std::ptr::null(),
            push: Cell::new(std::ptr::null_mut()),
            unique: true,
            fixed: false,
            transitions: Default::default(),
            elem_transitions: Default::default(),
            relied: Cell::new(false),
            left: Cell::new(false),
            lineage_relied: Cell::new(false),
            parent: Self::lineage_parent(s),
            mark: Default::default(),
            traced: Cell::new(0),
            pinned: Cell::new(false),
            dictionary: false,
            proto_relied: Cell::new(0),
            proto_lineage: Cell::new(false),
            ext_store_relied: Cell::new(false),
            from_delete: {
                let p = Self::lineage_parent(s);
                !p.is_null() && p.live().from_delete
            },
            exotic: Cell::new(s.exotic.get()),
        };
        crate::object::set_shape(o.ptr(), self.add_shape(u));
        // What compiled code assumed of `o` before must hold of it as a
        // prototype from now on, or a change to it drop the code: its new
        // shape carries no mark (`Shape::proto_relied`), as no lookup went
        // through it yet. A typed array kind's prototype is the exception:
        // code may take every typed array's `length` to be the builtin
        // getter's (`jit::typed_lengths_standard`), which a `length` given
        // to a kind's prototype once it has typed arrays would change, so
        // it is relied on from the start if such code may run. (Asked
        // first: the search cost 1.3% instructions on a micro-benchmark
        // making a prototype at each step.)
        if self.typed_lengths_relied == self.jit_proto_epoch.wrapping_add(1) && self.typed_prototypes.contains(&o) {
            crate::jit::rely_on_protos_in(self, object_value(o.ptr()));
        }
    }

    /// An object of shape `s` became a prototype: `s` and the shapes it was
    /// made from are marked (`Shape::proto_lineage`), and compiled code
    /// that stored to an object of at least one of them, taking it for no
    /// prototype, is dropped.
    fn prototype_made_from(&mut self, s: &Shape) {
        let mut p: *const Shape = s;
        while !p.is_null() && !p.live().proto_lineage.replace(true) {
            if p.live().ext_store_relied.replace(false) {
                self.field_epoch = self.field_epoch.wrapping_add(1);
                self.bump_code_epoch();
            }
            p = p.live().parent;
        }
    }

    /// Prototype `proto` just became exotic or gained an exotic prototype:
    /// mark every live shape whose prototype chain reaches `proto` with
    /// `SHAPE_EXOTIC_PROTO` and `NO_ELEMENTS`, and invalidate all prototype
    /// caches and compiled code.
    pub(crate) fn propagate_exotic_proto(&mut self, proto: Obj) {
        let target = proto.ptr();
        for s in &self.shapes {
            if s.exotic.get() & crate::object::SHAPE_EXOTIC_PROTO != 0 {
                continue;
            }
            let mut p = s.proto;
            while p.is_cell() {
                let po = Obj::of(p);
                if po.ptr() == target {
                    s.exotic.set(s.exotic.get() | crate::object::SHAPE_EXOTIC_PROTO);
                    s.elems_code.set(NO_ELEMENTS);
                    if !s.push.get().is_null() {
                        s.with_push_cache(|c| *c = crate::object::PushCache::default());
                    }
                    break;
                }
                p = po.shape().live().proto;
            }
        }
        self.prototypes_changed();
    }

    /// The parent of a shape made from `s`: `s`, or if it is unique (an
    /// object's own, a prototype's say) the shared shape it descends from. A
    /// unique shape is left for good by the object that had it when it moves
    /// to the next (a property added, its elements' type generalized), and kept
    /// as that one's parent, every live shape keeping its parents, it kept a
    /// chain of every shape a prototype had: MathJax's 123,000 shapes of live
    /// objects (84,000 unique) kept 657,000. The chain is for objects that
    /// share shapes (`Vm::shape_left`); the slot table it shares is kept by
    /// its own count.
    fn lineage_parent(s: &Shape) -> *const Shape {
        if s.unique { s.parent } else { s }
    }

    /// The object of `s` leaves it for a shape made from it: if `s` is
    /// unique, that shape's chain of parents skips it (`lineage_parent`),
    /// so no later `shape_left` of its successors reaches it. Compiled code
    /// that took an object of at least `s` to have its slots (`Ty::Ext`,
    /// `Shape::lineage_relied`) would then run on it after it lost some:
    /// dropped now, and `s` left (none relies on it again).
    pub(crate) fn unique_left(&mut self, s: &Shape) {
        if s.unique {
            s.left.set(true);
            if s.lineage_relied.replace(false) {
                self.field_epoch = self.field_epoch.wrapping_add(1);
                self.bump_code_epoch();
            }
        }
    }

    // ---- Objects ----

    /// [`Vm::global_lexicals`] as an [`Obj`]: set up when the VM is made, never null
    /// after.
    #[inline(always)]
    pub(crate) fn global_lexicals_obj(&self) -> Obj {
        // SAFETY: an object the VM made and keeps.
        unsafe { Obj::from_ptr(self.global_lexicals) }
    }

    /// [`Vm::object_prototype`] as an [`Obj`]: set up when the VM is made, never null
    /// after.
    #[inline(always)]
    pub(crate) fn object_prototype_obj(&self) -> Obj {
        // SAFETY: an object the VM made and keeps.
        unsafe { Obj::from_ptr(self.object_prototype) }
    }

    /// [`Vm::function_prototype`] as an [`Obj`]: set up when the VM is made, never null
    /// after.
    #[inline(always)]
    pub(crate) fn function_prototype_obj(&self) -> Obj {
        // SAFETY: an object the VM made and keeps.
        unsafe { Obj::from_ptr(self.function_prototype) }
    }

    /// [`Vm::array_prototype`] as an [`Obj`]: set up when the VM is made, never null
    /// after.
    #[inline(always)]
    pub(crate) fn array_prototype_obj(&self) -> Obj {
        // SAFETY: an object the VM made and keeps.
        unsafe { Obj::from_ptr(self.array_prototype) }
    }

    /// [`Vm::string_prototype`] as an [`Obj`]: set up when the VM is made, never null
    /// after.
    #[inline(always)]
    pub(crate) fn string_prototype_obj(&self) -> Obj {
        // SAFETY: an object the VM made and keeps.
        unsafe { Obj::from_ptr(self.string_prototype) }
    }

    /// [`Vm::number_prototype`] as an [`Obj`]: set up when the VM is made, never null
    /// after.
    #[inline(always)]
    pub(crate) fn number_prototype_obj(&self) -> Obj {
        // SAFETY: an object the VM made and keeps.
        unsafe { Obj::from_ptr(self.number_prototype) }
    }

    /// [`Vm::regexp_constructor`] as an [`Obj`]: set up when the VM is made, never null
    /// after.
    #[inline(always)]
    pub(crate) fn regexp_constructor_obj(&self) -> Obj {
        // SAFETY: an object the VM made and keeps.
        unsafe { Obj::from_ptr(self.regexp_constructor) }
    }

    /// [`Vm::callee`], the native being called, as an [`Obj`]: set by
    /// every call of one, so not null while a native runs.
    #[inline(always)]
    pub(crate) fn callee_obj(&self) -> Obj {
        // SAFETY: a live function object while a native runs (see `callee`).
        unsafe { Obj::from_ptr(self.callee) }
    }

    /// The current realm's global environment this-value.
    #[inline]
    pub(crate) fn global_this(&self) -> Value {
        if self.global_receiver.0 == Value::EMPTY { object_value(self.global) } else { self.global_receiver.0 }
    }

    /// [`Vm::global`], the global object, as an [`Obj`].
    #[inline(always)]
    pub(crate) fn global_obj(&self) -> Obj {
        // SAFETY: the global object, which the VM keeps.
        unsafe { Obj::from_ptr(self.global) }
    }

    pub(crate) fn new_object_with(&mut self, class: Class, proto: Value, capacity: u32) -> Obj {
        self.new_object_with_exotic(class, 0, proto, capacity)
    }

    pub(crate) fn new_object_with_exotic(&mut self, class: Class, own_exotic: u8, proto: Value, capacity: u32) -> Obj {
        let s = self.root_shape_with_exotic(class, own_exotic, proto, capacity);
        // SAFETY: a new cell.
        unsafe { Obj::from_ptr(self.heap.alloc_object(s.live())) }
    }

    /// A plain object with prototype `proto`.
    #[allow(clippy::disallowed_methods)] // (The VM's core: it roots what it makes itself.)
    pub(crate) fn new_plain(&mut self, proto: Value) -> Obj {
        self.check_own(proto, "Vm::new_object");
        self.new_object_with(Class::Plain, proto, 4)
    }

    pub(crate) fn new_array(&mut self) -> Value {
        object_value(self.heap.alloc_object(self.array_shape.live()))
    }

    /// Add property `name` (which `o` must not have) with `value`, and
    /// return its slot.
    pub(crate) fn add_property(&mut self, o: Obj, name: Atom, value: Value) -> u32 {
        self.add_property_with(o, name, value, 0)
    }

    /// `add_property` for a store by a computed key (`Vm::set`), which
    /// may make `o` a table first (`Vm::keyed_table`).
    pub(crate) fn add_property_keyed(&mut self, o: Obj, name: Atom, value: Value) -> u32 {
        self.keyed_table(o, name);
        self.add_property(o, name, value)
    }

    /// Before `o` gets property `name`, which it doesn't have, by a key
    /// computed at run time (`Vm::set`, and `Vm::create_data_property`:
    /// `JSON.parse`, `Object.fromEntries`, `Object.groupBy`, a spread). A
    /// plain object with [`DICTIONARY_AT`] properties that gets one no
    /// object of its shape got before goes to dictionary mode first: it
    /// is a table, keyed by names made at run time, and would make a
    /// shape, a transition and a field cell for each (the SheetJS app
    /// 705,000 shapes, 230 MiB). One whose shape has the transition
    /// (named stores or a literal made it: a record with many fields,
    /// copied key by key) keeps its shapes, and named stores add to them
    /// as before: the inline caches and the JIT read such objects by
    /// shape, and every add a dictionary made the TypeScript app a
    /// quarter slower. (V8 normalizes past 128 properties out of the
    /// object, past 12 on a keyed store: `Map::TooManyFastProperties`.)
    pub(crate) fn keyed_table(&mut self, o: Obj, name: Atom) {
        let s = o.shape().live();
        if !s.dictionary
            && s.keys().len() >= dictionary_at()
            && self.may_be_dictionary(o)
            && (s.unique || s.fixed || self.find_transition(s, name, 0).is_none())
        {
            self.to_dictionary(o);
        }
    }

    /// `add_property` with attributes `attrs`.
    pub(crate) fn add_property_with(&mut self, o: Obj, name: Atom, value: Value, attrs: u8) -> u32 {
        if self.builtins.installing {
            return self.add_builtin_property(o, name, value, attrs);
        }
        let new = self.transition_with(o.shape(), name, attrs);
        self.add_property_shaped(o, new, value)
    }

    /// Room in `o`'s out-of-line slots (`props`) for slot `i`: doubled
    /// (at least 4) if there is none. A prototype's moving drops the
    /// compiled code that relied on it: it reads them where they were.
    #[inline]
    pub(crate) fn reserve_props(&mut self, o: Obj, i: u32) {
        unsafe {
            let old = Object::props_cap(o.ptr().cast_const());
            if i >= old {
                if old > 0 && o.flags() & PROTOTYPE != 0 {
                    self.prototype_props_move(o);
                }
                let cap = (old * 2).max(4).max(i + 1);
                let p = self.heap.alloc_values(cap as usize);
                if !o.props().is_null() {
                    #[expect(clippy::disallowed_methods, reason = "into a new cell: young, which the marker skips")]
                    std::ptr::copy_nonoverlapping(o.props(), p, old as usize);
                }
                crate::heap::store_young(o.ptr().cast(), &(*o.ptr()).props, p);
            }
        }
    }

    /// Prototype `o`'s out-of-line slots are about to move: compiled code
    /// that relied on it is dropped. (Out of line: `reserve_props`, inlined
    /// into the adds of each regexp match's properties, stays small.)
    #[cold]
    #[inline(never)]
    fn prototype_props_move(&mut self, o: Obj) {
        if self.prototype_relied(o) {
            self.prototypes_changed();
        }
    }

    /// Add the property that shape `new`, a transition from `o`'s, adds,
    /// with `value`: its slot.
    ///
    /// The field's type is `value`'s as it was before: `o` itself stored
    /// into its new field (`this.$val = this`, GopherJS's every struct)
    /// counts with its shape before the transition, which it extends
    /// after, as `FieldType::Obj` allows. So the inline caches' and the
    /// compiled transitions' checks, made before the shape changes, see
    /// it fit; with the shape after, each such store failed them, and
    /// compiled code exited at every one.
    pub(crate) fn add_property_shaped(&mut self, o: Obj, new: *const Shape, value: Value) -> u32 {
        let t = FieldType::of(value);
        let ns = new.live();
        let slot = ns.keys().len() as u32 - 1;
        let proto = o.flags() & PROTOTYPE != 0;
        let relied = proto && self.prototype_relied(o);
        if slot >= ns.capacity.get() {
            self.reserve_props(o, slot - ns.capacity.get());
        }
        // SAFETY: `new`, a transition from `o`'s shape, is of `o`'s class,
        // and the room for its new slot was just made. (Not `set_shape`,
        // whose checks of both cost 1% instructions on Octane's RegExp:
        // each exec's result gets its properties here. A prototype's, which
        // carries compiled code's mark, does.)
        if proto {
            crate::object::set_shape(o.ptr(), new);
        } else {
            unsafe { crate::object::set_shape_unchecked(o.ptr(), new) };
        }
        self.store_field_typed(o, slot, value, t);
        if proto {
            self.prototype_reshaped(relied);
        }
        slot
    }

    /// Whether an inline cache may cache stores to slot `slot` of `o`'s
    /// shape, asked after one on a slow path: not while the field is
    /// constant on the global object or a function, whose constant fields
    /// compiled code folds, until such stores have been many and none did
    /// (`FieldCell::kept`); on other objects, and then, once the field is
    /// made mutable (see `FieldCell`).
    fn may_cache_store(&mut self, o: Obj, slot: u32) -> bool {
        let cell = o.shape().live().field_cell(slot);
        if !cell.is_constant() {
            return true;
        }
        if (o == self.global_obj() || o == self.global_lexicals_obj() || o.class() == Class::Function) && !cell.kept() {
            return false;
        }
        self.field_made_mutable(cell);
        true
    }

    /// Whether `o.name = value` stores what a constant own field of `o`, the
    /// global object or a function, holds, bit for bit, and so is done: a
    /// writable data property's store has no other effect (OrdinarySet,
    /// 10.1.9.2, finds it on `o` itself; an exotic object is left to the
    /// full path, as are an accessor and a read-only property). Such stores
    /// are counted (`FieldCell::kept`): the one that makes the field mutable
    /// is left to the full path too, which caches it.
    fn keeps_constant(&mut self, o: Obj, name: Atom, value: Value) -> bool {
        // (A prototype's stores are never cached: nothing to count for.)
        if o.flags() & PROTOTYPE != 0 {
            return false;
        }
        let shape = o.shape().live();
        let Some(slot) = shape.lookup(name) else { return false };
        let cell = shape.field_cell(slot);
        if !cell.is_constant()
            || shape.exotic.get() != 0
            || shape.attrs()[slot as usize] & (crate::object::READ_ONLY | crate::object::ACCESSOR) != 0
            || o.slot_value(shape.location(slot)).to_bits() != value.to_bits()
        {
            return false;
        }
        if cell.kept() {
            self.field_made_mutable(cell);
            return false;
        }
        true
    }

    /// Something all compiled code may rely on changed: the own epoch
    /// (`Code::field_deps`) of each function the JIT has state for
    /// (`jitted`) moves, which its code, once a call returns, and its next
    /// entry notice. (Others compare the VM's epochs when they compile.)
    pub(crate) fn bump_code_epoch(&mut self) {
        self.code_epoch = self.code_epoch.wrapping_add(1);
        for &c in &self.jitted {
            let c = c.live();
            c.field_deps.set(c.field_deps.get().wrapping_add(1));
        }
    }

    /// Shape `s` gets a transition: drop compiled code that relied on it
    /// being stable (see `Shape::relied`).
    pub(crate) fn shape_left_stable(&mut self, s: &Shape) {
        if s.relied.replace(false) {
            self.field_epoch = self.field_epoch.wrapping_add(1);
            self.bump_code_epoch();
        }
    }

    /// An object of shape `s` moves to one made from it, with more
    /// properties, that no transition of `s` leads to: `s` is no longer
    /// stable, now or later, as its transitions don't tell (an object known
    /// to have at least `s` may have those properties: see
    /// `Shape::is_stable`).
    pub(crate) fn shape_extended_apart(&mut self, s: &Shape) {
        self.shape_left_stable(s);
        self.prototype_made_from(s);
    }

    /// An object of shape `s` moves to one without some of its slots (or
    /// another prototype): `s` and the shapes it was made from are no longer
    /// stable, now or later, and compiled code that took an object of at
    /// least one of them to have its slots is dropped (see `Shape::left`).
    pub(crate) fn shape_left(&mut self, s: &Shape) {
        self.shape_left_stable(s);
        let mut p: *const Shape = s;
        while !p.is_null() && (!p.live().left.get()) {
            let shape = p.live();
            shape.left.set(true);
            if shape.lineage_relied.replace(false) {
                self.field_epoch = self.field_epoch.wrapping_add(1);
                self.bump_code_epoch();
            }
            p = shape.parent;
        }
    }

    /// Make constant field `cell` mutable, dropping compiled code that
    /// folded it (see `FieldCell`).
    pub(crate) fn field_made_mutable(&mut self, cell: &FieldCell) {
        if cell.make_mutable() {
            self.field_epoch = self.field_epoch.wrapping_add(1);
            self.bump_code_epoch();
        }
    }

    /// Write `value` to slot `slot` of `o`, generalizing the field's type
    /// first if `value` doesn't fit it. Every store to a field that doesn't
    /// go through an inline cache whose check passed must use this.
    pub(crate) fn store_field(&mut self, o: Obj, slot: u32, value: Value) {
        self.store_field_typed(o, slot, value, FieldType::of(value))
    }

    /// [`Vm::store_field`] given `value`'s type, `FieldType::of(value)`
    /// (or, `value` being `o` itself, its type before the transition
    /// that added the slot: see `add_property_shaped`).
    #[inline(always)]
    fn store_field_typed(&mut self, o: Obj, slot: u32, value: Value, t: FieldType) {
        debug_assert!(t == FieldType::of(value) || value == object_value(o.ptr()));
        unsafe {
            let shape = o.shape().live();
            let cell = &*shape.fields()[slot as usize];
            let at = Object::slot(o.ptr(), shape.location(slot));
            let value = as_field(cell.get(), value);
            // The common case, calling nothing: the type holds, and the
            // field isn't constant or a prototype's, or keeps its value.
            let unchanged = *at == value;
            if cell.get().join(t) == cell.get()
                && (unchanged || !cell.is_constant() || *at == Value::UNDEFINED)
                && (unchanged || o.flags() & PROTOTYPE == 0)
            {
                crate::heap::store(o.ptr().cast(), at, value);
                return;
            }
            self.store_field_slow(o, slot, value, t);
        }
    }

    #[cold]
    #[inline(never)]
    fn store_field_slow(&mut self, o: Obj, slot: u32, value: Value, t: FieldType) {
        unsafe {
            let shape = o.shape().live();
            let cell = &*shape.fields()[slot as usize];
            let old = cell.get();
            let new = old.join(t);
            if new != old {
                cell.set(new);
                // Its int32s become doubles once compiled code would read
                // them as such (`int_fields_to_doubles`).
                if old == FieldType::Int && new == FieldType::Num {
                    cell.set_ints(true);
                    self.int_fields.push(cell);
                }
                if cell.take_relied() {
                    self.field_generalized(cell, old);
                }
            }
            let value = as_field(new, value);
            let at = Object::slot(o.ptr(), shape.location(slot));
            // Constant while stores fill the field or store what it holds
            // (see `FieldCell`).
            if cell.is_constant() && *at != value && *at != Value::UNDEFINED {
                self.field_made_mutable(cell);
            }
            // A prototype's slots whose values compiled code folded hold
            // them while the prototype epoch holds (`relied_slots`); every
            // store to one comes here (inline caches don't cache them).
            if o.flags() & PROTOTYPE != 0 && *at != value {
                self.prototype_slot_changed(at);
            }
            crate::heap::store(o.ptr().cast(), at, value);
        }
    }

    /// Field `cell`, whose type compiled code took, generalized from
    /// `old`: the functions whose code did recompile (code running notices
    /// after its calls), and other functions' direct calls into them are
    /// unbound; no code relies on an empty field's.
    #[cold]
    #[inline(never)]
    fn field_generalized(&mut self, cell: &FieldCell, old: FieldType) {
        let key = cell as *const FieldCell as usize;
        let deps = self.field_deps.remove(&key);
        let through = self.through_deps.remove(&key);
        if old != FieldType::None {
            // (Compiled code that stored through the runtime goes on only
            // if nothing it relies on changed: `jit::cloison_rt_set_named`.)
            self.code_epoch = self.code_epoch.wrapping_add(1);
            for code in deps.into_iter().flatten() {
                let c = unsafe { &*(code as *const Code) };
                c.field_deps.set(c.field_deps.get().wrapping_add(1));
            }
            for (caller, callee) in through.into_iter().flatten() {
                unsafe { crate::jit::unbind_calls(caller as *const Code, callee as *const Code) };
            }
        }
    }

    /// The fields in `int_fields`, which went from `Int` to `Num`, hold
    /// doubles only from here on in objects' own memory (see
    /// `FieldType::Num`): their int32s there become doubles, in every
    /// object in the heap, live or not, in one walk of it. Out of line they
    /// stay: a dead object's `props` may be some other cell's by now.
    /// A sweep under way is finished first: the dead old cells it has yet
    /// to free may have zombie shapes (#54), whose `location` takes every
    /// field for in-object, and the sweeper may be poisoning them.
    /// The JIT calls this before it compiles a load that takes a double
    /// from one of them.
    #[cold]
    #[inline(never)]
    pub(crate) fn int_fields_to_doubles(&mut self) {
        use crate::heap::{COLOR, GRANULE, YOUNG, cell_size, meta_load, meta_word};
        if self.int_fields.is_empty() {
            return;
        }
        let cells: std::collections::HashSet<*const FieldCell> = self.int_fields.drain(..).collect();
        for &c in &cells {
            unsafe { (*c).set_ints(false) };
        }
        // Whether the slot at `loc` of shape `s` is of `cells`. (The slot,
        // inverting `Shape::location`: not a search of every field, which
        // shapes of objects with hundreds of properties out of line made
        // slow.)
        let of_cells = |s: *const Shape, loc: i32| {
            let s = unsafe { &*s };
            let cap = s.capacity.get() as i64;
            let slot = if loc >= 0 {
                (loc as i64 - crate::layout::slots_offset(s.class) as i64) / 8
            } else {
                cap + !loc as i64
            };
            (0..s.fields().len() as i64).contains(&slot)
                && s.location(slot as u32) == loc
                && cells.contains(&s.fields()[slot as usize])
        };
        // Stores the interpreter's caches took for the int32s the field
        // held check for a number now (see `FieldType::encode`).
        let int = FieldType::Int.encode() as *mut Object;
        for code in &self.codes {
            for ways in code.made_ics() {
                for w in unsafe { &mut *ways.get() } {
                    if w.holder != int || w.shape.is_null() {
                        continue;
                    }
                    if of_cells(if w.new_shape.is_null() { w.shape } else { w.new_shape }, w.loc) {
                        w.holder = FieldType::Num.encode() as *mut Object;
                    }
                }
            }
        }
        // And compiled code's megamorphic stores (`MegaStore`), which would
        // store int32s there as they are, read as doubles.
        for e in self.mega_stores[1..].iter_mut() {
            if e.ft == crate::layout::FIELD_INT
                && e.shape != 0
                && of_cells((if e.new_shape == 0 { e.shape } else { e.new_shape }) as *const Shape, e.loc)
            {
                e.ft = crate::layout::FIELD_NUM;
            }
        }
        // Per shape, its slots of `cells` in objects' own memory, as offsets.
        // (Objects of a shape mostly come together: the last one's first.)
        let mut slots: HashMap<*const Shape, std::rc::Rc<[i32]>> = HashMap::default();
        let mut last: (*const Shape, std::rc::Rc<[i32]>) = (std::ptr::null(), std::rc::Rc::from([]));
        // (Metadata only, so cheaper than the walk; and blocks the walk
        // would have read the dead of are swept here instead.)
        self.heap.finish_sweep();
        for (start, end) in self.heap.block_ranges() {
            let mut p = start;
            while p < end {
                if unsafe { meta_load(p) } & (YOUNG | COLOR) == 0 {
                    // Free space: eight granules at a time while their
                    // metadata is all 0. (The marker may be marking.)
                    while p + 8 * GRANULE <= end && unsafe { meta_word(p) } == 0 {
                        p += 8 * GRANULE;
                    }
                    if p < end && unsafe { meta_load(p) } & (YOUNG | COLOR) == 0 {
                        p += GRANULE;
                    }
                    continue;
                }
                unsafe {
                    if *(p as *const u64) & 1 == 0 {
                        let o = p as *mut Object;
                        let shape = Obj::from_ptr(o).shape();
                        if shape != last.0 {
                            let at = slots.entry(shape).or_insert_with(|| {
                                let s = shape.live();
                                (0..s.fields().len() as u32)
                                    .filter(|&i| cells.contains(&s.fields()[i as usize]))
                                    .map(|i| s.location(i))
                                    .filter(|&l| l >= 0)
                                    .collect()
                            });
                            last = (shape, at.clone());
                        }
                        for &l in last.1.iter() {
                            debug_assert!(
                                (l as usize)
                                    < crate::layout::slots_offset(Obj::from_ptr(o).class()) + 8 * Object::inline_cap(o),
                                "slot {l} past the object at {p:#x}"
                            );
                            let v = Object::slot(o, l);
                            if (*v).is_int32() {
                                // (The marker may be reading it.)
                                crate::layout::store_word(v, Value::from_f64((*v).as_i32_unchecked() as f64));
                            }
                        }
                    }
                    p += cell_size(p as *const u8);
                }
            }
        }
    }

    /// Function `caller`'s compiled code calls straight into `callee`'s
    /// (a bound direct call), whose code took field types: generalizing
    /// one unbinds those calls (`jit::unbind_calls`), which bind again to
    /// the callee's next code. `caller`'s own code stays. (Mandreel's
    /// `malloc` took global `tlsf_ptr` for an int32; a double stored there
    /// made it recompile, but a loop calling it kept calling the old code,
    /// which read the double's low half.)
    pub(crate) fn rely_through(&mut self, caller: usize, callee: usize) {
        if caller == callee || caller == 0 {
            return;
        }
        let Some(cells) = self.relied_cells.get(&callee) else {
            return;
        };
        for &cell in cells {
            if self.field_deps.get(&cell).is_some_and(|deps| deps.contains(&callee)) {
                let through = self.through_deps.entry(cell).or_default();
                if !through.contains(&(caller, callee)) {
                    through.push((caller, callee));
                }
            }
        }
    }

    /// A prototype's slot `at` gets another value: compiled code that
    /// folded it is dropped (see `relied_slots`).
    #[cold]
    #[inline(never)]
    fn prototype_slot_changed(&mut self, at: *mut Value) {
        if self.relied_slots.contains(&(at as usize)) {
            self.prototypes_changed();
        }
    }

    /// Something about prototypes changed that compiled code may rely on,
    /// and no list says which code: both prototype epochs move, and all
    /// compiled code is dropped, the code running too (once its call
    /// returns). The one place `jit_proto_epoch` moves: a bump voids
    /// every prototype's mark (`Shape::proto_relied`) and every relied
    /// slot, which code kept running would still rely on, unasked.
    pub(crate) fn prototypes_changed(&mut self) {
        self.proto_epoch = self.proto_epoch.wrapping_add(1);
        self.iter_guard.fast = 0;
        self.jit_proto_epoch = self.jit_proto_epoch.wrapping_add(1);
        self.relied_slots.clear();
        self.bump_code_epoch();
    }

    /// The prototype epoch compiled code is keyed by (see
    /// [`Vm::prototypes_changed`]).
    #[inline]
    pub(crate) fn jit_proto_epoch(&self) -> u32 {
        self.jit_proto_epoch
    }

    /// Whether compiled code relied on prototype `o` as it is now: on its
    /// shape (`Shape::proto_relied`, which its shapes carry from one to the
    /// next), or on the value of one of its slots (`relied_slots`). Asked
    /// before `o` changes, while its slots are where its shape says (they
    /// may move: out-of-line ones grow).
    ///
    /// Asked before every change to a prototype, so in time
    /// O(min(its slots, relied slots)), not O(its slots): a prototype
    /// built property by property, while one relied slot elsewhere is
    /// set, would take quadratic time.
    pub(crate) fn prototype_relied(&self, o: Obj) -> bool {
        let s = o.shape().live();
        if s.proto_relied.get() == self.jit_proto_epoch.wrapping_add(1) {
            return true;
        }
        if self.relied_slots.is_empty() {
            return false;
        }
        let n = s.keys().len();
        if n <= self.relied_slots.len() {
            return (0..n as u32).any(|k| {
                let at = unsafe { Object::slot(o.ptr(), s.location(k)) };
                self.relied_slots.contains(&(at as usize))
            });
        }
        // Slots 0..n are the first `capacity` in the object, then the rest
        // out of line from the first (`Shape::location`): two runs of
        // words, which a relied slot's address is in or not.
        let cap = s.capacity.get() as usize;
        let inline = n.min(cap);
        let base = o.ptr() as usize + crate::layout::slots_offset(s.class);
        let runs = [(base, inline), (if n > cap { o.props() as usize } else { 0 }, n.saturating_sub(cap))];
        self.relied_slots.iter().any(|&a| {
            runs.iter().any(|&(start, len)| len > 0 && a >= start && a < start + 8 * len && (a - start) % 8 == 0)
        })
    }

    /// A prototype changed shape (gained, lost or redefined a property,
    /// changed its elements or its prototype): the interpreter's caches
    /// look again (`proto_epoch`). Compiled code is dropped only if it
    /// relied on the prototype as it was (`relied`, from
    /// [`Vm::prototype_relied`] before the change): a lookup through it
    /// may find something else now. Code that never looked through it
    /// can't tell (each lookup compiled code relies on marks the shapes of
    /// the prototypes on its way), so a class set up, or an object made
    /// with a new prototype, drops no code.
    pub(crate) fn prototype_reshaped(&mut self, relied: bool) {
        if relied {
            self.prototypes_changed();
        } else {
            self.proto_epoch = self.proto_epoch.wrapping_add(1);
            self.iter_guard.fast = 0;
        }
    }

    /// `shape` with elements of type `elems`. Shared shapes share these
    /// transitions; unique ones get a fresh unique successor. Past
    /// [`MAX_ELEM_SHAPES`] objects' shapes, elements of objects of another
    /// are of any type.
    pub(crate) fn elements_transition(&mut self, shape: *const Shape, elems: FieldType) -> *const Shape {
        let s = shape.live();
        // (A dictionary shape's elements are `Any`: none.)
        debug_assert!(!s.dictionary);
        if !s.unique && !s.fixed {
            let ts = s.elem_transitions.borrow();
            if let Some(&(_, t)) = ts.iter().find(|(e, _)| *e == elems) {
                return t;
            }
            if matches!(elems, FieldType::Obj(_))
                && ts.iter().filter(|(e, _)| matches!(e, FieldType::Obj(_))).count() >= MAX_ELEM_SHAPES
            {
                drop(ts);
                return self.elements_transition(shape, FieldType::Any);
            }
        }
        self.unique_left(s);
        let exotic = s.exotic.get();
        let t = self.add_shape(Shape {
            class: s.class,
            proto: s.proto,
            capacity: Cell::new(s.capacity.get()),
            slots: s.slots.clone().into(),
            elems,
            elems_code: Cell::new(if exotic != 0 { NO_ELEMENTS } else { elems.encode() }),
            // (A unique shape's own family: no object has the one it
            // leaves, see `lineage_parent`.)
            family: if s.unique { std::ptr::null() } else { s.family },
            push: Cell::new(std::ptr::null_mut()),
            // (A fixed shape's successors are unique: see `Shape::fixed`.)
            unique: s.unique || s.fixed,
            fixed: false,
            transitions: Default::default(),
            elem_transitions: Default::default(),
            relied: Cell::new(false),
            left: Cell::new(false),
            lineage_relied: Cell::new(false),
            parent: Self::lineage_parent(s),
            mark: Default::default(),
            traced: Cell::new(0),
            pinned: Cell::new(false),
            dictionary: false,
            proto_relied: Cell::new(0),
            proto_lineage: Cell::new(false),
            ext_store_relied: Cell::new(false),
            from_delete: {
                let p = Self::lineage_parent(s);
                !p.is_null() && p.live().from_delete
            },
            exotic: Cell::new(exotic),
        });
        if !s.unique {
            self.shape_left_stable(s);
            if !s.fixed {
                s.elem_transitions.borrow_mut().push((elems, t));
            }
        }
        t
    }

    /// Write element `i` (within capacity) of `o`, first moving `o` to a
    /// shape whose elements' type `value` fits (see `Shape::elems`).
    pub(crate) fn store_element(&mut self, o: Obj, i: usize, value: Value) {
        unsafe {
            let s = o.shape().live();
            let elems = s.elems.join(FieldType::of(value));
            if elems != s.elems {
                let t = self.elements_transition(o.shape(), elems);
                // For the `array_push` stencils (see `Shape::push_key`).
                if !s.unique && s.class == crate::object::Class::Array && s.exotic.get() == 0 {
                    if s.elems == FieldType::None {
                        s.with_push_cache(|c| {
                            c.to.rotate_right(1);
                            c.to[0] = (crate::object::push_key(value), t as u64);
                        });
                    } else if elems == FieldType::Any {
                        s.with_push_cache(|c| c.any = t as u64);
                    }
                }
                crate::object::set_shape(o.ptr(), t);
            }
            crate::heap::store(o.elems().cast::<u8>().sub(8), o.elems().add(i), value);
        }
    }

    /// Write the `n` values at `from` (holes as they are) to `o`'s
    /// elements `at` on (within capacity; `from` may be in them): each
    /// value that fits `o`'s elements' type is only written.
    pub(crate) fn store_elements(&mut self, o: Obj, at: usize, from: *const Value, n: usize) {
        unsafe {
            let e = o.elems();
            let fwd = from >= e.add(at).cast_const();
            for k in 0..n {
                let i = if fwd { k } else { n - 1 - k };
                let v = *from.add(i);
                let s = o.shape().live();
                if v == Value::EMPTY || s.elems.join(FieldType::of(v)) == s.elems {
                    crate::heap::store(e.cast::<u8>().sub(8), e.add(at + i), v);
                } else {
                    self.store_element(o, at + i, v);
                }
            }
        }
    }

    /// The object holding `name` on `o`'s prototype chain (`o` included),
    /// and its slot there.
    pub(crate) fn lookup(&self, o: Obj, name: Atom) -> Option<(Obj, u32)> {
        let shape = o.shape();
        if shape.live().dictionary {
            return self.lookup_uncached(o, name);
        }
        let e = &self.lookups[lookup_index(shape, name)];
        let c = e.get();
        if c.shape == shape && c.name == name.0 {
            if c.holder.is_null() {
                return Some((o, c.slot));
            }
            if c.epoch == self.proto_epoch {
                return (c.slot != u32::MAX).then(|| (unsafe { Obj::from_ptr(c.holder) }, c.slot));
            }
        }
        let found = self.lookup_uncached(o, name);
        e.set(LookupEntry {
            shape,
            name: name.0,
            epoch: self.proto_epoch,
            holder: match found {
                Some((h, _)) if h == o => std::ptr::null_mut(),
                Some((h, _)) => h.ptr(),
                None => PROTO_NONE,
            },
            slot: found.map_or(u32::MAX, |f| f.1),
        });
        found
    }

    /// The megamorphic store table's entries (the first holds the
    /// prototype epoch's address in `new_shape`).
    pub(crate) fn mega_store_entries(&self) -> &[MegaStore] {
        &self.mega_stores[1..]
    }

    /// The address of [`MegaStore`] table `Vm::mega_stores`'s entry 1,
    /// past which `mega_index`'s entries are (the stencils add the hash's
    /// entry to it in one instruction; entry 0 is just before).
    pub(crate) fn mega_stores_addr(&self) -> u64 {
        self.mega_stores[1..].as_ptr() as u64
    }

    /// Note in `Vm::mega_stores` how `o.name` was just stored, `o` of
    /// shape `old` before: as `set_named_miss` would cache it, for a plain
    /// object or a typed array's named property (not a prototype, nor the
    /// global object), in place or by a transition `old` made the new
    /// shape by; for a function, in place.
    pub(crate) fn mega_store_note(&mut self, o: Value, old: *const Shape, name: Atom) {
        // (Keyed by a shape, which implies its realm: see `mega_note`. Only
        // plain objects, functions and typed arrays are noted below, no
        // primitive cell among them. The global object left out below is the current
        // realm's alone, and another realm's is let in: what that
        // exclusion is for -- a store to a field a compiled load folded --
        // the in-place branch's own `is_constant` test covers, whichever
        // realm the global is of.)
        if !o.is_cell() || self.proxy_protos {
            return;
        }
        let o = Obj::of(o);
        if !(matches!(o.class(), Class::Plain | Class::Function) || self.typed_named(o, name))
            || o.flags() & PROTOTYPE != 0
            || o == self.global_obj()
            || o.shape().live().dictionary
            || o.shape().live().exotic.get()
                & (crate::object::SHAPE_HOST_TRAPS_FIRST | crate::object::SHAPE_HOST_DYN_PROTO)
                != 0
        {
            return;
        }
        let new = o.shape();
        let e = if new == old {
            let Some(slot) = old.live().lookup(name) else { return };
            if old.live().field_cell(slot).is_constant() {
                return;
            }
            MegaStore {
                shape: old as u64,
                name: name.0,
                ft: old.live().field_type(slot).encode(),
                loc: old.live().location(slot),
                ..MegaStore::EMPTY
            }
        } else {
            // (A function's new field may be constant, which a store by the
            // transition would not know: see `FieldCell`.)
            if o.class() == Class::Function
                || old.live().unique
                || new.live().unique
                || new.live().parent != old
                || old.live().exotic.get() & crate::object::SHAPE_EXOTIC_MOP != 0
            {
                return;
            }
            let Some(slot) = new.live().lookup(name) else { return };
            MegaStore {
                shape: old as u64,
                name: name.0,
                epoch: self.proto_epoch,
                ft: new.live().field_type(slot).encode(),
                new_shape: new as u64,
                loc: new.live().location(slot),
                _pad: 0,
            }
        };
        self.mega_stores[0].new_shape = &raw const self.proto_epoch as u64;
        // Two ways: the entry's own, and its neighbour's (`mega_pair`),
        // which the entry there moves to (as JSC's megamorphic cache
        // moves its primary entry to its secondary table).
        let k = mega_index(old as u64, name.0);
        let here = self.mega_stores[k];
        if here.shape != 0 && (here.shape, here.name) != (e.shape, e.name) {
            self.mega_stores[mega_pair(k)] = here;
        }
        self.mega_stores[k] = e;
    }

    /// The address of [`MegaEntry`] table `Vm::megas`'s entry 1, as
    /// [`Vm::mega_stores_addr`].
    pub(crate) fn megas_addr(&self) -> u64 {
        self.megas[1..].as_ptr() as u64
    }

    /// Note in `Vm::megas` where `o.name` is, if a data property's slot
    /// is what `Vm::get` reads (not a proxy's, a typed array's element, a
    /// `length`, an accessor, another realm's).
    pub(crate) fn mega_note(&mut self, o: Value, name: Atom) {
        if !o.is_cell() || name == self.a_length || self.proxy_protos {
            return;
        }
        let o = Obj::of(o);
        // (An entry is keyed by the receiver's shape, which names its
        // prototype, and so its whole chain and the realm the chain is of:
        // `root_shape` keys on the prototype, so every realm's ordinary
        // objects have shapes of their own, rooted in their own
        // `Object.prototype`. Two exceptions, both sound. A null prototype
        // is the same in every realm, so realms do share those root
        // shapes -- but such a chain is empty, and answers every realm's
        // load alike. A primitive cell is the other
        // exception: the chain a load of one walks is the current realm's,
        // not the one its shape names, so an entry noted for it in one
        // realm would answer another realm's load with the wrong
        // prototype's property. No test reaches that through the stencils
        // today; the entry is left unmade for the invariant, not for a
        // failure seen.)
        let ex = o.shape().live().exotic.get();
        if o.class() == Class::TypedArray && !self.typed_named(o, name)
            || o.shape().live().dictionary
            || self.realm_primitive(o)
            || ex & (crate::object::SHAPE_HOST_TRAPS_FIRST | crate::object::SHAPE_HOST_DYN_PROTO) != 0
        {
            return;
        }
        let shape = o.shape() as u64;
        let Some((h, slot)) = self.lookup(o, name) else {
            // Absent (Snap!'s, ECharts' and SiYuan's options and flags
            // tested for, 17-30 M times a run): `undefined`, while the
            // prototype epoch holds, unless a slotless property answers
            // (a `name`), a typed array (a numeric name), an exotic or
            // lazy-resolve host object, or a proxy's trap (the receiver:
            // none is on its chain, see above).
            if ex & crate::object::SHAPE_EXOTIC_MOP != 0
                || name == self.a_name
                || self.maybe_numeric(name)
                || self.proxies_exist && crate::proxy::is_proxy(self, o)
            {
                return;
            }
            self.megas[0].addr = &raw const self.proto_epoch as u64;
            self.megas[mega_index(shape, name.0)] = MegaEntry {
                shape,
                name: name.0,
                epoch: self.proto_epoch,
                off: 0,
                _pad: 0,
                addr: &raw const ABSENT as u64,
            };
            return;
        };
        if h != o && ex & (crate::object::SHAPE_HOST_RESOLVE | crate::object::SHAPE_EXOTIC_PROTO) != 0 {
            return;
        }
        // (Nor where a typed array before the holder answers a numeric
        // name: `get_named_miss` doesn't cache it either.)
        if name == self.a_name && self.virtual_before(o, h, name).is_some() || self.typed_holder(o, name).is_some() {
            return;
        }
        let loc = h.shape().live().location(slot);
        // An accessor: a prototype's bytecode getter, for a plain object
        // but a mapped `arguments` (plain too: its getter's call
        // `Vm::may_keep` notes; the bit is `RAW_JSON`'s as well, whose
        // objects are left out with it), its name tagged (`MEGA_GETTER`,
        // see `MegaEntry`), for the loads made calls only (`get_named_rt_j`
        // stencils); the others miss it and leave at it (as
        // `Vm::get_named_rt` does). (The flag is checked here, the entry
        // keyed by shape: an unmapped `arguments` of the same shape may
        // note one a mapped one then hits. Sound: a named load of a
        // mapped `arguments`, or passing it on, sets its code's
        // `arguments_escape`, which makes its record escape from the
        // start, as `may_keep` would.)
        let getter = self.is_accessor(h, slot);
        if getter
            && (h == o
                || o.class() != Class::Plain
                || o.flags() & crate::object::MAPPED != 0
                || !Obj::of(h.field(slot)).elem(0).is_cell()
                || Obj::of(Obj::of(h.field(slot)).elem(0)).class() != Class::Function)
        {
            return;
        }
        let (off, addr) = if h == o {
            (if loc >= 0 { loc } else { !(!loc * 8) }, 0)
        } else {
            (0, unsafe { Object::slot(h.ptr(), loc) } as u64)
        };
        debug_assert!(name.0 & crate::layout::MEGA_GETTER == 0);
        let tagged = if getter { name.0 | crate::layout::MEGA_GETTER } else { name.0 };
        self.megas[0].addr = &raw const self.proto_epoch as u64;
        self.megas[mega_index(shape, name.0)] =
            MegaEntry { shape, name: tagged, epoch: self.proto_epoch, off, _pad: 0, addr };
    }

    /// [`Vm::mega_note`] for a runtime's keyed load of `o[name]` (`o` a
    /// cell) that missed `Vm::megas`, if its entry is free or the same
    /// key missed it last: keyed loads' keys outnumber the table at times
    /// (thousands of names, mostly absent, tested on a few shapes), and
    /// noting each miss would walk the chain again after `get_keyed` did,
    /// to write an entry the next key's miss overwrites, evicting named
    /// loads' entries.
    pub(crate) fn mega_note_keyed(&mut self, o: Value, name: Atom) {
        let shape = Obj::of(o).shape() as u64;
        let (k, key) = (mega_index(shape, name.0), shape ^ (name.0 as u64) << 32);
        if self.megas[k].shape != 0 && std::mem::replace(&mut self.mega_misses[k], key) != key {
            return;
        }
        self.mega_note(o, name);
    }

    /// `o.name` as `Vm::megas` has it, if it does (as the `get_named_rt`
    /// stencils read it: `mega_load`), for the runtime's keyed loads.
    #[inline]
    pub(crate) fn mega_get(&self, o: Obj, name: Atom) -> Option<Value> {
        let shape = o.shape() as u64;
        let e = &self.megas[mega_index(shape, name.0)];
        if e.shape != shape || e.name != name.0 {
            return None;
        }
        if e.addr == 0 {
            // (`off` is the slot's location, or `!(byte offset)` into the
            // out-of-line slots: see `mega_note`.)
            let loc = if e.off >= 0 { e.off } else { !((!e.off) / 8) };
            return Some(o.slot_value(loc));
        }
        // SAFETY: a prototype's slot (or `ABSENT`) while the prototype
        // epoch holds: moving or reshaping the prototype moves the epoch
        // or clears the table (`forget_lookups`).
        (e.epoch == self.proto_epoch).then(|| unsafe { *(e.addr as *const Value) })
    }

    /// [`Vm::lookup`], without its cache.
    fn lookup_uncached(&self, o: Obj, name: Atom) -> Option<(Obj, u32)> {
        let mut o = o;
        loop {
            let s = o.shape().live();
            if let Some(slot) = s.lookup(name) {
                return Some((o, slot));
            }
            if !s.proto.is_cell() {
                return None;
            }
            o = Obj::of(s.proto);
        }
    }

    /// Whether this VM is the one running (see `interp::Running`): the
    /// one a run entered, here. (It is then `interp::current_vm` too: a
    /// VM entered that isn't the current one, a run nested in its native
    /// going on, is borrowed by that native, which waits.) Not one a
    /// native put in the running one's place (see [`Vm::entered`]), which
    /// `interp::current_vm` names too: its operations enter it, as
    /// between runs.
    #[inline(always)]
    pub(crate) fn running(&self) -> bool {
        debug_assert!(!self.entered() || std::ptr::eq(crate::interp::current_vm(), self));
        self.entered()
    }

    /// Whether a run entered this VM where it is now (`entered_at`, set
    /// as a run enters it, is its address). Not so of a VM moved since
    /// (it was entered at its old place), nor of the one a
    /// `std::mem::swap` or `replace` left in its place (which no run
    /// entered there: one running is borrowed, out of safe code's reach).
    /// A native can do either through its `&mut Vm` (#357): the run's
    /// frames, its compiled code and `interp::current_vm` then name the
    /// wrong VM. Nothing sees the move as it happens. The process aborts
    /// ([`moved_running`]) at the places that would use them: as the VM
    /// moved is dropped (its stack and heap, which the native's arguments
    /// are in, freed: `Drop for Vm`), as the native returns or unwinds,
    /// if the VM here isn't the one it was given ([`Vm::run_native`]),
    /// and as a run or an operation enters a VM entered elsewhere
    /// (`interp::Running`). Until its return the
    /// native may use the VM it put here, which isn't taken for the
    /// running one ([`Vm::running`]), and may swap the first back: then
    /// nothing happened.
    #[inline(always)]
    pub(crate) fn entered(&self) -> bool {
        std::ptr::eq(self.entered_at, self)
    }

    /// Panics if `v` is a cell of another VM's heap: stored here, this
    /// heap's collector would mark it in the other's metadata (issue #223).
    /// A tag test alone for a value not a cell. (Only another live heap's:
    /// a raw `Value` kept past its VM, or past a collection that freed its
    /// cell, is dangling, and the heap a later VM takes may be where it
    /// pointed. The host has no raw `Value` to give: its [`Local`]s are
    /// checked at its entries, see `Vm::host_value`.)
    #[inline(always)]
    fn check_own(&self, v: Value, what: &str) {
        if v.is_cell() && !self.heap.contains(v.to_bits() as usize) {
            foreign_cell(what)
        }
    }

    /// The value of `l`, a [`Local`] the host gives operation `what`.
    /// Panics unless it is a primitive, or tagged as this VM's are now
    /// (`Globals::stamp`): a cell of another VM's isn't, nor one the host
    /// kept past a run or an operation that may have collected, whatever
    /// is at its address now (#359).
    #[inline]
    /// An `Error` from outside the crate -- a host function's -- to throw
    /// in this VM: its thrown value kept only if it is the one this VM
    /// handed the host with it, which is how [`Vm::thrown`] and
    /// [`Vm::uncaught_message`] decide to read one. That field is public
    /// and raw, and a host can hold the error of any VM it runs, so a
    /// callback may return a cell of another VM's heap (freed with it) or
    /// one of this VM's that an operation since may have moved or
    /// collected. Thrown as a live value, either is a read of memory the
    /// engine no longer owns, reachable from safe code (a P1 of the pull
    /// request's review, 2026-12-14).
    ///
    /// The message is the host's own, so it stays: the throw keeps its
    /// text and loses only the value no one can vouch for.
    pub(crate) fn host_thrown_error(&self, e: Error) -> Error {
        if e.is_terminated() {
            return e;
        }
        // (`e.2` is the tag the error was handed out with, 0 within the
        // VM, where the value is the engine's own and always live.)
        match e.1 {
            Some(v) if v.is_cell() && self.host_error != Some((v, e.2)) => Error(e.0, None, 0),
            _ => Error(e.0, e.1, 0),
        }
    }

    /// An [`Error`] for a host callback to return, throwing `v` again:
    /// vouched for as the error this VM handed the host, so that the
    /// trampoline keeps the value instead of dropping it (see
    /// [`Vm::host_thrown_error`]). `v` comes from a root of the host's
    /// scope, so it is live and where the collector last put it.
    ///
    /// An operation of the host's takes the vouching back
    /// ([`Vm::host_enter`] clears it), as it must: the value may move or
    /// go while that operation runs, and nothing else would tell.
    pub(crate) fn host_rethrow(&mut self, message: String, v: Value) -> Error {
        let stamp = self.globals.stamp.get();
        self.host_error = Some((v, stamp));
        Error(message, Some(v), stamp)
    }

    pub(crate) fn host_value(&self, l: Local, what: &str) -> Value {
        if l.v.is_cell() && l.stamp != self.globals.stamp.get() {
            stale_local(what)
        }
        l.v
    }

    /// `v`, of this VM's, for the host: tagged as this VM's are now.
    #[inline]
    pub(crate) fn local(&self, v: Value) -> Local {
        self.globals.local(v)
    }

    /// What [`Vm::local`] tags with now (`Globals::stamp`): for a host
    /// function's call, which tags the frame's values as the host asks
    /// for them, not before (`crate::cx::HostCall`).
    #[inline]
    pub(crate) fn stamp(&self) -> u64 {
        self.globals.stamp.get()
    }

    /// A run, or an operation of the host's that may run JavaScript,
    /// begins: it may collect, so the [`Local`]s the host has are no
    /// longer this VM's (their values checked first, and rooted through
    /// it: see [`Vm::host`]), nor the error it kept.
    ///
    /// The host's entries call it ([`Vm::host_op`]), and so does whatever
    /// enters the VM from outside a run, where the collector's native
    /// stack gets its base (`RunState::new`, [`Vm::host`]): a collection
    /// needs that base, so none runs that the tag doesn't tell, whichever
    /// entry is added later.
    fn host_enter(&mut self) {
        assert_eq!(self.heap.gc.in_finalize, 0, "VM operation inside a host finalizer");
        self.globals.stamp.set(next_stamp());
        self.host_error = None;
    }

    /// A host function's callback has returned, its result already read
    /// ([`crate::cx::host_trampoline`]): the [`Local`]s it was handed and
    /// the ones it made stop being this VM's, as they do when an
    /// operation of the host's runs ([`Vm::host_enter`]).
    ///
    /// The JavaScript that resumes here allocates, collects and moves
    /// cells, and moves no stamp of its own, so a `Local` a callback put
    /// away -- in a `static`, in the embedding's own state -- would still
    /// be tagged as this VM's in the next callback, and its value read
    /// wherever the cell used to be: a stale read reachable from safe
    /// code, with no `unsafe` anywhere in the host (a P1 of the review of
    /// 2026-12-15). Across callbacks a host keeps a value in a
    /// [`Global`](crate::handles::Global), which the collector updates.
    ///
    /// The error it kept goes the same way, and for the same reason: an
    /// `Error` is vouched for by the value and tag it was handed out with
    /// (`host_error`, see [`Vm::host_thrown_error`]), which a moved stamp
    /// says nothing about, so a callback could keep the error `rethrow`
    /// gave it, return, let JavaScript collect, and have a later callback
    /// throw its value -- the same stale read through the other channel
    /// (the second P1 of the review of 2026-12-15). [`Vm::host_enter`]
    /// ends both, which is what a host operation does too.
    ///
    /// (The callback's own result and error are read before this: the
    /// trampoline holds this to the end of the call, unwinding included.)
    pub(crate) fn host_returned(&mut self) {
        self.host_enter();
    }

    /// The run or operation [`Vm::host_enter`] began ends with `r`: its
    /// error is the one [`Vm::uncaught_message`] reads the value of.
    fn host_leave<T>(&mut self, mut r: Result<T>) -> Result<T> {
        if self.terminating {
            self.host_error = None;
            return Err(Error::termination());
        }
        if let Err(e) = &mut r {
            // An error the engine made carries a message and no object
            // until something asks for one, and the object made then is
            // whatever realm is current then. Made here, it is made
            // while the realm that threw is still current -- this is the
            // operation's own way out, and a caller that entered a realm
            // for it leaves afterwards -- so a host that carries an
            // error out of `HandleScope::with_realm` hands its caller
            // that realm's `TypeError`, which is what a browser needs of
            // a frame. `realm::run_in` does the same for the engine's
            // own crossings.
            //
            // Only with a realm to get wrong: with one there is nothing
            // to choose, and an error stays a message with nothing
            // allocated, which is what every failed operation wants.
            if !self.realms.is_empty() {
                *e = crate::realm::own_error(self, std::mem::replace(e, Error(String::new(), None, 0)));
            }
            e.2 = self.globals.stamp.get();
            self.host_error = e.1.filter(|v| v.is_cell()).map(|v| (v, e.2));
            // An error object's message, for when its value is no longer
            // read (see [`Vm::uncaught_message`]).
            if let Some(text) = e.1.and_then(|v| self.error_text(v)) {
                e.0 = text;
            }
        }
        r
    }

    /// What `Error.prototype.toString` gives for `v` if it is an error
    /// object (one with [[ErrorData]]) whose `name` and `message` are
    /// found without running JavaScript: data properties, strings or
    /// missing, through no proxy. Read as the error leaves for the host,
    /// for the message it keeps, whole (not [`shown`]'s: it is the one
    /// [`Vm::uncaught_message`] gives later).
    ///
    /// Of any realm: an object's own prototype chain is what [`Vm::get`]
    /// walks for it, which realms change only for a primitive's
    /// (`Vm::realm_proto`, a string's, a symbol's, a BigInt's), and a
    /// slotless `name` before the holder (a function's on the chain) is
    /// read as `Vm::get` reads it.
    fn error_text(&mut self, v: Value) -> Option<String> {
        if !crate::props::is_object(v) || !crate::object::is_error(crate::object::as_object(v)) {
            return None;
        }
        let o = Obj::of(v);
        if crate::host_exotic::chain_has_exotic(self, o) {
            return None;
        }
        let part = |vm: &mut Vm, name: Atom, missing: &str| {
            let x = match vm.lookup(o, name) {
                Some((h, slot)) => match vm.virtual_before(o, h, name) {
                    Some(x) => x,
                    None if vm.is_accessor(h, slot) => return None,
                    None => h.field(slot),
                },
                None => vm.virtual_get(o, name),
            };
            match string_len(x) {
                _ if x.is_undefined() => Some(missing.to_string()),
                Some(n) => Some(String::from_utf16_lossy(&string_prefix(x, n))),
                None => None,
            }
        };
        let message = self.intern("message");
        let name = part(self, self.a_name, "Error")?;
        let message = part(self, message, "")?;
        Some(match (name.is_empty(), message.is_empty()) {
            (_, true) => name,
            (true, false) => message,
            (false, false) => format!("{name}: {message}"),
        })
    }

    /// `a`, an atom the host gives operation `what`. Panics unless it
    /// names a string of this VM's now: [`Atom`]'s number is public, and
    /// one out of range, or freed since ([`Vm::intern`]'s are kept only
    /// while something in the VM uses the name), would be read as a name
    /// later. (Another VM's in range, or one whose number a new name
    /// took, is that name: not what the host meant, but a name.)
    #[inline]
    fn host_atom(&self, a: Atom, what: &str) -> Atom {
        if !self.atoms.get(a.0 as usize).is_some_and(Option::is_some) {
            panic!("{what}: an Atom that names nothing in this VM (another VM's, or freed since: intern it again)")
        }
        a
    }

    /// The value `e` threw, for the host to look at or keep (a
    /// [`Global`]): `None` if it threw none (the VM's own errors: see
    /// `e.0`), and for a cell, if `e` isn't the error of this VM's last
    /// run or operation, whose value alone is still what it was. Take it
    /// at once.
    ///
    /// ```
    /// use cloison::vm::{Global, Vm, display};
    /// let mut vm = Vm::new();
    /// let e = vm.run(&cloison::js::compile("var e = new RangeError('no'); e.code = 7; throw e").unwrap()).unwrap_err();
    /// let thrown = Global::new(&vm, vm.thrown(&e).unwrap());
    /// let code = vm.intern("code");
    /// assert_eq!(display(thrown.local().get(&mut vm, code).unwrap(), &vm), "7");
    /// // (The `get` was an operation: `e` is no longer the last error.)
    /// assert!(vm.thrown(&e).is_none());
    /// assert_eq!(vm.uncaught_message(&e), "RangeError: no");
    /// ```
    pub fn thrown(&self, e: &Error) -> Option<Local> {
        let v = e.1?;
        (!v.is_cell() || self.host_error == Some((v, e.2))).then(|| self.local(v))
    }

    /// `f` given the values of `args`, the [`Local`]s of operation `what`
    /// (see [`Vm::host_value`]): on the stack up to 8, the usual call's.
    fn host_args<T>(&mut self, args: &[Local], what: &str, f: impl FnOnce(&mut Vm, &[Value]) -> T) -> T {
        let mut few = [Value::UNDEFINED; 8];
        if args.len() <= few.len() {
            for (to, &a) in few.iter_mut().zip(args) {
                *to = self.host_value(a, what);
            }
            return f(self, &few[..args.len()]);
        }
        let many: Vec<Value> = args.iter().map(|&a| self.host_value(a, what)).collect();
        f(self, &many)
    }

    /// [`Vm::host_enter`], `f`, [`Vm::host_leave`], with what a
    /// conversion threw made the operation's error.
    ///
    /// A native tells its caller of a conversion that threw by leaving
    /// the error in `conv_error` and returning a value anyway
    /// (`conv_thrown`, see [`Vm::converted`]): `Math.tan(Symbol())`
    /// returns `NaN`. Every caller inside the engine takes it right after
    /// the call (the interpreter's call opcodes, `interp::call_function_on`
    /// for the natives it calls), and so does an operation of the host's
    /// made between runs ([`Vm::host`]). One made from a host function's
    /// callback runs with the VM running, where it reaches the native
    /// through `Vm::call_own`, which passes the value on as it is -- so
    /// it is taken here, the one place both ways go through. Else the
    /// call gave `Ok` with the exception left pending, out of reach of
    /// the host's own error handling, for whatever the engine did next to
    /// throw: the callback's result was dropped and JavaScript saw the
    /// TypeError in its place.
    fn host_op<T>(&mut self, f: impl FnOnce(&mut Vm) -> Result<T>) -> Result<T> {
        self.host_enter();
        let r = self.usable().and_then(|_| f(self));
        let r = if self.conv_failed() { Err(self.take_conv_error()) } else { r };
        self.host_leave(r)
    }

    /// `f` run from the host between runs, with this VM entered as a run
    /// enters it: the one running (the public operations reach it through
    /// `interp::current_vm` too: a cons string key made flat, a native
    /// getter), its native stack's limit from here, the VM stack free from
    /// its base for the JS functions it calls (getters, traps, a key's
    /// `toString`), and `roots` and `args`, the host's values it operates
    /// on (its [`Local`]s', checked as it gave them), rooted, with what is
    /// pushed to `handles`. What a conversion threw is `f`'s error, none
    /// left pending for the next operation. The JavaScript it runs
    /// collects as a run's would (#342): the collector's native stack
    /// starts here, as a run's at its frame, and no cell moves meanwhile
    /// (`unmovable`: the host's slices of arguments, `call_other`'s,
    /// aren't updated). A value the host kept from before is then as
    /// stale as after a run (see [`Vm::run`]).
    #[cold]
    #[inline(never)]
    fn host<R>(&mut self, roots: &[Value], args: &[Value], f: impl FnOnce(&mut Vm) -> Result<R>) -> Result<R> {
        self.usable()?;
        /// What `host` changed, back on return or unwinding.
        struct Entered {
            vm: *mut Vm,
            top: *mut Value,
            limit: usize,
            handles: usize,
            in_js: bool,
            outer: bool,
        }
        impl Drop for Entered {
            fn drop(&mut self) {
                unsafe {
                    let vm = &mut *self.vm;
                    if self.outer {
                        // As a run's end (`RunState`): the job is over, its
                        // `WeakRef` targets no longer kept (ClearKeptObjects).
                        vm.kept_alive.clear();
                        vm.heap.gc.stack_base = 0;
                        vm.pause_marker();
                    }
                    vm.native_top = self.top;
                    vm.native_limit = self.limit;
                    // (As `RunState`: the JavaScript this operation ran
                    // has ended, whether it returned or is unwinding.)
                    vm.in_js = self.in_js;
                    vm.unmovable -= 1;
                    vm.handles.truncate(self.handles);
                    vm.conv_redo = false;
                    vm.conv_thrown = false;
                    vm.conv_error = None;
                }
            }
        }
        let _running = crate::interp::Running::new(self);
        let here = 0u8;
        // (Stores through a pointer: what `f` runs reaches the VM through
        // `interp::current_vm`, not `self`, and mustn't miss them.)
        let vm: *mut Vm = self;
        unsafe {
            let outer = (*vm).heap.gc.stack_base == 0;
            if outer {
                (*vm).host_enter();
            }
            let _entered = Entered {
                vm,
                top: (*vm).native_top,
                limit: (*vm).native_limit,
                handles: (*vm).handles.len(),
                in_js: (*vm).in_js,
                outer,
            };
            (*vm).unmovable += 1;
            (*vm).handles.extend_from_slice(roots);
            (*vm).handles.extend_from_slice(args);
            if outer {
                std::ptr::write_volatile(&raw mut (*vm).heap.gc.stack_base, &raw const here as usize & !7);
            }
            std::ptr::write_volatile(
                &raw mut (*vm).native_limit,
                crate::stack::limit(&raw const here as usize, crate::interp::NATIVE_STACK),
            );
            std::ptr::write_volatile(&raw mut (*vm).native_top, (*vm).stack.as_mut_ptr());
            let r = f(&mut *vm);
            if (*vm).conv_failed() { Err((*vm).take_conv_error()) } else { r }
        }
    }

    /// `obj[name]`.
    pub(crate) fn get(&mut self, obj: Value, name: Atom) -> Result<Value> {
        if !self.running() {
            return self.host(&[obj], &[], |vm| vm.get(obj, name));
        }
        self.check_own(obj, "Vm::get");
        if !obj.is_cell() {
            return self.get_primitive(obj, name);
        }
        let o = Obj::of(obj);
        if !self.realms.is_empty()
            && name != self.a_length
            && let Some(p) = self.realm_proto(o)
        {
            return self.get_through(p, name, obj);
        }
        if crate::host_exotic::chain_has_exotic(self, o) {
            if !crate::proxy::chain_has_proxy(self, o)
                && (o.shape().live().exotic.get()
                    & (crate::object::SHAPE_EXOTIC_MOP & !crate::object::SHAPE_HOST_DEFINE))
                    == crate::object::SHAPE_HOST_PROTO_FIRST
            {
                if let Some(t) = self.typed_holder(o, name) {
                    return Ok(crate::typed::element_get(self, t, Key::Name(name)).unwrap_or(Value::UNDEFINED));
                }
                let found = self.lookup(o, name);
                if let Some((h, _)) = found
                    && let Some(v) = self.virtual_before(o, h, name)
                {
                    return Ok(v);
                }
                if let Some((h, slot)) = found {
                    if self.is_accessor(h, slot) {
                        let pair = h.field(slot);
                        return self.call_getter(pair, obj);
                    }
                    return Ok(h.field(slot));
                }
                if name == self.a_length || name == self.a_name {
                    let v = self.virtual_get(o, name);
                    if !v.is_undefined() {
                        return Ok(v);
                    }
                }
                return crate::host_exotic::proto_first_get_miss(self, o, Key::Name(name), obj);
            }
            return crate::proxy::generic_get(self, obj, Key::Name(name), obj);
        }
        if name == self.a_length && matches!(o.class(), Class::Array | Class::String) {
            return Ok(Value::number(self.length_field(o) as f64));
        }
        if name == self.a_length || name == self.a_name {
            return self.get_slotless(o, obj, name);
        }
        if let Some(t) = self.typed_holder(o, name) {
            return Ok(crate::typed::element_get(self, t, Key::Name(name)).unwrap_or(Value::UNDEFINED));
        }
        Ok(match self.lookup(o, name) {
            Some((h, slot)) if self.is_accessor(h, slot) => {
                let pair = h.field(slot);
                return self.call_getter(pair, obj);
            }
            Some((h, slot)) => h.field(slot),
            None => return Ok(self.virtual_get(o, name)),
        })
    }

    /// [`Vm::get`] of a `length` or `name` (not an array's or a string's
    /// `length`), out of line: a typed array's by the builtin getter
    /// (`known_typed_length`), a slotless one nearer than a slot
    /// (`virtual_before`).
    #[inline(never)]
    fn get_slotless(&mut self, o: Obj, obj: Value, name: Atom) -> Result<Value> {
        if name == self.a_length && o.class() == Class::TypedArray && self.known_typed_length(o).is_some() {
            return Ok(Value::number(crate::typed::ta_length_seq_cst(self, o).unwrap_or(0) as f64));
        }
        let found = self.lookup(o, name);
        if let Some((h, _)) = found
            && let Some(v) = self.virtual_before(o, h, name)
        {
            return Ok(v);
        }
        match found {
            Some((h, slot)) if self.is_accessor(h, slot) => {
                let pair = h.field(slot);
                self.call_getter(pair, obj)
            }
            Some((h, slot)) => Ok(h.field(slot)),
            None => Ok(self.virtual_get(o, name)),
        }
    }

    /// `o.name` for a property without a slot (a function's `length` and
    /// `name`, a string object's or an array's `length`: see
    /// `Vm::own_property`), `o`'s or a prototype's, else `undefined`.
    /// Whether `name` is a canonical numeric string and `o` a typed array
    /// (see `typed::canonical_numeric`).
    pub(crate) fn typed_numeric(&self, o: Obj, name: Atom) -> bool {
        (o.class() == Class::TypedArray) && crate::typed::canonical_numeric(self.atom_name(name))
    }

    /// An array's, a string's or a typed array's `length` (a typed array's
    /// 0 once its buffer is detached: see `typed::ta_length`; a far array's
    /// its store's: see `far`; a growable shared buffer's view's read from
    /// its block, as the getter would: see `typed::ta_length_seq_cst`).
    pub(crate) fn length_field(&mut self, o: Obj) -> u32 {
        if o.class() == Class::TypedArray {
            return crate::typed::ta_length_seq_cst(self, o).unwrap_or(0) as u32;
        }
        crate::far::array_length(o)
    }

    /// A slotless `length` or `name` (as `virtual_get` reads it) of `o`
    /// or of a prototype nearer than `holder`, where `lookup` found `name`
    /// in a slot: it shadows that slot (an array with a prototype that has
    /// a `length`, say).
    #[inline(always)]
    pub(crate) fn virtual_before(&mut self, o: Obj, holder: Obj, name: Atom) -> Option<Value> {
        if holder == o || name != self.a_length && name != self.a_name {
            return None;
        }
        self.virtual_between(o, holder, name)
    }

    #[inline(never)]
    fn virtual_between(&mut self, o: Obj, holder: Obj, name: Atom) -> Option<Value> {
        let mut p = o;
        while p != holder {
            if let Some(v) = self.virtual_own(p, name) {
                return Some(v);
            }
            let proto = p.shape().live().proto;
            if !proto.is_cell() {
                return None;
            }
            p = Obj::of(proto);
        }
        None
    }

    /// The prototype holding the builtin `length` getter typed array `o`
    /// reaches, if [`Vm::typed_lengths`] knows its shape does.
    #[inline(always)]
    pub(crate) fn known_typed_length(&self, o: Obj) -> Option<Obj> {
        let s = o.shape();
        let e = self.typed_lengths[typed_length_index(s)];
        (e.shape == s && e.epoch == self.proto_epoch && !s.is_null()).then(|| unsafe { Obj::from_ptr(e.holder) })
    }

    /// Typed array `o`'s `length` found to be the builtin getter in
    /// prototype `holder`'s slot `at` (no proxy on the way, no slotless
    /// `length` before it): known for its shape (see [`TypedLength`]).
    #[cold]
    #[inline(never)]
    fn note_typed_length(&mut self, o: Obj, holder: Obj, at: *mut Value) {
        unsafe {
            if o.shape().live().dictionary {
                return;
            }
            let mut p = o;
            while p != holder {
                let proto = p.shape().live().proto;
                if !proto.is_cell() {
                    return;
                }
                p = Obj::of(proto);
                self.make_prototype(p);
            }
            // (Made prototypes may have new shapes: the slot again.)
            let Some((h, slot)) = self.lookup(o, self.a_length) else { return };
            let at2 = Object::slot(h.ptr(), h.shape().live().location(slot));
            if h != holder || at2 != at {
                return;
            }
            self.relied_slots.insert(at as usize);
            let s = o.shape();
            self.typed_lengths[typed_length_index(s)] =
                TypedLength { shape: s, holder: holder.ptr(), epoch: self.proto_epoch };
        }
    }

    /// See `Vm::typed_length_unusual`.
    pub(crate) fn typed_length_unusual(&mut self) {
        if !self.typed_length_unusual {
            self.typed_length_unusual = true;
            self.bump_code_epoch();
        }
    }

    /// Whether an object of class `class` on a chain may answer for
    /// `name` without a slot its shape has, which `get_named_miss` never
    /// caches: a slotless `length` or `name` ([`Vm::virtual_own`]), or a
    /// typed array's canonical numeric name ([`Vm::typed_holder`]). By
    /// class alone, so a superset of what those answer (a function whose
    /// `name` was deleted, a name only looking numeric).
    pub(crate) fn may_answer_slotless(&self, class: Class, name: Atom) -> bool {
        (name == self.a_length && matches!(class, Class::Array | Class::String))
            || (name == self.a_length || name == self.a_name)
                && matches!(class, Class::Function | Class::Native | Class::Wrapper)
            || class == Class::TypedArray && self.maybe_numeric(name)
    }

    /// `o`'s own slotless `length` or `name` (see `virtual_get`).
    pub(crate) fn virtual_own(&mut self, o: Obj, name: Atom) -> Option<Value> {
        let class = o.class();
        if name == self.a_length && matches!(class, Class::Array | Class::String) {
            return Some(Value::number(self.length_field(o) as f64));
        }
        if (name == self.a_length || name == self.a_name)
            && matches!(class, Class::Function | Class::Native | Class::Wrapper)
            && let Some(d) = self.own_property(o, Key::Name(name))
        {
            return Some(d.value.unwrap_or(Value::UNDEFINED));
        }
        None
    }

    #[cold]
    fn virtual_get(&mut self, o: Obj, name: Atom) -> Value {
        if name != self.a_length && name != self.a_name {
            return Value::UNDEFINED;
        }
        let mut p = o;
        loop {
            let class = p.class();
            if name == self.a_length && matches!(class, Class::Array | Class::String) {
                return Value::number(self.length_field(p) as f64);
            }
            if matches!(class, Class::Function | Class::Native | Class::Wrapper)
                && let Some(d) = self.own_property(p, Key::Name(name))
            {
                return d.value.unwrap_or(Value::UNDEFINED);
            }
            let proto = p.shape().live().proto;
            if !proto.is_cell() {
                return Value::UNDEFINED;
            }
            p = Obj::of(proto);
        }
    }

    /// Whether `o` or a prototype has `name` with no slot, as
    /// `virtual_get` reads it: an array's or a string wrapper's `length`, a
    /// function's `length` and `name`.
    fn virtual_has(&mut self, o: Obj, name: Atom) -> bool {
        if name != self.a_length && name != self.a_name {
            return false;
        }
        let mut p = o;
        loop {
            let class = p.class();
            if name == self.a_length && matches!(class, Class::Array | Class::String) {
                return true;
            }
            if matches!(class, Class::Function | Class::Native | Class::Wrapper)
                && self.own_property(p, Key::Name(name)).is_some()
            {
                return true;
            }
            let proto = p.shape().live().proto;
            if !proto.is_cell() {
                return false;
            }
            p = Obj::of(proto);
        }
    }

    /// A wrapper object for primitive `v` (see `Class::Wrapper`).
    #[allow(clippy::disallowed_methods)] // (The VM's core: it roots what it makes itself.)
    pub(crate) fn new_wrapper(&mut self, v: Value) -> Value {
        let proto = if v.is_number() {
            self.number_prototype
        } else if v.is_bool() {
            self.boolean_prototype
        } else if crate::symbol::is_symbol(v) {
            self.symbol_roots[crate::symbol::Root::SymbolPrototype as usize].ptr()
        } else if crate::bigint::is_bigint(v) {
            self.bigint_prototype
        } else {
            self.string_prototype
        };
        let o = self.new_object_with(Class::Wrapper, object_value(proto), 0);
        unsafe { (*o.ptr()).code.init(v.to_bits() as *const Code) };
        object_value(o.ptr())
    }

    /// An uncaught error's message: a thrown error object's `name` and
    /// `message`, else the error's own.
    ///
    /// The thrown value is a raw one, valid as the run's result is (see
    /// [`Vm::run`]): it is read for the error of this VM's last run or
    /// operation only (as often as asked: its `toString` runs each
    /// time), which the error's tag and the VM's note of the value tell
    /// (#359). For an earlier error, another VM's, or one whose value
    /// the host changed, the message is the error's own (`e.0`), with no
    /// panic: a diagnostic, under `panic = "abort"` too (#323). That one
    /// was made as the error left the VM, without running JavaScript: an
    /// error object's `name` and `message` as `Error.prototype.toString`
    /// joins them (if they are plain string properties), any other
    /// object's `[object Object]`. So an `Error` reads the same later
    /// unless its `toString` is its own; for that, report it before the
    /// next run or operation, or keep its value ([`Vm::thrown`]). As an
    /// operation that may run JavaScript, it ends the host's [`Local`]s.
    pub fn uncaught_message(&mut self, e: &Error) -> String {
        if e.1.is_some_and(|v| v.is_cell() && self.host_error != Some((v, e.2))) {
            return e.0.clone();
        }
        match e.1 {
            // (Still the error's after: rooted through the `toString`.)
            Some(v) => self.message_of(v, &e.0),
            None => e.0.clone(),
        }
    }

    /// The message of a thrown value `v` of this VM's, live: an object's
    /// `toString` run, as a host's operation (`own`, the error's own
    /// message, if it throws), a primitive's text whole (an error's own
    /// is cut: see `Error::thrown`). The VM's last error stays its last
    /// ([`Vm::thrown`], [`Vm::uncaught_message`]): the `toString` is a
    /// diagnostic's, not the host's operation.
    pub(crate) fn message_of(&mut self, v: Value, own: &str) -> String {
        if !crate::props::is_object(v) {
            return display_raw(v);
        }
        let kept = self.host_error;
        let s = if self.running() {
            // (In a run: `Vm::host` would take the VM stack from its base
            // for the `toString` it runs, over the frames running, and cut
            // the native stack's limit to this frame. So the conversion as
            // a native's, its value rooted as one roots its own, and the
            // conversion state the engine's operation left put back: this
            // is a diagnostic, not an operation of the host's.)
            // (The stamp moves even though this is not an operation of
            // the host's: the `toString` it may run is JavaScript, and a
            // value the host kept is as stale after it as after any
            // operation. See `Vm::host_enter`.)
            self.globals.stamp.set(next_stamp());
            self.rooted(&[v], |vm| {
                let saved = (vm.conv_redo, vm.conv_thrown, vm.conv_error.take());
                let u = crate::interp::to_string_units(v);
                let failed = vm.conv_failed();
                (vm.conv_redo, vm.conv_thrown, vm.conv_error) = saved;
                if failed { Err(()) } else { Ok(u) }
            })
        } else {
            self.host(&[v], &[], |_| Ok(crate::interp::to_string_units(v))).map_err(|_| ())
        };
        self.host_error = kept;
        match s {
            Ok(s) => String::from_utf16_lossy(&s),
            Err(_) => own.to_string(),
        }
    }

    /// Whether `o` is a primitive cell while another realm exists: its
    /// properties are looked up on the *current* realm's prototype for its
    /// kind, not on its own shape's (see [`Vm::realm_proto`]), so a cache
    /// keyed by its shape would answer a load made in another realm with
    /// this one's answer.
    pub(crate) fn realm_primitive(&self, o: Obj) -> bool {
        !self.realms.is_empty() && matches!(o.class(), Class::String | Class::Symbol | Class::BigInt)
    }

    /// Whether no other realm was made (see `realm_proto`).
    pub(crate) fn realms_empty(&self) -> bool {
        self.realms.is_empty()
    }

    pub(crate) fn is_accessor(&self, h: Obj, slot: u32) -> bool {
        unsafe { (&(*h.shape()).attrs())[slot as usize] & ACCESSOR != 0 }
    }

    /// The accessor property `name` of `o` or its prototypes, if that is
    /// what `o.name` finds: its getter-setter pair.
    fn accessor(&self, o: Obj, name: Atom) -> Option<Value> {
        let (h, slot) = self.lookup(o, name)?;
        self.is_accessor(h, slot).then(|| h.field(slot))
    }

    /// `this.name` through an accessor `pair`'s getter (`undefined`
    /// without one).
    fn call_getter(&mut self, pair: Value, this: Value) -> Result<Value> {
        let g = unsafe { *Obj::of(pair).elems() };
        if g.is_undefined() {
            return Ok(Value::UNDEFINED);
        }
        if g == object_value(self.thrower) && crate::builtins::legacy_caller_of(self, pair, this) {
            return Ok(crate::builtins::legacy_caller(self, Obj::of(this)));
        }
        self.may_keep(this);
        crate::interp::call_function(self, g, this, &[])
    }

    /// `this.name = value` through an accessor `pair`'s setter (nothing
    /// without one: sloppy mode).
    fn call_setter(&mut self, pair: Value, this: Value, value: Value) -> Result<()> {
        let s = unsafe { *Obj::of(pair).elems().add(1) };
        // (The legacy `f.caller`'s setter does nothing: see
        // `builtins::legacy_caller_of`.)
        if s == object_value(self.thrower) && crate::builtins::legacy_caller_of(self, pair, this) {
            return Ok(());
        }
        if s.is_undefined() {
            self.store_failed = true;
            return Ok(());
        }
        self.may_keep(this);
        crate::interp::call_function(self, s, this, &[value]).map(|_| ())
    }

    /// `this.key` through getter `g` (not `undefined`), found as
    /// `holder`'s own accessor `key`: what every [[Get]] that finds the
    /// accessor by descriptor, not by slot (`call_getter`), calls it
    /// through, for the legacy `f.caller` (see
    /// `builtins::legacy_caller_at`).
    pub(crate) fn call_getter_at(&mut self, g: Value, holder: Obj, key: Key, this: Value) -> Result<Value> {
        if g == object_value(self.thrower) && crate::builtins::legacy_caller_at(self, holder, key, this) {
            return Ok(crate::builtins::legacy_caller(self, Obj::of(this)));
        }
        self.call_b(g, this, &[]).map(Fresh::take)
    }

    /// `this.key = value` through setter `s` (not `undefined`), found as
    /// `holder`'s own accessor `key`: [`Vm::call_getter_at`]'s [[Set]].
    pub(crate) fn call_setter_at(&mut self, s: Value, holder: Obj, key: Key, this: Value, value: Value) -> Result<()> {
        if s == object_value(self.thrower) && crate::builtins::legacy_caller_at(self, holder, key, this) {
            return Ok(());
        }
        self.call_b(s, this, &[value]).map(|_| ())
    }

    /// `this` of a getter or setter about to run: if a mapped `arguments`
    /// object whose frame runs, the code may keep it (see
    /// `MappedArgs::escapes`).
    #[inline]
    fn may_keep(&mut self, this: Value) {
        if !self.mapped_args.is_empty()
            && let Some(m) = self.mapped_args.iter_mut().rev().find(|m| object_value(m.o) == this)
        {
            m.escapes = true;
        }
    }

    /// `Object.defineProperty(o, name, {get, set, …})`: an accessor
    /// property with attributes `attrs` (`ACCESSOR` added). An existing
    /// accessor keeps the function a descriptor leaves out; an existing
    /// data property becomes an accessor.
    #[allow(clippy::disallowed_methods)] // (The VM's core: it roots what it makes itself.)
    pub(crate) fn define_accessor(&mut self, o: Obj, name: Atom, get: Option<Value>, set: Option<Value>, attrs: u8) {
        let (mut g, mut st) = (Value::UNDEFINED, Value::UNDEFINED);
        // (The builtins' are new.)
        let installing = self.builtins.installing;
        let s = o.shape().live();
        let old = if installing { None } else { s.lookup(name) };
        if let Some(k) = old.filter(|&k| s.attrs()[k as usize] & ACCESSOR != 0) {
            let pair = Obj::of(o.slot_value(s.location(k)));
            (g, st) = (pair.elem(0), pair.elem(1));
        }
        let pair = self.new_array();
        // (No script sees the pair.)
        push_words(self, Obj::of(pair), &[get.unwrap_or(g), set.unwrap_or(st)]);
        if installing {
            return self.define_builtin(o, name, pair, attrs | ACCESSOR);
        }
        self.define_property(o, name, Some(pair), attrs | ACCESSOR);
    }

    /// For a primitive cell (a string, a symbol, a bigint) whose prototype
    /// is another realm's, the current realm's (whose properties a
    /// primitive has).
    fn realm_proto(&self, o: Obj) -> Option<Obj> {
        let p = match o.class() {
            Class::String => self.string_prototype,
            Class::Symbol => (self.symbol_roots[crate::symbol::Root::SymbolPrototype as usize]).ptr(),
            Class::BigInt => self.bigint_prototype,
            _ => return None,
        };
        (o.shape().live().proto != object_value(p)).then(|| unsafe { Obj::from_ptr(p) })
    }

    /// `p.[[Get]](name, receiver)`.
    fn get_through(&mut self, p: Obj, name: Atom, receiver: Value) -> Result<Value> {
        if crate::host_exotic::chain_has_exotic(self, p) {
            return crate::proxy::generic_get(self, object_value(p.ptr()), Key::Name(name), receiver);
        }
        let found = self.lookup(p, name);
        if let Some((h, _)) = found
            && let Some(v) = self.virtual_before(p, h, name)
        {
            return Ok(v);
        }
        match found {
            // (A getter's `this` the primitive.)
            Some((h, slot)) if self.is_accessor(h, slot) => {
                let pair = h.field(slot);
                self.call_getter(pair, receiver)
            }
            Some((h, slot)) => Ok(h.field(slot)),
            None => Ok(self.virtual_get(p, name)),
        }
    }

    /// `p.[[Set]](name, value, receiver)` for a primitive `receiver`:
    /// an inherited setter's call (or a proxy's / host exotic's trap), or nothing.
    fn set_through(&mut self, p: Obj, name: Atom, value: Value, receiver: Value) -> Result<()> {
        if crate::host_exotic::chain_has_exotic(self, p) {
            if !crate::proxy::generic_set(self, object_value(p.ptr()), Key::Name(name), value, receiver)? {
                self.store_failed = true;
            }
            return Ok(());
        }
        if let Some(pair) = self.accessor(p, name) {
            return self.call_setter(pair, receiver, value);
        }
        self.store_failed = true;
        Ok(())
    }

    fn get_primitive(&mut self, obj: Value, name: Atom) -> Result<Value> {
        if obj.is_undefined() || obj.is_null() {
            return Err(Error::type_error(format!(
                "Cannot read properties of {obj:?} (reading '{}')",
                self.shown_key(Key::Name(name))
            )));
        }
        // A number's properties are `Number.prototype`'s, a boolean's
        // `Boolean.prototype`'s. (A `length` or `name` through the ordered
        // lookup: a slotless one, an array's `length`, say, may precede a
        // farther slot on their prototype chain.)
        if obj.is_number() || obj.is_bool() {
            let o =
                unsafe { Obj::from_ptr(if obj.is_number() { self.number_prototype } else { self.boolean_prototype }) };
            if crate::host_exotic::chain_has_exotic(self, o) || name == self.a_length || name == self.a_name {
                return self.get_through(o, name, obj);
            }
            return match self.lookup(o, name) {
                // (A getter's `this` the primitive.)
                Some((h, slot)) if self.is_accessor(h, slot) => {
                    let pair = h.field(slot);
                    self.call_getter(pair, obj)
                }
                Some((h, slot)) => Ok(h.field(slot)),
                None => Ok(Value::UNDEFINED),
            };
        }
        Ok(Value::UNDEFINED)
    }

    /// `obj[name] = value`.
    pub(crate) fn set(&mut self, obj: Value, name: Atom, value: Value) -> Result<()> {
        if !self.running() {
            return self.host(&[obj, value], &[], |vm| vm.set(obj, name, value));
        }
        self.check_own(obj, "Vm::set");
        self.check_own(value, "Vm::set");
        if !obj.is_cell() {
            return self.set_primitive(obj, name, value);
        }
        let o = Obj::of(obj);
        if !self.realms.is_empty()
            && name != self.a_length
            && let Some(p) = self.realm_proto(o)
        {
            return self.set_through(p, name, value, obj);
        }
        if crate::host_exotic::chain_has_exotic(self, o) {
            if !crate::proxy::generic_set(self, obj, Key::Name(name), value, obj)? {
                self.store_failed = true;
            }
            return Ok(());
        }
        if o.class() == Class::Array && name == self.a_length {
            return self.set_array_length(o, value);
        }
        // A string is a primitive: stores to it do nothing, but call
        // setters.
        if o.class() == Class::String {
            return self.set_string(obj, o, name, value);
        }
        if let Some(done) = self.typed_store(obj, o, name, value)? {
            self.store_failed |= !done;
            return Ok(());
        }
        if self.read_only(o, name) {
            self.store_failed = true;
            return Ok(());
        }
        if let Some(pair) = self.accessor(o, name) {
            return self.call_setter(pair, obj, value);
        }
        match o.shape().live().lookup(name) {
            Some(slot) => self.store_field(o, slot, value),
            None => {
                if o.flags() & crate::object::NOT_EXTENSIBLE != 0 {
                    self.store_failed = true;
                    return Ok(());
                }
                self.add_property_keyed(o, name, value);
            }
        }
        Ok(())
    }

    /// The typed array that answers for property `name` of object `o`
    /// (TypedArray [[Get]], [[Set]], [[HasProperty]]) where `name` is a
    /// canonical numeric string (no array index): `o`, or the first on its
    /// chain before an own property `name` (callers have dealt with a
    /// proxy on the chain). Without a typed array on a prototype (which
    /// protects indices) only `o` is looked at.
    #[inline(always)]
    pub(crate) fn typed_holder(&mut self, o: Obj, name: Atom) -> Option<Obj> {
        if !self.typed_may_answer(o) || !self.maybe_numeric(name) {
            return None;
        }
        self.typed_holder_slow(o, name)
    }

    /// Whether a typed array may answer for a property of `o` (see
    /// `typed_holder`): `o` is one, or one is a prototype.
    #[inline(always)]
    fn typed_may_answer(&self, o: Obj) -> bool {
        o.class() == Class::TypedArray || self.indices_protected
    }

    /// Whether `o` is a typed array and `name` one of its ordinary named
    /// properties, which it keeps in slots as a plain object does: no
    /// canonical numeric string (an element) nor `length` (the getter).
    /// SheetJS's buffers, `Uint8Array`s, keep their read offset in `l`.
    #[inline(always)]
    pub(crate) fn typed_named(&self, o: Obj, name: Atom) -> bool {
        o.class() == Class::TypedArray && name != self.a_length && !self.maybe_numeric(name)
    }

    /// Whether `name` may be a canonical numeric string, by its first
    /// character (most names' says they aren't): those a typed array on
    /// the chain answers for.
    #[inline(always)]
    pub(crate) fn maybe_numeric(&self, name: Atom) -> bool {
        let c = self.atom_name(name).as_bytes().first().copied().unwrap_or(0);
        c.is_ascii_digit() || c == b'-' || c == b'I' || c == b'N'
    }

    #[inline(never)]
    fn typed_holder_slow(&mut self, o: Obj, name: Atom) -> Option<Obj> {
        if !crate::typed::canonical_numeric(self.atom_name(name)) {
            return None;
        }
        let mut p = o;
        loop {
            if p.class() == Class::TypedArray {
                return Some(p);
            }
            if self.own_property(p, Key::Name(name)).is_some() {
                return None;
            }
            let proto = p.shape().live().proto;
            if !proto.is_cell() {
                return None;
            }
            p = Obj::of(proto);
        }
    }

    /// `obj[name] = value` (object `o`) taken by a typed array (see
    /// `typed_holder`, `typed::element_set`): whether it was set (`None`
    /// if not taken).
    #[inline(always)]
    fn typed_store(&mut self, obj: Value, o: Obj, name: Atom, value: Value) -> Result<Option<bool>> {
        if !self.typed_may_answer(o) {
            return Ok(None);
        }
        self.typed_store_slow(obj, o, name, value)
    }

    /// (Out of line: stores and their misses past no typed array don't
    /// carry it.)
    #[inline(never)]
    fn typed_store_slow(&mut self, obj: Value, o: Obj, name: Atom, value: Value) -> Result<Option<bool>> {
        match self.typed_holder(o, name) {
            Some(t) => crate::typed::element_set(self, t, Key::Name(name), value, obj),
            None => Ok(None),
        }
    }

    fn set_primitive(&mut self, obj: Value, name: Atom, value: Value) -> Result<()> {
        if obj.is_undefined() || obj.is_null() {
            return Err(Error::type_error(format!(
                "Cannot set properties of {obj:?} (setting '{}')",
                self.shown_key(Key::Name(name))
            )));
        }
        // (An inherited setter's `this` the primitive.)
        let o = if obj.is_number() { self.number_prototype } else { self.boolean_prototype };
        self.set_through(unsafe { Obj::from_ptr(o) }, name, value, obj)
    }

    /// A store to string `o`'s property `name`: an inherited setter's
    /// call, or nothing (a primitive's own properties can't be set).
    fn set_string(&mut self, obj: Value, o: Obj, name: Atom, value: Value) -> Result<()> {
        if name != self.a_length
            && let Some(pair) = self.accessor(o, name)
        {
            return self.call_setter(pair, obj, value);
        }
        self.store_failed = true;
        Ok(())
    }

    // ---- Inline-cache misses ----

    /// `GetNamed` miss: look `obj.name` up and cache how, if possible.
    pub(crate) fn get_named_miss(&mut self, code: &Code, ic: u32, obj: Value) -> Result<Value> {
        code.ic_misses.set(code.ic_misses.get().wrapping_add(1));
        let (ic, name) = code.ic(ic);
        if !obj.is_cell() {
            return self.get_primitive(obj, name);
        }
        let o = Obj::of(obj);
        // (A primitive of another realm's: never cached.)
        if !self.realms.is_empty()
            && name != self.a_length
            && let Some(p) = self.realm_proto(o)
        {
            return self.get_through(p, name, obj);
        }
        // (Never cached through a proxy or a TrapsFirst / DynProto / ExoticProto host object.)
        let ex = o.shape().live().exotic.get();
        if crate::proxy::chain_has_proxy(self, o)
            || ex
                & (crate::object::SHAPE_HOST_TRAPS_FIRST
                    | crate::object::SHAPE_HOST_DYN_PROTO
                    | crate::object::SHAPE_EXOTIC_PROTO)
                != 0
        {
            return crate::proxy::generic_get(self, obj, Key::Name(name), obj);
        }
        // A lazy-resolve host object caches own-slot hits once resolved,
        // and never caches misses or prototype hits (which must ask `resolve`).
        if ex & crate::object::SHAPE_HOST_RESOLVE != 0 && o.shape().live().lookup(name).is_none() {
            return crate::proxy::generic_get(self, obj, Key::Name(name), obj);
        }
        unsafe {
            if name == self.a_length && matches!(o.class(), Class::Array | Class::String) {
                // Recorded for the JIT (`jit::Prop::Length`); no shape, so
                // the interpreter's hit path never takes it.
                *ic = Ic { loc: LENGTH_LOC, ..Ic::EMPTY };
                return Ok(Value::number(self.length_field(o) as f64));
            }
            if (name == self.a_length || name == self.a_name)
                && let Some(r) = self.named_miss_slotless(ic, o, name)
            {
                return r;
            }
            // (A typed array's numeric property: never cached.)
            if let Some(t) = self.typed_holder(o, name) {
                return Ok(crate::typed::element_get(self, t, Key::Name(name)).unwrap_or(Value::UNDEFINED));
            }
            // Absent: cached as a load from `missing_holder`'s `undefined`
            // slot, valid (like a prototype's property) while no prototype
            // changes shape.
            let Some((h, slot)) = self.lookup(o, name) else {
                // (A virtual `length` or `name`, maybe a prototype's: not
                // cached.)
                if name == self.a_length || name == self.a_name {
                    let v = self.virtual_get(o, name);
                    if !v.is_undefined() || matches!(o.class(), Class::Function | Class::Native | Class::Wrapper) {
                        return Ok(v);
                    }
                }
                // PrototypeFirst host object: own + static prototype chain
                // missed, so ask traps and do not install a `missing_holder` IC.
                if ex & crate::object::SHAPE_HOST_PROTO_FIRST != 0 {
                    return crate::host_exotic::proto_first_get_miss(self, o, Key::Name(name), obj);
                }
                let e = Ic {
                    shape: o.shape(),
                    holder: self.missing_holder,
                    new_shape: std::ptr::null(),
                    loc: crate::object::HEADER_BYTES as i32,
                    epoch: self.proto_epoch,
                };
                if install(ic, e) {
                    self.megamorphic.insert(ic as usize);
                }
                return Ok(Value::UNDEFINED);
            };
            let loc = h.shape().live().location(slot);
            // A getter's: called, never cached (noted for the JIT).
            if self.is_accessor(h, slot) {
                if h != o {
                    self.heap.note(object_value(h.ptr()));
                    note_accessor(ic, o.shape(), h, self.proto_epoch);
                }
                return self.call_getter(h.field(slot), obj);
            }
            self.heap.note(object_value(h.ptr()));
            let e = Ic {
                shape: o.shape(),
                holder: if h == o { std::ptr::null_mut() } else { h.ptr() },
                new_shape: std::ptr::null(),
                loc,
                epoch: self.proto_epoch,
            };
            if install(ic, e) {
                self.megamorphic.insert(ic as usize);
                // (An own data property: in the interpreter's megamorphic
                // cache, for the next receivers of this shape.)
                if h == o && !o.shape().live().dictionary {
                    let sh = o.shape();
                    self.interp_megas[interp_mega_index(sh, name.0)] = InterpMega { shape: sh, name: name.0, loc };
                }
            }
            Ok(h.field(slot))
        }
    }

    /// [`Vm::get_named_miss`] of a `length` or `name` (not an array's or
    /// a string's `length`), out of line, where it isn't as for another
    /// name: a typed array's `length` by the builtin getter (noted for the
    /// JIT, and known for its shape: `note_typed_length`), a slotless one
    /// nearer than a slot (`virtual_before`; not cached). `None` for the
    /// rest.
    #[inline(never)]
    fn named_miss_slotless(&mut self, ic: *mut Ic, o: Obj, name: Atom) -> Option<Result<Value>> {
        unsafe {
            let typed = name == self.a_length && o.class() == Class::TypedArray;
            if typed && let Some(h) = self.known_typed_length(o) {
                // (Not over a site's arrays' `length`: the interpreter's
                // and the JIT's `get_length` take both.)
                let w = &*ic;
                if w.loc != LENGTH_LOC
                    && !(w.loc == ACCESSOR_LOC
                        && w.holder == h.ptr()
                        && w.new_shape == o.shape()
                        && w.epoch == self.proto_epoch)
                {
                    self.heap.note(object_value(h.ptr()));
                    note_accessor(ic, o.shape(), h, self.proto_epoch);
                }
                return Some(Ok(Value::number(crate::typed::ta_length_seq_cst(self, o).unwrap_or(0) as f64)));
            }
            let (h, slot) = self.lookup(o, name)?;
            if let Some(v) = self.virtual_before(o, h, name) {
                return Some(Ok(v));
            }
            if typed && h != o && self.is_accessor(h, slot) {
                let at = Object::slot(h.ptr(), h.shape().live().location(slot));
                if crate::typed::is_length_getter(*(*as_object(*at)).elems.get()) {
                    self.heap.note(object_value(h.ptr()));
                    note_accessor(ic, o.shape(), h, self.proto_epoch);
                    self.note_typed_length(o, h, at);
                    return Some(Ok(Value::number(crate::typed::ta_length_seq_cst(self, o).unwrap_or(0) as f64)));
                }
            }
            None
        }
    }

    /// `SetNamed` miss: store `obj.name = value` and cache how, if possible.
    pub(crate) fn set_named_miss(&mut self, code: &Code, k: u32, obj: Value, value: Value) -> Result<()> {
        let (ic, name) = code.ic(k);
        // (Not a miss where the cache has the transition, out of line, and
        // only the object's `props` had no room: the store grows them. As
        // misses, Box2D's initializers kept cooling in the interpreter, see
        // `jit::MAX_SETTLE`.)
        let room_only = obj.is_cell()
            && unsafe {
                (*ic).shape == Obj::of(obj).shape()
                    && !(*ic).new_shape.is_null()
                    && (*ic).loc < 0
                    && (*ic).epoch == self.proto_epoch
            };
        if !room_only {
            code.ic_misses.set(code.ic_misses.get().wrapping_add(1));
        }
        if !obj.is_cell() {
            return self.set_primitive(obj, name, value);
        }
        let o = Obj::of(obj);
        if o.class() == Class::Function && self.keeps_constant(o, name, value) {
            return Ok(());
        }
        // An object literal's property past a proxy: defined, not the
        // trap's [[Set]]. Any other chain the cached path below walks is
        // the one [[Set]] walks, inherited setters and read-only
        // properties included -- which is why that path is right here with
        // one realm, and so with several. (`realm_primitive` is the cell
        // whose properties come from the current realm's prototype and not
        // its shape's, which the next branch sends through that prototype.
        // A define IC's receiver is a fresh object literal, the only thing
        // `js::codegen` records one for, so it cannot be such a cell: the
        // test is here to keep the branch right if that changes.)
        if (self.realm_primitive(o) || crate::host_exotic::chain_has_exotic(self, o)) && code.define_ics.contains(&k) {
            return self.create_data_property(obj, Key::Name(name), value);
        }
        if !self.realms.is_empty()
            && name != self.a_length
            && let Some(p) = self.realm_proto(o)
        {
            return self.set_through(p, name, value, obj);
        }
        let ex = o.shape().live().exotic.get();
        if crate::proxy::chain_has_proxy(self, o)
            || ex
                & (crate::object::SHAPE_HOST_TRAPS_FIRST
                    | crate::object::SHAPE_HOST_DYN_PROTO
                    | crate::object::SHAPE_EXOTIC_PROTO
                    | crate::object::SHAPE_HOST_DEFINE)
                != 0
            || (ex & (crate::object::SHAPE_HOST_RESOLVE | crate::object::SHAPE_HOST_PROTO_FIRST) != 0
                && o.shape().live().lookup(name).is_none())
        {
            if !crate::proxy::generic_set(self, obj, Key::Name(name), value, obj)? {
                self.store_failed = true;
            }
            return Ok(());
        }
        unsafe {
            let old = o.shape();
            if o.class() == Class::Array && name == self.a_length {
                return self.set_array_length(o, value);
            }
            // A store to a read-only property, own or inherited, does
            // nothing (and isn't cached, so it stays slow); strict code's
            // throws (see `store_failed`).
            if o.class() == Class::String {
                return self.set_string(obj, o, name, value);
            }
            // (Not an object literal's: its own property is defined.)
            if self.typed_may_answer(o)
                && !code.define_ics.contains(&k)
                && let Some(done) = self.typed_store(obj, o, name, value)?
            {
                self.store_failed |= !done;
                return Ok(());
            }
            // An object literal's property past a prototype's setter or
            // read-only property: defined, not cached.
            let defines = || code.define_ics.contains(&k);
            if self.read_only(o, name) {
                if defines() {
                    return self.create_data_property(obj, Key::Name(name), value);
                }
                self.store_failed = true;
                return Ok(());
            }
            // A setter's: called, never cached (noted for the JIT).
            if let Some((h, slot)) = self.lookup(o, name)
                && self.is_accessor(h, slot)
            {
                if defines() {
                    return self.create_data_property(obj, Key::Name(name), value);
                }
                if h != o {
                    self.heap.note(object_value(h.ptr()));
                    note_accessor(ic, old, h, self.proto_epoch);
                }
                return self.call_setter(h.field(slot), obj, value);
            }
            if let Some(slot) = old.live().lookup(name) {
                self.store_field(o, slot, value);
                // Stores to a prototype stay on this path, which bumps the
                // epoch (see `store_field`), as do those to a constant field
                // of a function's.
                if o.flags() & PROTOTYPE != 0 || !self.may_cache_store(o, slot) {
                    return Ok(());
                }
                let e = Ic {
                    shape: old,
                    holder: old.live().field_type(slot).encode() as *mut Object,
                    loc: old.live().location(slot),
                    ..Ic::EMPTY
                };
                if install(ic, e) {
                    self.megamorphic.insert(ic as usize);
                }
                return Ok(());
            }
            if o.flags() & crate::object::NOT_EXTENSIBLE != 0 {
                self.store_failed = true;
                return Ok(());
            }
            let slot = self.add_property(o, name, value);
            let new = o.shape();
            // (Out of line too: the fast paths check there is room, see
            // `interp::has_room`. Without, an initializer adding properties
            // past the constructor's slots (Box2D's `b2Contact.Reset`) missed
            // at every store, and compiled code left at each.)
            if !old.live().unique {
                let e = Ic {
                    shape: old,
                    holder: new.live().field_type(slot).encode() as *mut Object,
                    new_shape: new,
                    loc: new.live().location(slot),
                    epoch: self.proto_epoch,
                };
                if install(ic, e) {
                    self.megamorphic.insert(ic as usize);
                }
            }
        }
        Ok(())
    }

    /// Whether a store of `name` to `o` is blocked by a read-only property
    /// of that name: `o`'s own, or else the nearest on its prototype chain.
    pub(crate) fn read_only(&self, o: Obj, name: Atom) -> bool {
        let Some((h, slot)) = self.lookup(o, name) else {
            return self.virtual_read_only(o.ptr(), name, std::ptr::null_mut());
        };
        // (A slot-less one nearer than the slot shadows it.)
        unsafe {
            self.virtual_read_only(o.ptr(), name, h.ptr()) || (&(*h.shape()).attrs())[slot as usize] & READ_ONLY != 0
        }
    }

    /// Whether `o` or a prototype of it before `until` has `name` with no
    /// slot, which is read-only: a function's `length` and `name`, a string
    /// object's `length` (see `props`).
    fn virtual_read_only(&self, mut o: *mut Object, name: Atom, until: *mut Object) -> bool {
        if name != self.a_length && name != self.a_name {
            return false;
        }
        while o != until {
            // (Not one a slot of its own redefined.)
            let own = unsafe { Obj::from_ptr(o) }.shape().live().lookup(name).is_none()
                && match unsafe { Obj::from_ptr(o) }.class() {
                    Class::Function | Class::Native => {
                        name == self.a_length
                            && unsafe { Obj::from_ptr(o) }.flags() & crate::object::FN_LENGTH_DELETED == 0
                            || name == self.a_name
                                && unsafe { Obj::from_ptr(o) }.flags() & crate::object::FN_NAME_DELETED == 0
                    }
                    Class::Wrapper => {
                        name == self.a_length && wrapped(object_value(o)).and_then(string_units).is_some()
                    }
                    _ => false,
                };
            if own {
                return true;
            }
            let proto = unsafe { Obj::from_ptr(o) }.shape().live().proto;
            if !proto.is_cell() {
                return false;
            }
            o = Obj::of(proto).ptr();
        }
        false
    }

    /// `Object.defineProperty(o, name, …)` of a data property: `value` (if
    /// given) with attributes `attrs`. An existing property keeps its value
    /// if none is given, and changes its attributes: `o` gets a shape of
    /// its own (no shared transition leads to it).
    pub(crate) fn define_property(&mut self, o: Obj, name: Atom, value: Option<Value>, attrs: u8) {
        let s = o.shape().live();
        let Some(slot) = s.lookup(name) else {
            self.add_property_with(o, name, value.unwrap_or(Value::UNDEFINED), attrs);
            return;
        };
        if s.attrs()[slot as usize] != attrs {
            // (A dictionary shape's slots are copied: none buried.)
            if s.dictionary && s.slots.holes() != 0 {
                self.dict_compact(o);
                return self.define_property(o, name, value, attrs);
            }
            let proto = o.flags() & PROTOTYPE != 0;
            let relied = proto && self.prototype_relied(o);
            self.shape_left(s);
            let mut slot_attrs = s.attrs().to_vec();
            slot_attrs[slot as usize] = attrs;
            let u = Shape {
                class: s.class,
                proto: s.proto,
                capacity: Cell::new(s.capacity.get()),
                slots: Slots::new(s.keys(), &slot_attrs, s.fields()).into(),
                elems: s.elems,
                elems_code: Cell::new(s.elems_code.get()),
                family: std::ptr::null(),
                push: Cell::new(std::ptr::null_mut()),
                unique: true,
                fixed: false,
                transitions: Default::default(),
                elem_transitions: Default::default(),
                relied: Cell::new(false),
                left: Cell::new(false),
                lineage_relied: Cell::new(false),
                parent: std::ptr::null(),
                mark: Default::default(),
                traced: Cell::new(0),
                pinned: Cell::new(false),
                dictionary: false,
                proto_relied: Cell::new(0),
                proto_lineage: Cell::new(false),
                ext_store_relied: Cell::new(false),
                from_delete: false,
                exotic: Cell::new(s.exotic.get()),
            };
            crate::object::set_shape(o.ptr(), self.add_shape(u));
            // A prototype's: code that relied on it is dropped. Another
            // object leaves its shape for one of its own, which no cache or
            // compiled code has seen: code that took objects of at least the
            // old shape to have its properties as they were (or exactly it:
            // stable) is dropped by `shape_left`, code that folded the
            // property's value by `store_field` if that changes. (Each
            // class set up gives its constructor's `prototype` attributes:
            // dropping every compiled function each time made them
            // recompile till out of compilations.)
            if proto {
                self.prototype_reshaped(relied);
            }
        }
        if let Some(v) = value {
            self.store_field(o, slot, v);
        }
    }

    /// The slot of the global scope's block-scoped binding `name` in
    /// `global_lexicals`, if a script declared one.
    pub(crate) fn global_lexical_slot(&self, name: Atom) -> Option<u32> {
        self.global_lexicals_obj().shape().live().lookup(name)
    }

    /// Whether the global object has its own property `name`.
    pub(crate) fn global_has_own(&self, name: Atom) -> bool {
        self.global_obj().shape().live().lookup(name).is_some()
    }

    /// A global name's load (GetBindingValue) finding the global scope's
    /// block-scoped binding, which comes before the global object: its
    /// value (or a ReferenceError, not initialized yet), cached in `ic`'s
    /// first way as the global object's are (see `global_way`), once
    /// initialized: it never is uninitialized again. `None` if there is no
    /// such binding.
    fn get_global_lexical(&mut self, code: &Code, ic: u32) -> Option<Result<Value>> {
        let (ic, name) = code.ic(ic);
        let slot = self.global_lexical_slot(name)?;
        let l = self.global_lexicals_obj();
        unsafe {
            let shape = l.shape();
            let loc = shape.live().location(slot);
            let v = l.field(slot);
            if v == Value::HOLE {
                return Some(Err(Error::reference_error(format!(
                    "Cannot access '{}' before initialization",
                    self.atom_name(name)
                ))));
            }
            *ic = Ic { shape, loc, ..Ic::EMPTY };
            Some(Ok(v))
        }
    }

    /// A global name's store (SetMutableBinding) finding the global
    /// scope's block-scoped binding: a ReferenceError if not initialized
    /// yet, a TypeError for a `const`; cached as the global object's are
    /// (see `set_global_miss`). `None` if there is no such binding.
    fn set_global_lexical(&mut self, code: &Code, ic: u32, value: Value) -> Option<Result<()>> {
        let (ic, name) = code.ic(ic);
        let slot = self.global_lexical_slot(name)?;
        let l = self.global_lexicals_obj();
        unsafe {
            let shape = l.shape();
            if l.slot_value(shape.live().location(slot)) == Value::HOLE {
                return Some(Err(Error::reference_error(format!(
                    "Cannot access '{}' before initialization",
                    self.atom_name(name)
                ))));
            }
            if shape.live().attrs()[slot as usize] & READ_ONLY != 0 {
                let n = self.atom_name(name);
                return Some(Err(Error::type_error(format!("Assignment to constant variable '{n}'."))));
            }
            self.store_field(l, slot, value);
            if self.may_cache_store(l, slot) {
                *ic = Ic {
                    shape,
                    holder: shape.live().field_type(slot).encode() as *mut Object,
                    loc: shape.live().location(slot),
                    ..Ic::EMPTY
                };
            }
        }
        Some(Ok(()))
    }

    /// Initialize the global scope's block-scoped binding `name` (see
    /// `codegen::global_lexical`) to `value`: its field filled as though
    /// nothing were stored yet (as `declare_global`'s).
    pub(crate) fn init_global_lexical(&mut self, name: Atom, value: Value) {
        let l = self.global_lexicals_obj();
        let slot = self.global_lexical_slot(name).expect("declared by its script");
        unsafe {
            crate::layout::store_word(Object::slot(l.ptr(), l.shape().live().location(slot)), Value::UNDEFINED);
        }
        self.store_field(l, slot, value);
    }

    /// Whether global `name` exists (HasBinding): on the global object or
    /// its prototypes, a proxy among them asked (its `has` trap).
    pub(crate) fn has_global(&mut self, name: Atom) -> Result<bool> {
        let g = self.global_obj();
        if crate::host_exotic::chain_has_exotic(self, g) {
            return crate::proxy::generic_has(self, object_value(g.ptr()), Key::Name(name));
        }
        Ok(self.lookup(g, name).is_some())
    }

    /// `LdaGlobal` miss: a ReferenceError if the global doesn't exist.
    pub(crate) fn get_global_miss(&mut self, code: &Code, ic: u32) -> Result<Value> {
        if let Some(r) = self.get_global_lexical(code, ic) {
            return r;
        }
        let (_, name) = code.ic(ic);
        if !self.has_global(name)? {
            // (A script's `var`s are made before it runs: see
            // `global_declarations`.)
            return Err(Error::reference_error(format!("{} is not defined", self.atom_name(name))));
        }
        // ECMA-262 §9.1.1.2.6 ObjectEnvironmentRecord::GetBindingValue(N, S):
        // after ResolveBinding's HasBinding succeeded, GetBindingValue checks
        // HasProperty(bindings, N) a second time before Get(bindings, N).
        if crate::host_exotic::chain_has_exotic(self, self.global_obj()) && !self.has_global(name)? {
            if code.strict {
                return Err(Error::reference_error(format!("{} is not defined", self.atom_name(name))));
            }
            return Ok(Value::UNDEFINED);
        }
        unsafe { global_way(code, ic) };
        self.get_named_miss(code, ic, object_value(self.global))
    }

    /// `LdaGlobalInsideTypeof` miss: as `LdaGlobal`'s, but `undefined` for a
    /// missing global.
    pub(crate) fn get_global_typeof_miss(&mut self, code: &Code, ic: u32) -> Result<Value> {
        if let Some(r) = self.get_global_lexical(code, ic) {
            return r;
        }
        let (_, name) = code.ic(ic);
        if !self.has_global(name)? {
            return Ok(Value::UNDEFINED);
        }
        if crate::host_exotic::chain_has_exotic(self, self.global_obj()) && !self.has_global(name)? {
            if code.strict {
                return Err(Error::reference_error(format!("{} is not defined", self.atom_name(name))));
            }
            return Ok(Value::UNDEFINED);
        }
        unsafe { global_way(code, ic) };
        self.get_named_miss(code, ic, object_value(self.global))
    }

    /// The string of `v` if it is `true`, `false`, `null` or `undefined`: a
    /// string constant, made once (`"" + true` made one at each `+`).
    pub(crate) fn primitive_string(&mut self, v: Value) -> Option<Value> {
        let (k, name) = if v.is_undefined() {
            (1, "undefined")
        } else if v == Value::TRUE {
            (8, "true")
        } else if v == Value::FALSE {
            (9, "false")
        } else if v.is_null() {
            (10, "null")
        } else {
            return None;
        };
        if let Some(s) = self.type_names[k] {
            return Some(s);
        }
        let units: Vec<u16> = name.encode_utf16().collect();
        let s = self.string_constant(&units);
        self.type_names[k] = Some(s);
        Some(s)
    }

    /// ECMAScript ToNumber of `v`: a string parsed, an object through its
    /// `@@toPrimitive`, `valueOf` or `toString` (run as a host operation
    /// between runs), a Symbol's or a BigInt's TypeError the error.
    /// (`Value::to_number`, the primitives' alone, is the VM's: #343.)
    pub(crate) fn to_number(&mut self, v: Value) -> Result<f64> {
        if !self.running() {
            return self.host(&[v], &[], |vm| vm.to_number(v));
        }
        self.check_own(v, "Vm::to_number");
        let d = crate::interp::to_number(v);
        if self.conv_failed() { Err(self.take_conv_error()) } else { Ok(d) }
    }

    /// `typeof v`, a string constant (each made once: EarleyBoyer's
    /// `sc_isNumber` and others spent 3% encoding and looking them up).
    pub(crate) fn type_of_own(&mut self, v: Value) -> Value {
        const NAMES: [&str; 8] = ["number", "undefined", "boolean", "string", "function", "object", "symbol", "bigint"];
        let k = if v.is_number() {
            0
        } else if v.is_undefined() {
            1
        } else if v.is_bool() {
            2
        } else if v.is_cell() {
            match Obj::of(v).class() {
                Class::String => 3,
                Class::Function => 4,
                // ("undefined" for an [[IsHTMLDDA]] object: ECMA-262
                // B.3.6.3.)
                Class::Native => {
                    if crate::props::native_is_html_dda(Obj::of(v)) {
                        1
                    } else {
                        4
                    }
                }
                Class::Symbol => 6,
                Class::BigInt => 7,
                Class::Host if crate::host_exotic::is_callable_host(Obj::of(v)) => 4,
                _ => 5,
            }
        } else {
            5
        };
        if let Some(s) = self.type_names[k] {
            return s;
        }
        let units: Vec<u16> = NAMES[k].encode_utf16().collect();
        let s = self.string_constant(&units);
        self.type_names[k] = Some(s);
        s
    }

    /// `ResolveGlobal` on an exotic global (or a global with an exotic
    /// prototype): performs `GlobalEnvironmentRecord::HasBinding` before the
    /// assignment's RHS runs. Returns `undefined` if shadowed by a global
    /// lexical binding, else `true` (existing) or `false` (unresolvable).
    pub(crate) fn resolve_global_exotic(&mut self, code: &Code, ic: u32) -> Result<Value> {
        let (_, name) = code.ic(ic);
        if self.global_lexical_slot(name).is_some() {
            return Ok(Value::UNDEFINED);
        }
        Ok(Value::from_bool(self.has_global(name)?))
    }

    /// `StaGlobalResolved` miss: uses the pre-RHS resolution state `resolved`
    /// (`true` existing, `false` unresolvable, `undefined` plain/lexical) to
    /// execute `PutValue` / `SetMutableBinding` in spec order.
    pub(crate) fn set_global_resolved_miss(
        &mut self,
        code: &Code,
        ic: u32,
        value: Value,
        resolved: Value,
    ) -> Result<()> {
        if resolved.is_undefined() {
            return self.set_global_miss(code, ic, value);
        }
        let sc = crate::brand::Scope::new(self);
        let vh = sc.root(value);
        if let Some(r) = self.set_global_lexical(code, ic, vh.v()) {
            return r;
        }
        let (_, name) = code.ic(ic);
        if resolved == Value::TRUE {
            // Existing binding: ObjectEnvironmentRecord::SetMutableBinding
            // performs HasProperty(bindings, N) even in sloppy mode before Set.
            let still_exists = self.has_global(name)?;
            if code.strict && !still_exists {
                return Err(Error::reference_error(format!("{} is not defined", self.atom_name(name))));
            }
        } else if code.strict {
            // Unresolvable reference in strict mode: PutValue throws ReferenceError.
            return Err(Error::reference_error(format!("{} is not defined", self.atom_name(name))));
        }
        let gv = object_value(self.global);
        if !crate::proxy::generic_set(self, gv, Key::Name(name), vh.v(), gv)? {
            self.store_failed = true;
        }
        Ok(())
    }

    /// `StaGlobalAssign` miss: when no RHS code ran between `ResolveBinding`
    /// and `PutValue` (literal RHS, `for … of`, `for … in`, `Pattern::Name`),
    /// ordinary globals and resolved own slots use `set_global_miss` (installing
    /// a store IC), while exotic globals run `ResolveBinding` then
    /// `SetMutableBinding`/`PutValue` in one opcode.
    pub(crate) fn set_global_assign_miss(&mut self, code: &Code, ic: u32, value: Value) -> Result<()> {
        let g = self.global_obj();
        let ex = g.shape().live().exotic.get();
        let needs_resolve = crate::proxy::chain_has_proxy(self, g)
            || ex
                & (crate::object::SHAPE_HOST_TRAPS_FIRST
                    | crate::object::SHAPE_HOST_DYN_PROTO
                    | crate::object::SHAPE_EXOTIC_PROTO
                    | crate::object::SHAPE_HOST_DEFINE)
                != 0
            || (ex & (crate::object::SHAPE_HOST_RESOLVE | crate::object::SHAPE_HOST_PROTO_FIRST) != 0
                && g.shape().live().lookup(code.ic(ic).1).is_none());
        if !needs_resolve {
            return self.set_global_miss(code, ic, value);
        }
        let sc = crate::brand::Scope::new(self);
        let vh = sc.root(value);
        let resolved = self.resolve_global_exotic(code, ic)?;
        self.set_global_resolved_miss(code, ic, vh.v(), resolved)
    }

    /// `StaGlobal` miss (sloppy mode: creates the global if missing). Only
    /// stores to existing globals are cached.
    pub(crate) fn set_global_miss(&mut self, code: &Code, ic: u32, value: Value) -> Result<()> {
        if let Some(r) = self.set_global_lexical(code, ic, value) {
            return r;
        }
        let (ic, name) = code.ic(ic);
        let g = self.global_obj();
        if self.keeps_constant(g, name, value) {
            return Ok(());
        }
        // Exotic or lazy-resolve global (or exotic prototype on its chain):
        // TrapsFirst, dynamic-prototype, exotic-prototype, and PrototypeFirst
        // with a `define_own_property` trap always go through generic dispatch
        // (even for existing shape slots) and never install a store IC;
        // lazy-resolve / PrototypeFirst without `define_own_property` only
        // need generic dispatch on a slot miss.
        let ex = g.shape().live().exotic.get();
        let exotic_store = crate::proxy::chain_has_proxy(self, g)
            || ex
                & (crate::object::SHAPE_HOST_TRAPS_FIRST
                    | crate::object::SHAPE_HOST_DYN_PROTO
                    | crate::object::SHAPE_EXOTIC_PROTO
                    | crate::object::SHAPE_HOST_DEFINE)
                != 0
            || (ex & (crate::object::SHAPE_HOST_RESOLVE | crate::object::SHAPE_HOST_PROTO_FIRST) != 0
                && g.shape().live().lookup(name).is_none());
        if exotic_store {
            let sc = crate::brand::Scope::new(self);
            let vh = sc.root(value);
            // ObjectEnvironmentRecord::SetMutableBinding performs HasProperty
            // even in non-strict mode before invoking Set.
            let still_exists = self.has_global(name)?;
            if code.strict && !still_exists {
                return Err(Error::reference_error(format!("{} is not defined", self.atom_name(name))));
            }
            let gv = object_value(self.global);
            if !crate::proxy::generic_set(self, gv, Key::Name(name), vh.v(), gv)? {
                self.store_failed = true;
            }
            return Ok(());
        }
        if self.read_only(g, name) {
            // (In strict code a TypeError: `interp::strict_store_check`.)
            self.store_failed = true;
            return Ok(());
        }
        unsafe {
            let shape = g.shape();
            match shape.live().lookup(name) {
                Some(slot) if self.is_accessor(g, slot) => {
                    let pair = g.slot_value(shape.live().location(slot));
                    return self.call_setter(pair, object_value(g.ptr()), value);
                }
                Some(slot) => {
                    self.store_field(g, slot, value);
                    // (A prototype's stay on this path, as in
                    // `set_named_miss`: compiled code may hold the slot's
                    // value for a load through an object made from it.)
                    if g.flags() & PROTOTYPE != 0 || !self.may_cache_store(g, slot) {
                        return Ok(());
                    }
                    *ic = Ic {
                        shape,
                        holder: shape.live().field_type(slot).encode() as *mut Object,
                        loc: shape.live().location(slot),
                        ..Ic::EMPTY
                    };
                }
                // An inherited setter, else a new global (a ReferenceError
                // in strict code).
                None => {
                    if let Some(pair) = self.accessor(g, name) {
                        return self.call_setter(pair, object_value(g.ptr()), value);
                    }
                    // (A script's `var` or function: not deletable; an
                    // eval's is.)
                    if self.script_declared.contains(&name) {
                        self.add_property_with(g, name, value, crate::object::DONT_DELETE);
                        return Ok(());
                    }
                    if code.strict {
                        return Err(Error::reference_error(format!("{} is not defined", self.atom_name(name))));
                    }
                    // (Not on a non-extensible global object: OrdinarySet's
                    // CreateDataProperty fails, 10.1.9.2.)
                    if !Self::is_extensible(g) {
                        self.store_failed = true;
                        return Ok(());
                    }
                    self.add_property(g, name, value);
                }
            }
        }
        Ok(())
    }

    /// `v instanceof f` (InstanceofOperator): `f[Symbol.hasInstance](v)`,
    /// which for a function is `Function.prototype`'s (it can't be changed
    /// there: not looked up for a plain function, of `function_shape`, nor
    /// but in a proxy until some other object has had one, or a proxy
    /// became a prototype), OrdinaryHasInstance.
    pub(crate) fn instance_of(&mut self, v: Value, f: Value) -> Result<bool> {
        if !self.running() {
            return self.host(&[v, f], &[], |vm| vm.instance_of(v, f));
        }
        self.check_own(v, "Vm::instance_of");
        self.check_own(f, "Vm::instance_of");
        let function = f.is_cell() && matches!(Obj::of(f).class(), Class::Function | Class::Native);
        if !function
            || Obj::of(f).shape() != self.function_shape
                && (self.has_instance_defined
                    || crate::host_exotic::chain_has_host_exotic(Obj::of(f))
                    || self.proxies_exist && crate::proxy::is_proxy(self, Obj::of(f)))
        {
            return self.instance_of_generic(v, f);
        }
        self.ordinary_has_instance(v, f)
    }

    #[cold]
    #[inline(never)]
    fn instance_of_generic(&mut self, v: Value, f: Value) -> Result<bool> {
        if !crate::props::is_object(f) {
            return Err(Error::type_error("Right-hand side of 'instanceof' is not an object"));
        }
        let h = self.get(f, self.a_sym_has_instance)?;
        if !h.is_undefined() && !h.is_null() && h != object_value(self.has_instance_fn) {
            if !crate::props::is_callable(h) {
                return Err(Error::type_error("Symbol.hasInstance is not a function"));
            }
            let r = crate::interp::call_function(self, h, f, &[v])?;
            return Ok(crate::interp::to_boolean(r));
        }
        if h.is_undefined() || h.is_null() {
            if !crate::props::is_callable(f) {
                return Err(Error::type_error("Right-hand side of 'instanceof' is not callable"));
            }
        }
        self.ordinary_has_instance(v, f)
    }

    /// OrdinaryHasInstance(f, v): whether `f.prototype` is on `v`'s
    /// prototype chain (a bound function's target's instances, through its
    /// `instanceof`).
    #[inline(always)]
    pub(crate) fn ordinary_has_instance(&mut self, v: Value, f: Value) -> Result<bool> {
        if !crate::props::is_callable(f) {
            return Ok(false);
        }
        if let Some(t) = self.bound_target(f) {
            // (InstanceofOperator of the target, its `Symbol.hasInstance`
            // looked up again: a chain of bound functions recurses as deep
            // as it is long.)
            crate::interp::check_native_stack(self)?;
            return self.instance_of(v, t);
        }
        // Strings (and symbols) are primitives.
        if !crate::props::is_object(v) {
            return Ok(false);
        }
        let p = self.get(f, self.a_prototype)?;
        if !crate::props::is_object(p) {
            return Err(Error::type_error("Function has non-object prototype in instanceof check"));
        }
        let mut o = as_object(v);
        loop {
            // A proxy on the chain: on through its traps, from it, rooted
            // (only then: snap's every `instanceof` pushed both handles
            // once a proxy existed anywhere, 3% of its instructions).
            let ob = unsafe { Obj::from_ptr(o) };
            if crate::host_exotic::has_dyn_proto(ob) || (self.proxies_exist && crate::proxy::is_proxy(self, ob)) {
                let at = object_value(o);
                return self.rooted(&[p, at], |vm| vm.has_instance_through_proxies(at, p));
            }
            let proto = ob.shape().live().proto;
            if !proto.is_cell() {
                return Ok(false);
            }
            if proto == p {
                return Ok(true);
            }
            o = as_object(proto);
        }
    }

    /// [`ordinary_has_instance`](Self::ordinary_has_instance)'s walk from
    /// `v` for prototype `p` through proxies' traps: `p`, maybe a getter's
    /// only, and the object the walk is at, maybe a trap's only, in the
    /// two handles last pushed.
    #[cold]
    #[inline(never)]
    fn has_instance_through_proxies(&mut self, v: Value, p: Value) -> Result<bool> {
        let slot = self.handles.len() - 1;
        let mut o = Obj::of(v);
        let mut hops = 0;
        loop {
            // take: kept in `self.handles[slot]` before the next walk.
            let proto = crate::proxy::walk_prototype(self, o, &mut hops)?.take();
            if !proto.is_cell() {
                return Ok(false);
            }
            if proto == p {
                return Ok(true);
            }
            self.handles[slot] = proto;
            o = Obj::of(proto);
        }
    }

    /// The function bound function `f` calls, if `f` is one.
    pub(crate) fn bound_target(&self, f: Value) -> Option<Value> {
        let o = Obj::of(f);
        crate::builtins::is_bound(o).then(|| crate::builtins::bound_target(o))
    }

    /// Whether `o` has element `i` of its own: within the length, and not
    /// a hole (strings and typed arrays have none; buffers no elements).
    /// (A sparse object's far keys are named properties: [`Vm::sparse_get`].)
    pub(crate) fn has_element(o: Obj, i: u32) -> bool {
        match o.class() {
            Class::String => i < o.elems_len(),
            Class::TypedArray => (i as usize) < crate::typed::ta_length(o).unwrap_or(0),
            c if c.no_elements() => false,
            // SAFETY: values, below the length (as `Vm::get_index_from`'s).
            _ => i < o.elems_len() && unsafe { *o.elems().add(i as usize) } != Value::EMPTY,
        }
    }

    /// A sparse object's own key `i`, stored as a named property (see
    /// `object::SPARSE`), if it has it: a getter's gets `receiver` (`o`, or
    /// an object `o` is a prototype of).
    fn sparse_get(&mut self, o: Obj, i: u32, receiver: Value) -> Result<Option<Value>> {
        let a = self.intern_name(&i.to_string());
        let Some(slot) = o.shape().live().lookup(a) else {
            return Ok(None);
        };
        let v = o.field(slot);
        if self.is_accessor(o, slot) {
            return self.call_getter(v, receiver).map(Some);
        }
        Ok(Some(v))
    }

    /// Whether `o` has key `i` of its own: an element, or a sparse one.
    pub(crate) fn has_own_index(&mut self, o: Obj, i: u32) -> bool {
        Self::has_element(o, i)
            || (o.class() == Class::Wrapper)
                && string_units(wrapped(object_value(o.ptr())).unwrap()).is_some_and(|u| (i as usize) < u.len())
            || crate::far::is_far(o) && crate::far::has(o, i)
            || {
                o.flags() & crate::object::SPARSE != 0 && {
                    let a = self.intern_name(&i.to_string());
                    o.shape().live().lookup(a).is_some()
                }
            }
    }

    /// `key in obj`: whether `obj` or its prototypes have the property or
    /// element `key`.
    pub(crate) fn has_property(&mut self, obj: Value, key: Value) -> Result<bool> {
        if !self.running() {
            return self.host(&[obj, key], &[], |vm| vm.has_property(obj, key));
        }
        self.check_own(obj, "Vm::has_property");
        self.check_own(key, "Vm::has_property");
        if !obj.is_cell() || string_len(obj).is_some() {
            return Err(Error::type_error(format!(
                "Cannot use 'in' operator to search for '{}' in {}",
                shown(key),
                shown(obj)
            )));
        }
        // (ToPropertyKey's error thrown before any trap runs: 13.10.1
        // step 6.)
        let key = crate::intrinsics::to_property_key(self, key)?;
        let mut o = Obj::of(obj);
        if crate::host_exotic::chain_has_exotic(self, o) {
            return crate::proxy::generic_has(self, obj, key);
        }
        match key {
            Key::Name(a) if let Some(t) = self.typed_holder(o, a) => {
                Ok(crate::typed::element_has(self, t, Key::Name(a)).unwrap_or(false))
            }
            Key::Name(a) => Ok(self.lookup(o, a).is_some() || self.virtual_has(o, a)),
            Key::Index(i) => loop {
                if o.class() != Class::String && self.has_own_index(o, i) {
                    return Ok(true);
                }
                // (A typed array's indices are its own, or none.)
                if o.class() == Class::TypedArray {
                    return Ok(false);
                }
                let proto = o.shape().live().proto;
                if !proto.is_cell() {
                    return Ok(false);
                }
                o = Obj::of(proto);
            },
        }
    }

    /// `delete obj[key]`: an element becomes a hole; a property is
    /// removed, the object getting a shape of its own without it (see
    /// [`Vm::delete_named`]). False for what can't be deleted.
    /// `obj.[[SetPrototypeOf]](proto)` for the host, `proto` an object or
    /// null: whether it was set (see [`Local::set_prototype`]). Enters
    /// the VM as the other operations of the host's do, since a proxy's
    /// `setPrototypeOf` trap is JavaScript and needs a stack to run on.
    pub(crate) fn set_prototype(&mut self, obj: Value, proto: Value) -> Result<bool> {
        if !self.running() {
            return self.host(&[obj, proto], &[], |vm| vm.set_prototype(obj, proto));
        }
        self.check_own(obj, "Vm::set_prototype");
        self.check_own(proto, "Vm::set_prototype");
        crate::proxy::set_prototype_of(self, Obj::of(obj), proto)
    }

    pub(crate) fn delete_property(&mut self, obj: Value, key: Value) -> Result<bool> {
        if !self.running() {
            return self.host(&[obj, key], &[], |vm| vm.delete_property(obj, key));
        }
        self.check_own(obj, "Vm::delete_property");
        self.check_own(key, "Vm::delete_property");
        if !obj.is_cell() {
            if obj.is_undefined() || obj.is_null() {
                return Err(Error::type_error(format!("Cannot convert {} to object", shown(obj))));
            }
            crate::intrinsics::to_property_key(self, key)?;
            return Ok(true);
        }
        let o = Obj::of(obj);
        // (ToPropertyKey's error thrown before a trap runs or a property
        // goes: 13.5.1.2.)
        let key = crate::intrinsics::to_property_key(self, key)?;
        if self.proxies_exist || crate::host_exotic::is_host_exotic(o) {
            return crate::proxy::delete(self, o, key);
        }
        Ok(self.delete_own(o, key))
    }

    /// `delete name` of an exotic or lazy-resolve host global object (or a
    /// global with an exotic prototype): identifier resolution
    /// (`GlobalEnvironmentRecord::HasBinding`, ECMA-262 §9.1.1.4.1) followed
    /// by `DeleteBinding` (§9.1.1.4.7).
    pub(crate) fn delete_global_exotic(&mut self, name: Atom) -> Result<bool> {
        if self.global_lexical_slot(name).is_some() {
            return Ok(false);
        }
        self.holding_atoms([name], |vm| {
            let gv = object_value(vm.global);
            if !crate::proxy::generic_has(vm, gv, Key::Name(name))? {
                return Ok(true);
            }
            let g = vm.global_obj();
            if crate::proxy::get_own_property(vm, g, Key::Name(name))?.is_none() {
                return Ok(true);
            }
            let status = crate::proxy::delete(vm, vm.global_obj(), Key::Name(name))?;
            if status {
                vm.script_declared.remove(&name);
            }
            Ok(status)
        })
    }

    /// Remove property `name` of `o`, unless it can't be deleted. The
    /// object gets a shape of its own (as a prototype's), with the other
    /// properties' slots moved down. Compiled code that folded `o`'s fields
    /// or relied on its shape is dropped: every field of its old shape is
    /// made mutable (they no longer describe `o`'s), and its shape left
    /// stable.
    /// `delete name` of a global: false for a script's `var` or function
    /// (made before it runs, not deletable: see `global_declarations`).
    pub(crate) fn delete_global(&mut self, name: Atom) -> bool {
        // (The global scope's block-scoped binding: not deletable.)
        if self.global_lexical_slot(name).is_some() {
            return false;
        }
        let g = self.global_obj();
        if g.shape().live().lookup(name).is_none() && self.script_declared.contains(&name) {
            return false;
        }
        self.delete_named(g, name)
    }

    pub(crate) fn delete_named(&mut self, o: Obj, name: Atom) -> bool {
        unsafe {
            let s = o.shape().live();
            let Some(slot) = s.lookup(name) else {
                return !(name == self.a_length && matches!(o.class(), Class::Array | Class::String));
            };
            if s.attrs()[slot as usize] & DONT_DELETE != 0 {
                return false;
            }
            // An ordinary object deleting again (its shape unique, a
            // delete's copy or a property added since; or shared, a
            // delete's successor or made from one) goes to dictionary
            // mode, where its deletes and adds change its shape in place
            // (V8 normalizes at the first: `LookupIterator::Delete`). At its
            // first delete it gets a shape caches still hold: objects that
            // delete once and are read after keep their reads cached (100
            // such objects read 2M times took 5.6 times as long in
            // dictionary mode). From a shared shape, it is that shape's
            // successor for the delete, shared too (a transition under the
            // name with attributes [`DELETED`]): 100,000 objects of a shape
            // deleting a property each made a shape of their own. Other
            // objects get a unique shape for each delete.
            let plain = self.may_be_dictionary(o);
            let from_delete = !s.unique && !s.fixed && plain && s.from_delete;
            if !s.dictionary && (s.unique || from_delete) && plain {
                self.to_dictionary(o);
            }
            if o.shape().live().dictionary {
                self.dict_remove(o, slot);
                return true;
            }
            let n = s.keys().len() as u32;
            // The property added last: back to the shape it was added to,
            // shared, as V8 rolls a map back to its parent
            // (`DeleteObjectPropertyFast`). A bound function's `prototype`,
            // its closure's last, made each of MathJax's 430,000 bound
            // functions two shapes of their own.
            if slot + 1 == n
                && let Some(parent) = self.parent_without_last(o, s)
            {
                self.shape_left(s);
                // (Compiled code may have folded its value: the field's
                // cell is only `s`'s.)
                self.field_made_mutable(&*s.fields()[slot as usize]);
                let at = Object::slot(o.ptr(), s.location(slot));
                crate::layout::store_word(at, Value::EMPTY);
                crate::object::set_shape(o.ptr(), parent);
                return true;
            }
            let kept: Vec<u32> = (0..n).filter(|&k| k != slot).collect();
            let values: Vec<Value> = kept.iter().map(|&k| o.slot_value(s.location(k))).collect();
            self.shape_left(s);
            for &cell in s.fields() {
                self.field_made_mutable(&*cell);
            }
            let shared = !s.unique && !s.fixed && plain;
            let found = if shared { self.find_transition(s, name, DELETED) } else { None };
            let new = match found {
                Some(t) => t,
                None => {
                    // (A shared successor shares the kept fields' cells, as
                    // a fixed one does: every object leaving `s` for it has
                    // values of their types.)
                    let mut fields = Vec::with_capacity(kept.len());
                    for &k in &kept {
                        if shared {
                            fields.push(s.fields()[k as usize]);
                            continue;
                        }
                        let cell = self.new_field_cell();
                        (*cell).set((*s.fields()[k as usize]).get());
                        fields.push(cell);
                    }
                    let u = Shape {
                        class: s.class,
                        proto: s.proto,
                        capacity: Cell::new(s.capacity.get()),
                        slots: Slots::new(
                            &kept.iter().map(|&k| s.keys()[k as usize]).collect::<Vec<_>>(),
                            &kept.iter().map(|&k| s.attrs()[k as usize]).collect::<Vec<_>>(),
                            &fields,
                        )
                        .into(),
                        elems: s.elems,
                        elems_code: Cell::new(s.elems_code.get()),
                        family: std::ptr::null(),
                        push: Cell::new(std::ptr::null_mut()),
                        unique: !shared,
                        fixed: false,
                        transitions: Default::default(),
                        elem_transitions: Default::default(),
                        relied: Cell::new(false),
                        left: Cell::new(false),
                        lineage_relied: Cell::new(false),
                        parent: std::ptr::null(),
                        mark: Default::default(),
                        traced: Cell::new(0),
                        pinned: Cell::new(false),
                        dictionary: false,
                        proto_relied: Cell::new(0),
                        proto_lineage: Cell::new(false),
                        ext_store_relied: Cell::new(false),
                        from_delete: shared,
                        exotic: Cell::new(s.exotic.get()),
                    };
                    let t = self.add_shape(u);
                    if shared {
                        self.add_transition(s, name, DELETED, t);
                    }
                    t
                }
            };
            crate::object::set_shape(o.ptr(), new);
            for (k, v) in values.into_iter().enumerate() {
                let at = Object::slot(o.ptr(), new.live().location(k as u32));
                // (Out of line, a `Num` field may still hold an int32.)
                let v = as_field(new.live().field_type(k as u32), v);
                crate::heap::store(o.ptr().cast(), at, v);
            }
            if o.flags() & PROTOTYPE != 0 {
                self.prototypes_changed();
            }
            true
        }
    }

    /// The shape `s` (`o`'s) was made from by adding its last property, if
    /// `o` can take it back for that property's delete: `s` shared (not a
    /// prototype's, a delete's copy, a dictionary's, nor fixed), `o` with
    /// no flags, and the parent the same but for that slot (its slot
    /// table a prefix of `s`'s, as a transition makes it).
    fn parent_without_last(&self, o: Obj, s: &Shape) -> Option<*const Shape> {
        if s.unique || s.dictionary || s.fixed || o.flags() & !crate::object::EXTERNAL != 0 || s.parent.is_null() {
            return None;
        }
        let p = s.parent.live();
        let n = s.keys().len();
        (p.keys().len() + 1 == n
            && !p.unique
            && !p.dictionary
            && !p.fixed
            && p.class == s.class
            && p.proto.to_bits() == s.proto.to_bits()
            && p.elems == s.elems
            && p.capacity.get() == s.capacity.get()
            // (Most often the same table, not compared: a table of
            // 200,000 keys emptied from its last took 17 s.)
            && s.slots.starts_with(&p.slots))
        .then_some(s.parent)
    }

    /// Whether `o` may go to dictionary mode: a plain object, not a
    /// prototype (lookups through prototypes cache their shapes, V8 keeps
    /// them fast too), nor the global object, nor with flags (not
    /// extensible, sealed, frozen, elements with attributes: rare, and
    /// their shapes are made by `props`).
    fn may_be_dictionary(&self, o: Obj) -> bool {
        matches!(o.class(), Class::Plain | Class::Host)
            && o.flags() & !crate::object::EXTERNAL == 0
            && o != self.global_obj()
            && o != self.global_lexicals_obj()
    }

    /// The field cell of dictionary shapes' slots.
    fn dictionary_cell(&mut self) -> *const FieldCell {
        if self.dictionary_cell.is_null() {
            let c = self.field_cells.alloc();
            unsafe {
                (*c).set(FieldType::Any);
                (*c).make_mutable();
                (*c).hold();
            }
            self.dictionary_cell = c;
        }
        self.dictionary_cell
    }

    /// Give `o` a dictionary shape (see `Shape::dictionary`) with the slots
    /// it has: its values stay where they are.
    fn to_dictionary(&mut self, o: Obj) {
        unsafe {
            let s = o.shape().live();
            self.shape_left(s);
            for &cell in s.fields() {
                self.field_made_mutable(&*cell);
            }
            let cell = self.dictionary_cell();
            let fields = vec![cell; s.keys().len()];
            let exotic = s.exotic.get();
            let d = self.add_shape(Shape {
                class: s.class,
                proto: s.proto,
                capacity: Cell::new(s.capacity.get()),
                slots: Slots::new(s.keys(), s.attrs(), &fields).into(),
                // (Elements of any type: no transition, which would copy
                // the shape. A plain object's that no store's fast path
                // fits still fits none: a mapped `arguments`'s, say.)
                elems: FieldType::Any,
                elems_code: Cell::new(if exotic != 0 || s.class == Class::Plain && s.elems_code.get() == NO_ELEMENTS {
                    NO_ELEMENTS
                } else {
                    FieldType::Any.encode()
                }),
                family: std::ptr::null(),
                push: Cell::new(std::ptr::null_mut()),
                unique: true,
                fixed: false,
                transitions: Default::default(),
                elem_transitions: Default::default(),
                relied: Cell::new(false),
                left: Cell::new(true),
                lineage_relied: Cell::new(false),
                parent: std::ptr::null(),
                mark: Default::default(),
                traced: Cell::new(0),
                pinned: Cell::new(false),
                dictionary: true,
                proto_relied: Cell::new(0),
                proto_lineage: Cell::new(false),
                ext_store_relied: Cell::new(false),
                from_delete: false,
                exotic: Cell::new(exotic),
            });
            crate::object::set_shape(o.ptr(), d);
        }
    }

    /// Remove slot `k` of `o`, of a dictionary shape, in place: the slot
    /// is buried (`Slots::bury`), the others and their values staying
    /// where they are until half the slots are buried (`dict_compact`: a
    /// removal's time doesn't grow with the table then, nor do the slots
    /// kept past twice the properties).
    fn dict_remove(&mut self, o: Obj, k: u32) {
        unsafe {
            let s = o.shape();
            let n = s.live().keys().len() as u32;
            // (Read before the slots are borrowed: no `&Shape` while they are.)
            let (class, cap) = (s.live().class, s.live().capacity.get());
            let loc = |i| Shape::location_of(class, cap, i);
            let slots = Shape::dictionary_slots(s);
            slots.bury(k, self.a_hole);
            for j in slots.len() as u32..n {
                crate::layout::store_word(Object::slot(o.ptr(), loc(j)), Value::UNDEFINED);
            }
            if slots.len() == n as usize {
                crate::layout::store_word(Object::slot(o.ptr(), loc(k)), Value::UNDEFINED);
            }
            if slots.holes() > DICTIONARY_HOLES && 2 * slots.holes() as usize > slots.len() {
                self.dict_compact(o);
            }
        }
    }

    /// `o`'s slots, of a dictionary shape, without the buried ones: the
    /// values of the others move down with them. (Before its slots are
    /// copied to another shape too, which has none buried.)
    fn dict_compact(&mut self, o: Obj) {
        unsafe {
            let s = o.shape();
            // (Read before the slots are borrowed: no `&Shape` while they are.)
            let (class, cap) = (s.live().class, s.live().capacity.get());
            let loc = |i| Shape::location_of(class, cap, i);
            let slots = Shape::dictionary_slots(s);
            if slots.holes() == 0 {
                return;
            }
            let n = slots.len() as u32;
            slots.compact(self.a_hole, |from, to| {
                let v = o.slot_value(loc(from));
                crate::heap::store(o.ptr().cast(), Object::slot(o.ptr(), loc(to)), v);
            });
            for j in slots.len() as u32..n {
                crate::layout::store_word(Object::slot(o.ptr(), loc(j)), Value::UNDEFINED);
            }
        }
    }

    /// Before `o`'s shape is copied (attributes, the prototype, extensibility
    /// change, it becomes a prototype): out of dictionary mode, to a unique
    /// shape with a table and cells of its own (`Any`), so that the copies
    /// don't share a table that changes.
    pub(crate) fn leave_dictionary(&mut self, o: Obj) {
        unsafe {
            if !o.shape().live().dictionary {
                return;
            }
            self.dict_compact(o);
            let s = o.shape().live();
            let fields: Vec<*const FieldCell> = (0..s.keys().len())
                .map(|_| {
                    let c = self.new_field_cell();
                    (*c).set(FieldType::Any);
                    (*c).make_mutable();
                    c
                })
                .collect();
            let u = self.add_shape(Shape {
                class: s.class,
                proto: s.proto,
                capacity: Cell::new(s.capacity.get()),
                slots: Slots::new(s.keys(), s.attrs(), &fields).into(),
                elems: s.elems,
                elems_code: Cell::new(s.elems_code.get()),
                family: std::ptr::null(),
                push: Cell::new(std::ptr::null_mut()),
                unique: true,
                fixed: false,
                transitions: Default::default(),
                elem_transitions: Default::default(),
                relied: Cell::new(false),
                left: Cell::new(false),
                lineage_relied: Cell::new(false),
                parent: std::ptr::null(),
                mark: Default::default(),
                traced: Cell::new(0),
                pinned: Cell::new(false),
                dictionary: false,
                proto_relied: Cell::new(0),
                proto_lineage: Cell::new(false),
                ext_store_relied: Cell::new(false),
                from_delete: false,
                exotic: Cell::new(s.exotic.get()),
            });
            crate::object::set_shape(o.ptr(), u);
        }
    }

    // ---- Elements ----

    /// The atom string `key` keeps (see [`Vm::property_key`]), if it is a
    /// flat string that has one.
    #[inline]
    pub(crate) fn cached_atom(key: Value) -> Option<Atom> {
        if string_len(key).is_none() || Obj::of(key).elems().is_null() {
            return None;
        }
        let cached = unsafe { Object::string_atom(as_object(key)) };
        (cached != 0).then(|| Atom(cached - 1))
    }

    /// What `o[key]` accesses: an element, for an array index (a number,
    /// or its canonical string, below 2^32 - 1), else the property named
    /// by the key's string.
    pub(crate) fn property_key(&mut self, key: Value) -> Key {
        if key.is_int32() && key.as_i32_unchecked() >= 0 {
            return Key::Index(key.as_i32_unchecked() as u32);
        }
        if crate::symbol::is_symbol(key) {
            let a = crate::symbol::symbol_atom(self, key);
            self.hold_atom(a);
            return Key::Name(a);
        }
        if let Some(d) = key.as_number()
            && d >= 0.0
            && d < u32::MAX as f64
            && d.fract() == 0.0
            && !(d == 0.0 && d.is_sign_negative())
        {
            return Key::Index(d as u32);
        }
        // A string's atom, once found, is kept in it (`Object::string_atom`,
        // a flat string's): a key looked up again isn't converted and hashed
        // again (PdfJS's `map[command]`).
        let flat = |key: Value| string_len(key).is_some() && (!Obj::of(key).elems().is_null());
        if let Some(a) = Self::cached_atom(key) {
            self.hold_atom(a);
            return Key::Name(a);
        }
        let units = crate::interp::to_string_units(key);
        if let Some(i) = canonical_index(&units) {
            return Key::Index(i);
        }
        // (A lone surrogate kept, as the front end keeps it in a literal:
        // `js::lex::units_to_string`.)
        let name = crate::js::lex::units_to_string(&units);
        let a = self.intern_name(&name);
        // (A cons string flattened by `to_string_units` too.)
        if flat(key) && a.0 < crate::object::ATOM_TAG - 1 {
            unsafe { Object::set_string_atom(as_object(key), a.0 + 1) };
            self.keyed_strings.push(as_object(key));
        }
        Key::Name(a)
    }

    /// `GetKeyed` miss: remember the receiver's shape (for the JIT: its
    /// elements' type), then `obj[key]`.
    pub(crate) fn get_keyed_miss(&mut self, code: &Code, ic: u32, obj: Value, key: Value) -> Result<Value> {
        code.ic_misses.set(code.ic_misses.get().wrapping_add(1));
        // A string's elements are code units, not values, and a typed
        // array's or buffer's bytes: recorded as such (`note_bytes`).
        if obj.is_cell() && {
            let c = Obj::of(obj).class();
            matches!(c, Class::String | Class::TypedArray) || c.no_elements()
        } {
            let (ic, _) = code.ic(ic);
            note_bytes(ic, Obj::of(obj));
        } else if obj.is_cell()
            // (Not a mapped `arguments` object's: its elements' values are
            // the parameters', see `mapped_get`. Not an exotic or lazy-resolve
            // host object's either: indices must consult traps/resolve.)
            && !self.maps_elements(Obj::of(obj))
            && !crate::host_exotic::is_host_exotic(Obj::of(obj))
        {
            let (ic, _) = code.ic(ic);
            unsafe {
                install(ic, Ic { shape: Obj::of(obj).shape(), ..Ic::EMPTY });
            }
        }
        self.get_keyed(obj, key)
    }

    /// `obj[key]`.
    pub(crate) fn get_keyed(&mut self, obj: Value, key: Value) -> Result<Value> {
        if !self.running() {
            return self.host(&[obj, key], &[], |vm| vm.get_keyed(obj, key));
        }
        self.check_own(obj, "Vm::get_keyed");
        self.check_own(key, "Vm::get_keyed");
        if !obj.is_cell() {
            if obj.is_undefined() || obj.is_null() {
                return Err(Error::type_error(format!("Cannot read properties of {obj:?}")));
            }
            // A number's or a boolean's properties are `Number.prototype`'s
            // or `Boolean.prototype`'s, the primitive the receiver (as
            // `get_primitive`'s).
            let i = match self.property_key(key) {
                Key::Index(i) => i,
                Key::Name(a) => return self.get(obj, a),
            };
            let proto =
                unsafe { Obj::from_ptr(if obj.is_number() { self.number_prototype } else { self.boolean_prototype }) };
            if crate::host_exotic::chain_has_exotic(self, proto) {
                return crate::proxy::generic_get(self, object_value(proto.ptr()), Key::Index(i), obj);
            }
            return self.get_index_from(proto, i, obj);
        }
        if crate::host_exotic::chain_has_exotic(self, Obj::of(obj))
            && (self.realms.is_empty() || self.realm_proto(Obj::of(obj)).is_none())
        {
            let k = self.property_key(key);
            return crate::proxy::generic_get(self, obj, k, obj);
        }
        let i = match self.property_key(key) {
            Key::Index(i) => i,
            Key::Name(a) => return self.get(obj, a),
        };
        let mut o = as_object(obj);
        if let Some(v) = self.mapped_get(unsafe { Obj::from_ptr(o) }, i) {
            return Ok(v);
        }
        // A string's index is its code unit there, as a string.
        if let Some(u) = string_units(obj) {
            if (i as usize) < u.len() {
                return Ok(self.single_char(u[i as usize]));
            }
            o = self.string_prototype;
        } else if let Some(u) = wrapped(obj).and_then(string_units)
            && (i as usize) < u.len()
        {
            return Ok(self.single_char(u[i as usize]));
        } else if crate::symbol::is_symbol(obj) {
            // (A symbol's or a bigint's indices are its prototype's.)
            o = (self.symbol_roots[crate::symbol::Root::SymbolPrototype as usize]).ptr();
        } else if crate::bigint::is_bigint(obj) {
            o = self.bigint_prototype;
        }
        let po = unsafe { Obj::from_ptr(o) };
        if crate::host_exotic::chain_has_exotic(self, po) {
            return crate::proxy::generic_get(self, object_value(po.ptr()), Key::Index(i), obj);
        }
        self.get_index_from(po, i, obj)
    }

    /// Index `i` of `o` or the first of its prototypes to have it, for
    /// receiver `obj`.
    fn get_index_from(&mut self, mut o: Obj, i: u32, obj: Value) -> Result<Value> {
        loop {
            // (A mapped `arguments` prototype's: its parameter. The
            // receiver's `get_keyed` read.)
            if object_value(o.ptr()) != obj
                && let Some(v) = self.mapped_get(o, i)
            {
                return Ok(v);
            }
            unsafe {
                // A string wrapper's code units, as its own elements.
                if let Some(u) = wrapped(object_value(o.ptr())).and_then(string_units)
                    && (i as usize) < u.len()
                {
                    return Ok(self.single_char(u[i as usize]));
                }
                // A typed array's elements are all there is at an index (no
                // holes, nothing inherited), on the receiver or on its chain;
                // a buffer has none. Their `elems` are bytes.
                match o.class() {
                    Class::TypedArray => {
                        return Ok(if (i as usize) < crate::typed::ta_length(o).unwrap_or(0) {
                            let kind = crate::object::TypedKind::from_u8(o.kind());
                            kind.load(o.elems().cast(), i as usize)
                        } else {
                            Value::UNDEFINED
                        });
                    }
                    Class::Proxy => return Ok(Value::UNDEFINED),
                    // (Their `elems` word is theirs: an index key is a
                    // named property, `SPARSE`; see `Vm::own_property`.)
                    c if c.no_elements() => {
                        if o.flags() & crate::object::SPARSE != 0
                            && let Some(v) = self.sparse_get(o, i, obj)?
                        {
                            return Ok(v);
                        }
                        let proto = o.shape().live().proto;
                        if !proto.is_cell() {
                            return Ok(Value::UNDEFINED);
                        }
                        o = Obj::of(proto);
                        continue;
                    }
                    _ => {}
                }
                if i < o.elems_len() && o.class() != Class::String {
                    // SAFETY: values (not a string's, a typed array's or a
                    // buffer's bytes, all returned above), below the length.
                    // (Not `elem`, whose checks cost 1% instructions on
                    // Octane's DeltaBlue without the JIT.)
                    let v = *o.elems().add(i as usize);
                    if v != Value::EMPTY {
                        return Ok(v);
                    }
                }
                if crate::far::is_far(o)
                    && let Some(v) = crate::far::get(o, i)
                {
                    return Ok(v);
                }
                if o.flags() & crate::object::SPARSE != 0
                    && let Some(v) = self.sparse_get(o, i, obj)?
                {
                    return Ok(v);
                }
                let proto = o.shape().live().proto;
                if !proto.is_cell() {
                    return Ok(Value::UNDEFINED);
                }
                o = Obj::of(proto);
            }
        }
    }

    /// `obj[key] = value`.
    /// `obj[key] = value` for compiled code's keyed stores through the
    /// runtime, where `key` names a property: a data property of a plain
    /// object or an array that is neither a prototype nor the global
    /// object, with no accessor of that name on its chain (a store that
    /// runs no code). `None` where the interpreter must do it.
    pub(crate) fn set_named_plain(&mut self, obj: Value, key: Value, value: Value) -> Option<()> {
        let Key::Name(a) = self.property_key(key) else {
            return None;
        };
        self.set_named_rt(obj, a, value)
    }

    /// `obj.name = value` for compiled code's runtime path: on a plain
    /// object, an array or a typed array's named property
    /// (`typed_named`), not a prototype or the global object (stores
    /// there move epochs compiled code relies on), and not through a
    /// setter; else nothing (`None`: the interpreter stores).
    pub(crate) fn set_named_rt(&mut self, obj: Value, name: Atom, value: Value) -> Option<()> {
        if !obj.is_cell() {
            return None;
        }
        let o = Obj::of(obj);
        // (A function's too: its constant fields, which stores
        // don't cache, come here once given up. Box2D's never set
        // `b2Distance.b2_gjkCalls`, `++`ed: `NaN`, stored at every
        // call, kept it constant, and each call exited there.)
        if !(matches!(o.class(), Class::Plain | Class::Array | Class::Function) || self.typed_named(o, name))
            || o.flags() & crate::object::PROTOTYPE != 0
            || o == self.global_obj()
            || crate::host_exotic::chain_has_host_exotic(o)
        {
            return None;
        }
        if self.accessor(o, name).is_some() {
            return None;
        }
        if o.class() == Class::Function && self.keeps_constant(o, name, value) {
            return Some(());
        }
        self.set(obj, name, value).ok()
    }

    /// `obj.name` for compiled code's runtime path: `None` where it would
    /// throw or call a bytecode getter (the interpreter does). A native
    /// getter (a typed array's `byteLength`) is called.
    pub(crate) fn get_named_rt(&mut self, obj: Value, name: Atom) -> Option<Value> {
        // A number's or a boolean's: its prototype's (PdfJS's
        // `command.charAt`, a number's or a string's, left at each number).
        let holder = if obj.is_cell() {
            as_object(obj)
        } else if obj.is_number() {
            self.number_prototype
        } else if obj.is_bool() {
            self.boolean_prototype
        } else {
            return None;
        };
        let ho = unsafe { Obj::from_ptr(holder) };
        if crate::host_exotic::chain_has_host_exotic(ho)
            || (!self.realms.is_empty()
                && obj.is_cell()
                && self.realm_proto(ho).is_some_and(crate::host_exotic::chain_has_host_exotic))
        {
            return None;
        }
        if let Some(pair) = self.accessor(ho, name) {
            let g = unsafe { *Obj::of(pair).elems() };
            if g.is_cell() && Obj::of(g).class() != Class::Native {
                return None;
            }
        }
        self.get(obj, name).ok()
    }

    /// The bytecode getter `obj.name` would call (`Vm::get`, with `obj`
    /// as `this`), for compiled code to call itself (a load made a call:
    /// `jit::Lowering::via_call`); `None` for any other load, or one that
    /// [`Vm::get`] makes another way (a proxy's, a realm's primitive's, a
    /// `length` or `name`, a typed array's element). The getter's call
    /// is as `Vm::call_getter`'s (its `may_keep` done here).
    pub(crate) fn getter_of(&mut self, obj: Value, name: Atom) -> Option<Value> {
        if name == self.a_length || name == self.a_name {
            return None;
        }
        let o = if obj.is_cell() {
            let o = Obj::of(obj);
            if !self.realms.is_empty() && self.realm_proto(o).is_some()
                || crate::proxy::chain_has_proxy(self, o)
                || o.shape().live().exotic.get()
                    & (crate::object::SHAPE_HOST_RESOLVE
                        | crate::object::SHAPE_HOST_TRAPS_FIRST
                        | crate::object::SHAPE_HOST_DYN_PROTO
                        | crate::object::SHAPE_EXOTIC_PROTO)
                    != 0
                || self.typed_holder(o, name).is_some()
            {
                return None;
            }
            o
        } else if obj.is_number() {
            let o = self.number_prototype_obj();
            if crate::host_exotic::chain_has_exotic(self, o) {
                return None;
            }
            o
        } else {
            // (A boolean's too, through `get_named_via`.)
            return None;
        };
        let g = Obj::of(self.accessor(o, name)?).elem(0);
        if !g.is_cell() || Obj::of(g).class() != Class::Function {
            return None;
        }
        self.may_keep(obj);
        Some(g)
    }

    pub(crate) fn set_keyed(&mut self, obj: Value, key: Value, value: Value) -> Result<()> {
        if !self.running() {
            return self.host(&[obj, key, value], &[], |vm| vm.set_keyed(obj, key, value));
        }
        self.check_own(obj, "Vm::set_keyed");
        self.check_own(key, "Vm::set_keyed");
        self.check_own(value, "Vm::set_keyed");
        if !obj.is_cell() {
            if obj.is_undefined() || obj.is_null() {
                return Err(Error::type_error(format!("Cannot set properties of {obj:?}")));
            }
            return match self.property_key(key) {
                Key::Name(a) => self.set_primitive(obj, a, value),
                Key::Index(i) => {
                    let p = if obj.is_number() { self.number_prototype } else { self.boolean_prototype };
                    self.set_primitive_element(obj, object_value(p), i, value)
                }
            };
        }
        if crate::host_exotic::chain_has_exotic(self, Obj::of(obj))
            && (self.realms.is_empty() || self.realm_proto(Obj::of(obj)).is_none())
        {
            let k = self.property_key(key);
            if !crate::proxy::generic_set(self, obj, k, value, obj)? {
                self.store_failed = true;
            }
            return Ok(());
        }
        let i = match self.property_key(key) {
            Key::Index(i) => i,
            Key::Name(a) => return self.set(obj, a, value),
        };
        let o = Obj::of(obj);
        // (A mapped `arguments` element: its parameter too.)
        if self.mapped_get(o, i).is_some() && self.writable_element(o, i) {
            self.mapped_set(o, i, value);
        }
        unsafe {
            // A string's characters can't be changed; a typed array stores
            // within its length only (a buffer has no elements).
            match o.class() {
                // (Nor a string's other elements, a symbol's or a
                // bigint's: a primitive's own property can't be made,
                // §10.1.9.2 step 2.c, and a strict store throws, but for
                // a setter on its prototype chain.)
                Class::String | Class::Symbol | Class::BigInt => {
                    if o.class() == Class::String && string_units(obj).is_some_and(|u| (i as usize) < u.len()) {
                        self.store_failed = true;
                        return Ok(());
                    }
                    let p = self.realm_proto(o).map_or(o.shape().live().proto, |p| object_value(p.ptr()));
                    return self.set_primitive_element(obj, p, i, value);
                }
                Class::TypedArray => {
                    // (An immutable buffer's element can't be set.)
                    if crate::typed::is_immutable_view(o) {
                        self.store_failed = true;
                        return Ok(());
                    }
                    // (Converted first: the conversion may detach or
                    // shrink its buffer.)
                    let kind = crate::object::TypedKind::from_u8(o.kind());
                    let v = crate::typed::to_element(self, kind, value)?;
                    if (i as usize) < crate::typed::ta_length(o).unwrap_or(0) {
                        kind.store_value(o.elems().cast(), i as usize, v.peek());
                    }
                    return Ok(());
                }
                // (A string object's characters are read-only.)
                Class::Wrapper if wrapped(obj).and_then(string_units).is_some_and(|u| (i as usize) < u.len()) => {
                    self.store_failed = true;
                    return Ok(());
                }
                _ => {}
            }
            // (A new element: a prototype's setter or read-only one, or a
            // typed array, may take the store.)
            if self.indices_protected && !Self::has_element(o, i) && self.set_new_element(obj, o, i, value)? {
                return Ok(());
            }
            // Far past the elements of an object that isn't an array (a
            // map keyed by numbers): a named property, not as many holes.
            // (So is any index key of an object whose `elems` word is its
            // own: see `Vm::own_property`.)
            if o.class() != Class::Array && (o.class().no_elements() || self.sparse_key(o, i)) {
                o.set_flags(o.flags() | crate::object::SPARSE);
                let a = self.intern_name(&i.to_string());
                return self.set(obj, a, value);
            }
            // Past an array's dense elements: far if it is, or if the
            // store would leave it too sparse (see `far::Density`).
            if o.class() == Class::Array
                && i >= o.elems_len()
                && (crate::far::is_far(o) || crate::far::goes_far(self, o, i as usize + 1, 1))
            {
                return self.set_far(obj, o, i, value);
            }
            if o.flags() & !(crate::object::EXTERNAL | PROTOTYPE) != 0 {
                return self.set_keyed_flagged(obj, o, i, value);
            }
            if i >= o.elems_len() {
                self.reserve_elems(o, i as usize + 1);
                for j in o.elems_len()..i {
                    o.clear_elem(j as usize);
                }
                o.set_elems_len(i + 1);
            }
            self.store_element(o, i as usize, value);
        }
        Ok(())
    }

    /// `obj[i] = value` where `obj` (object `o`) has no element `i`, once
    /// indices are protected (see `protect_indices`): whether the store
    /// is done, by a setter on the prototype chain, failed on a read-only
    /// element there, or taken by a typed array there without the index
    /// (else `obj` gets the element).
    #[cold]
    fn set_new_element(&mut self, obj: Value, o: Obj, i: u32, value: Value) -> Result<bool> {
        if self.own_property(o, Key::Index(i)).is_some() {
            return Ok(false);
        }
        self.set_element_through(obj, o.shape().live().proto, i, value)
    }

    /// `obj[i] = value` for primitive `obj`, whose prototype (its
    /// wrapper's) is `p`: ToObject(obj).[[Set]](i, value, obj)
    /// (§6.2.5.6 step 3.d): OrdinarySet calls a setter found on the
    /// chain with the primitive as `this`; any other outcome fails, a
    /// primitive having no own property to make or change (§10.1.9.2
    /// step 2.c), so a strict store throws.
    #[cold]
    #[inline(never)]
    fn set_primitive_element(&mut self, obj: Value, p: Value, i: u32, value: Value) -> Result<()> {
        let done = if crate::host_exotic::chain_has_exotic(self, Obj::of(p)) {
            crate::proxy::generic_set(self, p, Key::Index(i), value, obj)?
        } else {
            self.set_element_through(obj, p, i, value)?
        };
        if !done {
            self.store_failed = true;
        }
        Ok(())
    }

    /// The prototype walk of [`Vm::set_new_element`] from `p`: whether a
    /// setter, a read-only element or a typed array there took the store.
    fn set_element_through(&mut self, obj: Value, mut p: Value, i: u32, value: Value) -> Result<bool> {
        while p.is_cell() {
            let po = Obj::of(p);
            if let Some(d) = self.own_property(po, Key::Index(i)) {
                if d.is_accessor() {
                    match d.set.filter(|f| !f.is_undefined()) {
                        Some(f) => {
                            crate::interp::call_function(self, f, obj, &[value])?;
                        }
                        None => self.store_failed = true,
                    }
                    return Ok(true);
                }
                if d.writable == Some(false) {
                    self.store_failed = true;
                    return Ok(true);
                }
                return Ok(false);
            }
            // (TypedArray [[Set]] for another receiver: an index that isn't
            // valid stops there, the store done; failed if its buffer is
            // immutable.)
            if po.class() == Class::TypedArray {
                if crate::typed::is_immutable_view(po) {
                    self.store_failed = true;
                }
                return Ok(true);
            }
            p = po.shape().live().proto;
        }
        Ok(false)
    }

    /// `obj[i] = value` on array `o` past its dense elements, where it is
    /// far or goes far (see `far`): an element with attributes (a named
    /// property: `SPARSE`) as such, else a plain one, unless the array's
    /// flags forbid it (sloppy mode: nothing done).
    #[cold]
    fn set_far(&mut self, obj: Value, o: Obj, i: u32, value: Value) -> Result<()> {
        use crate::object::{FROZEN, LENGTH_READ_ONLY, NOT_EXTENSIBLE, SPARSE};
        let flags = o.flags();
        if flags & SPARSE != 0 {
            let a = self.intern_name(&i.to_string());
            if o.shape().live().lookup(a).is_some() {
                return self.set(obj, a, value);
            }
        }
        let far = crate::far::is_far(o);
        if far && crate::far::has(o, i) {
            if flags & FROZEN != 0 {
                self.store_failed = true;
            } else {
                crate::far::insert(self, o, i, value);
            }
            return Ok(());
        }
        if flags & NOT_EXTENSIBLE != 0 || i >= crate::far::array_length(o) && flags & LENGTH_READ_ONLY != 0 {
            self.store_failed = true;
            return Ok(());
        }
        if !far {
            crate::far::make_far(self, o, o.elems_len());
        }
        crate::far::set(self, o, i, value);
        Ok(())
    }

    /// `obj[i] = value` on an object with elements that have attributes,
    /// a frozen or sealed one, or one that isn't extensible (see
    /// `props`): the store does nothing where it can't happen (sloppy
    /// mode); a wrapped string's characters can't be set.
    #[cold]
    fn set_keyed_flagged(&mut self, obj: Value, o: Obj, i: u32, value: Value) -> Result<()> {
        use crate::object::{FROZEN, LENGTH_READ_ONLY, NOT_EXTENSIBLE, SPARSE};
        let flags = o.flags();
        if o.class() == Class::Wrapper && string_units(wrapped(obj).unwrap()).is_some_and(|u| (i as usize) < u.len()) {
            self.store_failed = true;
            return Ok(());
        }
        if flags & SPARSE != 0 {
            let a = self.intern_name(&i.to_string());
            if o.shape().live().lookup(a).is_some() {
                return self.set(obj, a, value);
            }
        }
        if Self::has_element(o, i) {
            if flags & FROZEN != 0 || !self.writable_element(o, i) {
                self.store_failed = true;
                return Ok(());
            }
            self.store_element(o, i as usize, value);
            return Ok(());
        }
        if flags & NOT_EXTENSIBLE != 0 {
            self.store_failed = true;
            return Ok(());
        }
        if i >= o.elems_len() {
            if o.class() == Class::Array && flags & LENGTH_READ_ONLY != 0 {
                self.store_failed = true;
                return Ok(());
            }
            self.reserve_elems(o, i as usize + 1);
            for j in o.elems_len()..i {
                o.clear_elem(j as usize);
            }
            // SAFETY: within the capacity `reserve_elems` made above.
            unsafe { o.set_elems_len(i + 1) };
        }
        self.store_element(o, i as usize, value);
        Ok(())
    }

    /// `a.length = value`: truncated (the elements past it removed) or
    /// grown with holes.
    pub(crate) fn set_array_length(&mut self, o: Obj, value: Value) -> Result<()> {
        // A read-only length fails before anything (OrdinarySet: the
        // property isn't writable), even set to what it is, and without
        // converting the value.
        if o.flags() & crate::object::LENGTH_READ_ONLY != 0 {
            self.store_failed = true;
            return Ok(());
        }
        let d = self.array_length_of(value)? as f64;
        if o.flags() & !(crate::object::EXTERNAL | PROTOTYPE) != 0 {
            // (The value converted: not again.)
            let d = crate::props::Desc { value: Some(Value::number(d)), ..Default::default() };
            // (Short of what it was set to: a non-configurable element
            // stops it, a TypeError in strict code.)
            if !self.define_array_length(o, &d)? {
                self.store_failed = true;
            }
            return Ok(());
        }
        let n = d as usize;
        let len = o.elems_len() as usize;
        if n > len && crate::far::goes_far(self, o, n, 0) {
            crate::far::make_far(self, o, n as u32);
            return Ok(());
        }
        if n > len {
            self.reserve_elems(o, n);
        }
        for i in n.min(len)..n.max(len) {
            o.clear_elem(i);
        }
        // SAFETY: within the capacity: `clear_elem` checked the indices below it.
        unsafe { o.set_elems_len(n as u32) };
        Ok(())
    }

    /// Reallocate `o`'s elements to just their count (room for 4 at
    /// least): what was past them freed at the next collection.
    pub(crate) fn shrink_elems(&mut self, o: Obj) {
        let len = o.elems_len() as usize;
        self.move_elems(o, len.max(4), len);
    }

    /// Move `o`'s first `len` elements to a new cell with room for `cap`
    /// (and a far array's store, in the slot after: see `far`).
    fn move_elems(&mut self, o: Obj, cap: usize, len: usize) {
        unsafe {
            let far = crate::far::is_far(o);
            let e = self.heap.alloc_values_from(cap + far as usize, len);
            if len > 0 {
                #[expect(clippy::disallowed_methods, reason = "into a new cell: young, which the marker skips")]
                std::ptr::copy_nonoverlapping(o.elems(), e, len);
            }
            if far {
                *e.add(cap) = *crate::far::store_slot(o);
            }
            crate::heap::store_young(o.ptr().cast(), &(*o.ptr()).elems, e);
        }
    }

    /// Make room for `n` elements.
    /// Whether element `i` of object `o`, not an array, is kept as a named
    /// property: far past its elements, or where storing it would leave
    /// them too sparse (as an array goes far: see `far::goes_far`). A
    /// TypeScript enum's flags (`NodeFlags[1 << 24] = "…"`, each key twice
    /// the last) doubled the elements up to 2^30, out of memory.
    pub(crate) fn sparse_key(&self, o: Obj, i: u32) -> bool {
        let len = o.elems_len() as usize;
        let i = i as usize;
        i >= len && (i > len * 2 + SPARSE_GAP || crate::far::goes_far(self, o, i + 1, 1))
    }

    pub(crate) fn reserve_elems(&mut self, o: Obj, n: usize) {
        unsafe {
            let old = Object::elems_cap(o.ptr().cast_const()) as usize;
            if n <= old {
                return;
            }
            let cap = n.max(old * 2).max(4);
            u32::try_from(cap + 1).expect("array too large");
            let len = if o.elems().is_null() { 0 } else { o.elems_len() as usize };
            self.move_elems(o, cap, len);
        }
    }

    /// `CreateObject n`: a plain object with room for `n` properties in
    /// itself, its root shape cached in inline-cache slot `ic`.
    pub(crate) fn create_object(&mut self, code: &Code, ic: u32, n: u32) -> Value {
        let (ic, _) = code.ic(ic);
        unsafe {
            // (Or made again if no object had it at a full collection:
            // `Vm::sweep_shapes` left it a zombie.)
            if (*ic).shape.is_null() || (*(*ic).shape).is_zombie() {
                let op = object_value(self.object_prototype);
                (*ic).shape = self.root_shape(Class::Plain, op, n);
            }
            // (Given to an object a full marking under way may not trace.)
            crate::object::mark_shape((*ic).shape);
            object_value(self.heap.alloc_object(&*(*ic).shape))
        }
    }

    /// `for … in`'s keys of `v`, as an array of strings: indices (of an
    /// array's elements or a string's code units) in order, then each
    /// object's enumerable properties in insertion order, from `v` up its
    /// prototype chain. A name seen once (even not enumerable) hides it
    /// further up. Null and undefined have none.
    pub(crate) fn for_in_keys(&mut self, v: Value) -> Result<Value> {
        if !self.running() {
            return self.host(&[v], &[], |vm| Ok(vm.for_in_key_array(v)));
        }
        self.check_own(v, "Vm::for_in_keys");
        let keys = self.for_in_key_array(v);
        if self.conv_failed() { Err(self.take_conv_error()) } else { Ok(keys) }
    }

    /// [`Vm::for_in_keys`] in a run: what a proxy's trap throws left as a
    /// conversion's error (see `conv_error`).
    #[allow(clippy::disallowed_methods)] // (The VM's core: it roots what it makes itself.)
    pub(crate) fn for_in_key_array(&mut self, v: Value) -> Value {
        // (Through a proxy's traps: what they throw, a conversion's error.
        // As a native, it holds the atoms of the keys it lists across the
        // traps, which may collect: the `ForInKeys` opcode isn't one, see
        // `Vm::held_atoms`.)
        if v.is_cell() && crate::host_exotic::chain_has_exotic(self, Obj::of(v)) {
            let names = match self.run_native(|vm| crate::proxy::for_in_names(vm, Obj::of(v))) {
                Ok(n) => n,
                Err(e) => {
                    self.conv_error.get_or_insert(e);
                    self.conv_thrown = true;
                    Vec::new()
                }
            };
            return self.array_of_with(names.len(), |vm, i| vm.string_constant(&names[i]));
        }
        if !v.is_cell() {
            return self.new_array();
        }
        // A plain object's own names, when no prototype has an enumerable
        // property (as `Object.prototype` has none): nothing is hidden,
        // nothing seen twice.
        let o = Obj::of(v);
        if self.plain_named(o) && self.chain_lists_nothing(o) {
            let slots = self.listed_slots(o, false, false).unwrap_or_default();
            return self.array_of_with(slots.len(), |vm, i| {
                let a = o.shape().live().keys()[slots[i] as usize];
                vm.atom_string(a)
            });
        }
        // `for … in` visits every object on the prototype chain.  A
        // vector here made a flat object with n properties take O(n²)
        // comparisons before it could produce its keys.
        let mut keys: Vec<Key> = Vec::new();
        let mut seen: HashSet<Key> = HashSet::default();
        let mut o = o;
        loop {
            for (key, enumerable) in self.own_keys(o) {
                if seen.insert(key) && enumerable {
                    keys.push(key);
                }
            }
            let proto = o.shape().live().proto;
            if !proto.is_cell() {
                break;
            }
            o = Obj::of(proto);
        }
        // (The names' atoms are their shapes', which the objects keep.)
        self.array_of_with(keys.len(), |vm, i| vm.key_string(keys[i]))
    }

    /// Whether no object above `o` on its prototype chain has a property
    /// `for … in` lists: each a plain object without elements whose names
    /// are all not enumerable.
    fn chain_lists_nothing(&self, o: Obj) -> bool {
        let mut p = o.shape().live().proto;
        while p.is_cell() {
            let o = Obj::of(p);
            let s = o.shape().live();
            if !self.plain_named(o) || s.attrs().iter().any(|&a| a & DONT_ENUM == 0) {
                return false;
            }
            p = s.proto;
        }
        true
    }

    // ---- Strings ----

    /// A new string of `units` (UTF-16 code units), stored after its header.
    ///
    /// For a string known to fit: past [`MAX_STRING_LEN`] units, see
    /// [`Vm::new_string_with`]. [`Vm::try_new_string`] throws instead.
    #[allow(clippy::disallowed_methods)] // (The VM's core: it roots what it makes itself.)
    pub(crate) fn new_string(&mut self, units: &[u16]) -> Value {
        self.new_string_with(units.len(), |out| out.copy_from_slice(units))
    }

    /// [`Vm::new_string`], or a RangeError past [`MAX_STRING_LEN`] units
    /// (2^30, the longest string): for a string of any length.
    #[allow(clippy::disallowed_methods)] // (The VM's core: it roots what it makes itself.)
    pub(crate) fn try_new_string(&mut self, units: &[u16]) -> Result<Value> {
        check_string_len(units.len())?;
        Ok(self.new_string(units))
    }

    /// [`Vm::new_string_with`], or a RangeError past [`MAX_STRING_LEN`]
    /// units (`fill` not called).
    #[allow(clippy::disallowed_methods)] // (The VM's core: it roots what it makes itself.)
    pub(crate) fn try_new_string_with(&mut self, len: usize, fill: impl FnOnce(&mut [u16])) -> Result<Value> {
        check_string_len(len)?;
        Ok(self.new_string_with(len, fill))
    }

    /// `v`'s code units if it is a string, borrowed from the VM (see
    /// [`Local::string_units`]).
    pub(crate) fn string_units(&self, v: Value) -> Option<std::borrow::Cow<'_, [u16]>> {
        // (The borrow is this VM's: another's string could be freed under it.)
        self.check_own(v, "Vm::string_units");
        units_in_place(v)
    }

    /// A new string of `len` code units, with `words` words after its
    /// header (at least the units'), which `fill` writes from their start.
    pub(crate) fn new_string_raw(&mut self, len: usize, words: usize, fill: impl FnOnce(*mut u16)) -> Value {
        // (Its callers' strings are short: a long one is a cons string.)
        debug_assert!(len <= MAX_STRING_LEN);
        unsafe {
            let o = self.alloc_string(words);
            let data = o.ptr().cast::<u8>().add(STRING_UNITS).cast::<u16>();
            fill(data);
            // The room past the units zero, not what memory held.
            debug_assert!(4 * words >= len);
            #[expect(clippy::disallowed_methods, reason = "a new string's units: young, which the marker skips")]
            std::ptr::write_bytes(data.add(len), 0, 4 * words - len);
            (*o.ptr()).elems.set(data.cast());
            o.set_elems_len(u32::try_from(len).expect("string too long"));
            object_value(o.ptr())
        }
    }

    /// A string cell with `words` words of units after its `code`, which
    /// records them (`Object::string_words`, see `heap::cell_size`).
    fn alloc_string(&mut self, words: usize) -> Obj {
        let o = self.heap.alloc(crate::heap::object_bytes(1 + words)).cast::<Object>();
        unsafe {
            o.cast::<[u64; crate::layout::HEADER_WORDS]>()
                .write(crate::object::object_header(self.string_shape.live()));
            Object::set_string_words(o, words);
        }
        unsafe { Obj::from_ptr(o) }
    }

    /// A new string of `len` code units, which `fill` writes, every one:
    /// they hold what the heap held before (dead cells' words), not zeros.
    ///
    /// For a string known to fit. Past [`MAX_STRING_LEN`] units (a
    /// builder of the runtime's that doesn't check first), `fill` isn't
    /// called: from a native function, the string is empty and the
    /// RangeError is left pending, as a conversion's, for the native's
    /// caller to throw once it returns (so the native must return
    /// without running JS: see `Vm::conv_failed`); outside a run (no
    /// script, no conversion running), it panics. [`Vm::try_new_string_with`]
    /// throws instead.
    pub(crate) fn new_string_with(&mut self, len: usize, fill: impl FnOnce(&mut [u16])) -> Value {
        if len > MAX_STRING_LEN {
            return self.string_too_long();
        }
        unsafe {
            let words = len.div_ceil(4);
            let o = self.alloc_string(words);
            let data = o.ptr().cast::<u8>().add(STRING_UNITS).cast::<u16>();
            #[expect(clippy::disallowed_methods, reason = "a new string's units: young, which the marker skips")]
            fill(std::slice::from_raw_parts_mut(data, len));
            // The room past the units zero, not what memory held.
            #[expect(clippy::disallowed_methods, reason = "a new string's units: young, which the marker skips")]
            std::ptr::write_bytes(data.add(len), 0, 4 * words - len);
            (*o.ptr()).elems.set(data.cast());
            o.set_elems_len(u32::try_from(len).expect("string too long"));
            object_value(o.ptr())
        }
    }

    /// A string past the longest, from a builder that didn't check (see
    /// [`check_string_len`]): an empty one, the RangeError left for the
    /// operation to throw as a conversion's (as `new_cons`'s).
    #[cold]
    #[inline(never)]
    #[allow(clippy::disallowed_methods)] // (The VM's core: it roots what it makes itself.)
    fn string_too_long(&mut self) -> Value {
        // (Nothing would throw it: an embedder's string, made before a
        // run or after.)
        assert!(
            self.heap.gc.stack_base != 0 || !self.native_top.is_null(),
            "a string past the longest ({MAX_STRING_LEN} code units) made outside a run: see Vm::try_new_string"
        );
        self.conv_error.get_or_insert_with(|| Error::range_error("Invalid string length"));
        self.conv_thrown = true;
        self.new_string(&[])
    }

    /// A string of `units`: one made from equal units since the last
    /// collection began, if [`Vm::short_strings`] still has it, else a new
    /// one. For substrings: a scanner's identifiers repeat (TypeScript's
    /// live strings were 223,000 of 7,000 distinct contents).
    #[allow(clippy::disallowed_methods)] // (The VM's core: it roots what it makes itself.)
    pub(crate) fn short_string(&mut self, units: &[u16]) -> Value {
        if !(2..=SHORT_STRING_UNITS).contains(&units.len()) {
            return self.new_string(units);
        }
        let mut h = units.len() as u64;
        for &c in units {
            h = (h.rotate_left(5) ^ c as u64).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
        let slot = (h >> 54) as usize % SHORT_STRINGS;
        let v = self.short_strings[slot];
        if v != Value::EMPTY && string_units(v) == Some(units) {
            return v;
        }
        let v = self.new_string(units);
        self.short_strings[slot] = v;
        v
    }

    /// The string of the one code unit `c` (below 256, the string
    /// constant: shared).
    #[allow(clippy::disallowed_methods)] // (The VM's core: it roots what it makes itself.)
    pub(crate) fn single_char(&mut self, c: u16) -> Value {
        if c >= 256 {
            return self.new_string(&[c]);
        }
        if self.single_chars[c as usize] == Value::EMPTY {
            // (The constant `"c"` itself: equal to a literal's by identity,
            // which compiled `==` tells without the runtime.)
            self.single_chars[c as usize] = self.string_constant(&[c]);
        }
        self.single_chars[c as usize]
    }

    /// The table of [`Vm::single_char`]'s strings (`EMPTY` where not made
    /// yet), 256 values that stay where they are: compiled code reads it.
    pub(crate) fn single_chars_at(&self) -> u64 {
        self.single_chars.as_ptr() as u64
    }

    /// A cons string of strings `a` and `b` (V8's): no units of its own
    /// (`elems` null) until something reads them (`string_units` flattens
    /// it), `a` and `b` in `props` and `code`, its length the sum. So
    /// building a long string piece by piece costs memory linear in its
    /// length, not quadratic (pdfjs: 138 GB).
    pub(crate) fn new_cons(&mut self, a: Value, b: Value) -> Value {
        let len = string_len(a).unwrap() + string_len(b).unwrap();
        // Past the longest string (as `repeat`'s): a RangeError, left for
        // the operation to throw as a conversion's (compiled code's redone
        // in the interpreter, see `jit::converting`).
        if len > MAX_STRING_LEN {
            self.conv_error.get_or_insert_with(|| Error::range_error("Invalid string length"));
            self.conv_thrown = true;
            self.conv_redo = true;
            return a;
        }
        unsafe {
            let o = self.alloc_string(0);
            (*o.ptr()).elems.set(std::ptr::null_mut());
            o.set_elems_len(u32::try_from(len).expect("string too long"));
            (*o.ptr()).props.set(as_object(a).cast());
            (*o.ptr()).code.init(as_object(b).cast());
            object_value(o.ptr())
        }
    }

    /// Units `s..e` of flat string `parent` as a slice (V8's sliced
    /// string, JSC's substring): no units of its own, `elems` pointing
    /// into its parent's, the parent (a flat string, not a slice) in
    /// `props`, which keeps it alive. Only of a parent whose units are in
    /// a large cell, which never moves, and for a long part: else `None`,
    /// and the caller copies. So `s = s.substr(64)` over a long string,
    /// repeated, costs no copy of the rest each time (cyberchef's hashes).
    pub(crate) fn slice_string(&mut self, parent: Value, s: usize, e: usize) -> Option<Value> {
        const MIN: usize = 1024;
        if e - s < MIN || !parent.is_cell() {
            return None;
        }
        unsafe {
            let p = Obj::of(parent);
            if p.class() != Class::String || p.elems().is_null() {
                return None;
            }
            let units = p.elems() as usize;
            // A slice's parent is its root's: one level only.
            let root = if !p.props().is_null() { p.props().cast::<Object>() } else { p.ptr() };
            let ru = Obj::from_ptr(root).elems() as usize;
            // The cell holding the root's units: itself, or the buffer a
            // flattening made (past its header word).
            let cell = if ru == root as usize + STRING_UNITS { root as usize } else { ru - 8 };
            let (lo, hi) = self.heap.space_range();
            if !(lo..hi).contains(&cell) || !self.heap.is_large_start(cell) {
                return None;
            }
            let o = self.alloc_string(0);
            (*o.ptr()).elems.set((units + 2 * s) as *mut Value);
            o.set_elems_len((e - s) as u32);
            (*o.ptr()).props.set(root.cast());
            Some(object_value(o.ptr()))
        }
    }

    /// The string constant with `units`, shared by equal ones.
    #[allow(clippy::disallowed_methods)] // (The VM's core: it roots what it makes itself.)
    pub(crate) fn string_constant(&mut self, units: &[u16]) -> Value {
        if let Some(&v) = self.strings.get(units) {
            return v;
        }
        let v = self.new_string(units);
        self.heap.note(v);
        self.strings.insert(units.to_vec(), v);
        v
    }

    // ---- Functions ----

    /// A closure of `callee`, which has no upvalues.
    pub(crate) fn new_closure(&mut self, callee: *const Code) -> Value {
        unsafe {
            let f = self.heap.alloc_object(&*self.closure_shape(callee));
            (*f).code.init(callee);
            self.closure_prototype(Obj::from_ptr(f))
        }
    }

    /// `CreateClosure` in frame `regs` of function `current`: the closure's
    /// upvalues (after its in-object slots: see [`Vm::upvalues`]) are open
    /// ones for `regs`' registers, or `current`'s own.
    pub(crate) fn create_closure_in(&mut self, code: &Code, i: u32, regs: *mut Value, current: *mut Object) -> Value {
        self.closure_of(code.closures[i as usize], regs, current)
    }

    /// A new closure of `callee` in frame `regs` of function `current`
    /// (see [`Vm::create_closure_in`]).
    pub(crate) fn closure_of(&mut self, callee: *const Code, regs: *mut Value, current: *mut Object) -> Value {
        unsafe {
            let shape = &*self.closure_shape(callee);
            let ups = &(*callee).upvalues;
            let f = if ups.is_empty() {
                self.heap.alloc_object(shape)
            } else {
                let o = self.heap.alloc_object_extra(shape, ups.len());
                let out = Self::upvalues(Obj::from_ptr(o));
                for (k, &(local, idx)) in ups.iter().enumerate() {
                    *out.add(k) = if local {
                        self.open_upvalue(regs.add(idx as usize))
                    } else {
                        *Self::upvalues(Obj::from_ptr(current)).add(idx as usize)
                    };
                }
                o
            };
            (*f).code.init(callee);
            self.closure_prototype(Obj::from_ptr(f))
        }
    }

    /// The shape a closure of `callee` gets.
    fn closure_shape(&self, callee: *const Code) -> *const Shape {
        match callee.live().kind {
            4 if !self.generator_function_shape.is_null() => self.generator_function_shape,
            6 if !self.async_generator_function_shape.is_null() => self.async_generator_function_shape,
            5 if !self.async_function_shape.is_null() => self.async_function_shape,
            1 | 5 => self.method_shape,
            _ => self.function_shape,
        }
    }

    /// Give new closure `f` its `prototype` object; `f` as a value.
    #[allow(clippy::disallowed_methods)] // (The VM's core: it roots what it makes itself.)
    fn closure_prototype(&mut self, f: Obj) -> Value {
        // (Live in a marking under way: the closure may be allocated
        // black, untraced.)
        crate::gc::mark_code(f.code());
        let made = unsafe { &(*f.code()).closures_made };
        made.set(made.get().saturating_add(1).min(2));
        // A second closure: compiled code that took the first one's
        // upvalues for its own (as its only closure's) mustn't run for it.
        // (TypeScript's parser appended a lambda's parameters to an
        // earlier lambda's list, through `translateBinExOperand`'s folded
        // `formals`.) Only that code is lowered again: calls straight into
        // it check for the first closure (`jit::CallSite::closure`); sites
        // bound to the code come once there are two.
        let code = f.code().live();
        if made.get() == 2 && code.upvalues_folded.replace(false) {
            code.field_deps.set(code.field_deps.get().wrapping_add(1));
            // And the calls bound to that code already: those to any
            // closure of it (`jit::CallSite::by_code`) don't look at the
            // epoch again. (An arrow capturing an object, called from a
            // function compiled on its first call's loop: its next calls'
            // arrows read the first one's object, cloison-fuzz's C02.)
            for &c in &self.jitted {
                unsafe { crate::jit::unbind_calls(c, code) };
            }
        }
        // (An arrow's, a method's or an async function's: none.)
        if matches!(f.code().live().kind, 1 | 5) {
            return object_value(f.ptr());
        }
        // (A generator function's: a `%GeneratorPrototype%` object; an
        // async one's, an `%AsyncGeneratorPrototype%` one.)
        let kind = f.code().live().kind;
        if kind == 4 || kind == 6 {
            let root = if kind == 6 {
                crate::symbol::Root::AsyncGeneratorPrototype
            } else {
                crate::symbol::Root::GeneratorPrototype
            };
            let gp = self.symbol_roots.get(root as usize).copied();
            let proto = gp.map_or(Value::NULL, |p| object_value(p.ptr()));
            let p = self.new_plain(proto);
            self.store_field(f, 0, object_value(p.ptr()));
            return object_value(f.ptr());
        }
        let p = self.heap.alloc_plain(self.proto_object_shape.live());
        // (Neither shape is a dictionary's: their objects' type is theirs.)
        self.store_field_typed(unsafe { Obj::from_ptr(p) }, 0, object_value(f.ptr()), FieldType::Obj(f.shape()));
        self.store_field_typed(f, 0, object_value(p), FieldType::Obj(self.proto_object_shape));
        object_value(f.ptr())
    }

    /// A closure's upvalues: after its in-object slots, of which every
    /// closure has [`FUNCTION_CAPACITY`] (a function's shapes keep the
    /// capacity they were created with), at a fixed offset.
    #[inline(always)]
    pub(crate) fn upvalues(f: Obj) -> *mut *mut Upvalue {
        debug_assert_eq!(Object::inline_cap(f.ptr().cast_const()), FUNCTION_CAPACITY as usize);
        unsafe { f.ptr().cast::<u8>().add(UPVALUES_OFF).cast() }
    }

    /// The open upvalue of register `at`, made if there is none.
    fn open_upvalue(&mut self, at: *mut Value) -> *mut Upvalue {
        // The registers captured are usually the newest frame's, at or
        // near the end of the list: probe from there first (in deep
        // recursion the list is long, and every probe is a cell's load).
        let ups = &self.open_upvalues;
        let mut k = ups.len();
        let near = k.saturating_sub(8);
        while k > near && unsafe { (*ups[k - 1]).at } >= at {
            k -= 1;
        }
        if k == near && k > 0 {
            k = ups[..k].partition_point(|&u| unsafe { (*u).at } < at);
        }
        if let Some(&u) = self.open_upvalues.get(k)
            && unsafe { (*u).at } == at
        {
            return u;
        }
        let u = self.heap.alloc_upvalue().cast::<Upvalue>();
        unsafe { u.write(Upvalue { at, closed: Value::UNDEFINED }) };
        self.open_upvalues.insert(k, u);
        u
    }

    /// The value of parameter `i` of mapped `arguments` object `o`, if
    /// mapped: in its register, or in its function's scope object (see
    /// [`MappedArgs::scope`]); once the frame ended, where a closure keeps
    /// it (see [`Vm::release_mapped`]).
    #[inline]
    pub(crate) fn mapped_get(&self, o: Obj, i: u32) -> Option<Value> {
        if self.mapped_args.is_empty() && self.released_mark.is_none() {
            return None;
        }
        if let Some(m) = self.mapped_args.iter().rev().find(|m| m.o == o.ptr()) {
            return (m.mapped.get(i as usize) == Some(&true)).then(|| unsafe { m.value(i as usize) });
        }
        // (No record made yet: none to look for.)
        self.released_mark?;
        self.released_get(o, i)
    }

    /// [`Vm::mapped_get`] once the frame ended.
    #[cold]
    #[inline(never)]
    fn released_get(&self, o: Obj, i: u32) -> Option<Value> {
        match self.released_binding(o, i)? {
            Binding::Upvalue(u) => Some(unsafe { *(*u).at }),
            Binding::Scope(env, slot) => Some(unsafe { Obj::from_ptr(env) }.field(slot)),
        }
    }

    /// Set parameter `i` of mapped `arguments` object `o`, if mapped.
    pub(crate) fn mapped_set(&mut self, o: Obj, i: u32, v: Value) {
        let Some(m) = self.mapped_args.iter().rev().find(|m| m.o == o.ptr()) else {
            match self.released_binding(o, i) {
                Some(Binding::Upvalue(u)) => unsafe {
                    crate::heap::store(crate::layout::payload_cell(u), (*u).at, v);
                },
                Some(Binding::Scope(env, slot)) => self.store_field(unsafe { Obj::from_ptr(env) }, slot, v),
                None => {}
            }
            return;
        };
        if m.mapped.get(i as usize) != Some(&true) {
            return;
        }
        match m.scope_slot(i as usize) {
            Some((env, slot)) => self.store_field(env, slot, v),
            None => unsafe { *m.regs.add(1 + i as usize) = v },
        }
    }

    /// Index `i` of `o` no longer mapped: its element keeps the value.
    pub(crate) fn unmap_argument(&mut self, o: Obj, i: u32) {
        if let Some(m) = self.mapped_args.iter_mut().rev().find(|m| m.o == o.ptr()) {
            if let Some(on) = m.mapped.get_mut(i as usize) {
                *on = false;
            }
        } else if let Some(r) = self.released_record(o)
            && 1 + i < r.elems_len()
        {
            r.clear_elem(1 + i as usize);
        }
    }

    /// `o` frozen: if a mapped `arguments` object, each element still
    /// mapped gets its parameter's value and is unmapped, as a non-writable
    /// definition of it does (`define_own_property`; the arguments object's
    /// [[DefineOwnProperty]]).
    pub(crate) fn unmap_arguments(&mut self, o: Obj) {
        let n = match self.mapped_args.iter().rev().find(|m| m.o == o.ptr()) {
            // (Its elements their values from here on: and frozen, which
            // `MAPPED`'s bit means too, see `object::RAW_JSON`.)
            Some(m) => {
                unsafe { (*o.ptr()).flags &= !crate::object::MAPPED };
                m.mapped.len() as u32
            }
            None => match self.released_record(o) {
                Some(r) => r.elems_len() - 1,
                None => return,
            },
        };
        for i in 0..n {
            if let Some(v) = self.mapped_get(o, i) {
                if Self::has_element(o, i) {
                    unsafe {
                        let at = o.elems().add(i as usize);
                        crate::heap::store(o.ptr().cast(), at, v);
                    }
                } else if o.flags() & crate::object::SPARSE != 0 {
                    // (Kept as a named property: see `hide_element`.)
                    let a = self.intern_name(&i.to_string());
                    if let Some(slot) = o.shape().live().lookup(a)
                        && (o.shape().live().attrs()[slot as usize]) & crate::object::ACCESSOR == 0
                    {
                        self.store_field(o, slot, v);
                    }
                }
            }
            self.unmap_argument(o, i);
        }
    }

    /// The value of `o`'s `builtins::ARGUMENTS_MARK`, if `o` may be a
    /// mapped `arguments` object whose frame ended (a plain object no
    /// element store's fast path fits; see [`Vm::release_mapped`]).
    fn released_mark_value(&self, o: Obj) -> Option<Value> {
        let mark = self.released_mark?;
        let s = o.shape().live();
        if o.class() != Class::Plain || s.elems_code.get() != NO_ELEMENTS {
            return None;
        }
        Some(o.slot_value(s.location(s.lookup(mark)?)))
    }

    /// The record of mapped `arguments` object `o`, whose frame ended with
    /// indices still mapped (see [`Vm::release_mapped`]), if it is one.
    fn released_record(&self, o: Obj) -> Option<Obj> {
        let v = self.released_mark_value(o)?;
        v.is_cell().then(|| Obj::of(v))
    }

    /// Where parameter `i` of mapped `arguments` object `o` is, if its
    /// frame ended with index `i` mapped and it still is.
    fn released_binding(&self, o: Obj, i: u32) -> Option<Binding> {
        let r = self.released_record(o)?;
        if 1 + i >= r.elems_len() {
            return None;
        }
        let e = r.elem(1 + i as usize);
        if e == Value::EMPTY {
            return None;
        }
        let env = r.elem(0);
        if env.is_cell() {
            let env = Obj::of(env);
            let slot = env.shape().live().lookup(Atom(e.as_i32_unchecked() as u32))?;
            Some(Binding::Scope(env.ptr(), slot))
        } else {
            Some(Binding::Upvalue((e.to_bits() + 8) as *mut Upvalue))
        }
    }

    /// Whether `o`'s elements may not be its indices' values: a mapped
    /// `arguments` object's, while its frame runs or after it (see
    /// [`Vm::release_mapped`]). No inline cache reads them.
    pub(crate) fn maps_elements(&self, o: Obj) -> bool {
        self.mapped_args.iter().any(|m| m.o == o.ptr()) || self.released_mark_value(o).is_some_and(|v| v != Value::TRUE)
    }

    /// The mapped `arguments` objects of frames at or past `level`, ended:
    /// each element still mapped gets its parameter's value. One that may
    /// outlive its frame (`MappedArgs::escapes`) keeps the indices whose
    /// parameter does too mapped to it (see [`Vm::keep_mapped`]).
    fn release_mapped(&mut self, level: *mut Value) {
        while let Some(m) = self.mapped_args.last()
            && m.regs >= level
        {
            let m = self.mapped_args.pop().unwrap();
            let o = m.o;
            // (Its elements its parameters' values again, or hidden: see
            // `keep_mapped`.)
            unsafe { (*o).flags &= !crate::object::MAPPED };
            for (i, &on) in m.mapped.iter().enumerate() {
                if on && (i as u32) < unsafe { Obj::from_ptr(o) }.elems_len() {
                    unsafe {
                        let v = m.value(i);
                        let at = Obj::from_ptr(o).elems().add(i);
                        crate::heap::store(o.cast(), at, v);
                    }
                }
            }
            if m.escapes {
                self.keep_mapped(&m);
            }
        }
    }

    /// Mapped `arguments` object `m.o`, its frame ending and its elements
    /// given their parameters' values, which may outlive the frame: the
    /// indices whose parameter does too, captured by a closure (an open
    /// upvalue has it) or in a scope object (`MappedArgs::scope`), stay
    /// mapped to it, as the closure may still read or assign it
    /// (ECMA-262's MakeArgGetter and MakeArgSetter close over the
    /// function's environment, #163). Those go in a record, the object's
    /// `ARGUMENTS_MARK` value: an object whose elements are the scope
    /// object (or `undefined`), then per index the upvalue's cell or the
    /// name's atom (a hole once unmapped), traced as any object's; their
    /// elements are hidden (see [`Vm::hide_element`]).
    ///
    /// An object of the mapped shape with no index left mapped takes the
    /// unmapped one, whose elements inline caches read. One of a shape
    /// made from it (a property added) keeps that, its mark `false` (see
    /// [`Vm::maps_elements`]): only mapped objects have such shapes, so
    /// no cache of one reads stale elements.
    #[cold]
    #[inline(never)]
    #[allow(clippy::disallowed_methods)] // (The VM's core: it roots what it makes itself.)
    fn keep_mapped(&mut self, m: &MappedArgs) {
        let (o, env) = (m.o, m.scope.0);
        let mut kept = Vec::new();
        for (i, &on) in m.mapped.iter().enumerate() {
            if !on {
                continue;
            }
            if !env.is_null() {
                if m.scope_slot(i).is_some() {
                    kept.push((i, Value::from_i32(m.scope.1[i].0 as i32)));
                }
            } else if let Some(u) = self.open_upvalue_of(unsafe { m.regs.add(1 + i) }) {
                kept.push((i, Value::from_bits(unsafe { crate::layout::payload_cell(u) } as u64)));
            }
        }
        let record = if !kept.is_empty() {
            let n = 1 + m.mapped.len();
            let r = self.new_object_with(Class::Plain, Value::NULL, 0);
            unsafe {
                let e = self.heap.alloc_values_from(n, n);
                *e = if env.is_null() { Value::UNDEFINED } else { object_value(env) };
                for k in 1..n {
                    *e.add(k) = Value::EMPTY;
                }
                for &(i, b) in &kept {
                    *e.add(1 + i) = b;
                }
                crate::heap::store_young(r.ptr().cast(), &(*r.ptr()).elems, e);
                r.set_elems_len(n as u32);
            }
            for &(i, _) in &kept {
                self.hide_element(unsafe { Obj::from_ptr(o) }, i as u32);
            }
            object_value(r.ptr())
        } else if unsafe { Obj::from_ptr(o) }.shape() == self.mapped_arguments_shape {
            crate::object::set_shape(o, self.arguments_shape);
            return;
        } else {
            Value::FALSE
        };
        let mark = match self.released_mark {
            Some(a) => a,
            None => {
                let a = self.intern(crate::builtins::ARGUMENTS_MARK);
                self.released_mark = Some(a);
                a
            }
        };
        if let Some(slot) = unsafe { Obj::from_ptr(o) }.shape().live().lookup(mark) {
            self.store_field(unsafe { Obj::from_ptr(o) }, slot, record);
        }
    }

    /// Element `i` of `o`, a mapped `arguments` object whose frame ended
    /// with the index mapped (see [`Vm::release_mapped`]), kept as a named
    /// property under its decimal string, its slot a hole, as an element
    /// with attributes is (see `props`): compiled code reading elements
    /// in place (`get_keyed` stencils, which check no shape) finds none,
    /// and asks the runtime, which reads the parameter.
    #[cold]
    #[inline(never)]
    pub(crate) fn hide_element(&mut self, o: Obj, i: u32) {
        if !Self::has_element(o, i) {
            return;
        }
        unsafe {
            let at = o.elems().add(i as usize);
            let v = *at;
            crate::layout::store_word(at, Value::EMPTY);
            o.set_flags(o.flags() | crate::object::SPARSE);
            let a = self.intern_name(&i.to_string());
            let attrs = if o.flags() & crate::object::SEALED != 0 { DONT_DELETE } else { 0 };
            self.add_property_with(o, a, v, attrs);
        }
    }

    /// The open upvalue of register `at`, if there is one.
    fn open_upvalue_of(&self, at: *mut Value) -> Option<*mut Upvalue> {
        let ups = &self.open_upvalues;
        let k = ups.partition_point(|&u| unsafe { (*u).at } < at);
        ups.get(k).copied().filter(|&u| unsafe { (*u).at } == at)
    }

    /// Close the open upvalue of register `at`, if there is one.
    pub(crate) fn close_upvalue(&mut self, at: *mut Value) {
        if let Some(k) = self.open_upvalues.iter().rposition(|&u| unsafe { (*u).at } == at) {
            let u = self.open_upvalues.remove(k);
            unsafe {
                crate::layout::store_word(&raw mut (*u).closed, *(*u).at);
                (*u).at = &raw mut (*u).closed;
                crate::heap::barrier(u.cast::<u8>().sub(8), &raw const (*u).closed, (*u).closed);
            }
        }
    }

    /// Close the open upvalues of registers at or past `level` (a frame
    /// ending): their values move into them. (And its mapped `arguments`
    /// keep its parameters' values.)
    pub(crate) fn close_upvalues(&mut self, level: *mut Value) {
        if !self.mapped_args.is_empty() {
            self.release_mapped(level);
        }
        while let Some(&u) = self.open_upvalues.last()
            && unsafe { (*u).at } >= level
        {
            unsafe {
                crate::layout::store_word(&raw mut (*u).closed, *(*u).at);
                (*u).at = &raw mut (*u).closed;
                crate::heap::barrier(u.cast::<u8>().sub(8), &raw const (*u).closed, (*u).closed);
            }
            self.open_upvalues.pop();
        }
    }

    /// Define `obj.name` as a native function, whose results are always of
    /// type `ret` (compiled code calling it predicts them).
    pub(crate) fn define_native(
        &mut self,
        obj: Obj,
        name: &str,
        f: NativeFn,
        nparams: u32,
        ret: crate::jit::Ty,
        constructs: bool,
    ) -> Obj {
        let fo = self.native_function(name, f, nparams, ret, constructs);
        let a = self.intern_name(name);
        // Builtins' methods aren't enumerable.
        self.add_property_with(obj, a, object_value(fo.ptr()), DONT_ENUM);
        fo
    }

    /// Define natives `fs` (name, function, parameters) on `obj`, not
    /// enumerable, their results of any type: one shape for them all (see
    /// [`Vm::add_properties`]).
    pub(crate) fn define_natives(&mut self, obj: Obj, fs: &[(&str, NativeFn, u32)]) {
        if self.builtins.installing {
            return self.define_builtin_natives(obj, fs);
        }
        let mut names = Vec::with_capacity(fs.len());
        let mut values = Vec::with_capacity(fs.len());
        for &(name, f, n) in fs {
            let fo = self.native_function(name, f, n, crate::jit::Ty::Any, false);
            names.push(self.intern_name(name));
            values.push(object_value(fo.ptr()));
        }
        self.add_properties(obj, &names, &values, DONT_ENUM);
    }

    /// A native function object.
    pub(crate) fn native_function(
        &mut self,
        name: &str,
        f: NativeFn,
        nparams: u32,
        ret: crate::jit::Ty,
        constructs: bool,
    ) -> Obj {
        let code = self.native_code(name, f, nparams, ret, constructs);
        self.native_object(code)
    }

    /// A function object of the host's: JavaScript calling it calls `f`
    /// (see [`crate::cx::HostFn`]). Not a constructor, and not of any
    /// kind the interpreter or compiled code calls directly (`Code::leaf`
    /// and its like are of the natives the crate names, and the
    /// trampoline is not among them), so every call of it goes through
    /// `Vm::callee`, which the trampoline reads.
    pub(crate) fn host_function(&mut self, name: &str, f: crate::cx::HostFn, nparams: u32) -> Obj {
        self.host_function_with(name, f, nparams, None)
    }

    /// [`Vm::host_function`] carrying `data`, which its callback reads
    /// back through the function it was called as
    /// (`crate::cx::HostCall::callee`, [`Vm::host_data_of`]): the state
    /// of a callback that has no environment of its own.
    pub(crate) fn host_function_with(
        &mut self,
        name: &str,
        f: crate::cx::HostFn,
        nparams: u32,
        data: Option<std::rc::Rc<dyn std::any::Any>>,
    ) -> Obj {
        self.host_callable(name, f, nparams, data, false)
    }

    /// [`Vm::host_function_with`] that `new` may call: `constructs` is
    /// set on its code, which is what `intrinsics::is_constructor` reads
    /// for a `Class::Native` object, so `new` reaches the callback
    /// instead of failing. The callback is told by
    /// `crate::cx::HostCall::is_construct`, and is given the instance as
    /// `this`: what it returns is `new`'s value only if it is an object,
    /// and the instance otherwise.
    pub(crate) fn host_constructor_with(
        &mut self,
        name: &str,
        f: crate::cx::HostFn,
        nparams: u32,
        data: Option<std::rc::Rc<dyn std::any::Any>>,
    ) -> Obj {
        self.host_callable(name, f, nparams, data, true)
    }

    fn host_callable(
        &mut self,
        name: &str,
        f: crate::cx::HostFn,
        nparams: u32,
        data: Option<std::rc::Rc<dyn std::any::Any>>,
        constructs: bool,
    ) -> Obj {
        // (From outside the crate, so bounded here: `nregs` is `1 +
        // nparams` and `Function.length` an `i32`, which `u32::MAX`
        // overflowed in a debug build and made negative in a release one.
        // 255 is what `asm`'s frames allow a function of JavaScript's.)
        debug_assert!(nparams <= 255, "a host function's arity is at most 255, not {nparams}");
        let nparams = nparams.min(255);
        let trampoline = crate::cx::host_trampoline as NativeFn;
        let code = self.native_code_with(
            name,
            trampoline,
            nparams,
            crate::jit::Ty::Any,
            constructs,
            false,
            Some(f),
            data,
            self.realm,
        );
        self.native_object(code)
    }

    /// An object of the host's carrying `data`: a plain object to
    /// JavaScript, of this realm's `Object.prototype`, whose `code` word
    /// names the box this VM keeps the host's payload in (see
    /// [`crate::cx`], `Class::Host`).
    pub(crate) fn host_object(&mut self, data: std::rc::Rc<dyn std::any::Any>) -> Obj {
        self.host_object_with(data, 0, None)
    }

    /// [`Vm::host_object`] with `slots` slots of its own for JavaScript
    /// values, which only the host can see ([`Vm::host_slot`]): a buffer
    /// of values its `aux` word names, as a promise's state, traced from
    /// the object and no root of its own (`gc::trace_with`'s
    /// `Class::Host`). So a value a slot names lives while the object
    /// does and dies with it, where a [`Global`]'s is kept whatever
    /// reaches it: the two kinds of reference a host holds, a root it
    /// owns and an edge its object owns.
    pub(crate) fn host_object_with_slots(&mut self, data: std::rc::Rc<dyn std::any::Any>, slots: usize) -> Obj {
        self.host_object_with(data, slots, None)
    }

    /// [`Vm::host_object_with_slots`] with an optional owner-thread
    /// finalizer (`finalize`, see [`crate::cx::HostFinalizer`]).
    #[allow(clippy::disallowed_methods)] // (The VM's core: it roots what it makes itself.)
    pub(crate) fn host_object_with(
        &mut self,
        data: std::rc::Rc<dyn std::any::Any>,
        slots: usize,
        finalize: Option<crate::cx::HostFinalizer>,
    ) -> Obj {
        let op = object_value(self.object_prototype);
        self.alloc_host_object(op, 4, data, slots, finalize, None, 0)
    }

    #[allow(clippy::disallowed_methods)] // (The VM's core: it roots what it makes itself.)
    pub(crate) fn alloc_host_object(
        &mut self,
        proto: Value,
        inline_cap: u32,
        data: std::rc::Rc<dyn std::any::Any>,
        slots: usize,
        finalize: Option<crate::cx::HostFinalizer>,
        class: Option<std::rc::Rc<crate::cx::HostClassInner>>,
        own_exotic: u8,
    ) -> Obj {
        // The cell first, its slots next, the box last. Nothing between
        // them but allocation, which asks for a collection and never
        // makes one (`Heap::alloc_slow` sets `requested`, which the next
        // safepoint honours), so none runs here: a marking never sees
        // the cell's words still zero, no full collection prunes the box
        // for want of an object naming it, and the cell -- which no root
        // holds until the caller roots it -- is neither freed nor moved
        // (as `promise::new_promise`'s "only calls that don't collect
        // follow").
        let o = self.new_object_with_exotic(Class::Host, own_exotic, proto, inline_cap);
        if slots > 0 {
            // Its slots, all `undefined`: a cell of its own, which the
            // object's `aux` word names and the marking traces from the
            // object (`gc::trace_with`).
            let st = self.heap.alloc_values(slots);
            // SAFETY: a host object this made, young, which the marker
            // skips; the word is never written again (`gc::trace_with`
            // reads it where it traces a promise's state).
            unsafe { *crate::object::Object::host_slots(o.ptr()) = st };
        }
        // (Boxed and kept by the VM: the object holds its address, which
        // must not move as the table grows, and the collector frees it.
        // Made as found live in the marking under way: belt and braces,
        // since a marking that prunes is a complete one and marks every
        // live object's box, but it costs a word and it means a box is
        // never younger than the epoch it would be judged by.)
        let box_ = Box::new(crate::cx::HostData {
            mark: std::sync::atomic::AtomicU32::new(crate::gc::code_epoch()),
            data,
            finalize,
            external_bytes: std::cell::Cell::new(0),
            class,
        });
        let at: *const crate::cx::HostData = &*box_;
        self.host_data.push(box_);
        // SAFETY: a new cell, young, which the marker skips; the word is
        // never written again (`gc::mark_host_data` reads it Relaxed).
        unsafe { (*o.ptr()).code.init(at.cast::<Code>()) };
        o
    }

    /// Register an immutable [`crate::cx::HostClass`] bound to this VM.
    pub(crate) fn register_host_class(&mut self, spec: crate::cx::HostClassSpec) -> crate::cx::HostClass {
        if let crate::cx::ProtoPolicy::Fixed(ref g) = spec.proto {
            assert!(g.is_of(self), "register_class: ProtoPolicy::Fixed holds a Global of another VM");
            let v = g.raw_value();
            assert!(
                v.is_null() || crate::props::is_object(v),
                "register_class: ProtoPolicy::Fixed must hold an object or null"
            );
        }
        let shape_exotic = crate::cx::HostClassInner::compute_shape_exotic(&spec.traps, spec.trap_order);
        crate::cx::HostClass {
            inner: std::rc::Rc::new(crate::cx::HostClassInner {
                vm_serial: self.serial,
                name: spec.name,
                slots: spec.slots,
                proto: spec.proto,
                finalize: spec.finalize,
                traps: spec.traps,
                trap_order: spec.trap_order,
                shape_exotic,
            }),
        }
    }

    /// Create an instance of `class` carrying `data`. If `proto_override`
    /// is `Some(p)`, use `p` as the initial prototype (ignored when
    /// `class` has a dynamic `get_prototype` trap, which always keeps a
    /// null shape prototype).
    pub(crate) fn host_object_of_class(
        &mut self,
        class: &crate::cx::HostClass,
        data: std::rc::Rc<dyn std::any::Any>,
        proto_override: Option<Value>,
    ) -> Result<Obj> {
        assert!(class.is_of(self), "new_host_object: a HostClass of another VM");
        if let Some(p) = proto_override {
            self.check_own(p, "Vm::host_object_of_class");
            assert!(
                p.is_null() || crate::props::is_object(p),
                "new_host_object_with_proto: prototype must be an object or null"
            );
        }
        let proto = if class.inner.traps.get_prototype.is_some() {
            Value::NULL
        } else if let Some(p) = proto_override {
            p
        } else {
            match &class.inner.proto {
                crate::cx::ProtoPolicy::ObjectPrototype => object_value(self.object_prototype),
                crate::cx::ProtoPolicy::Null => Value::NULL,
                crate::cx::ProtoPolicy::Fixed(g) => g.raw_value(),
                crate::cx::ProtoPolicy::FromRealm(f) => self.host_proto_from_realm(*f)?,
            }
        };
        let cls = std::rc::Rc::clone(&class.inner);
        let slots = cls.slots;
        let finalize = cls.finalize;
        let own_exotic = cls.shape_exotic;
        Ok(self.alloc_host_object(proto, 4, data, slots, finalize, Some(cls), own_exotic))
    }

    /// Invoke a [`crate::cx::ProtoPolicy::FromRealm`] callback in the
    /// current realm, publishing any thrown JS error via [`Vm::host_op`].
    pub(crate) fn host_proto_from_realm(&mut self, f: fn(&crate::cx::RawCx) -> Result<Local>) -> Result<Value> {
        self.host_op(|vm| {
            if !vm.running() {
                vm.host(&[], &[], |vm| crate::host_exotic::proto_from_realm(vm, f))
            } else {
                crate::host_exotic::proto_from_realm(vm, f)
            }
        })
    }

    /// Invoke a [`crate::cx::ProtoPolicy::FromRealm`] callback in the
    /// current realm and install its result as the global object's
    /// prototype, publishing any thrown JS or cycle error via [`Vm::host_op`].
    pub(crate) fn host_set_global_proto_from_realm(&mut self, f: fn(&crate::cx::RawCx) -> Result<Local>) -> Result<()> {
        self.host_op(|vm| {
            let proto = if !vm.running() {
                vm.host(&[], &[], |vm| crate::host_exotic::proto_from_realm(vm, f))?
            } else {
                crate::host_exotic::proto_from_realm(vm, f)?
            };
            let g = vm.global_obj();
            if !vm.set_prototype_of(g, proto) {
                return Err(Error::type_error("ProtoPolicy::FromRealm created a cyclic global prototype"));
            }
            Ok(())
        })
    }

    /// The registered [`crate::cx::HostClassInner`] of `v`, if `v` is a
    /// `Class::Host` object made with one.
    pub(crate) fn host_class_of_val(&self, v: Value) -> Option<&std::rc::Rc<crate::cx::HostClassInner>> {
        self.host_box_of(v)?.class.as_ref()
    }

    /// Validate that `a` is a live non-symbol, non-private string atom of
    /// this VM.
    pub(crate) fn check_host_atom(&self, a: Atom, who: &str) {
        let idx = a.0 as usize;
        assert!(
            idx < self.atoms.len() && self.atom_used.get(idx).copied().unwrap_or(0) != 0,
            "{who}: invalid or freed Atom({})",
            a.0
        );
        assert!(
            !crate::symbol::is_symbol_atom(self, a),
            "{who}: internal symbol Atom({}) passed as a name key (use PropertyKey::Symbol)",
            a.0
        );
    }

    /// `o.[[DefineOwnProperty]](key, desc)` for the host.
    pub(crate) fn host_define_property(
        &mut self,
        obj: Value,
        key: Key,
        d: &crate::props::Desc,
        ordinary: bool,
    ) -> Result<bool> {
        let [v, g, s] = d.values();
        let run = |vm: &mut Vm| {
            vm.check_own(obj, "Vm::host_define_property");
            assert!(crate::props::is_object(obj), "define_property: target must be an object");
            if ordinary {
                vm.define_own_property_ordinary(Obj::of(obj), key, d)
            } else {
                crate::proxy::define_property(vm, Obj::of(obj), key, d)
            }
        };
        if !self.running() { self.host(&[obj, v, g, s], &[], run) } else { run(self) }
    }

    /// `o.[[GetOwnProperty]](key)` for the host.
    pub(crate) fn host_get_own_property(
        &mut self,
        obj: Value,
        key: Key,
        ordinary: bool,
    ) -> Result<Option<crate::props::Desc>> {
        let run = |vm: &mut Vm| {
            vm.check_own(obj, "Vm::host_get_own_property");
            assert!(crate::props::is_object(obj), "get_own_property_descriptor: target must be an object");
            if ordinary {
                Ok(vm.own_property(Obj::of(obj), key))
            } else {
                crate::proxy::get_own_property(vm, Obj::of(obj), key)
            }
        };
        if !self.running() { self.host(&[obj], &[], run) } else { run(self) }
    }

    /// Ordinary `[[Delete]]` on `obj` for the host, bypassing proxy and
    /// host traps.
    pub(crate) fn host_delete_ordinary(&mut self, obj: Value, key: Key) -> Result<bool> {
        let run = |vm: &mut Vm| {
            vm.check_own(obj, "Vm::host_delete_ordinary");
            assert!(crate::props::is_object(obj), "delete_own_property_ordinary: target must be an object");
            Ok(vm.delete_own(Obj::of(obj), key))
        };
        if !self.running() { self.host(&[obj], &[], run) } else { run(self) }
    }

    /// `o.[[OwnPropertyKeys]]()` for the host.
    pub(crate) fn host_own_keys(&mut self, obj: Value, ordinary: bool) -> Result<Vec<Key>> {
        let run = |vm: &mut Vm| {
            vm.check_own(obj, "Vm::host_own_keys");
            assert!(crate::props::is_object(obj), "own_property_keys: target must be an object");
            if ordinary {
                Ok(crate::host_exotic::ordinary_own_keys(vm, Obj::of(obj)))
            } else {
                crate::proxy::own_keys(vm, Obj::of(obj))
            }
        };
        if !self.running() { self.host(&[obj], &[], run) } else { run(self) }
    }

    /// `o.[[GetPrototypeOf]]()` for the host.
    pub(crate) fn host_get_prototype(&mut self, obj: Value) -> Result<Value> {
        let run = |vm: &mut Vm| {
            vm.check_own(obj, "Vm::host_get_prototype");
            assert!(crate::props::is_object(obj), "get_prototype: target must be an object");
            crate::proxy::get_prototype_of(vm, Obj::of(obj))
        };
        if !self.running() { self.host(&[obj], &[], run) } else { run(self) }
    }

    /// `o.[[IsExtensible]]()` for the host.
    pub(crate) fn host_is_extensible(&mut self, obj: Value) -> Result<bool> {
        let run = |vm: &mut Vm| {
            vm.check_own(obj, "Vm::host_is_extensible");
            assert!(crate::props::is_object(obj), "is_extensible: target must be an object");
            crate::proxy::is_extensible(vm, Obj::of(obj))
        };
        if !self.running() { self.host(&[obj], &[], run) } else { run(self) }
    }

    /// `o.[[PreventExtensions]]()` for the host.
    pub(crate) fn host_prevent_extensions(&mut self, obj: Value) -> Result<bool> {
        let run = |vm: &mut Vm| {
            vm.check_own(obj, "Vm::host_prevent_extensions");
            assert!(crate::props::is_object(obj), "prevent_extensions: target must be an object");
            crate::proxy::prevent_extensions(vm, Obj::of(obj))
        };
        if !self.running() { self.host(&[obj], &[], run) } else { run(self) }
    }

    /// `ToPropertyKey(v)` for the host when not already running.
    pub(crate) fn host_to_property_key(&mut self, v: Value) -> Result<Key> {
        let run = |vm: &mut Vm| {
            vm.check_own(v, "Vm::host_to_property_key");
            crate::intrinsics::to_property_key(vm, v)
        };
        if !self.running() { self.host(&[v], &[], run) } else { run(self) }
    }

    /// `Array.isArray(v)` for the host.
    pub(crate) fn host_is_array(&mut self, v: Value) -> Result<bool> {
        let run = |vm: &mut Vm| {
            vm.check_own(v, "Vm::host_is_array");
            crate::proxy::is_array(vm, v)
        };
        if !self.running() { self.host(&[v], &[], run) } else { run(self) }
    }

    /// Whether any JavaScript `Proxy` has been made on this VM (for
    /// capability/cache diagnostics; host exotic objects leave this false).
    #[doc(hidden)]
    pub fn proxies_active(&self) -> bool {
        self.proxies_exist
    }

    /// Whether any JavaScript `Proxy` has become a prototype on this VM,
    /// disabling megamorphic caches (host exotic objects leave this false).
    #[doc(hidden)]
    pub fn proxy_protos_active(&self) -> bool {
        self.proxy_protos
    }

    /// Whether this VM is currently running its host finalization pass
    /// ([`crate::cx::HostFinalizer`]).
    pub fn is_finalizing(&self) -> bool {
        self.heap.gc.in_finalize > 0
    }

    /// Total live off-heap bytes currently accounted for on this VM
    /// (both bytes attached to host objects and unattached bytes).
    pub fn external_bytes(&self) -> usize {
        self.heap.gc.host_external()
    }

    /// Adjust the VM's unattached off-heap byte count by `delta` (clamped
    /// at zero) and return the VM's new total [`external_bytes`](Self::external_bytes).
    ///
    /// Positive adjustments may trigger a full collection once the VM's
    /// external-bytes threshold is reached. Moves the host stamp so any
    /// unrooted [`Local`] held across this call becomes stale. The host
    /// is responsible for reporting honest sizes: inaccurate counts can
    /// distort collection pacing in either direction (underreporting
    /// delays collection, and overreporting live memory raises the
    /// geometric threshold for subsequent garbage), though they cannot
    /// compromise memory safety.
    pub fn adjust_external_bytes(&mut self, delta: isize) -> usize {
        if delta >= 0 {
            self.heap.gc.host_external_unattached = self.heap.gc.host_external_unattached.saturating_add(delta as u128);
            self.maybe_collect_host_external();
        } else {
            self.host_enter();
            self.heap.gc.host_external_unattached =
                self.heap.gc.host_external_unattached.saturating_sub(delta.unsigned_abs() as u128);
            self.heap.gc.lower_host_external_at();
        }
        self.external_bytes()
    }

    /// Run a full garbage collection now, reclaiming unreachable cells
    /// and finalizing dead host objects. Moves the host stamp so any
    /// unrooted [`Local`] held across this call becomes stale. Does
    /// nothing if the VM is [`poisoned`](Self::poisoned).
    pub fn collect_garbage(&mut self) {
        self.host_enter();
        self.collect_full_for_host();
    }

    /// Move the host stamp and run a full collection if live host
    /// external bytes have reached `host_external_at`.
    fn maybe_collect_host_external(&mut self) {
        self.host_enter();
        if self.heap.gc.check_host_external() {
            self.collect_full_for_host();
        }
    }

    /// The `HostData` box of a `Class::Host` object, or `None` for
    /// anything else.
    fn host_box_of(&self, v: Value) -> Option<&crate::cx::HostData> {
        if !crate::props::is_object(v) {
            return None;
        }
        let o = Obj::of(v);
        match o.class() {
            // SAFETY: a host object's `code` word is the address of a box
            // this VM owns and keeps alive (nothing takes one out of
            // `host_data` but a full collection, which first finds this
            // object dead), set when it was made and never written again.
            Class::Host => Some(unsafe { &*o.code().cast::<crate::cx::HostData>() }),
            _ => None,
        }
    }

    /// External bytes currently attributed to host object `v` (0 for
    /// anything else).
    pub(crate) fn host_external_bytes(&self, v: Value) -> usize {
        self.host_box_of(v).map_or(0, |d| d.external_bytes.get())
    }

    /// Attribute `bytes` more off-heap bytes to host object `v`, pacing
    /// full collections. Panics if `v` is not a host object.
    pub(crate) fn add_host_external_bytes(&mut self, v: Value, bytes: usize) {
        self.check_own(v, "Vm::add_host_external_bytes");
        let delta = {
            let d = self.host_box_of(v).expect("Vm::add_host_external_bytes: not a host object");
            let old = d.external_bytes.get();
            let new = old.saturating_add(bytes);
            d.external_bytes.set(new);
            new - old
        };
        self.heap.gc.host_external_attached += delta as u128;
        self.maybe_collect_host_external();
    }

    /// Credit back up to `bytes` off-heap bytes from host object `v`
    /// (clamped to `v`'s recorded count). Panics if `v` is not a host
    /// object. Never collects.
    pub(crate) fn remove_host_external_bytes(&mut self, v: Value, bytes: usize) {
        self.check_own(v, "Vm::remove_host_external_bytes");
        let removed = {
            let d = self.host_box_of(v).expect("Vm::remove_host_external_bytes: not a host object");
            let old = d.external_bytes.get();
            let removed = old.min(bytes);
            d.external_bytes.set(old - removed);
            removed
        };
        self.heap.gc.host_external_attached -= removed as u128;
        self.heap.gc.lower_host_external_at();
    }

    /// Set the off-heap bytes attributed to host object `v` to `bytes`,
    /// pacing full collections if the count grew. Panics if `v` is not a
    /// host object.
    pub(crate) fn set_host_external_bytes(&mut self, v: Value, bytes: usize) {
        self.check_own(v, "Vm::set_host_external_bytes");
        let old = {
            let d = self.host_box_of(v).expect("Vm::set_host_external_bytes: not a host object");
            let old = d.external_bytes.get();
            d.external_bytes.set(bytes);
            old
        };
        if bytes >= old {
            self.heap.gc.host_external_attached += (bytes - old) as u128;
            self.maybe_collect_host_external();
        } else {
            self.host_enter();
            self.heap.gc.host_external_attached -= (old - bytes) as u128;
            self.heap.gc.lower_host_external_at();
        }
    }

    /// The slots of `v`'s the host keeps JavaScript values in
    /// ([`Vm::host_object_with_slots`]): the payload of their buffer and
    /// how many, and `None` for a host object made without any and for
    /// any other value.
    fn host_slots_of(&self, v: Value) -> Option<(*mut Value, usize)> {
        if !crate::props::is_object(v) || Obj::of(v).class() != Class::Host {
            return None;
        }
        // SAFETY: a host object, whose `aux` word holds the payload of
        // its slots' buffer or null, written when it was made.
        let st = unsafe { *crate::object::Object::host_slots(Obj::of(v).ptr()) };
        Some((st, crate::raw::values_cap(st)?))
    }

    /// How many slots of its own `v` has for the host's JavaScript
    /// values ([`Vm::host_object_with_slots`]): 0 for anything else.
    pub(crate) fn host_slots(&self, v: Value) -> usize {
        self.host_slots_of(v).map_or(0, |(_, n)| n)
    }

    /// Slot `i` of `v`'s ([`Vm::host_object_with_slots`]). Panics unless
    /// `v` is a host object with more than `i` slots, as indexing does:
    /// a host asks how many it gave with [`Vm::host_slots`].
    pub(crate) fn host_slot(&self, v: Value, i: usize) -> Value {
        let (st, n) = self.host_slots_of(v).unwrap_or((std::ptr::null_mut(), 0));
        assert!(i < n, "a host object's slot {i} of {n}");
        // SAFETY: `i` is within the buffer, whose values this VM owns.
        unsafe { *st.add(i) }
    }

    /// Slot `i` of `v`'s set to `x` ([`Vm::host_slot`]): a slot store as
    /// any other, with the barriers a cell's slot takes.
    pub(crate) fn set_host_slot(&mut self, v: Value, i: usize, x: Value) {
        self.check_own(v, "Vm::set_host_slot");
        self.check_own(x, "Vm::set_host_slot");
        let (st, n) = self.host_slots_of(v).unwrap_or((std::ptr::null_mut(), 0));
        assert!(i < n, "a host object's slot {i} of {n}");
        // SAFETY: `i` is within the buffer, whose header word is the one
        // before its values (`Heap::alloc_values`, as `promise::put_cell`).
        unsafe { crate::heap::store(st.cast::<u8>().sub(8), st.add(i), x) };
    }

    /// The data the host put on `o`: a host object's
    /// ([`Vm::host_object`]) or a host function's
    /// ([`Vm::host_function_with`]), and `None` for any other value.
    pub(crate) fn host_data_of(&self, v: Value) -> Option<&std::rc::Rc<dyn std::any::Any>> {
        if let Some(d) = self.host_box_of(v) {
            return Some(&d.data);
        }
        if !crate::props::is_object(v) {
            return None;
        }
        let o = Obj::of(v);
        match o.class() {
            Class::Native => o.code().live().host_data.as_ref(),
            _ => None,
        }
    }

    /// test262's `$262.IsHTMLDDA`: a native function `f` whose object has
    /// the [[IsHTMLDDA]] internal slot (see `js::set_html_dda`).
    pub(crate) fn html_dda_function(&mut self, f: NativeFn) -> Obj {
        let code = self.native_code_with("IsHTMLDDA", f, 0, crate::jit::Ty::Any, false, true, None, None, self.realm);
        self.native_object(code)
    }

    /// A native function object of `code`.
    #[allow(clippy::disallowed_methods)] // (The VM's core: it roots what it makes itself.)
    pub(crate) fn native_object(&mut self, code: *const Code) -> Obj {
        let fo = if self.builtins.installing {
            let s = self.builtin_native_shape();
            // SAFETY: a new cell.
            unsafe { Obj::from_ptr(self.heap.alloc_object(s.live())) }
        } else {
            self.new_object_with(Class::Native, object_value(self.function_prototype), 0)
        };
        unsafe { crate::realm::init_native(fo.ptr(), code, self.realm) };
        fo
    }

    /// A native function's code: every realm's, if one of the builtins
    /// (see `install`).
    fn native_code(
        &mut self,
        name: &str,
        f: NativeFn,
        nparams: u32,
        ret: crate::jit::Ty,
        constructs: bool,
    ) -> *const Code {
        if self.builtins.installing {
            return self.builtin_code("", name, f, nparams, ret, constructs, crate::realm::SHARED);
        }
        self.native_code_with(name, f, nparams, ret, constructs, false, None, None, self.realm)
    }

    /// A native function's code, [`Code::html_dda`] as `html_dda` says
    /// and [`Code::host`] the host's callback `host`, if it is one of the
    /// host's ([`Vm::host_function`]); `realm` its [`Code::realm`].
    pub(crate) fn native_code_with(
        &mut self,
        name: &str,
        f: NativeFn,
        nparams: u32,
        ret: crate::jit::Ty,
        constructs: bool,
        html_dda: bool,
        host: Option<crate::cx::HostFn>,
        host_data: Option<std::rc::Rc<dyn std::any::Any>>,
        realm: u32,
    ) -> *const Code {
        self.add_code(Code {
            name: name.to_string(),
            line: 0,
            col: 0,
            bytecode: Vec::new(),
            nparams,
            length: nparams,
            kind: 0,
            uses_new_target: false,
            uses_callee: false,
            frame_args: false,
            forwards_args: false,
            text: None,
            nregs: 1 + nparams,
            ics: Default::default(),
            ic_names: Box::new([]),
            define_ics: Box::new([]),
            closures: Vec::new(),
            constants: Box::new([]),
            handlers: Box::new([]),
            compound_keys: Box::new([]),
            upvalues: Box::new([]),
            interpreted: false,
            catches_only: false,
            field_deps: Cell::new(0),
            ic_misses: Cell::new(0),
            native: Some(f),
            host,
            host_data,
            constructs,
            // (The built-ins' accessors' getters, named so, only read: an
            // Intl collator's `compare` makes its function once. The
            // convention is this crate's: a host naming its own getter
            // `get p` must not have its callback called twice for it,
            // which is what a reader a conversion may replay invites.)
            reads_only: crate::interp::reads_only(f) || (host.is_none() && name.starts_with("get ")),
            html_dda,
            leaf: is_leaf(f),
            leaf_this: leaf_this(f),
            alloc_this: alloc_this(f),
            arguments_escape: false,
            strict: false,
            simple_parameters: true,
            ctor_capacity: Cell::new(0),
            ctor_shape: Cell::new(std::ptr::null()),
            ctor_settled: Cell::new(true),
            ctor_result: Cell::new(std::ptr::null()),
            ctor_proto: Cell::new(0),
            ctor_shared: Cell::new(false),
            jit: RefCell::new(None),
            calls_left: Cell::new(i32::MAX),
            runtime_calls_left: Cell::new(i32::MAX),
            calls_interpret: Cell::new(false),
            closures_made: Cell::new(0),
            upvalues_folded: Cell::new(false),
            osr_enabled: false,
            loop_budget: Cell::new(POLL_BACK_EDGES),
            osr_remaining: Cell::new(0),
            cold_looks: Cell::new(0),
            ret_hint: Cell::new(ret),
            mark: Default::default(),
            // (A host function's is not: one is made per function the
            // host registers, and an embedding that registers them as
            // pages or components come and go would grow without bound.
            // It is kept by the objects that call it instead, which
            // `gc::mark_function_code` marks it from. The crate's own
            // natives are a fixed set made at startup, and the JIT's
            // whitelists and the engine's `*const Code` comparisons
            // expect them to stay.)
            pinned: Cell::new(host.is_none()),
            lazy: None,
            realm,
        })
    }

    /// Add properties `names` (none of which `o` has) with `values` and
    /// attributes `attrs`, as `add_property_with` would one by one, but
    /// through one new shape (no transition leads to it; startup made one
    /// shape per builtin, and copied its keys each time).
    pub(crate) fn add_properties(&mut self, o: Obj, names: &[Atom], values: &[Value], attrs: u8) {
        self.leave_dictionary(o);
        unsafe {
            let s = o.shape().live();
            let n = s.keys().len() + names.len();
            if names.contains(&self.a_sym_has_instance) {
                self.has_instance_defined = true;
            }
            if names.contains(&self.a_sym_to_primitive) {
                self.to_primitive_defined = true;
            }
            let mut keys = Vec::with_capacity(n);
            keys.extend_from_slice(s.keys());
            keys.extend_from_slice(names);
            let mut slot_attrs = Vec::with_capacity(n);
            slot_attrs.extend_from_slice(s.attrs());
            slot_attrs.resize(n, attrs);
            let mut fields = Vec::with_capacity(n);
            fields.extend_from_slice(s.fields());
            for _ in names {
                fields.push(self.new_field_cell());
            }
            self.shape_extended_apart(s);
            let new = self.add_shape(Shape {
                class: s.class,
                proto: s.proto,
                capacity: Cell::new(s.capacity.get()),
                slots: Slots::new(&keys, &slot_attrs, &fields).into(),
                elems: s.elems,
                elems_code: Cell::new(s.elems_code.get()),
                family: std::ptr::null(),
                push: Cell::new(std::ptr::null_mut()),
                unique: s.unique,
                fixed: s.fixed,
                transitions: Default::default(),
                elem_transitions: Default::default(),
                relied: Cell::new(false),
                left: Cell::new(false),
                lineage_relied: Cell::new(false),
                parent: s,
                mark: Default::default(),
                traced: Cell::new(0),
                pinned: Cell::new(false),
                dictionary: false,
                proto_relied: Cell::new(0),
                proto_lineage: Cell::new(false),
                ext_store_relied: Cell::new(false),
                from_delete: s.from_delete,
                exotic: Cell::new(s.exotic.get()),
            });
            // Out-of-line room for the slots past the object's capacity.
            let cap = new.live().capacity.get() as usize;
            let old = Object::props_cap(o.ptr().cast_const()) as usize;
            if n > cap && n - cap > old {
                let want = (n - cap).max(old * 2).max(4);
                let p = self.heap.alloc_values(want);
                if !o.props().is_null() {
                    #[expect(clippy::disallowed_methods, reason = "into a new cell: young, which the marker skips")]
                    std::ptr::copy_nonoverlapping(o.props(), p, old);
                }
                crate::heap::store_young(o.ptr().cast(), &(*o.ptr()).props, p);
            }
            crate::object::set_shape(o.ptr(), new);
            let first = n - names.len();
            for (k, &v) in values.iter().enumerate() {
                self.store_field(o, (first + k) as u32, v);
            }
            if o.flags() & PROTOTYPE != 0 {
                self.prototypes_changed();
            }
        }
    }

    /// The receiver for `new f`: a new object whose prototype is
    /// `f.prototype` (or `Object.prototype` if that is not an object).
    pub(crate) fn construct_this(&mut self, f: Obj) -> Value {
        let s = self.ctor_root(f);
        // (Given to an object a full marking under way may not trace.)
        crate::object::mark_shape(s);
        object_value(self.heap.alloc_plain(s.live()))
    }

    /// The shape `new f` gives `this` now: the root for `f.prototype` and
    /// `f`'s in-object capacity.
    pub(crate) fn ctor_root(&mut self, f: Obj) -> *const Shape {
        unsafe {
            debug_assert_eq!(f.class(), Class::Function);
            let code = f.code().live();
            // A bytecode function's slot 0 is always `prototype`: used if
            // an object (not a string, a symbol or a BigInt, cells too).
            let p = *f.ptr().cast::<u8>().add(crate::layout::slots_offset(Class::Function)).cast::<Value>();
            let proto = if crate::props::is_object(p) {
                p
            } else if !self.realms.is_empty() && code.realm != self.realm {
                // (`f`'s realm's.)
                crate::realm::intrinsic(self, code.realm, |vm| object_value(vm.object_prototype))
            } else {
                object_value(self.object_prototype)
            };
            if let Some(e) = self.ctor_proto(code, proto) {
                let e = &*e;
                let mut s = e.root.get();
                if s.is_null() || s.live().capacity.get() != e.cap.get() {
                    s = if e.settled() {
                        self.root_shape(Class::Plain, proto, e.cap.get())
                    } else {
                        self.private_root(proto, MAX_INLINE_CAPACITY)
                    };
                    e.root.set(s);
                }
                return s;
            }
            let cap = code.ctor_capacity.get();
            let mut s = code.ctor_shape.get();
            if s.is_null() || s.live().proto != proto || s.live().capacity.get() != cap {
                s = if code.ctor_settled.get() {
                    self.root_shape(Class::Plain, proto, cap)
                } else {
                    self.private_root(proto, cap)
                };
                code.ctor_shape.set(s);
            }
            s
        }
    }

    /// The slack tracking of `new` of `code` for objects with prototype
    /// `proto`, once `code` has made objects with another prototype than
    /// its first's (see `Code::ctor_shared`); `None` before: the code's.
    /// The prototypes constructor tracking knows by address (codes' first
    /// and `ctor_protos`' keys), for `CLOISON_GC_FRAG`.
    pub(crate) fn ctor_protos_keys(&self) -> Vec<usize> {
        let mut v: Vec<usize> = self.ctor_protos.keys().map(|&k| k as usize).collect();
        v.extend(self.codes().map(|c| c.ctor_proto.get() as usize).filter(|&p| p != 0));
        v
    }

    pub(crate) fn ctor_proto(&mut self, code: &Code, proto: Value) -> Option<*const CtorProto> {
        let p = proto.to_bits();
        if !code.ctor_shared.get() {
            if code.ctor_proto.get() == 0 {
                code.ctor_proto.set(p);
            } else if code.ctor_proto.get() != p {
                code.ctor_shared.set(true);
            }
        }
        if !code.ctor_shared.get() {
            return None;
        }
        let k = (p >> 4) as usize % CTOR_CACHE;
        if self.ctor_cache[k].0 == p {
            return Some(self.ctor_cache[k].1);
        }
        let e = self.ctor_protos.entry(p).or_insert_with(|| {
            // (The first prototype's tracking was the code's: settled, if
            // a `new` returned.)
            let first = code.ctor_proto.get() == p && code.ctor_settled.get();
            let root = code.ctor_shape.get();
            Box::new(CtorProto {
                cap: Cell::new(if first { code.ctor_capacity.get() } else { MAX_INLINE_CAPACITY }),
                root: Cell::new(if first && !root.is_null() && root.live().proto == proto {
                    root
                } else {
                    std::ptr::null()
                }),
                made: Cell::new(if first { SLACK_OBJECTS } else { 0 }),
            })
        });
        let e: *const CtorProto = &**e;
        self.ctor_cache[k] = (p, e);
        Some(e)
    }

    /// After `new` returned `this`: grow the in-object capacity for the next
    /// objects if this one outgrew it.
    pub(crate) fn construct_done(code: &Code, this: Obj) {
        if !code.ctor_settled.replace(true) {
            settle(code);
        }
        let shape = this.shape();
        let n = shape.live().keys().len() as u32;
        let cap = match Self::shared_proto(code, this) {
            Some(e) if !e.settled() => {
                e.made.set(e.made.get() + 1);
                if e.settled() && !e.root.get().is_null() {
                    e.cap.set(shrink_root(e.root.get()));
                }
                &e.cap
            }
            Some(e) => &e.cap,
            None => &code.ctor_capacity,
        };
        if n > cap.get() {
            cap.set(n.min(MAX_INLINE_CAPACITY));
        }
        let seen = code.ctor_result.get();
        // (A dictionary shape changes in place: as many.)
        if shape.live().dictionary {
            code.ctor_result.set(MANY_SHAPES);
        } else if seen.is_null() {
            code.ctor_result.set(shape);
        } else if seen != shape {
            code.ctor_result.set(MANY_SHAPES);
        }
    }

    /// The slack tracking of `this`'s prototype, made by `new` of `code`,
    /// if that is shared (see [`Vm::ctor_proto`]).
    pub(crate) fn shared_proto<'a>(code: &Code, this: Obj) -> Option<&'a CtorProto> {
        if !code.ctor_shared.get() {
            return None;
        }
        unsafe {
            let vm = &mut *crate::interp::current_vm();
            vm.ctor_proto(code, (*this.shape()).proto).map(|e| &*e)
        }
    }

    /// `new.target`'s prototype, if constructor `f` (a native) was called
    /// with another target, and Get it: OrdinaryCreateFromConstructor's
    /// read (which the runtime leaves to `f` then: see
    /// `intrinsics::construct_with`).
    /// `new.target` for a host constructor's call (`crate::cx::
    /// HostCall::new_target`): the subclass whose `super()` reached it,
    /// which `intrinsics::construct` left here, or the function itself
    /// for a plain `new f()`, where there is nothing to leave.
    ///
    /// Read, not taken, unlike [`Vm::take_new_target`]: taking it tells
    /// `intrinsics::construct` that the constructor gave its object the
    /// prototype itself, and a host callback that returns a plain object
    /// has not, so the engine must still do it.
    /// Runs `f` as a construct of its own: what `new.target` was for
    /// the construct the host was called from is put aside and restored
    /// after, so a callback that constructs something -- itself, even --
    /// does not hand the nested call the outer `new.target`.
    ///
    /// `native_new_target` names the callee it was parked for, and that
    /// is not enough to tell two constructions of the same function
    /// apart: `Reflect.construct(F, [], Sub)` whose callback constructs
    /// `F` again would give the inner call `Sub`, where `new F()` must
    /// give `F`.
    pub(crate) fn own_construct<T>(&mut self, f: impl FnOnce(&mut Vm) -> T) -> T {
        let outer = std::mem::replace(&mut self.native_new_target, (Value::EMPTY, Value::EMPTY));
        let r = f(self);
        self.native_new_target = outer;
        r
    }

    pub(crate) fn host_new_target(&self, callee: Value) -> Value {
        if self.native_new_target.0 == callee { self.native_new_target.1 } else { callee }
    }

    pub(crate) fn take_new_target(&mut self, f: Obj, default: Value) -> Result<Value> {
        if self.native_new_target.0 != object_value(f.ptr()) {
            return Ok(default);
        }
        let nt = std::mem::replace(&mut self.native_new_target, (Value::EMPTY, Value::EMPTY)).1;
        let a = self.a_prototype;
        let p = self.get(nt, a)?;
        if crate::props::is_object(p) {
            return Ok(p);
        }
        crate::realm::default_proto(self, nt, default).map(Fresh::take)
    }

    /// Whether the native now called was called by `new`, taken: a
    /// constructor reads it first thing (it is cleared by any call made
    /// after).
    pub(crate) fn is_construct(&mut self) -> bool {
        std::mem::replace(&mut self.constructing, false)
    }

    /// Whether a conversion threw (`conv_thrown`), read from memory: the
    /// conversions set it through the current VM's pointer, not this
    /// reference, so a plain read may be one from before them.
    pub(crate) fn conv_failed(&self) -> bool {
        unsafe { std::ptr::read_volatile(&raw const self.conv_thrown) }
    }

    /// What a conversion threw, dropped: its operation is redone (see
    /// `conv_redo`), whose conversions run again in order. (What one after
    /// the conversion asking for the redo threw may not be thrown: the
    /// redone one may throw first, or write what the other reads.)
    pub(crate) fn drop_conv_error(&mut self) {
        self.conv_thrown = false;
        self.conv_error = None;
    }

    /// What a conversion threw (see `conv_error`), taken.
    #[cold]
    #[inline(never)]
    pub(crate) fn take_conv_error(&mut self) -> Error {
        self.conv_thrown = false;
        self.conv_error.take().expect("a conversion's error")
    }

    /// What a conversion that just returned `v` gave, as the spec's `?`
    /// takes it: `v`, or what the conversion threw (left in `conv_error`),
    /// for the operation to stop there and run nothing more. A native
    /// converting with the infallible `interp` conversions passes their
    /// value through this before it reads, writes or calls anything.
    #[inline(always)]
    pub(crate) fn converted<T>(&mut self, v: T) -> Result<T> {
        if self.conv_failed() { Err(self.take_conv_error()) } else { Ok(v) }
    }

    /// ToString of `v`, as code units, its conversion's error thrown.
    pub(crate) fn units_of(&mut self, v: Value) -> Result<Vec<u16>> {
        if let Some(u) = string_units(v) {
            return Ok(u.to_vec());
        }
        let u = crate::interp::to_string_units(v);
        self.converted(u)
    }

    /// ToIntegerOrInfinity of `v` (7.1.5), its conversion's error thrown:
    /// never -0 (step 2 makes it +0, and a truncation to zero is
    /// mathematical), which a value passed on would show.
    #[inline]
    pub(crate) fn integer_of(&mut self, v: Value) -> Result<f64> {
        let d = if v.is_cell() { self.converted(crate::interp::to_number(v))? } else { v.to_number() };
        Ok(if d.is_nan() { 0.0 } else { d.trunc() + 0.0 })
    }

    /// Call `f` when it isn't a bytecode function (those the interpreter
    /// enters itself).
    #[inline]
    pub(crate) fn call_other(&mut self, f: Value, this: Value, args: &[Value]) -> Result<Value> {
        if !self.running() {
            return self.host(&[f, this], args, |vm| vm.call_other(f, this, args));
        }
        self.with_args(args, |vm, a| vm.call_own(f, this, a))
    }

    /// [`call_other`](Self::call_other) from a frame of this VM, which is
    /// running.
    #[inline(always)]
    pub(crate) fn call_own(&mut self, f: Value, this: Value, args: crate::brand::Args<'_>) -> Result<Value> {
        self.check_own(f, "Vm::call_other");
        self.check_own(this, "Vm::call_other");
        args.iter().for_each(|&a| self.check_own(a, "Vm::call_other"));
        if f.is_cell() {
            let o = Obj::of(f);
            if o.class() == Class::Native {
                // (A native calling natives, as iterator helpers' chains
                // or a proxy's of proxies do, recurses natively alone.)
                crate::interp::check_native_stack(self)?;
                let native = o.code().live().native.unwrap();
                if !self.realms.is_empty() && crate::realm::of_function(o) != self.realm {
                    return self.call_in_realm(crate::realm::of_function(o), o.ptr(), native, this, args, false);
                }
                self.constructing = false;
                self.callee = o.ptr();
                return self.run_native(|vm| native(vm, this, args));
            }
            if o.class() == Class::Function {
                // (A function of JavaScript's, called as the runtime
                // calls a getter or a callback: `call_function` makes its
                // frame, roots the arguments in the VM stack and runs it.
                // Reached from the host between runs through `Vm::host`,
                // which enters the VM first, and from a host function's
                // callback, which is in a run already.)
                return crate::interp::call_function(self, f, this, args.slice());
            }
            if o.class() == Class::Host && crate::host_exotic::is_callable_host(o) {
                return crate::host_exotic::call_host(self, o, this, args);
            }
        }
        Err(not_callable(f, "a function"))
    }

    /// [`call_own`](Self::call_own) or [`construct_own`](Self::construct_own)
    /// of native `o` of another realm, in its `realm`. Out of line, as the
    /// errors: inlined, their locals widened the frames of the calls from
    /// compiled code (`cloison_rt_call`) and from natives, which a
    /// recursion through them stacks once a level (ECharts' force layout
    /// reached the compiled calls' native stack limit sooner).
    #[cold]
    #[inline(never)]
    fn call_in_realm(
        &mut self,
        realm: u32,
        o: *mut Object,
        native: NativeFn,
        this: Value,
        args: crate::brand::Args<'_>,
        constructing: bool,
    ) -> Result<Value> {
        crate::realm::run_in(self, realm, |vm| {
            vm.constructing = constructing;
            vm.callee = o;
            let r = vm.run_native(|vm| native(vm, this, args));
            vm.constructing = false;
            r
        })
    }

    /// `new f(…args)` when `f` isn't a bytecode function: a native that
    /// constructs (`Array`, `Object`) makes its object.
    pub(crate) fn construct_other(&mut self, f: Value, args: &[Value]) -> Result<Value> {
        if !self.running() {
            return self.host(&[f], args, |vm| vm.construct_other(f, args));
        }
        self.with_args(args, |vm, a| vm.construct_own(f, a))
    }

    /// `new f(…args)` with explicit `new.target` `nt` for a constructible
    /// `Class::Host` object `f`.
    pub(crate) fn construct_host_with_target(&mut self, f: Value, args: &[Value], nt: Value) -> Result<Value> {
        let run = |vm: &mut Vm| vm.with_args(args, |vm, a| crate::host_exotic::construct_host(vm, Obj::of(f), a, nt));
        if !self.running() { self.host(&[f, nt], args, run) } else { run(self) }
    }

    /// [`construct_other`](Self::construct_other) from a frame of this VM,
    /// which is running, its arguments rooted.
    pub(crate) fn construct_own(&mut self, f: Value, args: crate::brand::Args<'_>) -> Result<Value> {
        self.check_own(f, "Vm::construct_other");
        args.iter().for_each(|&a| self.check_own(a, "Vm::construct_other"));
        if f.is_cell() {
            let o = Obj::of(f);
            // A function of JavaScript's, which the interpreter's own
            // `new` enters a frame for: the runtime's `new`, which makes
            // `this` from `new.target`'s `prototype` (a derived class's
            // left to `super()`), runs the body and keeps the object it
            // returns over an object it made. A host constructing one
            // comes here (`HandleScope::construct`), as does a `new` the
            // interpreter declines, which is this path's own TypeError
            // for an arrow, a generator or an async function: those are
            // not constructors, so the check stays.
            if o.class() == Class::Function && o.code().live().constructor() {
                return crate::intrinsics::construct(self, f, args.slice());
            }
            if o.class() == Class::Native && o.code().live().constructs {
                crate::interp::check_native_stack(self)?;
                let native = o.code().live().native.unwrap();
                if !self.realms.is_empty() && crate::realm::of_function(o) != self.realm {
                    return self.call_in_realm(
                        crate::realm::of_function(o),
                        o.ptr(),
                        native,
                        Value::UNDEFINED,
                        args,
                        true,
                    );
                }
                self.constructing = true;
                self.callee = o.ptr();
                let r = self.run_native(|vm| native(vm, Value::UNDEFINED, args));
                self.constructing = false;
                return r;
            }
            if o.class() == Class::Host && crate::host_exotic::is_construct_host(o) {
                return crate::host_exotic::construct_host(self, o, args, object_value(o.ptr()));
            }
        }
        Err(not_callable(f, "a constructor"))
    }

    // ---- Loading and running ----

    fn add_code(&mut self, c: Code) -> *const Code {
        let b = Box::new(c);
        let p: *const Code = &*b;
        self.codes.push(b);
        self.code_set.insert(p as usize);
        crate::gc::code_bytes(p.live().footprint());
        if self.heap.gc.code_full() {
            self.heap.requested.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        p
    }

    /// `%ThrowTypeError%`, as a value.
    pub(crate) fn throw_type_error_fn(&self) -> Value {
        object_value(self.thrower)
    }

    /// A script's global declarations (GlobalDeclarationInstantiation): a
    /// block-scoped name may not be another script's block-scoped one, nor
    /// a global the global object can't lose (a script's `var`; an
    /// `eval`'s can be shadowed), nor a `var` an earlier script's
    /// block-scoped one (a SyntaxError, before it runs).
    pub(crate) fn declare_script(&mut self, module: &Module) -> Result<Option<Vec<u32>>> {
        for n in &module.lexical {
            let a = self.intern_name(n);
            if self.lexical_declared.contains(&a) {
                return Err(Error(format!("SyntaxError: Identifier '{n}' has already been declared"), None, 0));
            }
            let g = self.global_obj();
            let own = if crate::host_exotic::is_exotic(self, g) {
                crate::proxy::get_own_property(self, g, Key::Name(a))?
            } else {
                self.own_property(g, Key::Name(a))
            };
            if let Some(d) = own
                && d.configurable == Some(false)
            {
                return Err(Error(format!("SyntaxError: Identifier '{n}' has already been declared"), None, 0));
            }
        }
        for n in &module.plain_declared {
            let a = self.intern_name(n);
            if self.lexical_declared.contains(&a) {
                return Err(Error(format!("SyntaxError: Identifier '{n}' has already been declared"), None, 0));
            }
        }
        let exotic = crate::host_exotic::is_exotic(self, self.global_obj());
        let skipped = self.global_declarations(module, false)?;
        for n in &module.lexical {
            let a = self.intern_name(n);
            self.lexical_declared.insert(a);
            self.declare_lexical(a, module.constants.contains(n));
        }
        if exotic {
            for n in &module.plain_declared {
                let a = self.intern_name(n);
                self.script_declared.insert(a);
            }
        } else {
            for n in &module.declared {
                if !self.annex_b_skipped(module, n) {
                    let a = self.intern_name(n);
                    self.script_declared.insert(a);
                }
            }
        }
        Ok(skipped)
    }

    /// Whether `module`'s `var` `n` is one only Annex B's functions in
    /// blocks declare, of a name the global scope has a block-scoped
    /// binding of (HasLexicalDeclaration), or the global object can't
    /// take (`annex_b_undefinable`): no `var` is made, nor is it an
    /// error, and the function stays its block's (B.3.2.2, B.3.2.3; see
    /// `intrinsics::annex_b_skipped`).
    pub(crate) fn annex_b_skipped(&mut self, module: &Module, n: &str) -> bool {
        if self.lexical_declared.is_empty() && Self::is_extensible(self.global_obj())
            || !module.annex_b.iter().any(|b| b == n)
        {
            return false;
        }
        let a = self.intern_name(n);
        self.lexical_declared.contains(&a) || self.annex_b_undefinable(a)
    }

    /// Whether the global object can't take Annex B's `var` `a` of a
    /// function in a block: CanDeclareGlobalVar (9.1.1.4.15) false, a
    /// non-extensible global object without the property (`fnDefinable`
    /// false, B.3.2.2 and B.3.2.3: the function stays its block's).
    pub(crate) fn annex_b_undefinable(&mut self, a: Atom) -> bool {
        !Self::is_extensible(self.global_obj()) && self.own_property(self.global_obj(), Key::Name(a)).is_none()
    }

    /// GlobalDeclarationInstantiation's (or an eval's, `eval`) checks for
    /// a script's `var`s and functions, a `TypeError` where the global
    /// object can't take one; a function's global made a writable,
    /// enumerable data property (configurable only by an eval) if it was a
    /// configurable property already; and the globals the script declares
    /// that don't exist yet made, functions' then `var`s' (see
    /// [`Vm::declare_global`]).
    pub(crate) fn global_declarations(&mut self, module: &Module, eval: bool) -> Result<Option<Vec<u32>>> {
        let g = self.global_obj();
        if crate::host_exotic::is_exotic(self, g) {
            // (An `eval`'s explicit `var` of a script's block-scoped name: a
            // SyntaxError, as a script's, see `declare_script`; Annex B block
            // functions are checked individually below.)
            if eval && !self.lexical_declared.is_empty() {
                for n in &module.plain_declared {
                    let a = self.intern_name(n);
                    if self.lexical_declared.contains(&a) {
                        return Err(Error(format!("SyntaxError: Identifier '{n}' has already been declared"), None, 0));
                    }
                }
            }
            return self.global_declarations_exotic(module, eval).map(Some);
        }
        // (Not Annex B's `var`s that a block-scoped binding stops.)
        let all = &module.declared;
        let declared: Vec<&String> = all.iter().filter(|n| !self.annex_b_skipped(module, n)).collect();
        // (An `eval`'s `var` of a script's block-scoped name: a SyntaxError,
        // as a script's, see `declare_script`.)
        let lexical = eval && !self.lexical_declared.is_empty();
        for &n in declared.iter().filter(|_| lexical) {
            let a = self.intern_name(n);
            if self.lexical_declared.contains(&a) {
                return Err(Error(format!("SyntaxError: Identifier '{n}' has already been declared"), None, 0));
            }
        }
        let extensible = Self::is_extensible(g);
        // (A bundle's top level may declare thousands of each.)
        let functions: crate::jit::HashSet<&str> = module.function_names.iter().map(|n| n.as_str()).collect();
        for &n in &declared {
            let a = self.intern_name(n);
            let function = functions.contains(n.as_str());
            let ok = match self.own_property(g, Key::Name(a)) {
                None => extensible,
                Some(_) if !function => true,
                Some(d) => {
                    d.configurable == Some(true)
                        || d.is_data() && d.writable == Some(true) && d.enumerable == Some(true)
                }
            };
            if !ok {
                let what = if function { "function" } else { "variable" };
                return Err(Error::type_error(format!("Cannot declare global {what} '{n}'")));
            }
        }
        // A `var` the global's prototypes have (`__proto__`'s accessor, a
        // read-only property): its own property now, for stores not to
        // reach theirs.
        for &n in &declared {
            let a = self.intern_name(n);
            if !functions.contains(n.as_str())
                && g.shape().live().lookup(a).is_none()
                && self.lookup(g, a).is_some()
                && extensible
            {
                let sc = crate::brand::Scope::new(self);
                let rd =
                    crate::brand::Fresh::new(crate::props::Desc::data(Value::UNDEFINED, true, true, eval)).root(&sc);
                self.define_own_property_ordinary(g, Key::Name(a), &rd.desc())?;
            }
        }
        for n in &module.function_names {
            let a = self.intern_name(n);
            if let Some(d) = self.own_property(g, Key::Name(a))
                && d.configurable == Some(true)
            {
                let v = d.value.unwrap_or(Value::UNDEFINED);
                let sc = crate::brand::Scope::new(self);
                let rd = crate::brand::Fresh::new(crate::props::Desc::data(v, true, true, eval)).root(&sc);
                self.define_own_property_ordinary(g, Key::Name(a), &rd.desc())?;
            }
        }
        if extensible {
            let attrs = if eval { 0 } else { DONT_DELETE };
            let vars = declared.iter().copied().filter(|n| !functions.contains(n.as_str()));
            for n in module.function_names.iter().chain(vars) {
                let a = self.intern_name(n);
                if g.shape().live().lookup(a).is_none() {
                    self.declare_global(a, attrs);
                }
            }
        }
        Ok(None)
    }

    /// `CreateGlobalVarBinding(name, configurable)` on an exotic global
    /// (ECMA-262 §9.1.1.4.17).
    pub(crate) fn create_exotic_global_var_binding(&mut self, name: Atom, configurable: bool) -> Result<()> {
        let g = self.global_obj();
        // Both HasOwnProperty and IsExtensible run unconditionally.
        let has_own = crate::proxy::get_own_property(self, g, Key::Name(name))?.is_some();
        let extensible = crate::proxy::is_extensible(self, self.global_obj())?;
        if has_own || !extensible {
            return Ok(());
        }
        // Step 5.a CreateMutableBinding -> DefinePropertyOrThrow(g, N, { value: undefined, ... })
        let sc = crate::brand::Scope::new(self);
        let rd =
            crate::brand::Fresh::new(crate::props::Desc::data(Value::UNDEFINED, true, true, configurable)).root(&sc);
        let g = self.global_obj();
        if !self.define_own_property(g, Key::Name(name), &rd.desc())? {
            return Err(Error::type_error(format!("Cannot declare global variable '{}'", self.atom_name(name))));
        }
        // Step 5.b InitializeBinding -> SetMutableBinding(N, undefined, false):
        // performs HasProperty(g, N) before Set(g, N, undefined, false).
        let gv = object_value(self.global);
        let _ = crate::proxy::generic_has(self, gv, Key::Name(name))?;
        let gv = object_value(self.global);
        let _ = crate::proxy::generic_set(self, gv, Key::Name(name), Value::UNDEFINED, gv)?;
        Ok(())
    }

    /// [`Vm::global_declarations`] when the global object is exotic or has a
    /// lazy-resolve hook: performs pre-execution `CanDeclareGlobalFunction` /
    /// `CanDeclareGlobalVar` validation and interleaved Annex B instantiation
    /// (before lexical bindings are installed in [`Vm::declare_script`]).
    fn global_declarations_exotic(&mut self, module: &Module, configurable: bool) -> Result<Vec<u32>> {
        let fn_names: Vec<Atom> = module.function_names.iter().map(|n| self.intern_name(n)).collect();
        let plain_declared: Vec<Atom> = module.plain_declared.iter().map(|n| self.intern_name(n)).collect();
        let annex_b_decls: Vec<Atom> = module.annex_b_decls.iter().map(|n| self.intern_name(n)).collect();
        self.validate_exotic_global_declarations(&fn_names, &plain_declared, &annex_b_decls, &[], configurable)
    }

    /// Validate explicit global function declarations (in reverse surviving
    /// order, ECMA-262 §16.1.7 step 5 / §19.2.1.3 step 5) and explicit
    /// non-function variable declarations (in forward source order including
    /// duplicate occurrences, step 6), then instantiate Annex B block-function
    /// declarations individually in source order (B.3.2.2 / B.3.2.3,
    /// interleaving `CanDeclareGlobalVar` with immediate
    /// `CreateGlobalVarBinding` before global lexical bindings are installed).
    /// Returns the skipped Annex B declaration slot indices.
    pub(crate) fn validate_exotic_global_declarations(
        &mut self,
        fn_names: &[Atom],
        plain_declared: &[Atom],
        annex_b_decls: &[Atom],
        blocked: &[Atom],
        configurable: bool,
    ) -> Result<Vec<u32>> {
        // Hold every declaration atom across trap calls: the script's Code has
        // not been loaded yet, so reentrant collections inside a trap could
        // otherwise reclaim and reuse later declaration atoms.
        self.holding_atoms(
            fn_names.iter().chain(plain_declared.iter()).chain(annex_b_decls.iter()).chain(blocked.iter()).copied(),
            |vm| {
                for &a in fn_names.iter().rev() {
                    let g = vm.global_obj();
                    let own = crate::proxy::get_own_property(vm, g, Key::Name(a))?;
                    let ok = match own {
                        None => crate::proxy::is_extensible(vm, vm.global_obj())?,
                        Some(d) => {
                            d.configurable == Some(true)
                                || d.is_data() && d.writable == Some(true) && d.enumerable == Some(true)
                        }
                    };
                    if !ok {
                        return Err(Error::type_error(format!("Cannot declare global function '{}'", vm.atom_name(a))));
                    }
                }
                // Step 6: CanDeclareGlobalVar for each explicit non-function var
                // occurrence in source order.
                let functions: crate::jit::HashSet<Atom> = fn_names.iter().copied().collect();
                for &a in plain_declared {
                    if functions.contains(&a) {
                        continue;
                    }
                    let g = vm.global_obj();
                    let own = crate::proxy::get_own_property(vm, g, Key::Name(a))?;
                    let ok = match own {
                        None => crate::proxy::is_extensible(vm, vm.global_obj())?,
                        Some(_) => true,
                    };
                    if !ok {
                        return Err(Error::type_error(format!("Cannot declare global variable '{}'", vm.atom_name(a))));
                    }
                }
                // Annex B (ECMA-262 B.3.2.2 / B.3.2.3): seed `declared` with
                // both top-level functions and explicit vars so redundant
                // binding creation is suppressed while each block function
                // still runs its own CanDeclareGlobalVar eligibility check.
                let mut declared: crate::jit::HashSet<Atom> =
                    plain_declared.iter().chain(fn_names.iter()).copied().collect();
                let mut skipped_slots: Vec<u32> = Vec::new();
                for (idx, &a) in annex_b_decls.iter().enumerate() {
                    if vm.lexical_declared.contains(&a) || blocked.contains(&a) {
                        skipped_slots.push(idx as u32);
                        continue;
                    }
                    let g = vm.global_obj();
                    let has_own = crate::proxy::get_own_property(vm, g, Key::Name(a))?.is_some();
                    let definable = if has_own { true } else { crate::proxy::is_extensible(vm, vm.global_obj())? };
                    if !definable {
                        skipped_slots.push(idx as u32);
                        continue;
                    }
                    if declared.insert(a) {
                        vm.create_exotic_global_var_binding(a, configurable)?;
                        if !configurable {
                            vm.script_declared.insert(a);
                        }
                    }
                }
                Ok(skipped_slots)
            },
        )
    }

    /// Run `f` with an active per-invocation list of skipped Annex B
    /// declaration slots computed on an exotic global (`None` for ordinary
    /// globals), popping it on exit (including unwind).
    pub(crate) fn with_exotic_annex_b_skipped<T>(
        &mut self,
        skipped: Option<Vec<u32>>,
        f: impl FnOnce(&mut Self) -> T,
    ) -> T {
        struct Guard<'a>(&'a mut Vm);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                self.0.exotic_annex_b_skipped.pop();
            }
        }
        self.exotic_annex_b_skipped.push(skipped);
        let guard = Guard(self);
        f(guard.0)
    }

    /// Global `name` made `undefined` before the script declaring it runs,
    /// its field left as though nothing were stored yet: its first store
    /// sets the field's type and constant value, as when the store made
    /// the global (an int, not `undefined`, for compiled code to read; see
    /// `FieldCell`), and compiled code folds no `undefined`.
    fn declare_global(&mut self, name: Atom, attrs: u8) {
        let g = self.global_obj();
        unsafe {
            let new = self.transition_with(g.shape(), name, attrs);
            let ns = new.live();
            let slot = ns.keys().len() as u32 - 1;
            if slot >= ns.capacity.get() {
                self.reserve_props(g, slot - ns.capacity.get());
            }
            crate::object::set_shape(g.ptr(), new);
            if (*ns.fields()[slot as usize]).get() == FieldType::None {
                crate::layout::store_word(Object::slot(g.ptr(), ns.location(slot)), Value::UNDEFINED);
            } else {
                // (A field another global's shape typed: a realm's.)
                self.store_field(g, slot, Value::UNDEFINED);
            }
            if g.flags() & PROTOTYPE != 0 {
                self.prototypes_changed();
            }
        }
    }

    /// The global scope's block-scoped binding `name` made (read-only for
    /// a `const`), not initialized, before the script declaring it runs
    /// (see `global_lexicals`). If the global object has a property of the
    /// name, which global names found so far, its shape is copied and the
    /// property's field made mutable: the inline caches and compiled code
    /// that found it there (or folded its value) miss, and find the
    /// binding.
    fn declare_lexical(&mut self, name: Atom, constant: bool) {
        let l = self.global_lexicals_obj();
        let attrs = DONT_DELETE | if constant { READ_ONLY } else { 0 };
        unsafe {
            let new = self.transition_with(l.shape(), name, attrs);
            let ns = new.live();
            let slot = ns.keys().len() as u32 - 1;
            if slot >= ns.capacity.get() {
                self.reserve_props(l, slot - ns.capacity.get());
            }
            crate::object::set_shape(l.ptr(), new);
            // (Its field as though nothing were stored yet: see
            // `init_global_lexical`.)
            crate::layout::store_word(Object::slot(l.ptr(), ns.location(slot)), Value::HOLE);
        }
        let g = self.global_obj();
        let s = g.shape().live();
        let Some(slot) = s.lookup(name) else {
            return;
        };
        self.field_made_mutable(s.field_cell(slot));
        self.shape_left(s);
        let u = Shape {
            class: s.class,
            proto: s.proto,
            capacity: Cell::new(s.capacity.get()),
            slots: Slots::new(s.keys(), s.attrs(), s.fields()).into(),
            elems: s.elems,
            elems_code: Cell::new(s.elems_code.get()),
            family: std::ptr::null(),
            push: Cell::new(std::ptr::null_mut()),
            unique: true,
            fixed: false,
            transitions: Default::default(),
            elem_transitions: Default::default(),
            relied: Cell::new(false),
            left: Cell::new(false),
            lineage_relied: Cell::new(false),
            parent: std::ptr::null(),
            mark: Default::default(),
            traced: Cell::new(0),
            pinned: Cell::new(false),
            dictionary: false,
            proto_relied: Cell::new(0),
            proto_lineage: Cell::new(false),
            ext_store_relied: Cell::new(false),
            from_delete: false,
            exotic: Cell::new(s.exotic.get()),
        };
        crate::object::set_shape(g.ptr(), self.add_shape(u));
        if g.flags() & PROTOTYPE != 0 {
            self.prototypes_changed();
        } else {
            self.bump_code_epoch();
        }
    }

    /// Load `module`'s functions; returns its top-level code. The crate's
    /// own: `module` is unchecked, and bad bytecode in it panics here or
    /// worse later; embedders load through [`Vm::run`], which takes an
    /// [`asm::Checked`](crate::asm::Checked).
    pub(crate) fn load(&mut self, module: Module) -> *const Code {
        for n in &module.declared {
            let a = self.intern_name(n);
            self.declared.insert(a);
        }
        let script = module.script;
        self.load_functions(module, None)[script]
    }

    /// Compile the function of stub `code` (see `asm::LazyFn`) into it:
    /// a syntax error (or what the code generator doesn't support) is
    /// thrown at its call, and it stays a stub.
    pub(crate) fn compile_lazy(&mut self, code: *const Code) -> Result<()> {
        let c = code.live();
        let mut module =
            crate::js::compile_lazy(c.lazy.as_ref().expect("a stub")).map_err(crate::intrinsics::eval_error)?;
        debug_assert_eq!(module.script, 0);
        module.functions[0].name = c.name.clone();
        self.load_functions(module, Some(code));
        Ok(())
    }

    /// Load `module`'s functions, the first into `into` if given (a stub
    /// compiled: see [`Vm::compile_lazy`]).
    fn load_functions(&mut self, module: Module, into: Option<*const Code>) -> Vec<*const Code> {
        // The front end's bytecode is right by construction, and the
        // interpreter indexes registers and upvalues without checking
        // (`interp::reg`, `op_lda_upvalue`): a code generator bug would
        // read or write out of bounds instead of failing cleanly. Debug
        // builds check the structure here, where every function loaded
        // passes, a stub as it is compiled included.
        #[cfg(debug_assertions)]
        if let Err(e) = crate::asm::verify_generated(&module) {
            panic!("the code generator produced bytecode that isn't safe to run: {e}");
        }
        let recursive = recursive_functions(&module);
        static QUICKEN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let quicken = *QUICKEN.get_or_init(|| std::env::var_os("CLOISON_NO_QUICKEN").is_none());
        let mut units = Vec::new();
        // Sized ahead: each growth hashes every key again, the longest
        // literal's too (TypeScript's 1.28 MB input: loading -10%).
        self.strings.reserve(module.functions.iter().map(|f| f.constants.len()).sum());
        let mut closures = Vec::with_capacity(module.functions.len());
        let codes: Vec<*const Code> = module
            .functions
            .into_iter()
            .zip(recursive)
            .enumerate()
            .map(|(i, (f, recursive))| {
                let scan = Scan::of(&f);
                // Not inlined nor called directly from compiled code (whose
                // frames an exception unwinds without their handlers):
                // `Code::interpreted`. With handlers, though, it is compiled,
                // entered from the runtime and at its loops: an exception
                // there unwinds from where its compiled code left, its
                // handlers included (`interp::drive_from`). (GameBoy's
                // `fromTypedArray`, a copy loop in a `try`, ran interpreted
                // at each run.)
                // The JIT exits before bytecodes it does not lower, so an
                // ordinary function may still enter compiled code, or tier
                // up at a loop, when one is only on a cold path.  Do not,
                // however, inline it or call it directly from compiled code:
                // those paths do not make an interpreter frame, while the
                // fallback instructions below require its full header.
                // Generators and async functions suspend their frames, which
                // needs their own compiled-frame machinery. So does a mapped
                // `arguments` (see [`Scan::mapped_arguments`]); and a prologue
                // that exits, for now (see [`Scan::prologue_exits`]).
                let only_interpreted =
                    matches!(f.kind, 4..=6) || scan.mapped_arguments || scan.prologue_exits || f.lazy.is_some();
                let interpreted = !f.handlers.is_empty() || scan.needs_frame || only_interpreted;
                let catches_only = interpreted && !scan.needs_frame && !only_interpreted;
                let huge = scan.ops > COMPILE_SIZE_MAX;
                let ic_names: Vec<Atom> = f.ics.iter().map(|n| self.intern_name(n)).collect();
                let constants: Box<[Value]> = f
                    .constants
                    .iter()
                    .map(|c| match c {
                        crate::asm::Constant::Number(d) => Value::number(*d),
                        crate::asm::Constant::String(t) => {
                            units.clear();
                            crate::js::lex::string_units(t, &mut units);
                            self.string_constant(&units)
                        }
                    })
                    .collect();
                let mut bytecode = f.code;
                let uses_new_target = bytecode.first() == Some(&(crate::bytecode::Op::LdaNewTarget as u8));
                // (Without the slack it grew with: it lives as long as the VM.)
                bytecode.shrink_to_fit();
                let counter = if f.lazy.is_some() { &STUBS } else { &FUNCTIONS };
                counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if f.lazy.is_none() {
                    BYTECODE_BYTES.fetch_add(bytecode.len() as u64, std::sync::atomic::Ordering::Relaxed);
                }
                if quicken {
                    crate::bytecode::quicken(&mut bytecode);
                }
                self.max_frame = self.max_frame.max(f.nregs as usize + crate::interp::HEADER);
                closures.push(f.closures);
                let calls_left = match (scan.has_loop, recursive || scan.ops >= ENTRY_COMPILE_SIZE) {
                    _ if only_interpreted || huge => i32::MAX,
                    _ if scan.intrinsic && (scan.has_loop || scan.ops < INTRINSIC_ENTRY_SIZE) => i32::MAX,
                    _ if f.captures && scan.ops > CAPTURING_ENTRY_SIZE => {
                        self.tier_calls.saturating_mul(CAPTURING_ENTRY_CALLS)
                    }
                    (true, _) => self.tier_calls,
                    (false, true) => self.tier_calls.saturating_mul(LOOP_FREE_CALLS),
                    // (One whose registers closures capture isn't inlined:
                    // compiled callers call it through the runtime, into
                    // the interpreter, unless it is compiled. EarleyBoyer's
                    // `deriv_trees`, recursive through its closures, ran
                    // interpreted for 12 million calls from `loop2`.)
                    (false, false) if f.captures => self.tier_calls.saturating_mul(LOOP_FREE_CALLS),
                    (false, false) => i32::MAX,
                };
                // A small loop-free one, whose calls never count, compiles
                // after calls from the runtime instead (see
                // `Code::runtime_calls_left`), if not too small.
                let runtime_calls_left = if calls_left == i32::MAX
                    && scan.ops >= RUNTIME_ENTRY_SIZE
                    && !only_interpreted
                    && !huge
                    && !scan.intrinsic
                    && !(f.captures && scan.ops > CAPTURING_ENTRY_SIZE)
                {
                    self.tier_calls.saturating_mul(LOOP_FREE_CALLS)
                } else {
                    i32::MAX
                };
                // (A generator's or an async function's loops tier up as
                // any function's: the frame a resume builds is an
                // interpreter frame on the VM stack, and compiled code
                // leaves at a `yield` or an `await`, for the interpreter to
                // suspend it. Not its calls, nor with a mapped `arguments`.)
                let osr = !only_interpreted || matches!(f.kind, 4..=6) && !scan.mapped_arguments && f.lazy.is_none();
                let osr_enabled = osr && !huge && self.frame_budget != i64::MAX;
                let loop_budget = if osr_enabled { self.frame_budget.min(POLL_BACK_EDGES) } else { POLL_BACK_EDGES };
                let osr_remaining = if osr_enabled { self.frame_budget.saturating_sub(POLL_BACK_EDGES) } else { 0 };
                // (Not with fewer calls or turns asked for, a test's.)
                let cold_looks = if osr_enabled
                    && calls_left == TIER_CALLS
                    && self.tier_calls == TIER_CALLS
                    && self.frame_budget > COLD_LOOP_TURNS
                {
                    COLD_LOOP_LOOKS
                } else {
                    0
                };
                if let Some(into) = into.filter(|_| i == 0) {
                    // The stub's runtime state stays (its constructor's
                    // slack tracking, its liveness): it has never run.
                    // Written field by field through the pointer, never as a
                    // `&mut Code`: an old closure of the stub may be traced
                    // meanwhile, the marker thread reading its `upvalues`
                    // (unchanged) and storing to `mark`.
                    let c = into.cast_mut();
                    unsafe {
                        debug_assert_eq!(c.live().nparams, f.nparams);
                        // Its upvalues in the stub's order: the names its
                        // closures captured, declared again in that order (see
                        // `js::compile_lazy`). The stub's sources, where they
                        // are in its parent, stay; the new ones are where they
                        // are in the wrapper declaring them.
                        debug_assert_eq!((&(*c).upvalues).len(), f.upvalues.len());
                        debug_assert_eq!(c.live().lazy.as_ref().map(|l| l.upvalues.len()), Some(f.upvalues.len()));
                        let before = c.live().footprint();
                        (*c).bytecode = bytecode;
                        (*c).nregs = f.nregs;
                        (*c).ics = Default::default();
                        (*c).ic_names = ic_names.into_boxed_slice();
                        (*c).define_ics = f.defines.into_boxed_slice();
                        (*c).constants = constants;
                        (*c).handlers = f.handlers.into_boxed_slice();
                        (*c).compound_keys = f.compound_keys.into_boxed_slice();
                        (*c).arguments_escape = f.arguments_escape;
                        (*c).simple_parameters = f.simple_parameters;
                        (*c).frame_args = scan.frame_args;
                        (*c).forwards_args = scan.forwards_args;
                        (*c).uses_callee = scan.uses_callee;
                        (*c).interpreted = interpreted;
                        (*c).catches_only = catches_only;
                        c.live().calls_left.set(calls_left);
                        c.live().runtime_calls_left.set(runtime_calls_left);
                        (*c).osr_enabled = osr_enabled;
                        c.live().loop_budget.set(loop_budget);
                        c.live().osr_remaining.set(osr_remaining);
                        c.live().cold_looks.set(cold_looks);
                        (*c).lazy = None;
                        crate::gc::code_bytes(c.live().footprint().saturating_sub(before));
                    }
                    return into;
                }
                self.add_code(Code {
                    name: f.name,
                    line: f.line,
                    col: f.col,
                    bytecode,
                    strict: f.strict,
                    simple_parameters: f.simple_parameters,
                    nparams: f.nparams,
                    length: f.length,
                    kind: f.kind,
                    uses_new_target,
                    uses_callee: scan.uses_callee,
                    frame_args: scan.frame_args,
                    forwards_args: scan.forwards_args,
                    text: f.text.clone(),
                    nregs: f.nregs,
                    ics: Default::default(),
                    ic_names: ic_names.into_boxed_slice(),
                    define_ics: f.defines.into_boxed_slice(),
                    closures: Vec::new(),
                    constants,
                    handlers: f.handlers.into_boxed_slice(),
                    compound_keys: f.compound_keys.into_boxed_slice(),
                    upvalues: f.upvalues.into_boxed_slice(),
                    interpreted,
                    catches_only,
                    field_deps: Cell::new(0),
                    ic_misses: Cell::new(0),
                    native: None,
                    host: None,
                    host_data: None,
                    constructs: false,
                    reads_only: false,
                    html_dda: false,
                    leaf: false,
                    leaf_this: 0,
                    alloc_this: 0,
                    arguments_escape: f.arguments_escape,
                    ctor_capacity: Cell::new(MAX_INLINE_CAPACITY),
                    ctor_shape: Cell::new(std::ptr::null()),
                    ctor_settled: Cell::new(false),
                    ctor_result: Cell::new(std::ptr::null()),
                    ctor_proto: Cell::new(0),
                    ctor_shared: Cell::new(false),
                    jit: RefCell::new(None),
                    ret_hint: Cell::new(crate::jit::Ty::Any),
                    calls_interpret: Cell::new(false),
                    closures_made: Cell::new(0),
                    upvalues_folded: Cell::new(false),
                    calls_left: Cell::new(calls_left),
                    runtime_calls_left: Cell::new(runtime_calls_left),
                    osr_enabled,
                    loop_budget: Cell::new(loop_budget),
                    osr_remaining: Cell::new(osr_remaining),
                    cold_looks: Cell::new(cold_looks),
                    mark: crate::gc::code_epoch().into(),
                    pinned: Cell::new(false),
                    lazy: f.lazy.map(Box::new),
                    realm: self.realm,
                })
            })
            .collect();
        for (nested, &c) in closures.into_iter().zip(&codes) {
            let closures = nested.iter().map(|&i| codes[i]).collect();
            unsafe { (*c.cast_mut()).closures = closures };
        }
        codes
    }

    /// Load and run `module`; returns its completion value. Its bytecode
    /// is run unchecked, which [`Checked`](crate::asm::Checked) makes safe.
    ///
    /// The [`Local`] it returns, and those the host has from the VM
    /// otherwise, are valid only until the next run (or
    /// [`Vm::run_module`], or an operation that may run JavaScript: a
    /// getter [`Local::get`] reads, a function [`Local::call_other`]
    /// calls) begins: no collection runs between them, but one in them
    /// frees the cells nothing in the VM refers to and moves others. A
    /// value kept past it is held as a [`Global`], which the collector
    /// keeps and updates. The VM's operations, [`display`] and
    /// [`Global::new`] refuse (panic on) a `Local` kept longer, by its
    /// tag (#359; see [`Local`]). (Natives are the VM's own: the host
    /// registers none, and the raw [`Value`]s they are given never leave
    /// the VM.)
    ///
    /// A panic unwinding out of the run (the heap limit's, `CLOISON_HEAP_
    /// LIMIT`, under an embedder's `catch_unwind`) leaves the VM as between
    /// runs (see `RunState`), to run again, unless it unwound out of a
    /// collection: the VM is then [`poisoned`](Vm::poisoned), its runs and
    /// operations failing. With the JIT on, a panic in a runtime call that
    /// compiled code made is kept till the code has left (the copied
    /// stencils have no unwind tables), then unwinds the same: the code
    /// leaves at once, without using what the call would have given (no
    /// store, no call, no return of a value made from it), and no such
    /// call aborts the process, a compiled regular expression's included
    /// (see `jit::unwinding`).
    ///
    /// The VM may move between runs: the code the JIT made for it where it
    /// was is dropped as the next run starts (see `Vm::rehome`), and its
    /// functions compile again. A VM moved before every run compiles
    /// everything again each time: keep it in one place (a `Box`) if it
    /// runs often; [`Vm::jit_rehomes`] counts those drops. It may not
    /// move during a run: a native that swaps or replaces the VM it is
    /// given (`std::mem::swap`, `replace`, `take`) aborts the process,
    /// at once if the running VM is dropped (see `Drop for Vm`), else as
    /// the native returns (#357).
    pub fn run(&mut self, module: &crate::asm::Checked) -> Result<Local> {
        self.run_owned(module.clone())
    }

    /// [`Vm::run`] of a module run once: loaded as it is, not a copy of it
    /// (what the caller kept through the run otherwise: 34 MB of the
    /// siyuan app's peak, for 6 MB of source). What the load freed, and
    /// the front end before it if the caller dropped the source, then
    /// goes back to the system (see [`release_freed`]).
    pub fn run_owned(&mut self, module: crate::asm::Checked) -> Result<Local> {
        let v = self.host_op(|vm| vm.run_script(module, true))?;
        Ok(self.local(v))
    }

    /// [`Vm::run`] with the promise jobs the script queued run, but not
    /// the event loop: an agent's script, whose event loop is the agent's
    /// own, taking broadcasts while its async waiters settle (see
    /// `agent`).
    pub(crate) fn run_jobs_only(&mut self, module: &crate::asm::Checked) -> Result<()> {
        self.host_op(|vm| vm.run_script(module.clone(), false)).map(|_| ())
    }

    /// [`Vm::run`], its value raw: the unit tests'.
    #[cfg(test)]
    pub(crate) fn run_raw(&mut self, module: &crate::asm::Checked) -> Result<Value> {
        self.run(module).map(Local::value)
    }

    /// [`Vm::run_owned`], its value raw.
    fn run_script(&mut self, module: crate::asm::Checked, event_loop: bool) -> Result<Value> {
        self.usable()?;
        self.poll_interrupt()?;
        let _running = crate::interp::Running::new(self);
        let here = 0u8;
        let entered = RunState::new(self, &raw const here as usize);
        // (Through `entered`'s pointer from here: its drop writes through
        // it.)
        let vm = unsafe { &mut *entered.vm };
        // `declare_script` may invoke host traps on an exotic global, which
        // need a non-null `native_top` and active native stack scan.
        let saved_top = vm.native_top;
        if saved_top.is_null() {
            vm.native_top = vm.stack.as_mut_ptr();
        }
        let dr = vm.declare_script(&module);
        vm.native_top = saved_top;
        let annex_b_skipped = match dr {
            Ok(s) => s,
            Err(e) => return vm.no_pending_error(Err(e)),
        };
        let big = module.functions.len() >= RELEASE_FUNCTIONS;
        let code = vm.load(module.into_inner());
        if big {
            release_freed();
        }
        let r = vm.with_exotic_annex_b_skipped(annex_b_skipped, |vm| unsafe { crate::interp::run_script(vm, code) });
        // The script done, the promise jobs it queued run (and theirs),
        // and the outermost's event loop until no async waiter is left.
        // A run inside a run queues them for the outer one instead: its
        // caller is suspended below, so a job running here would run
        // before the JavaScript that queued it had finished (found by
        // review on 2026-12-15).
        let r = r.and_then(|v| if vm.can_checkpoint() { vm.jobs_keeping(v, event_loop) } else { Ok(v) });
        vm.no_pending_error(r)
    }

    /// Whether a panic unwound out of a collection (see [`Vm::run`]), or
    /// the collector's marker thread panicked (#224): the heap is half
    /// collected (marked, or evacuated and its references not all brought
    /// up to date), and the VM's runs and the host operations that enter
    /// it fail. Dropping it is all that is left. (The run the marker
    /// panicked in runs on, collecting no more, and fails as it ends:
    /// compiled code has no way out for it, see `jit`'s runtime calls.)
    pub fn poisoned(&self) -> bool {
        self.heap.gc.unfinished || self.marker_panic().is_some()
    }

    /// An error if the VM is [`poisoned`](Vm::poisoned).
    fn check_poisoned(&self) -> Result<()> {
        if let Some(e) = self.marker_panic() {
            return Err(Error(
                format!("Error: the VM is poisoned: the collector's marker thread panicked: {e}"),
                None,
                0,
            ));
        }
        if self.poisoned() {
            return Err(Error("Error: the VM is poisoned: a panic unwound out of a collection".into(), None, 0));
        }
        Ok(())
    }

    /// An error if the VM is terminated or [`poisoned`](Vm::poisoned).
    fn usable(&self) -> Result<()> {
        if self.terminating {
            return Err(Error::termination());
        }
        self.check_poisoned()
    }

    /// `r`, or the error a conversion or a string past the longest left
    /// pending if nothing threw it (which would be a bug: see
    /// `conv_error`), so it doesn't go off in the next run.
    fn no_pending_error<T>(&mut self, r: Result<T>) -> Result<T> {
        let r = if self.conv_thrown {
            let e = self.take_conv_error();
            r.and(Err(e))
        } else {
            r
        };
        // (The marker panicked during the run: see `poisoned`.)
        self.usable().and(r)
    }

    /// Run `f` from the host, as `run` runs a script (then the event
    /// loop).
    #[cfg(test)]
    pub(crate) fn enter(&mut self, f: impl FnOnce(&mut Vm) -> Result<Value>) -> Result<Value> {
        self.enter_then(true, f)
    }

    /// Run `f` from the host, then the promise jobs it queued, and the
    /// event loop if `event_loop`: an agent's broadcast callback, and its
    /// async waiters settled (see `agent`).
    pub(crate) fn enter_then(&mut self, event_loop: bool, f: impl FnOnce(&mut Vm) -> Result<Value>) -> Result<Value> {
        self.usable()?;
        self.poll_interrupt()?;
        let _running = crate::interp::Running::new(self);
        let here = 0u8;
        let entered = RunState::new(self, &raw const here as usize);
        let vm = unsafe { &mut *entered.vm };
        let r = vm.handle_scope(|vm| {
            let saved = vm.native_top;
            vm.native_top = vm.stack.as_mut_ptr();
            let r = f(vm);
            vm.native_top = saved;
            r
        });
        // (As a run's, and for the same reason: see `run_script`.)
        let r = r.and_then(|v| if vm.can_checkpoint() { vm.jobs_keeping(v, event_loop) } else { Ok(v) });
        vm.no_pending_error(r)
    }

    /// Whether no execution of JavaScript is suspended below this point
    /// (`Vm::in_js`): a promise job is a checkpoint of JavaScript
    /// having finished, not of a host callback's nested run having
    /// finished, whose caller is suspended in the frames below and has
    /// its own job to end.
    ///
    /// The count, not the VM stack's free top: a host operation's
    /// arguments go on the stack too (`interp::with_args_on_stack`), and
    /// reading the top made a nested run's jobs wait for an outer run
    /// that doesn't exist when the host called the callback itself with
    /// an argument, and run where it called it with none.
    fn js_finished(&self) -> bool {
        !self.in_js
    }

    /// Whether execution is at a job boundary: no JavaScript is suspended
    /// below ([`Vm::js_finished`]) and no checkpoint is running already
    /// ([`Vm::draining_jobs`]), the two apart because a job runs a native of
    /// the host's with no JavaScript below it, where the first says yes and
    /// the second no.
    fn at_job_boundary(&self) -> bool {
        self.js_finished() && !self.draining_jobs
    }

    /// Whether an automatic microtask checkpoint may run here: execution is
    /// at a job boundary ([`Vm::at_job_boundary`]) and the policy allows
    /// automatic draining ([`JobPolicy::Automatic`]).
    fn can_checkpoint(&self) -> bool {
        self.at_job_boundary() && self.job_policy == JobPolicy::Automatic
    }

    /// After the outermost run's value `v`, the jobs it queued
    /// (`event_loop`: and the event loop), `v` rooted meanwhile and read
    /// back from its handle: the run's frame is above the native stack's
    /// base (`RunState::new`'s `here`), so no word of it pins `v`, which a
    /// collection may move.
    ///
    /// Only the outermost run's, and not one inside a job (see
    /// [`Vm::can_checkpoint`]).
    fn jobs_keeping(&mut self, v: Value, event_loop: bool) -> Result<Value> {
        let at = self.handles.len();
        let _held = self.root_scope(&[v]);
        if event_loop { self.run_event_loop() } else { self.run_jobs() }?;
        Ok(self.handles[at])
    }

    /// Whether `Atomics.wait` may block (test262's `CanBlockIsTrue`, the
    /// default; `CanBlockIsFalse`, as a browser's main thread).
    pub fn set_can_block(&mut self, on: bool) {
        self.can_block = on;
    }

    /// The script's file: its `import()`s resolve from its directory.
    pub fn set_script_path(&mut self, path: &str) {
        self.modules.script_path = Some(path.to_string());
    }

    /// Hand module resolution and reading to `loader`, for every module
    /// loaded from now on: what a host that fetches its own modules
    /// installs. Without one the engine resolves a specifier against
    /// the referrer's directory and reads the filesystem, which is what
    /// the shell wants and what every module test exercises.
    ///
    /// A module already loaded stays loaded: the graph is keyed by the
    /// key it was loaded under, so installing a loader does not reload
    /// anything.
    pub fn set_module_loader(&mut self, loader: std::rc::Rc<dyn ModuleLoader>) {
        self.modules.loader = Some(loader);
    }

    /// Run module `path` (see `module`) and the modules it imports, then
    /// the promise jobs queued. Fails with an early error (a syntax error,
    /// an import that can't be resolved), or what its evaluation threw.
    pub fn run_module(&mut self, path: &str) -> std::result::Result<(), ModuleError> {
        self.host_enter();
        match self.run_main_module(path) {
            Err(ModuleError::Thrown(e)) => Err(ModuleError::Thrown(self.host_leave::<()>(Err(e)).unwrap_err())),
            r => r,
        }
    }

    /// [`Vm::run_module`], within the VM.
    fn run_main_module(&mut self, path: &str) -> std::result::Result<(), ModuleError> {
        self.usable().map_err(ModuleError::Thrown)?;
        self.poll_interrupt().map_err(ModuleError::Thrown)?;
        let _running = crate::interp::Running::new(self);
        let here = 0u8;
        let entered = RunState::new(self, &raw const here as usize);
        let outer = entered.outer;
        let vm = unsafe { &mut *entered.vm };
        let r = vm.handle_scope(|vm| {
            let saved = vm.native_top;
            vm.native_top = vm.stack.as_mut_ptr();
            let r = crate::module::run_main(vm, path);
            vm.native_top = saved;
            match r {
                Ok(p) => {
                    vm.handles.push(p);
                    if vm.can_checkpoint() {
                        if outer { vm.run_event_loop() } else { vm.run_jobs() }.map_err(ModuleError::Thrown)?;
                    }
                    match crate::promise::state(p) {
                        (2, v) => Err(ModuleError::Thrown(Error::thrown(v))),
                        _ => Ok(()),
                    }
                }
                Err(Ok(m)) => Err(ModuleError::Early(m)),
                Err(Err(e)) => Err(ModuleError::Thrown(e)),
            }
        });
        match vm.no_pending_error(Ok(())) {
            Ok(()) => r,
            Err(e) => r.and(Err(ModuleError::Thrown(e))),
        }
    }

    /// Select automatic checkpoints or leave jobs for explicit host execution.
    /// Changing policy does not itself execute jobs.
    pub fn set_job_policy(&mut self, policy: JobPolicy) {
        self.job_policy = policy;
    }

    /// The current checkpoint policy.
    pub fn job_policy(&self) -> JobPolicy {
        self.job_policy
    }

    /// Whether jobs are queued or ready `Atomics.waitAsync` waiters are
    /// waiting to settle (excludes outstanding [`JobToken`]s).
    /// Returns `false` if the VM is [`poisoned`](Vm::poisoned) or
    /// [`terminated`](Vm::terminated).
    pub fn jobs_pending(&self) -> bool {
        if self.poisoned() || self.terminated() {
            return false;
        }
        crate::promise::jobs_pending(self) || crate::shared::has_ready_waiters(self)
    }

    /// Enqueue a callable with no arguments in the shared FIFO queue.
    pub fn enqueue_host_job(&mut self, callback: Local) -> Result<()> {
        assert_eq!(self.heap.gc.in_finalize, 0, "VM operation inside a host finalizer");
        self.usable()?;
        let callback = self.host_value(callback, "Vm::enqueue_host_job");
        self.host_op(|vm| {
            if vm.running() {
                crate::promise::enqueue_host(vm, callback)
            } else {
                vm.host(&[callback], &[], |vm| crate::promise::enqueue_host(vm, callback))
            }
        })
    }

    /// Hand the incumbent global to `host`, asked once for every job the
    /// engine makes from now on: what a host that owns the queue installs
    /// alongside [`Vm::set_job_policy`].
    ///
    /// It is asked when the job is *made*, not when it runs: for a promise
    /// reaction that is where `then` or `await` created the reaction, as
    /// HostMakeJobCallback has it, and the answer is carried on the
    /// reaction until the promise settles. Every other job -- a
    /// `PromiseResolveThenableJob`, one the host enqueued -- is made where
    /// it is queued, so it is asked there. [`Vm::job_incumbent_global`]
    /// reads the answer back off a dequeued job.
    ///
    /// Installing a host therefore puts a callback of the host's in the
    /// middle of every `then`, `await` and thenable resolution, and a
    /// callback's values end when it returns: so from here on, making a
    /// job ends the life of the bare [`Local`]s outstanding at that
    /// moment, wherever in a run it happens, and un-vouches an error the
    /// host kept. What must outlive it is a `Global` or a handle scope's
    /// value, which a collection rewrites in place.
    pub fn set_job_host(&mut self, host: std::rc::Rc<dyn JobHost>) {
        self.job_host = Some(host);
    }

    /// The host to ask for a job's incumbent global, if one is installed
    /// (see [`promise::incumbent`], which asks it and ends the life of
    /// what it made).
    pub(crate) fn job_host(&self) -> Option<std::rc::Rc<dyn JobHost>> {
        // (None in the common case, where the clone is the same branch.)
        self.job_host.clone()
    }

    /// The incumbent global the host gave for `token`'s job when the job
    /// was made, if it gave one (`MaybeGetHostDefinedDataFromJSMicroTask`).
    /// `None` without a [`JobHost`], for a job made before one was
    /// installed, for a host that answered `None`, and for one that
    /// answered with a `Global` of something that is not an object.
    ///
    /// Panics if `token` belongs to another VM.
    pub fn job_incumbent_global(&mut self, token: &JobToken) -> Option<Local> {
        assert_eq!(self.heap.gc.in_finalize, 0, "VM operation inside a host finalizer");
        assert!(token.is_of(self), "Vm::job_incumbent_global: a job token of another VM");
        // (As [`Vm::job_promise`]: a poisoned VM answers nothing.)
        if self.poisoned() {
            return None;
        }
        let g = crate::promise::job_incumbent(&token.values())?;
        Some(self.local(g))
    }

    /// Remove the next job without executing it. Its roots survive subsequent runs.
    /// Dropping the returned [`JobToken`] abandons the job, so any promise waiting
    /// on it will never settle. Returns `None` if the queue is empty, if the VM is
    /// [`poisoned`](Vm::poisoned) or [`terminated`](Vm::terminated), or while
    /// JavaScript or another checkpoint is running.
    pub fn dequeue_job(&mut self) -> Option<JobToken> {
        assert_eq!(self.heap.gc.in_finalize, 0, "VM operation inside a host finalizer");
        if self.poisoned() || self.terminated() || !self.at_job_boundary() {
            return None;
        }
        if crate::shared::has_ready_waiters(self) && self.poll_ready_waiters().is_err() {
            return None;
        }
        crate::promise::dequeue(self).map(|record| JobToken::from_record(&self.globals, record))
    }

    /// The object `token`'s job will settle, if it has one: a promise
    /// reaction's and a thenable job's capability promise, and `None` for
    /// a job the host enqueued or for an `await`'s reaction, which
    /// resumes a coroutine and settles no promise of its own. A host asks
    /// this of a queued job to attribute it to the promise it belongs to
    /// (`MaybeGetPromiseFromJSMicroTask`).
    ///
    /// **Any object, not necessarily a promise.** A `Symbol.species`
    /// constructor may return an ordinary object, which
    /// NewPromiseCapability accepts, so `p.then(f)` can hand back -- and
    /// this can report -- a plain object. That is the object a host
    /// attributing the job by identity wants, and it is what the QuickJS
    /// shim reports too; a host that needs a real promise checks the
    /// class of what it gets.
    ///
    /// Panics if `token` belongs to another VM, as reading a value of one
    /// VM through another would answer about an unrelated cell.
    ///
    /// The value is read from the slots the token roots, so it is the
    /// promise wherever collections have moved it since the job was
    /// dequeued.
    pub fn job_promise(&mut self, token: &JobToken) -> Option<Local> {
        assert_eq!(self.heap.gc.in_finalize, 0, "VM operation inside a host finalizer");
        assert!(token.is_of(self), "Vm::job_promise: a job token of another VM");
        // (A token outlives a collection that failed, and this reads the
        // class out of the cell its words name, which that collection may
        // have left half updated: no answer rather than a wrong one. Not
        // for termination, which leaves every reference right and through
        // which a host still has a teardown to do.)
        if self.poisoned() {
            return None;
        }
        let p = crate::promise::job_promise(token.tag, &token.values())?;
        Some(self.local(p))
    }

    /// Execute exactly one token. Rejects foreign tokens, poisoned VMs, and
    /// nested checkpoints, returning the unconsumed token in
    /// [`RunJobError::Refused`]. Jobs enqueued by it remain pending, even with
    /// automatic policy selected.
    pub fn run_job(&mut self, token: JobToken) -> std::result::Result<(), RunJobError> {
        assert_eq!(self.heap.gc.in_finalize, 0, "VM operation inside a host finalizer");
        if !token.is_of(self) {
            return Err(RunJobError::Refused { token, error: Error::type_error("A job token belongs to another VM") });
        }
        if let Err(error) = self.check_job_entry() {
            return Err(RunJobError::Refused { token, error });
        }
        self.run_checked_job(&token).map_err(RunJobError::Failed)
    }

    /// Execute `token` after verifying VM ownership and [`Vm::check_job_entry`].
    fn run_checked_job(&mut self, token: &JobToken) -> Result<()> {
        self.host_op(|vm| vm.run_job_inner(token))
    }

    /// Enter a job-level execution frame (`Running` + `RunState`) and invoke
    /// `f` strictly below `RunState::new`'s `stack_base` (`here`).
    fn run_entered<T>(&mut self, f: impl FnOnce(&mut Vm) -> Result<T>) -> Result<T> {
        let _running = crate::interp::Running::new(self);
        let here = 0u8;
        let entered = RunState::new(self, &raw const here as usize);
        // SAFETY: `entered` owns this entry and restores its state on return or unwind.
        let vm = unsafe { &mut *entered.vm };
        let r = Self::call_below_stack_base(vm, f);
        vm.no_pending_error(r)
    }

    #[inline(never)]
    fn call_below_stack_base<T>(vm: &mut Vm, f: impl FnOnce(&mut Vm) -> Result<T>) -> Result<T> {
        f(vm)
    }

    /// [`Vm::run_job`], within the VM.
    fn run_job_inner(&mut self, token: &JobToken) -> Result<()> {
        self.poll_interrupt()?;
        self.run_entered(|vm| vm.run_token_below(token))
    }

    /// Run `token`'s record in a frame strictly below `RunState::new`'s
    /// `stack_base` (`here`), so the conservative stack scan covers the copied
    /// record under `pin` mode (matching `promise::run_jobs`), while `token`'s
    /// `Global`s keep every word rooted under `drop` mode and evacuation stays
    /// enabled for the rest of the heap.
    #[inline(never)]
    fn run_token_below(&mut self, token: &JobToken) -> Result<()> {
        self.kept_alive.clear();
        let record = token.record();
        self.draining(|vm| crate::promise::run_record(vm, &record))
    }

    /// Move any ready `Atomics.waitAsync` waiters into the promise job queue.
    /// Caller must be at a job boundary with a usable (non-poisoned) VM.
    fn poll_ready_waiters(&mut self) -> Result<()> {
        if !crate::shared::has_ready_waiters(self) {
            return Ok(());
        }
        self.host_op(|vm| vm.run_entered(|vm| vm.draining(crate::shared::poll).map(|_| ())))
    }

    fn check_job_entry(&self) -> Result<()> {
        assert_eq!(self.heap.gc.in_finalize, 0, "VM operation inside a host finalizer");
        self.usable()?;
        if !self.at_job_boundary() {
            return Err(Error::type_error("A checkpoint cannot run during JavaScript or another checkpoint"));
        }
        Ok(())
    }

    /// Run one queued job: false means empty; errors are distinct from empty.
    pub fn run_next_job(&mut self) -> Result<bool> {
        self.check_job_entry()?;
        self.poll_interrupt()?;
        self.poll_ready_waiters()?;
        match crate::promise::dequeue(self).map(|record| JobToken::from_record(&self.globals, record)) {
            Some(token) => self.run_checked_job(&token).map(|()| true),
            None => Ok(false),
        }
    }

    /// Drain queued jobs and jobs they enqueue, without waiting for external events.
    pub fn checkpoint(&mut self) -> Result<()> {
        while self.run_next_job()? {}
        Ok(())
    }

    /// Run the promise jobs queued (see `promise::run_jobs`).
    fn run_jobs(&mut self) -> Result<()> {
        self.usable()?;
        self.poll_interrupt()?;
        self.draining(crate::promise::run_jobs)
    }

    /// Run `f`, a microtask checkpoint's work (the promise jobs, and the
    /// poll that settles the async waiters' promises): its frames from
    /// the VM stack's free top, and no checkpoint of its own under it
    /// (see [`Vm::draining_jobs`]).
    ///
    /// The free top is the stack's base between runs, and above a host
    /// operation's arguments where one of those called the callback whose
    /// run queued these jobs. Not the base itself, which would be the
    /// arguments' own words (found by review on 2026-12-15, for the poll
    /// as well as the jobs). Both put back as they were: a panic
    /// unwinding out of a job leaves them to `RunState`.
    fn draining<T>(&mut self, f: impl FnOnce(&mut Vm) -> Result<T>) -> Result<T> {
        let saved = self.native_top;
        self.native_top = if saved.is_null() { self.stack.as_mut_ptr() } else { saved };
        let was = std::mem::replace(&mut self.draining_jobs, true);
        let r = f(self);
        (self.native_top, self.draining_jobs) = (saved, was);
        r
    }

    /// Run the promise jobs queued, then wait for the async waiters
    /// (`Atomics.waitAsync`'s) to be notified or time out, running the
    /// jobs their promises queue, until none is left that may still be
    /// (see `shared::settling`).
    pub(crate) fn run_event_loop(&mut self) -> Result<()> {
        loop {
            self.run_jobs()?;
            if !crate::shared::settling(self) {
                return Ok(());
            }
            crate::shared::idle(self);
            self.draining(crate::shared::poll)?;
        }
    }

    /// Run `f` with `vs` rooted (in `vm.handles`) while it runs: the Rust
    /// locals a native holds across a call into JS, kept alive (not
    /// updated: what moves is pinned by the native stack's words, so no
    /// `unmovable`). Precise Rust roots, the cheap way.
    #[inline(always)]
    pub(crate) fn rooted<T>(&mut self, vs: &[Value], f: impl FnOnce(&mut Vm) -> T) -> T {
        let _scope = self.root_scope(vs);
        f(self)
    }

    /// `vs` rooted (in `vm.handles`, as [`Vm::rooted`]) until the scope
    /// returned drops: the end of the block holding it, for a native's
    /// values rooted for the rest of its body.
    #[inline(always)]
    pub(crate) fn root_scope(&mut self, vs: &[Value]) -> RootScope {
        let depth = self.handles.len();
        self.handles.extend_from_slice(vs);
        RootScope { vm: self, depth }
    }

    /// Run `f` with the values `vm.handles` gets meanwhile rooted: Rust
    /// code that keeps values in a heap container (a `Vec`) across a call
    /// into JS pushes them there. (Left on return or unwinding: a native's
    /// `catch_unwind` may catch a panic in `f`, and its run go on.)
    pub(crate) fn handle_scope<T>(&mut self, f: impl FnOnce(&mut Vm) -> T) -> T {
        /// The scope, closed as it drops.
        struct Scope {
            vm: *mut Vm,
            depth: usize,
        }
        impl Drop for Scope {
            fn drop(&mut self) {
                let vm = unsafe { &mut *self.vm };
                vm.unmovable -= 1;
                vm.handles.truncate(self.depth);
            }
        }
        let scope = Scope { vm: self, depth: self.handles.len() };
        let vm = unsafe { &mut *scope.vm };
        vm.unmovable += 1;
        f(vm)
    }

    /// [`Vm::handle_scope`] with `o` named among the joins in progress
    /// (`Vm::joins`) and rooted, both given back as `f` returns or
    /// unwinds.
    pub(crate) fn joining_scope<T>(&mut self, o: Value, f: impl FnOnce(&mut Vm) -> T) -> T {
        /// The mark, taken off as it drops.
        struct Joined(*mut Vm);
        impl Drop for Joined {
            fn drop(&mut self) {
                // SAFETY: the VM this was made from, borrowed by the
                // closure this outlives (as `handle_scope`'s own scope).
                unsafe { &mut *self.0 }.joins.pop();
            }
        }
        self.handle_scope(|vm| {
            // (Rooted here as well: `joins` keeps no cell alive.)
            vm.handles.push(o);
            vm.joins.push(o);
            let p: *mut Vm = vm;
            let _joined = Joined(p);
            f(vm)
        })
    }

    /// The cells the VM refers to itself: the global object, the builtins'
    /// prototypes and functions, `single_chars`, a pending error's value
    /// (a conversion's too), the key cache's objects and converted keys.
    pub(crate) fn named_roots(&self) -> Vec<Value> {
        let mut v: Vec<Value> = [
            self.global,
            self.object_prototype,
            self.function_prototype,
            self.array_prototype,
            self.string_prototype,
            self.missing_holder,
            self.function_call_fn,
            self.function_apply_fn,
            self.array_fn,
            self.date_prototype,
            self.number_prototype,
            self.bigint_prototype,
            self.regexp_prototype,
            self.boolean_prototype,
            self.array_buffer_prototype,
            self.shared_atomics,
            self.regexp_constructor,
            self.array_push_fn,
            self.array_pop_fn,
            self.get_named_via_fn,
            self.typed_array_prototype,
        ]
        .into_iter()
        .chain(self.typed_prototypes.iter().map(|o| o.ptr()))
        .chain(self.typed_constructors.iter().map(|o| o.ptr()))
        .chain(self.collection_prototypes.iter().map(|o| o.ptr()))
        .chain(self.promise_roots.iter().copied())
        .chain(self.iterator_roots.iter().map(|o| o.ptr()))
        .chain(self.symbol_roots.iter().map(|o| o.ptr()))
        .chain(std::iter::once(self.thrower))
        .chain(self.mapped_args.iter().map(|m| m.o))
        .chain(self.mapped_args.iter().map(|m| m.scope.0))
        .chain(std::iter::once(self.eval_function))
        .chain(self.error_prototypes.iter().map(|o| o.ptr()))
        .chain(self.shadow_roots.iter().map(|o| o.ptr()))
        .chain(self.intl_roots.iter().copied())
        .chain(self.bound_fns.iter().copied())
        .filter(|o| !o.is_null())
        .map(object_value)
        .collect();
        v.push(self.from_async_helper);
        v.extend_from_slice(&self.dispose_roots);
        v.extend(self.modules.roots());
        v.extend(self.shared.roots());
        v.extend([self.legacy_match.0, self.legacy_input].into_iter().filter(|v| v.is_cell()));
        v.extend(self.agent.roots());
        v.extend(self.temporal.roots());
        v.extend_from_slice(&self.single_chars);
        crate::realm::current_trace(self, &mut v);
        for r in &self.realms {
            r.trace(&mut v);
        }
        if !self.job_queue.is_null() {
            v.push(object_value(self.job_queue));
        }
        // (A conversion's error too: what keeps it until the operation
        // converting throws it is that conversions stop at the first that
        // throws, which nothing checks.)
        for Error(_, e, _) in self.error.iter().chain(&self.conv_error) {
            v.extend(e.filter(|v| v.is_cell()));
        }
        for &(k, c, _, _) in &self.key_cache {
            v.extend([k, c].into_iter().filter(|v| v.is_cell()));
        }
        v
    }

    /// [`Vm::named_roots`] as slots (see `gc::Root`), field by field.
    pub(crate) fn named_root_slots(&mut self, f: &mut dyn FnMut(crate::gc::Root)) {
        use crate::gc::Root;
        for o in [
            &mut self.global,
            &mut self.object_prototype,
            &mut self.function_prototype,
            &mut self.array_prototype,
            &mut self.string_prototype,
            &mut self.missing_holder,
            &mut self.function_call_fn,
            &mut self.function_apply_fn,
            &mut self.array_fn,
            &mut self.date_prototype,
            &mut self.number_prototype,
            &mut self.bigint_prototype,
            &mut self.regexp_prototype,
            &mut self.boolean_prototype,
            &mut self.array_buffer_prototype,
            &mut self.shared_atomics,
            &mut self.regexp_constructor,
            &mut self.array_push_fn,
            &mut self.array_pop_fn,
            &mut self.get_named_via_fn,
            &mut self.typed_array_prototype,
            &mut self.thrower,
            &mut self.eval_function,
            &mut self.job_queue,
        ] {
            f(Root::Object(o));
        }
        // SAFETY: the slots go to the collector, which writes there only
        // where a cell moved.
        let obj_slots = |v| unsafe { crate::object::obj_slots(v) };
        for v in [
            obj_slots(&mut self.typed_prototypes),
            obj_slots(&mut self.typed_constructors),
            obj_slots(&mut self.collection_prototypes),
            &mut self.promise_roots[..],
            obj_slots(&mut self.iterator_roots),
            obj_slots(&mut self.symbol_roots),
            obj_slots(&mut self.error_prototypes),
            obj_slots(&mut self.shadow_roots),
            &mut self.intl_roots[..],
            &mut self.bound_fns[..],
        ] {
            for o in v {
                f(Root::Object(o));
            }
        }
        for m in &mut self.mapped_args {
            f(Root::Object(&mut m.o));
            f(Root::Object(&mut m.scope.0));
        }
        for v in [&mut self.from_async_helper, &mut self.legacy_match.0, &mut self.legacy_input] {
            f(Root::Value(v));
        }
        for v in self.dispose_roots.iter_mut().chain(self.single_chars.iter_mut()) {
            f(Root::Value(v));
        }
        self.modules.root_slots(f);
        self.shared.root_slots(f);
        self.agent.root_slots(f);
        self.temporal.root_slots(f);
        crate::realm::current_slots(self, f);
        for r in &mut self.realms {
            r.slots(f);
        }
        for Error(_, e, _) in self.error.iter_mut().chain(&mut self.conv_error) {
            if let Some(e) = e {
                f(Root::Value(e));
            }
        }
        for (k, c, _, _) in &mut self.key_cache {
            f(Root::Value(k));
            f(Root::Value(c));
        }
    }

    /// Every shape.
    pub(crate) fn shapes(&self) -> impl Iterator<Item = &Shape> {
        self.shapes.iter().map(|s| &**s)
    }

    /// Every function's code.
    pub(crate) fn codes(&self) -> impl Iterator<Item = &Code> {
        self.codes.iter().map(|c| &**c)
    }

    /// Forget what the lookup, megamorphic and typed `length` tables
    /// hold: prototypes, and their slots' addresses, which a collection
    /// moving cells may have moved (`gc::Evacuation`). (Not by a new
    /// prototype epoch: that drops every compiled version, the CPU time to
    /// compile them again sass's 49% more.) The megamorphic table's first
    /// entry is the prototype epoch's address, which compiled code reads.
    pub(crate) fn forget_lookups(&mut self) {
        for e in self.lookups.iter() {
            e.set(LookupEntry::EMPTY);
        }
        for e in self.megas[1..].iter_mut() {
            *e = MegaEntry::EMPTY;
        }
        // (Their holders: prototypes, which may have moved, #329.)
        self.typed_lengths = [TypedLength::EMPTY; TYPED_LENGTHS];
    }

    /// Cells the VM's tables key by address (the root shapes' prototypes,
    /// regexp literals' sources and flags, the key cache's objects and
    /// keys), which a collection moving cells pins (`gc::Evacuation`).
    pub(crate) fn address_keyed_cells(&self, f: &mut dyn FnMut(u64)) {
        for &(_, _, p, _) in self.roots.keys() {
            f(p);
        }
        for &(a, b) in self.regexp_literals.keys() {
            f(a);
            f(b);
        }
        for &(k, c, _, _) in &self.key_cache {
            f(k.to_bits());
            f(c.to_bits());
        }
    }

    /// After a full marking: forget the tagged templates whose codes are all
    /// freed and whose arrays it didn't find (`live`: a cell found).
    pub(crate) fn prune_templates(&mut self, live: impl Fn(*mut Object) -> bool) {
        // (A pointer: the cell may be dead, which an `Obj` never is.)
        self.template_cache.retain(|_, (o, codes)| !codes.is_empty() || live(*o));
    }

    /// The string constants' slots.
    /// After a full marking: forget the strings it didn't find (#33: each
    /// key `for-in`, `Object.keys` and the like made a string of stayed,
    /// a root of every marking). `live`: a cell found.
    pub(crate) fn prune_strings(&mut self, live: impl Fn(Value) -> bool) {
        self.strings.retain(|_, v| live(*v));
        for v in &mut self.atom_strings {
            if *v != Value::EMPTY && !live(*v) {
                *v = Value::EMPTY;
            }
        }
        // `typeof`'s copies of them too: a name freed would be given again
        // (its cell another string's by then).
        for t in &mut self.type_names {
            if t.is_some_and(|v| !live(v)) {
                *t = None;
            }
        }
    }

    pub(crate) fn string_constant_slots(&mut self) -> impl Iterator<Item = &mut Value> {
        self.strings.values_mut().chain(self.atom_strings.iter_mut())
    }

    /// `Symbol.for`'s symbols, roots for as long as the agent lives (a
    /// young one is also in the log when registered: see `symbol_for`).
    pub(crate) fn registered_symbols(&self) -> Vec<Value> {
        self.symbol_registry.values().map(|&o| object_value(o)).collect()
    }

    /// Whether functions are compiled warm first, then hot, or hot from
    /// the start (the default; `CLOISON_WARM` set: warm first). See
    /// `jit::Tier`.
    pub fn set_warm_tier(&mut self, on: bool) {
        self.warm_tier = on;
    }

    /// The least code (in bytes) loaded before a full collection looks for
    /// dead code (for tests; see `gc::CODE_MIN`).
    pub fn set_code_room(&mut self, bytes: usize) {
        self.heap.gc.code_min = bytes;
        self.heap.gc.code_room = bytes;
    }

    /// Every collection full, stopping the world, and moving what it can
    /// of every other small block in use, the old copies poisoned, as
    /// `CLOISON_GC_FULL` and `CLOISON_GC_EVACUATE=all` do (for tests;
    /// nothing moves under `CLOISON_GC_NO_NATIVE_ROOTS=drop`).
    pub fn set_gc_evacuate_all(&mut self) {
        self.heap.gc.set_evacuate_all();
    }

    /// Collect every `bytes` allocated, checking references and poisoning
    /// what is freed, as `CLOISON_GC_VERIFY` does (for tests).
    pub fn set_gc_verify(&mut self, bytes: usize) {
        self.heap.gc.verify = bytes;
        self.heap.budget = self.heap.gc.budget();
    }

    /// After every full collection stopping the world, mark again from
    /// the roots' slots and pins alone and panic on a cell the collection
    /// marked that this does not reach, as `CLOISON_GC_SLOTS` does (for
    /// tests, and for a host whose data releases roots of its own: see
    /// `Vm::prune_host_data`).
    pub fn set_gc_slots_check(&mut self) {
        self.heap.gc.set_slots_check();
    }

    /// Every full collection due a concurrent cycle, each moving what it
    /// can of every other small block in use, and checking that no
    /// reference to a cell moved is left, as `CLOISON_GC_CYCLES`,
    /// `CLOISON_GC_EVACUATE=all` and `CLOISON_GC_SLOTS` do (for tests;
    /// nothing moves under `CLOISON_GC_NO_NATIVE_ROOTS=drop`).
    pub fn set_gc_evacuate_cycles(&mut self) {
        self.heap.gc.set_evacuate_cycles();
    }

    /// At a run's start: if the VM moved since the JIT made code for it,
    /// that code is dropped, all of it, and what the JIT keeps for each
    /// function, for them to compile anew here. Compiled code, its call
    /// sites and the JIT's per-function state hold the VM's address and
    /// its fields' (`native_limit`, the heap's bump pointer and collection
    /// count), and would read and write where the VM was (#330). Between
    /// runs no frame runs compiled code, so none is kept for one.
    pub(crate) fn rehome(&mut self) {
        let here: *const Vm = self;
        if self.home == here {
            return;
        }
        if !self.home.is_null() {
            self.unbind_versions();
            // (Between runs nothing borrows a function's JIT state: one
            // skipped would keep the code this drops.)
            for c in self.codes.iter().chain(self.condemned.iter()) {
                drop(c.jit.borrow_mut().take());
            }
            // (Counted where there was code: a VM moved before it compiled
            // anything, out of `Vm::new` say, loses nothing.)
            if !self.jitted.is_empty() {
                self.rehomes += 1;
            }
            self.jitted.clear();
        }
        self.home = here;
    }

    /// Unbind every compiled version's call sites, the retired ones' too:
    /// versions calling each other would outlive the VM, in the JIT's
    /// registry of them, naming its codes' addresses (see `Vm::drop`).
    fn unbind_versions(&mut self) {
        for c in self.codes.iter().chain(self.condemned.iter()) {
            if let Ok(mut j) = c.jit.try_borrow_mut()
                && let Some(j) = j.as_mut()
            {
                j.unbind_targets();
            }
        }
        self.jit_caches.drop_all_retired();
    }

    /// The codes the VM's tables name by address, the JIT's and the field
    /// types' (`jitted`, `field_deps`, `relied_cells`, `through_deps`), that
    /// aren't loaded, or are taken out of use (for tests: what a freed
    /// code left them to read, see `Vm::condemn_codes`).
    pub fn codes_named_but_not_live(&self) -> usize {
        let live = |c: usize| self.code_set.contains(&c);
        self.jitted.iter().filter(|&&c| !live(c as usize)).count()
            + self.field_deps.values().flatten().filter(|&&c| !live(c)).count()
            + self.relied_cells.keys().filter(|&&c| !live(c)).count()
            + self.through_deps.values().flatten().filter(|&&(a, b)| !live(a) || !live(b)).count()
    }

    /// The atoms not freed (for tests: see `Vm::prune_atoms`).
    pub fn atom_count(&self) -> usize {
        self.atoms.iter().filter(|a| a.is_some()).count()
    }

    /// `CLOISON_GC_ATOMS_POISON` for this VM (for tests).
    pub fn set_atoms_poison(&mut self, on: bool) {
        self.atoms_poison = on;
    }

    /// The functions' codes loaded and not freed (for tests).
    pub fn code_count(&self) -> usize {
        self.codes.len() + self.condemned.len()
    }

    /// The named-access sites found megamorphic, of codes not freed (for
    /// tests: see `Vm::forget_megamorphic`).
    pub fn megamorphic_count(&self) -> usize {
        self.megamorphic.len()
    }

    /// Forget the megamorphic sites of the caches of `codes`, which go
    /// (condemned, or a script's released): their addresses are then
    /// other caches', which would be compiled through the runtime as
    /// megamorphic from their first misses.
    pub(crate) fn forget_megamorphic<'c>(&mut self, codes: impl Iterator<Item = &'c Code>) {
        if self.megamorphic.is_empty() {
            return;
        }
        let mut ranges: Vec<(usize, usize)> = codes
            .map(|c| {
                let ics = c.made_ics();
                (ics.as_ptr() as usize, ics.as_ptr() as usize + size_of_val(ics))
            })
            .filter(|&(a, b)| a < b)
            .collect();
        if ranges.is_empty() {
            return;
        }
        ranges.sort_unstable();
        self.megamorphic.retain(|&a| {
            let i = ranges.partition_point(|&(from, _)| from <= a);
            i == 0 || a >= ranges[i - 1].1
        });
    }

    /// The compiled regular expressions kept (for tests: see
    /// `Vm::prune_regexps`).
    pub fn regexp_count(&self) -> usize {
        self.regexps.len()
    }

    /// The entries the weak collections (`WeakMap`s, `WeakSet`s) not yet
    /// found dead hold (for tests of the ephemeron pass).
    pub fn weak_entry_count(&self) -> usize {
        self.weak_tables.iter().map(|&t| crate::collections::live_entries(unsafe { Obj::from_ptr(t) })).sum()
    }

    /// Loop back edges a frame runs in the interpreter before tiering up
    /// into the JIT, and (up to `TIER_CALLS`) calls before a function's
    /// calls enter compiled code; `i64::MAX` disables the JIT.
    pub fn set_tier_back_edges(&mut self, n: i64) {
        self.frame_budget = n.max(1);
        self.tier_calls = if n == i64::MAX { i32::MAX } else { n.clamp(1, TIER_CALLS as i64) as i32 };
    }

    /// How often `function`'s inline caches missed in the interpreter (for
    /// tests).
    pub fn ic_misses(&self, function: &str) -> u32 {
        self.codes.iter().filter(|c| c.name == function).map(|c| c.ic_misses.get()).sum()
    }

    /// How many of `function`'s calls go straight into their callees'
    /// compiled code (for tests).
    pub fn jit_bound_direct_calls(&self, function: &str) -> usize {
        let Some(code) = self.codes.iter().find(|c| c.name == function) else {
            return 0;
        };
        let jit = code.jit.borrow();
        jit.as_ref().map_or(0, |f| f.bound_direct_calls())
    }

    /// The loads of sites compiled code made calls (where the runtime's
    /// path kept leaving at a bytecode getter) that the runtime's path
    /// answered with a function to call: the getter, or the native that
    /// loads (for tests: not a load the site's probe of `Vm::megas`
    /// answered, nor one of a data property).
    pub fn via_loads(&self) -> u64 {
        self.via_loads
    }

    /// `function`'s JIT counters, if it was compiled (for tests): those of
    /// the first function of that name the JIT has state for.
    pub fn jit_stats(&self, function: &str) -> Option<crate::jit::JitStats> {
        self.codes.iter().filter(|c| c.name == function).find_map(|c| c.jit.borrow().as_ref().map(|f| f.stats))
    }

    /// The runs that started with the VM elsewhere than where its code was
    /// compiled, which dropped all of it (see [`Vm::run`]).
    pub fn jit_rehomes(&self) -> u32 {
        self.rehomes
    }

    /// The direct calls' exits so far that left a compiled version retired
    /// during the call, kept until its frame left it (for tests).
    pub fn jit_retired_exits(&self) -> u32 {
        self.jit_caches.retired_exits()
    }

    /// `function`'s current lowering in the JIT, if it has a state there:
    /// its instructions and its tables' bytes (for tests).
    pub fn jit_lowering(&self, function: &str) -> Option<(usize, usize)> {
        let code = self.codes.iter().find(|c| c.name == function && c.native.is_none())?;
        Some(code.jit.borrow().as_ref()?.lowering())
    }

    /// The stencils of `function`'s most recent compiled code, if any (for
    /// tests).
    pub fn jit_stencils(&self, function: &str) -> Option<Vec<String>> {
        // (Not a native of that name, `Set.prototype.add` say.)
        let code = self.codes.iter().find(|c| c.name == function && c.native.is_none())?;
        let jit = code.jit.borrow();
        let names = jit.as_ref()?.last_code()?.stencils().map(String::from).collect();
        Some(names)
    }
}

/// What `load` needs of a function's code in one pass: whether it has a
/// loop ([`Scan::has_loop`]), whether an interpreter fallback needs an
/// ordinary frame ([`Scan::needs_frame`]), and its instruction count (large:
/// see [`ENTRY_COMPILE_SIZE`]).
struct Scan {
    /// Whether calls to a function should enter its compiled code once it is
    /// hot: if it has a loop (whose back-edge budget restarts with each frame,
    /// so a short loop in a function called often never tiers up by itself),
    /// or at least [`ENTRY_COMPILE_SIZE`] instructions ([`Scan::ops`]), or if it
    /// looks recursive (see [`recursive_functions`]): its compiled code can
    /// then call itself, or the functions it recurses through, directly.
    /// Entering compiled code costs a round trip through the driver, which a
    /// small loop-free function doesn't win back; when compiled code calls it,
    /// it is inlined instead. A loop-free one is entered after
    /// [`LOOP_FREE_CALLS`] times as many calls: compiled sooner, its callers'
    /// feedback is still growing and it gets compiled again (91: f and g
    /// three and two times; DeltaBlue's methods).
    has_loop: bool,
    /// A bytecode instruction that the JIT leaves to the interpreter and
    /// whose fallback needs a conventional frame.  Such a function still
    /// compiles at a normal entry or loop, whose frame has that header, but
    /// cannot be inlined or called directly from compiled code.
    needs_frame: bool,
    /// Whether it makes a mapped `arguments` (`CreateMappedArguments`, in
    /// its prologue). While the frame runs, the object's elements are the
    /// parameters' registers, which compiled code entered at a loop keeps
    /// unboxed or in registers of its own: it neither writes them back for
    /// `arguments[0]` to read nor reads back what `arguments[0] = v`
    /// stored (`a++` in a loop, then `arguments[0]`, gave `a` as it was at
    /// the exit). Such a function runs interpreted.
    mapped_arguments: bool,
    /// Whether its prologue has an instruction compiled code exits at:
    /// `CreateRest`, emitted there only, so
    /// run at every call. Such a function runs interpreted, as before
    /// #241: its calls would leave compiled code at once, and with its
    /// calls interpreted, its loops entered compiled at each call cost
    /// more than they win when short (siyuan, its named function
    /// expressions' loops entered 100,000 to 200,000 times each: +8%
    /// instructions).
    prologue_exits: bool,
    /// See [`Code::uses_callee`].
    uses_callee: bool,
    /// See [`Code::frame_args`].
    frame_args: bool,
    /// See [`Code::forwards_args`].
    forwards_args: bool,
    /// Whether it has an `Intrinsic` compiled code exits at (one not of
    /// `intrinsics::runs_compiled`), or a template literal (see `ops`),
    /// not on an error's path. With a loop too, or if small (see
    /// [`INTRINSIC_ENTRY_SIZE`]), its calls are not entered compiled until
    /// a loop tiers up by itself (once compiled, calls enter it). (#125: entered at its calls, Octane CodeLoad's
    /// `extend` and `each`, another copy at each load whose `for … in`
    /// exits at each call, were compiled at each: -22%; -14% again once
    /// cold intrinsics no longer kept functions from being entered, #241.)
    intrinsic: bool,
    ops: usize,
}

impl Scan {
    fn of(f: &crate::asm::FunctionDef) -> Scan {
        let mut s = Scan {
            has_loop: false,
            needs_frame: false,
            mapped_arguments: false,
            prologue_exits: false,
            uses_callee: false,
            frame_args: false,
            forwards_args: false,
            intrinsic: false,
            ops: 0,
        };
        for (op, cold, compiled) in ops(f) {
            s.ops += 1;
            s.frame_args |= matches!(
                op,
                crate::bytecode::Op::CreateArguments
                    | crate::bytecode::Op::CreateMappedArguments
                    | crate::bytecode::Op::CreateRest
                    | crate::bytecode::Op::CallApplyArguments
            );
            s.forwards_args |= op == crate::bytecode::Op::CallApplyArguments;
            s.uses_callee |= op == crate::bytecode::Op::LdaCallee;
            // (An intrinsic on an error's path alone: as if not there; so is
            // an instruction compiled code makes through the runtime.)
            if cold || compiled {
                continue;
            }
            s.has_loop |= op.is_loop();
            s.mapped_arguments |= op == crate::bytecode::Op::CreateMappedArguments;
            s.prologue_exits |= op == crate::bytecode::Op::CreateRest;
            s.intrinsic |= op == crate::bytecode::Op::Intrinsic;
            // These bytecodes all currently make compiled code exit.  A
            // normal interpreter entry and an OSR entry have a complete
            // frame header; direct calls and inlined frames do not.  Keep
            // the latter paths out until their frame setup can represent
            // every one of these states.
            s.needs_frame |= matches!(
                op,
                crate::bytecode::Op::CreateRest
                    | crate::bytecode::Op::CloseUpvalue
                    | crate::bytecode::Op::InitialYield
                    | crate::bytecode::Op::CreateMappedArguments
                    | crate::bytecode::Op::AsyncStart
                    | crate::bytecode::Op::Yield
                    // (Its fallback reuses the frame, which must be the
                    // interpreter's.)
                    | crate::bytecode::Op::TailCall
                    | crate::bytecode::Op::TailCallUndefined
                    | crate::bytecode::Op::Intrinsic
            );
        }
        s
    }
}

/// The opcodes of `f`'s code, each with whether it is an intrinsic only
/// an error's path runs (see [`crate::intrinsics::is_cold`], or one a
/// `Throw` follows in straight-line code: `throw new Error(\`…${x}\`)`,
/// with what that promises of the intrinsic's fallback, said there),
/// and whether compiled code makes it through the runtime, without
/// leaving (`IteratorOpen`, `IteratorNext` and an intrinsic of
/// [`crate::intrinsics::runs_compiled`]; see `jit::Insn::rt_intrinsic`).
///
/// A template literal (`template`, `template_part`) on a path that doesn't
/// throw counts as before, though compiled: a function building strings
/// is mostly not worth entering at its calls, nor calling directly.
/// (BeepBox's `effectsSynth` and `chipSynth` build a function's source in
/// template literals once, then call the function built: compiled and
/// called directly from their callers, they called it directly too, its
/// version compiled for the types they passed, not those it was entered
/// with from the interpreter, +40% instructions.)
fn ops(f: &crate::asm::FunctionDef) -> impl Iterator<Item = (crate::bytecode::Op, bool, bool)> + '_ {
    use crate::bytecode::Op;
    let mut pc = 0;
    std::iter::from_fn(move || {
        let op = Op::from_u8(*f.code.get(pc)?).expect("valid bytecode");
        let intrinsic = op == Op::Intrinsic;
        let id = if intrinsic { f.code[pc + 1] } else { 0 };
        let cold = intrinsic && (crate::intrinsics::is_cold(id) || throws_after(&f.code, pc + op.size()));
        let template = matches!(crate::intrinsics::INTRINSICS[id as usize].0, "template" | "template_part");
        let compiled = matches!(op, Op::IteratorOpen | Op::IteratorNext)
            || intrinsic && crate::intrinsics::runs_compiled(id) && f.code[pc + 3] > 0 && !template;
        pc += op.size();
        Some((op, cold, compiled))
    })
}

/// Whether the instructions from `pc` reach a `Throw` before any jump or
/// `Return` (within a few: an error's construction).
fn throws_after(code: &[u8], mut pc: usize) -> bool {
    use crate::bytecode::{Op, Operand};
    for _ in 0..16 {
        let Some(op) = code.get(pc).and_then(|&b| Op::from_u8(b)) else { return false };
        match op {
            Op::Throw => return true,
            Op::Return => return false,
            _ if op.operands().contains(&Operand::Off) => return false,
            _ => pc += op.size(),
        }
    }
    false
}

/// See [`Scan::has_loop`]. Measured (perf.sh --ab, against entering loop-free
/// functions after `TIER_CALLS` too): 91 -10%, 90 -5%, 87 -5%; 10 does the
/// same. A higher threshold for functions with loops too cost up to +70%
/// (61, 66, 80, 82: loops in functions called a few hundred times), so
/// only those whose loops hardly turn wait longer ([`COLD_LOOP_TURNS`]).
const LOOP_FREE_CALLS: i32 = 5;

/// Instructions from which a loop-free function with an intrinsic (which
/// is neither inlined nor called directly: `Code::interpreted`) is entered
/// compiled at its calls, through the runtime from compiled callers. A
/// smaller one mostly runs a short path, which the interpreter runs for
/// less than an entry costs: PdfJS's JPEG `readBit` (178 instructions, a
/// template literal on an error path, 290 million calls) +3%
/// instructions entered; jsnes's `emulate` (thousands) -8%. (300: the
/// same; 2,000: siyuan +0.8%.)
const INTRINSIC_ENTRY_SIZE: usize = 500;

/// Instructions past which a loop-free function is entered compiled as
/// one with a loop is, after more calls (see [`Scan::has_loop`]).
const ENTRY_COMPILE_SIZE: usize = 64;

/// Instructions from which a smaller loop-free function compiles after
/// [`LOOP_FREE_CALLS`] times [`TIER_CALLS`] calls from the runtime (a
/// native's callback, a getter it runs, a compiled call site not inlined),
/// which then enter its compiled code (see `Code::runtime_calls_left`).
/// An entry from the runtime costs some 150 instructions more than
/// interpreting a call does, which a smaller function doesn't win back:
/// with all of them, MathJax's getters (`get`, 3 instructions, 6.6
/// million entries) cost +1.9% instructions and TiddlyWiki's `each`
/// arrow (calling its callback through the runtime once compiled) +0.6%,
/// for PCjs -3.9% (its canvas getters) and Excalidraw -2.0%. From 16:
/// -0.2% over seven apps; 24 and 32: -0.5% (PCjs -2.4%, Snap! -1.3%,
/// TiddlyWiki even); 40: -0.3%.
const RUNTIME_ENTRY_SIZE: usize = 32;

/// A function whose registers its closures capture and of more
/// instructions than this counts down [`CAPTURING_ENTRY_CALLS`] times the
/// usual calls before its calls from the interpreter enter compiled code
/// (its loops tier up as any function's, and a compiled caller binds it
/// only once the countdown ran out, see `Lowering::direct_target`). Such a
/// function is mostly a driver making closures, called a few thousand
/// times in all, and its compiled code costs more (captured registers in
/// memory, nothing hoisted): compiling it after the usual countdown cost
/// more than it saved (TiddlyWiki +0.8% instructions). EarleyBoyer's hot
/// ones (`loop2`, `deriv_trees`) have fewer than 100.
const CAPTURING_ENTRY_SIZE: usize = 100;

/// See [`CAPTURING_ENTRY_SIZE`]: 5,000 calls at the usual `tier_calls`
/// (10). Measured (instructions, against calls from the interpreter never
/// entering, as before 2026-12-05): Octane's TypeScript -2.4% after the
/// usual countdown (10 calls, 50 without a loop), -2.6% after 2,000 calls,
/// -3.1% after 5,000, -0.6% after 20,000; the web apps within their noise
/// (±0.5%) from 2,000 calls on.
const CAPTURING_ENTRY_CALLS: i32 = 500;

/// Instructions past which a function never tiers up, neither at its
/// calls nor at its loops: the JIT lowers the whole function to compile
/// any part of it, and one this big is a bundle's module body, run once.
/// (Univer's, 330,000 instructions with a loop near its end, compiled
/// at it once its intrinsics no longer kept it interpreted (#125):
/// +30%, ~0.25 s a lowering. PdfJS's 104,000 and Mandreel's biggest
/// function, 19,000, compile.)
const COMPILE_SIZE_MAX: usize = 200_000;

/// Which of `module`'s functions look recursive: they reach themselves
/// through the functions they call by name (`fib(n - 1)` in `fib`,
/// `LdaGlobal fib`; `isOdd` calling `isEven`, which calls `isOdd`;
/// `this.visit(c)` in a method `visit`). Only a name loaded to be called
/// counts: a global read for a property of it (`C.parent.call(this)` in
/// constructor `C`) or a field read or written (`a.P |= 1`, minified
/// code's fields sharing its functions' names) isn't a call of the
/// function so named. A name finds the last function so named
/// (`function f`, `f = function`, a method `f() {}`); a property's (a
/// method's, or a name of a scope kept as an object, as one with a direct
/// `eval`) also the function assigned to such a property (`o.f =
/// function`, named `<f>`), if it is the only one: which of several a
/// call finds depends on its receiver.
fn recursive_functions(module: &Module) -> Vec<bool> {
    use crate::bytecode::Op;
    let fs = &module.functions;
    let by_name: HashMap<&str, usize> = fs.iter().enumerate().map(|(i, f)| (f.name.as_str(), i)).collect();
    // `o.f = function`'s, named `<f>`: the one so named, if no other is
    // (`this.list.add(x)` in a method `add` calls another class's `add`,
    // most likely).
    let mut methods: HashMap<&str, Option<usize>> = HashMap::default();
    for (i, f) in fs.iter().enumerate() {
        if let Some(n) = f.name.strip_prefix('<').and_then(|n| n.strip_suffix('>')) {
            methods.entry(n).and_modify(|m| *m = None).or_insert(Some(i));
        }
    }
    // What each function calls: a load's inline-cache slot, and whether
    // a property's (`GetNamed`) rather than a global's, when its value is
    // called. Followed straight through the code (a load, `Star r`, maybe
    // a `Mov`, then a call of `r`), its jumps ignored. A named function
    // expression's own name (`LdaCallee`, into a register in its prologue,
    // then `Ldar` of it) is the function itself: `CALLEE` for a slot.
    const CALLEE: u32 = u32::MAX;
    let mut regs: Vec<Option<(u32, bool)>> = Vec::new();
    let edges: Vec<Vec<usize>> = fs
        .iter()
        .enumerate()
        .map(|(i, f)| {
            let (code, mut pc, mut acc, mut to) = (&f.code, 0, None, Vec::new());
            regs.clear();
            regs.resize(f.nregs as usize, None);
            let reg = |at: usize| code[at] as usize;
            let ic = |at: usize| u32::from_le_bytes(code[at..at + 4].try_into().unwrap());
            while let Some(op) = code.get(pc).and_then(|&b| Op::from_u8(b)) {
                acc = match op {
                    Op::LdaGlobal => Some((ic(pc + 1), false)),
                    Op::GetNamed => Some((ic(pc + 2), true)),
                    Op::LdaCallee => Some((CALLEE, false)),
                    Op::Ldar => regs.get(reg(pc + 1)).copied().flatten().filter(|&(k, _)| k == CALLEE),
                    Op::Star => {
                        if let Some(r) = regs.get_mut(reg(pc + 1)) {
                            *r = acc;
                        }
                        acc
                    }
                    Op::Mov => {
                        let v = regs.get(reg(pc + 1)).copied().flatten();
                        if let Some(r) = regs.get_mut(reg(pc + 2)) {
                            *r = v;
                        }
                        acc
                    }
                    Op::Call | Op::CallUndefined | Op::Construct | Op::CallApplyArguments => {
                        if let Some((CALLEE, _)) = regs.get(reg(pc + 1)).copied().flatten() {
                            to.push(i);
                        } else if let Some((k, property)) = regs.get(reg(pc + 1)).copied().flatten() {
                            let n = &*f.ics[k as usize];
                            to.extend(by_name.get(n).copied());
                            if property {
                                to.extend(methods.get(n).copied().flatten());
                            }
                        }
                        None
                    }
                    _ => None,
                };
                pc += op.size();
            }
            to
        })
        .collect();
    // On a cycle: calling itself, or in a strongly connected component of
    // more than one (Tarjan's, without recursion; a search from each
    // function was quadratic: a bundle's thousands of methods calling
    // each other).
    let n = fs.len();
    let mut recursive: Vec<bool> = (0..n).map(|i| edges[i].contains(&i)).collect();
    let (mut index, mut low, mut on) = (vec![usize::MAX; n], vec![0; n], vec![false; n]);
    let (mut next, mut stack, mut work) = (0, Vec::new(), Vec::new());
    for root in 0..n {
        if index[root] != usize::MAX {
            continue;
        }
        work.push((root, 0));
        while let Some(&mut (v, ref mut k)) = work.last_mut() {
            if *k == 0 {
                (index[v], low[v], on[v]) = (next, next, true);
                next += 1;
                stack.push(v);
            }
            if let Some(&w) = edges[v].get(*k) {
                *k += 1;
                if index[w] == usize::MAX {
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
                let at = stack.iter().rposition(|&w| w == v).unwrap();
                let scc = stack.split_off(at);
                for &w in &scc {
                    on[w] = false;
                    recursive[w] |= scc.len() > 1;
                }
            }
        }
    }
    recursive
}

/// `Array(…)` and `new Array(…)`: `Array(n)` has length `n` (holes), any
/// other arguments are the elements.
fn array_constructor(vm: &mut Vm, _: Value, args: Args<'_>) -> Result<Value> {
    // raw: filled where nothing collects, then returned.
    let a = vm.mu().new_array().raw();
    let o = Obj::of(a.v());
    let elems: Vec<Value> = match &*args {
        [n] if n.is_number() => {
            let len = n.as_number().unwrap();
            if len < 0.0 || len.fract() != 0.0 || len > u32::MAX as f64 {
                return Err(Error::range_error("Invalid array length"));
            }
            if vm.density.goes_far(0, len as usize, false) {
                crate::far::make_far(vm, o, len as u32);
                return Ok(a.v());
            }
            vec![Value::EMPTY; len as usize]
        }
        _ => args.to_vec(),
    };
    vm.reserve_elems(o, elems.len());
    for (i, &v) in elems.iter().enumerate() {
        // Holes don't type the elements.
        if v == Value::EMPTY {
            o.clear_elem(i);
        } else {
            vm.store_element(o, i, v);
        }
    }
    // SAFETY: within the capacity `reserve_elems` made above.
    unsafe { o.set_elems_len(elems.len() as u32) };
    Ok(a.v())
}

/// Whether native `f` is a [`Code::leaf`]: `Math`'s functions of numbers
/// (not `sumPrecise`, which iterates). The string methods reading a unit
/// aren't: they may flatten a cons string or allocate their result, so
/// they keep the general entry's safepoint and roots.
fn is_leaf(f: NativeFn) -> bool {
    use crate::builtins as b;
    let math: [NativeFn; 35] = [
        math_log,
        math_exp,
        math_sqrt,
        math_abs,
        math_floor,
        math_ceil,
        math_round,
        math_sin,
        math_cos,
        math_pow,
        math_min,
        math_max,
        math_random,
        b::math_tan,
        b::math_atan,
        b::math_atan2,
        b::math_asin,
        b::math_acos,
        b::math_imul,
        b::math_cbrt,
        b::math_clz32,
        b::math_cosh,
        b::math_sinh,
        b::math_tanh,
        b::math_acosh,
        b::math_asinh,
        b::math_atanh,
        b::math_expm1,
        b::math_log1p,
        b::math_log2,
        b::math_log10,
        b::math_sign,
        b::math_trunc,
        b::math_fround,
        b::math_hypot,
    ];
    let numbers: [NativeFn; 4] = [b::is_nan, b::is_finite, b::number_is_nan, b::number_is_finite];
    math.iter().chain(&numbers).any(|&g| g as usize == f as usize)
}

/// [`Code::leaf_this`]: any receiver and argument (`Map.prototype.get`,
/// `has`, `Set.prototype.has`: a key's hash and comparison run no JS;
/// `Array.isArray`).
pub(crate) const LEAF_THIS_ANY: u8 = 1;
/// [`Code::leaf_this`]: a string receiver and an argument that isn't a
/// cell (`String.prototype.codePointAt`: converting another may run JS).
pub(crate) const LEAF_THIS_STRING: u8 = 2;

/// Native `f`'s [`Code::leaf_this`].
fn leaf_this(f: NativeFn) -> u8 {
    use crate::collections as c;
    let any: [NativeFn; 4] = [c::map_get, c::map_has, c::set_has, crate::array::array_is_array];
    let string: [NativeFn; 1] = [crate::builtins::string_code_point_at];
    if any.iter().any(|&g| g as usize == f as usize) {
        LEAF_THIS_ANY
    } else if string.iter().any(|&g| g as usize == f as usize) {
        LEAF_THIS_STRING
    } else {
        0
    }
}

/// [`Code::alloc_this`]: any receiver and argument (`Set.prototype.add`:
/// a key's hash and comparison run no JS).
pub(crate) const ALLOC_THIS_ANY: u8 = 1;
/// [`Code::alloc_this`]: a string receiver and an argument that is a
/// string or no cell (`trim`, `toLowerCase`, `charAt`, `indexOf`, …:
/// converting another may run JS).
pub(crate) const ALLOC_THIS_STRING: u8 = 2;
/// [`Code::alloc_this`]: any receiver, which it ignores, and one argument
/// (not none) that is a string or no cell (`String.fromCodePoint`).
pub(crate) const ALLOC_THIS_ARG: u8 = 3;

/// Native `f`'s [`Code::alloc_this`].
fn alloc_this(f: NativeFn) -> u8 {
    use crate::builtins as b;
    let any: [NativeFn; 1] = [crate::collections::set_add];
    let string: [NativeFn; 13] = [
        b::string_trim,
        b::string_trim_start,
        b::string_trim_end,
        b::string_to_lower_case,
        b::string_to_upper_case,
        b::string_char_at,
        b::string_index_of,
        b::string_last_index_of,
        b::string_starts_with,
        b::string_ends_with,
        b::string_includes,
        b::string_slice,
        b::string_substring,
    ];
    if any.iter().any(|&g| g as usize == f as usize) {
        ALLOC_THIS_ANY
    } else if string.iter().any(|&g| g as usize == f as usize) {
        ALLOC_THIS_STRING
    } else if f as usize == b::string_from_code_point as NativeFn as usize {
        ALLOC_THIS_ARG
    } else {
        0
    }
}

/// `Object(…)` and `new Object(…)`: an object argument itself, else a new
/// plain object (there are no wrapper objects yet).
/// Argument `i` as a number (ToNumber), `NaN` if missing.
fn num_arg(args: &[Value], i: usize) -> f64 {
    args.get(i).map_or(f64::NAN, |&v| crate::interp::to_number(v))
}

fn math_log(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    Ok(Value::number(crate::math::log(num_arg(&a, 0))))
}
fn math_exp(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    Ok(Value::number(crate::math::exp(num_arg(&a, 0))))
}
fn math_sqrt(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    Ok(Value::number(num_arg(&a, 0).sqrt()))
}
fn math_abs(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    Ok(Value::number(num_arg(&a, 0).abs()))
}
fn math_floor(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    Ok(Value::number(num_arg(&a, 0).floor()))
}
fn math_ceil(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    Ok(Value::number(num_arg(&a, 0).ceil()))
}
/// `Math.round`: halves round up (`-2.5` is `-2`), unlike Rust's `round`.
fn math_round(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let x = num_arg(&a, 0);
    // (Not `(x + 0.5).floor()`: 0.49999999999999994 + 0.5 rounds to 1.)
    let f = x.floor();
    let r = if x - f >= 0.5 { f + 1.0 } else { f };
    // (-0.5 rounds to -0; x + 0.5 is inexact past 2^52, where x is
    // integral already.)
    Ok(Value::number(if x.abs() >= 4503599627370496.0 {
        x
    } else if r == 0.0 && x.is_sign_negative() {
        -0.0
    } else {
        r
    }))
}
fn math_sin(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    Ok(Value::number(crate::math::sin(num_arg(&a, 0))))
}
fn math_cos(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    Ok(Value::number(crate::math::cos(num_arg(&a, 0))))
}
/// `Math.pow` (fdlibm's, as V8's: `pow(1, NaN)` and `pow(±1, ±∞)` are NaN).
fn math_pow(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    Ok(Value::number(crate::math::pow(num_arg(&a, 0), num_arg(&a, 1))))
}
/// `Math.min`/`max` of all the arguments (NaN if any is; no arguments:
/// `Infinity`/`-Infinity`).
fn math_min(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let mut r = f64::INFINITY;
    let mut nan = false;
    for i in 0..a.len() {
        let x = num_arg(&a, i);
        // (Not past one that throws.)
        if vm.conv_failed() {
            return Err(vm.take_conv_error());
        }
        if x.is_nan() {
            // (The rest still converted, for their `valueOf`s' effects.)
            nan = true;
        }
        if x < r || (x == 0.0 && r == 0.0 && x.is_sign_negative()) {
            r = x;
        }
    }
    Ok(Value::number(if nan { f64::NAN } else { r }))
}
fn math_max(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let mut r = f64::NEG_INFINITY;
    let mut nan = false;
    for i in 0..a.len() {
        let x = num_arg(&a, i);
        // (Not past one that throws.)
        if vm.conv_failed() {
            return Err(vm.take_conv_error());
        }
        if x.is_nan() {
            // (The rest still converted, for their `valueOf`s' effects.)
            nan = true;
        }
        if x > r || (x == 0.0 && r == 0.0 && r.is_sign_negative()) {
            r = x;
        }
    }
    Ok(Value::number(if nan { f64::NAN } else { r }))
}
/// `Math.random`: xorshift64*, seeded from the clock.
fn math_random(_: &mut Vm, _: Value, _: Args<'_>) -> Result<Value> {
    thread_local! {
        static STATE: Cell<u64> = Cell::new(
            (crate::date::now_ms() as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1,
        );
    }
    let x = STATE.with(|s| {
        let mut x = s.get();
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        s.set(x);
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    });
    Ok(Value::from_f64((x >> 11) as f64 / (1u64 << 53) as f64))
}

/// `this` as a number for `Number.prototype` methods.
fn this_number(this: Value) -> Result<f64> {
    let n = wrapped(this).filter(|v| v.is_number()).unwrap_or(this);
    n.as_number().ok_or_else(|| Error::type_error("Number.prototype method called on a non-number"))
}

/// `Number.prototype.toFixed(digits)`: rounded to `digits` (0 to 100)
/// decimals, halves away from zero; `ToString` past 1e21.
fn number_to_fixed(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let x = this_number(this)?;
    let f = to_integer_arg(vm, a.first().copied())?;
    if !(0.0..=100.0).contains(&f) {
        return Err(Error::range_error("toFixed() digits argument must be between 0 and 100"));
    }
    let f = f as usize;
    let s = if !x.is_finite() || x.abs() >= 1e21 {
        number_to_string(x)
    } else {
        // n: x × 10^f rounded, ties up (the spec's "larger n"). `{:.*}` is
        // exact but rounds ties to even: at a tie one digit more is exact,
        // and rounds up here.
        let tie = is_tie(x.abs(), -(f as i32));
        let d = digit_values(&format!("{:.*}", f + tie as usize, x.abs()));
        let n = round_digits(&d, d.len() as i32 - tie as i32);
        let digits = format!("{:0>width$}", n, width = f + 1);
        let (int, frac) = digits.split_at(digits.len() - f);
        // (The spec's sign: of x, even when it rounds to 0; -0 has none.)
        let sign = if x < 0.0 { "-" } else { "" };
        if f == 0 { format!("{sign}{int}") } else { format!("{sign}{int}.{frac}") }
    };
    let units: Vec<u16> = s.encode_utf16().collect();
    Ok(vm.mu().new_string(&units).v())
}

/// ToIntegerOrInfinity of an optional argument (its conversion's errors
/// thrown).
fn to_integer_arg(vm: &mut Vm, v: Option<Value>) -> Result<f64> {
    let d = v.map_or(0.0, crate::interp::to_number);
    if vm.conv_thrown {
        return Err(vm.take_conv_error());
    }
    Ok(if d.is_nan() { 0.0 } else { d.trunc() })
}

/// Whether `x` (finite, ≥ 0) is halfway between two multiples of 10^k
/// (2x / 10^k an odd integer): there rounding half up, which `toFixed`,
/// `toPrecision` and `toExponential` want, and Rust's `{:.*}` and `{:.*e}`,
/// exact but ties to even, differ.
pub(crate) fn is_tie(x: f64, k: i32) -> bool {
    let bits = x.to_bits();
    let (exp, frac) = ((bits >> 52) as i32 & 0x7ff, bits & ((1 << 52) - 1));
    // x = m × 2^e
    let (m, e) = if exp == 0 { (frac, -1074) } else { (frac | 1 << 52, exp - 1075) };
    if m == 0 {
        // (0 is a multiple of every 10^k; and `m >> 64` would overflow.)
        return false;
    }
    // 2x = odd × 2^b; 2x × 10^-k = odd × 5^-k × 2^(b - k), odd at b = k
    // when k ≤ 0, and for k > 0 if also 5^k divides odd.
    let t = m.trailing_zeros() as i32;
    let (odd, b) = (m >> t, e + t + 1);
    b == k && (k <= 0 || 5u64.checked_pow(k as u32).is_some_and(|q| odd % q == 0))
}

/// The digits of a formatted number, as values (signs, points and exponents
/// left out: only for the mantissa).
fn digit_values(s: &str) -> Vec<u8> {
    s.bytes().filter(u8::is_ascii_digit).map(|c| c - b'0').collect()
}

/// The integer of `d`'s first `keep` digits, rounded at the next one
/// half up, as a decimal string (`keep` ≤ 0: 0 or 1).
pub(crate) fn round_digits(d: &[u8], keep: i32) -> String {
    if keep < 0 {
        return "0".into();
    }
    let k = keep as usize;
    let mut n: Vec<u8> = (0..k).map(|i| d.get(i).copied().unwrap_or(0)).collect();
    if d.get(k).is_some_and(|&c| c >= 5) {
        let mut i = n.len();
        loop {
            if i == 0 {
                n.insert(0, 1);
                break;
            }
            i -= 1;
            if n[i] == 9 {
                n[i] = 0;
            } else {
                n[i] += 1;
                break;
            }
        }
    }
    let s: String = n.iter().map(|&c| (b'0' + c) as char).collect();
    let s = s.trim_start_matches('0');
    if s.is_empty() { "0".into() } else { s.into() }
}

/// `x`'s `p` significant digits, rounded half up (`x` > 0): the digits and
/// the exponent of the first.
pub(crate) fn significant(x: f64, p: usize) -> (String, i32) {
    let digits = |k: usize| {
        let s = format!("{x:.*e}", k - 1);
        let (m, e) = s.split_once('e').unwrap();
        (m.replace('.', ""), e.parse::<i32>().unwrap())
    };
    let (n, e) = digits(p);
    // A tie is at x's p-th digit, which is the 10^(e - p + 1)s, or the
    // 10^(e - p)s if rounding carried (9.96 to 1.0e1).
    let p32 = p as i32;
    if is_tie(x, e - p32 + 1) || is_tie(x, e - p32) {
        // `p + 1` digits are exact at a tie, and give its exponent.
        let (d, e) = digits(p + 1);
        if is_tie(x, e - p32 + 1) {
            let mut n = round_digits(&digit_values(&d), p32);
            let mut e = e;
            if n.len() > p {
                // (A carry: 9.99… to 10.0….)
                n.truncate(p);
                e += 1;
            }
            return (n, e);
        }
    }
    (n, e)
}

/// `Number.prototype.toPrecision(p)`: `p` (1 to 100) significant digits,
/// in exponent form when the exponent is below -6 or at least `p`.
fn number_to_precision(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let x = this_number(this)?;
    let s = match a.first() {
        None => number_to_string(x),
        Some(&v) if v.is_undefined() => number_to_string(x),
        Some(&v) => {
            let p = to_integer_arg(vm, Some(v))?;
            if !x.is_finite() {
                number_to_string(x)
            } else {
                if !(1.0..=100.0).contains(&p) {
                    return Err(Error::range_error("toPrecision() argument must be between 1 and 100"));
                }
                let p = p as usize;
                if x == 0.0 {
                    if p == 1 { "0".into() } else { format!("0.{}", "0".repeat(p - 1)) }
                } else {
                    let (n, exp) = significant(x.abs(), p);
                    let sign = if x < 0.0 { "-" } else { "" };
                    if exp < -6 || exp >= p as i32 {
                        let es = if exp >= 0 { format!("+{exp}") } else { exp.to_string() };
                        let m = if p == 1 { n.clone() } else { format!("{}.{}", &n[..1], &n[1..]) };
                        format!("{sign}{m}e{es}")
                    } else if exp >= 0 {
                        let (int, frac) = n.split_at(exp as usize + 1);
                        if frac.is_empty() { format!("{sign}{int}") } else { format!("{sign}{int}.{frac}") }
                    } else {
                        format!("{sign}0.{}{n}", "0".repeat((-exp - 1) as usize))
                    }
                }
            }
        }
    };
    let units: Vec<u16> = s.encode_utf16().collect();
    Ok(vm.mu().new_string(&units).v())
}

/// `Number.prototype.toString(radix)` (2 to 36, 10 by default).
pub(crate) fn number_to_string_method(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let radix = match a.first() {
        Some(r) if !r.is_undefined() => crate::interp::to_number(*r).trunc(),
        _ => 10.0,
    };
    if !(2.0..=36.0).contains(&radix) {
        return Err(Error::range_error("toString() radix must be between 2 and 36"));
    }
    let units: Vec<u16> = crate::builtins::radix_string(this_number(this)?, radix as u32).encode_utf16().collect();
    Ok(vm.mu().new_string(&units).v())
}

fn object_constructor(vm: &mut Vm, _: Value, args: Args<'_>) -> Result<Value> {
    // §20.1.1.1 step 1: constructed with another `new.target` (a
    // subclass's `super(value)`), a new object of its prototype, the
    // value ignored.
    if vm.is_construct() {
        let f = vm.callee_obj();
        if vm.native_new_target.0 == object_value(f.ptr()) {
            let op = object_value(vm.object_prototype);
            let sc = crate::brand::Scope::new(vm);
            let p = sc.root(vm.take_new_target(f, op)?);
            return Ok(vm.mu().new_plain(p.v()).v());
        }
    }
    match args.first() {
        Some(&v) if !v.is_undefined() && !v.is_null() => Ok(object_value(vm.to_obj_b(v)?.take().ptr())),
        _ => {
            let op = object_value(vm.object_prototype);
            Ok(vm.mu().new_plain(op).v())
        }
    }
}

/// `Function.prototype` called: `undefined`.
fn function_prototype_fn(_: &mut Vm, _: Value, _: Args<'_>) -> Result<Value> {
    Ok(Value::UNDEFINED)
}

/// The primitive `v` wraps, if it is a wrapper object.
pub(crate) fn wrapped(v: Value) -> Option<Value> {
    if !v.is_cell() {
        return None;
    }
    let o = Obj::of(v);
    (o.class() == Class::Wrapper).then(|| Value::from_bits(o.code() as u64))
}

/// A mapped `arguments` object (see `Vm::mapped_args`).
pub(crate) struct MappedArgs {
    pub(crate) o: *mut Object,
    /// Its frame's registers (`r1…` its parameters).
    pub(crate) regs: *mut Value,
    pub(crate) mapped: Vec<bool>,
    /// It may be reachable once its frame has ended: its function's code
    /// may let it go (`Code::arguments_escape`), or a getter or setter
    /// got it as `this` (`Vm::call_getter`). Else its parameters' values
    /// are copied in then, as nothing can see the difference.
    pub(crate) escapes: bool,
    /// A function with a direct `eval` keeps its parameters in its scope
    /// object, by name: that object (null if they are in registers) and
    /// the parameters' names.
    pub(crate) scope: (*mut Object, Vec<Atom>),
}

/// Where a parameter a mapped `arguments` object outlived its frame with
/// is (see `Vm::release_mapped`): an upvalue, or a scope object's slot.
enum Binding {
    Upvalue(*mut Upvalue),
    Scope(*mut Object, u32),
}

impl MappedArgs {
    /// Where parameter `i` is in the scope object: it and the slot.
    fn scope_slot(&self, i: usize) -> Option<(Obj, u32)> {
        let env = self.scope.0;
        if env.is_null() {
            return None;
        }
        let slot = (unsafe { Obj::from_ptr(env) }.shape().live().lookup(*self.scope.1.get(i)?))?;
        Some((unsafe { Obj::from_ptr(env) }, slot))
    }

    unsafe fn value(&self, i: usize) -> Value {
        unsafe {
            match self.scope_slot(i) {
                Some((env, slot)) => env.field(slot),
                None => *self.regs.add(1 + i),
            }
        }
    }
}

/// `Function.prototype.call` on a native: a call through it to a bytecode
/// function is unwrapped where it is made (`interp::unwrap_call`).
fn function_call(vm: &mut Vm, this: Value, args: Args<'_>) -> Result<Value> {
    let (that, rest) = match &*args {
        [] => (Value::UNDEFINED, args.slice()),
        [t, rest @ ..] => (*t, rest),
    };
    if !crate::props::is_callable(this) {
        return Err(Error::type_error("Function.prototype.call called on a non-function"));
    }
    vm.call_b(this, that, rest).map(crate::brand::Fresh::take)
}

/// `this.name`, `name` the number of an `Atom`: what compiled code calls
/// for a named load whose runtime path (`Vm::get_named_rt`) kept leaving
/// to the interpreter, at a bytecode getter (see `jit::Lowering::via_call`).
/// As a native, it may call the getter, after which compiled code goes on
/// as after any call.
///
/// Its name is [`Vm::via_name`], which the runtime's path set as it
/// returned this function for the site to call (`jit::rt_get_named_call`),
/// as it returns a bytecode getter to call: the same call, of no argument.
fn get_named_via(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    vm.get(this, vm.via_name)
}

/// `this[length++] = v` for each argument (a failed store throws), as
/// `push` does on an array-like object.
fn array_push_generic(vm: &mut Vm, this: Value, args: &[Value]) -> Result<Value> {
    // (`args`, maybe a Rust caller's only, and `this`'s object rooted
    // across the getters and setters.)
    vm.rooted(&args, |vm| {
        // take: rooted at once by the closure.
        let this = object_value(vm.to_obj_b(this)?.take().ptr());
        vm.rooted(&[this], |vm| array_push_generic_of(vm, this, args))
    })
}

/// [`array_push_generic`] onto the object `this`.
fn array_push_generic_of(vm: &mut Vm, this: Value, args: &[Value]) -> Result<Value> {
    let a_length = vm.a_length;
    let mut n = vm.length_of(this)?;
    if n + args.len() as f64 > 9007199254740991.0 {
        return Err(Error::type_error("Pushing past the largest array-like length"));
    }
    for &v in args {
        let k = vm.property_key(Value::number(n));
        vm.put_key(this, k, v)?;
        n += 1.0;
    }
    vm.put_key(this, Key::Name(a_length), Value::number(n))?;
    Ok(Value::number(n))
}

/// `Array.prototype.push`: [`array_push`], but each element stored with
/// `Set` once a prototype may have a setter or read-only element there
/// (see `Vm::protect_indices`).
fn array_push_method(vm: &mut Vm, this: Value, args: Args<'_>) -> Result<Value> {
    if vm.indices_protected || (this.is_cell() && crate::host_exotic::chain_has_exotic(vm, Obj::of(this))) {
        return array_push_generic(vm, this, &args);
    }
    array_push(vm, this, &args)
}

/// Push onto array `this` (as array literals do: elements defined, not
/// stored through prototypes).
pub(crate) fn array_push(vm: &mut Vm, this: Value, args: &[Value]) -> Result<Value> {
    if !this.is_cell() || Obj::of(this).class() != Class::Array {
        return array_push_generic(vm, this, args);
    }
    let o = Obj::of(this);
    if o.flags() & !(crate::object::EXTERNAL | PROTOTYPE) != 0 {
        return array_push_flagged(vm, this, args);
    }
    let len = o.elems_len() as usize;
    if len + args.len() > unsafe { Object::elems_cap(o.ptr().cast_const()) } as usize {
        // (`args`, maybe a Rust caller's only (a new string), rooted
        // across the growth.)
        vm.rooted(&args, |vm| vm.reserve_elems(o, len + args.len()));
    }
    for (i, &v) in args.iter().enumerate() {
        vm.store_element(o, len + i, v);
    }
    // SAFETY: within the capacity `reserve_elems` made above.
    unsafe { o.set_elems_len((len + args.len()) as u32) };
    Ok(Value::from_i32(o.elems_len() as i32))
}

/// Push `vals` onto `o`, an array of the engine's own that no script and
/// no compiled code ever touches (the job queue, a promise's reaction
/// list): the words of one record, stored as one.
///
/// [`Vm::store_element`] is written for a store a script asked for, and
/// does its work for each word in turn: it reads the shape, widens the
/// elements' type if the value does not fit, keeps the `array_push`
/// stencils' cache in step, and ends in the write barrier. For a record
/// of six or eight words pushed as a unit that is six or eight times
/// work that can be done once -- the push path was most of what the
/// incumbent word cost when it was measured, more than the word itself.
/// So: the elements' type is widened once for the whole record; the
/// values are copied with [`layout::copy_words`](crate::layout::copy_words),
/// which the marker may read safely; and the barrier is replaced by
/// [`heap::barrier_range`](crate::heap::barrier_range), which marks the
/// cards the record falls on.
///
/// It skips the stencils' push cache, which is why this is only for an
/// array compiled code cannot push onto: see `Shape::push_key`.
pub(crate) fn push_words<const N: usize>(vm: &mut Vm, o: Obj, vals: &[Value; N]) {
    // (A record of no words, and one so wide that the barrier's two card
    // marks would leave a card between them clean, fail the `const` block
    // in `heap::barrier_range<N>` below: the width is that function's own
    // guarantee, settled where `N` is the type.)
    // The array is one of the engine's own and dense: `array_push` sends
    // every other kind down a generic path, and this writes the elements
    // directly. A far array's `elems_len` counts only its dense prefix,
    // so a push at that index would write over elements its far store
    // holds (its own slot is out of reach, `Object::elems_cap` having
    // already taken it off). A class whose elements are bytes would be
    // worse: `elems_cap` would read a byte buffer's header as a count of
    // values, and the record could land past the cell.
    debug_assert!(
        o.class() == Class::Array && o.flags() & !(crate::object::EXTERNAL | PROTOTYPE) == 0,
        "push_words onto an array with flags or another class"
    );
    let len = o.elems_len() as usize;
    // SAFETY: `o` is an array of the engine's own, with elements.
    if len + vals.len() > unsafe { Object::elems_cap(o.ptr().cast_const()) } as usize {
        // (`vals` may be a Rust caller's only root: rooted across the
        // growth, as `array_push` does.)
        vm.rooted(vals, |vm| vm.reserve_elems(o, len + vals.len()));
    }
    unsafe {
        // The elements' type for every value of the record at once.
        let s = o.shape().live();
        let elems = vals.iter().fold(s.elems, |t, v| t.join(FieldType::of(*v)));
        if elems != s.elems {
            let t = vm.elements_transition(o.shape(), elems);
            crate::object::set_shape(o.ptr(), t);
        }
        let at = o.elems().add(len);
        crate::layout::copy_words(vals.as_ptr(), at, vals.len());
        // The barrier for the record, in place of one store's each.
        crate::heap::barrier_range::<N>(o.elems().cast::<u8>().sub(8), at);
        // SAFETY: within the capacity reserved above.
        o.set_elems_len((len + vals.len()) as u32);
    }
}

/// `push` onto an array with elements that have attributes, or that
/// isn't extensible: through the generic stores, which throw where they
/// can't store.
#[cold]
fn array_push_flagged(vm: &mut Vm, this: Value, args: &[Value]) -> Result<Value> {
    let o = Obj::of(this);
    // (Past the largest array index: a named property, then a RangeError
    // for the length.)
    if crate::far::array_length(o) as u64 + args.len() as u64 > u32::MAX as u64 {
        return array_push_generic(vm, this, args);
    }
    // (`args` rooted across the setters.)
    vm.rooted(&args, |vm| {
        for &v in args {
            let n = crate::far::array_length(o);
            vm.put_key(this, Key::Index(n), v)?;
        }
        Ok::<_, Error>(())
    })?;
    let n = crate::far::array_length(o);
    let a_length = vm.a_length;
    let len = Value::number(n as f64);
    vm.put_key(this, Key::Name(a_length), len)?;
    Ok(len)
}

#[cold]
#[inline(never)]
fn foreign_cell(what: &str) -> ! {
    panic!("{what}: a value not of this VM's heap")
}

/// `Vm::host_value`'s panic.
#[cold]
#[inline(never)]
fn stale_local(what: &str) -> ! {
    panic!(
        "{what}: a Local of another VM, or kept past its VM's next run or operation (a Local is valid until then: keep it as a Global)"
    )
}

/// The next of the numbers VMs tag their [`Local`]s with (`Globals::stamp`):
/// each given once in the process, to one VM, so that one compare tells
/// both the VM and the moment. (Not 0, a primitive's. 2^64 don't run out.)
///
/// Taken a block at a time, one atomic to a block, and handed out from
/// the thread's block: VMs on other threads neither wait for it nor share
/// its cache line, and the numbers are still each given once, since no
/// two threads hold the same block. One global counter cost 5 ns a host
/// call on this 96-core host when four threads each drove a VM of their
/// own through a loop of them, and 14 ns at sixteen -- found by review on
/// 2026-12-15, which asked what the stamp a callback's return now moves
/// would cost there.
fn next_stamp() -> u64 {
    /// Numbers a thread takes at once (its last is `BLOCK - 1` more than
    /// its first). A thread that stamps 100 million times a second takes
    /// a block every half a millisecond.
    const BLOCK: u64 = 1 << 16;
    thread_local! {
        /// The next number this thread hands out, and the end of its
        /// block: equal when it has none left.
        static NEXT: std::cell::Cell<(u64, u64)> = const { std::cell::Cell::new((0, 0)) };
    }
    NEXT.with(|c| {
        let (n, end) = c.get();
        if n != end {
            c.set((n + 1, end));
            return n;
        }
        // (From 1, so that no block starts at 0.)
        static BLOCKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let first = BLOCKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) * BLOCK;
        c.set((first + 1, first + BLOCK));
        first
    })
}

/// `String(v)` for the values that exist so far, of `vm`'s, without
/// running any JavaScript (an object is `[object Object]`). Panics if `v`
/// isn't a [`Local`] of `vm`'s still valid (one of another VM, or kept
/// past the next run or operation). (The value first, so that
/// `display(vm.run(m)?, &vm)` borrows `vm` after the run.)
pub fn display(v: Local, vm: &Vm) -> String {
    display_raw(vm.host_value(v, "display"))
}

/// [`display`] unchecked, for the VM's own values: a cell's must be of a
/// VM alive, with no run of it on another thread, and not freed since.
pub(crate) fn display_raw(v: Value) -> String {
    if v.is_int32() {
        return v.as_i32_unchecked().to_string();
    }
    if let Some(d) = v.as_number() {
        return number_to_string(d);
    }
    if v.is_undefined() {
        "undefined".into()
    } else if v.is_null() {
        "null".into()
    } else if v.is_bool() {
        (v == Value::TRUE).to_string()
    } else if let Some(s) = units_in_place(v) {
        // (A cons string's units copied out, not made flat: no VM may run
        // to allocate for it.)
        String::from_utf16_lossy(&s)
    } else if crate::symbol::is_symbol(v) {
        String::from_utf16_lossy(&crate::symbol::symbol_string(v))
    } else if crate::bigint::is_bigint(v) {
        crate::bigint::to_string(v)
    } else if v.is_cell() {
        "[object Object]".into()
    } else {
        format!("{v:?}")
    }
}

/// The most code units of a string, or of a symbol's description, that
/// an error message shows (see [`shown`]).
pub(crate) const SHOWN_UNITS: usize = 1000;

/// [`display_raw`] for an error message: a string, or a symbol's description,
/// past [`SHOWN_UNITS`] code units cut there and `...` after (its units
/// read without flattening it). So a message stays short (V8 shows a long
/// string whole, and one past its longest as `<error>`).
pub(crate) fn shown(v: Value) -> String {
    let cut = |s: Value| {
        let mut t = String::from_utf16_lossy(&string_prefix(s, SHOWN_UNITS));
        t.push_str("...");
        t
    };
    if string_len(v).is_some_and(|n| n > SHOWN_UNITS) {
        return cut(v);
    }
    if crate::symbol::is_symbol(v) {
        let d = crate::symbol::description(v);
        if string_len(d).is_some_and(|n| n > SHOWN_UNITS) {
            return format!("Symbol({})", cut(d));
        }
    }
    display_raw(v)
}

/// String `v`'s first `n` code units (all of them if it has fewer), read
/// from its pieces if it is a cons string (see [`Vm::new_cons`]): not
/// flattened.
pub(crate) fn string_prefix(v: Value, n: usize) -> Vec<u16> {
    let mut out = Vec::with_capacity(n.min(string_len(v).unwrap_or(0)));
    let mut stack = vec![as_object(v)];
    unsafe {
        while let Some(s) = stack.pop() {
            let s = Obj::from_ptr(s);
            let left = n - out.len();
            if left == 0 {
                break;
            }
            if s.elems().is_null() {
                // (The second piece only if the first is short: so the
                // stack stays as deep as `n`, not as the chain `s += c`
                // makes.)
                let (a, b) = (s.props().cast::<Object>(), s.code() as *mut Object);
                if (Obj::from_ptr(a).elems_len() as usize) < left {
                    stack.push(b);
                }
                stack.push(a);
            } else {
                let k = (s.elems_len() as usize).min(left);
                out.extend_from_slice(std::slice::from_raw_parts(s.elems().cast::<u16>(), k));
            }
        }
    }
    out
}

/// `v`'s code units if it is a string. The slice is bound to no borrow:
/// it is only valid until the next allocation can move the string (see
/// [`Local::string_units`] for the public, borrowed form).
pub(crate) fn string_units<'a>(v: Value) -> Option<&'a [u16]> {
    if !v.is_cell() {
        return None;
    }
    let o = Obj::of(v);
    unsafe {
        if o.class() != Class::String {
            return None;
        }
        if o.elems().is_null() {
            flatten(o);
        }
        Some(std::slice::from_raw_parts(o.elems().cast::<u16>(), o.elems_len() as usize))
    }
}

/// `v`'s code units if it is a string, without making it flat: a cons
/// string's copied out of its pieces. (Bound to no borrow, as
/// [`string_units`].)
pub(crate) fn units_in_place<'a>(v: Value) -> Option<std::borrow::Cow<'a, [u16]>> {
    let n = string_len(v)?;
    let o = Obj::of(v);
    unsafe {
        if o.elems().is_null() {
            let mut units = vec![0u16; n];
            copy_units(o, units.as_mut_ptr());
            Some(std::borrow::Cow::Owned(units))
        } else {
            Some(std::borrow::Cow::Borrowed(std::slice::from_raw_parts(o.elems().cast::<u16>(), n)))
        }
    }
}

/// The array index `units` spell canonically (`"7"`, not `"07"`), below
/// 2^32 - 1.
pub(crate) fn canonical_index(units: &[u16]) -> Option<u32> {
    if units.is_empty() || units.len() > 10 || (units[0] == b'0' as u16 && units.len() > 1) {
        return None;
    }
    let mut n: u64 = 0;
    for &c in units {
        if !(b'0' as u16..=b'9' as u16).contains(&c) {
            return None;
        }
        n = n * 10 + (c - b'0' as u16) as u64;
    }
    (n < u32::MAX as u64).then_some(n as u32)
}

/// Whether `v` is a string, without flattening it (as `string_units`
/// would a cons string).
pub(crate) fn is_string(v: Value) -> bool {
    string_len(v).is_some()
}

/// A string's length without flattening it (see [`Vm::new_cons`]).
pub(crate) fn string_len(v: Value) -> Option<usize> {
    if !v.is_cell() {
        return None;
    }
    let o = Obj::of(v);
    (o.class() == Class::String).then(|| o.elems_len() as usize)
}

/// The most code units a string has: past it, what makes one throws a
/// RangeError (see `check_string_len`).
pub const MAX_STRING_LEN: usize = 1 << 30;

/// A RangeError if a string of `len` code units is past the longest: for
/// what builds one to check as it grows, before it holds gigabytes (and,
/// given a piece's `string_len`, before a long cons string is flattened).
#[inline]
pub(crate) fn check_string_len(len: usize) -> Result<()> {
    if len > MAX_STRING_LEN {
        return Err(string_len_error());
    }
    Ok(())
}

/// [`check_string_len`]'s RangeError, out of the builders' loops.
#[cold]
#[inline(never)]
fn string_len_error() -> Error {
    Error::range_error("Invalid string length")
}

/// Append string `s`'s units to `out` (none if it isn't one), checked as
/// [`check_string_len`] before they are read.
#[inline]
pub(crate) fn push_string(out: &mut Vec<u16>, s: Value) -> Result<()> {
    if !s.is_cell() {
        return Ok(());
    }
    let o = Obj::of(s);
    unsafe {
        if o.class() != Class::String {
            return Ok(());
        }
        check_string_len(out.len() + o.elems_len() as usize)?;
        if o.elems().is_null() {
            flatten(o);
        }
        out.extend_from_slice(std::slice::from_raw_parts(o.elems().cast::<u16>(), o.elems_len() as usize));
    }
    Ok(())
}

/// Make the cons string `o` (see [`Vm::new_cons`]) flat: its units copied
/// out of its pieces, the pieces dropped. Its own VM allocates them, which
/// must be the one running (see `heap::owner`): not one a run of which
/// encloses another VM's, which a value of it reached.
#[cold]
#[inline(never)]
unsafe fn flatten(o: Obj) {
    unsafe {
        let vm = crate::heap::owner(o.ptr() as usize);
        assert!(
            !vm.is_null() && std::ptr::eq(vm, crate::interp::current_vm()),
            "a string made flat outside its VM's run"
        );
        let vm = &mut *vm;
        let len = o.elems_len() as usize;
        // Padded to whole words, and one more (copies read past the end).
        let buf = vm.heap.alloc_bytes(8 * (len.div_ceil(4) + 1)).cast::<u16>();
        copy_units(o, buf);
        // The halves dropped first, `elems` published last (Release): the
        // marker thread may be sizing `o` (`Object::string_words`), and a
        // non-null `elems` with the right half still in `code` would read
        // as the low half of its address in words of units. It may be
        // tracing `o` too, reading the halves (atomically, as they are
        // written here: `gc::trace`). They need no shading: the marking's
        // barrier is on stores, not deletions, a half still reachable is
        // marked where it is.
        (*o.ptr()).props.set(std::ptr::null_mut());
        (*o.ptr()).code.set_relaxed(std::ptr::null());
        (*o.ptr()).elems.publish(buf.cast());
        crate::heap::barrier_young(o.ptr().cast(), (*o.ptr()).elems.addr());
    }
}

/// Copy the units of the cons string `o` to `buf`, out of its pieces
/// (iteratively: `s += c` makes a chain as long as the string).
unsafe fn copy_units(o: Obj, buf: *mut u16) {
    unsafe {
        let len = o.elems_len() as usize;
        let mut at = 0;
        let mut stack: Vec<*mut Object> = vec![o.code() as *mut Object, o.props().cast::<Object>()];
        while let Some(s) = stack.pop() {
            let s = Obj::from_ptr(s);
            if s.elems().is_null() {
                stack.push(s.code() as *mut Object);
                stack.push(s.props().cast::<Object>());
            } else {
                let n = s.elems_len() as usize;
                #[expect(clippy::disallowed_methods, reason = "a new string's units: young, which the marker skips")]
                std::ptr::copy_nonoverlapping(s.elems().cast::<u16>(), buf.add(at), n);
                at += n;
            }
        }
        debug_assert_eq!(at, len);
    }
}

/// Code units as source text for the front end or the regular expression
/// parser, which take Rust strings: a lone surrogate as the escape
/// `\uXXXX`, which means it in string literals, template literals' cooked
/// values and patterns (not U+FFFD, as a lossy conversion would make it).
pub(crate) fn source_text(u: &[u16]) -> String {
    let mut s = String::with_capacity(u.len());
    for c in char::decode_utf16(u.iter().copied()) {
        match c {
            Ok(c) => s.push(c),
            Err(e) => s.push_str(&format!("\\u{:04X}", e.unpaired_surrogate())),
        }
    }
    s
}

/// A number's string being made: ASCII, at most 64 bytes (the longest is
/// 26), on the stack.
pub(crate) struct NumBuf {
    bytes: [u8; 64],
    len: usize,
}

impl NumBuf {
    fn new() -> NumBuf {
        NumBuf { bytes: [0; 64], len: 0 }
    }

    pub(crate) fn as_str(&self) -> &str {
        // (Only ASCII is written.)
        std::str::from_utf8(&self.bytes[..self.len]).unwrap_or("")
    }

    fn push(&mut self, s: &str) {
        let n = s.len().min(self.bytes.len() - self.len);
        self.bytes[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
    }

    fn zeros(&mut self, n: usize) {
        for _ in 0..n {
            self.push("0");
        }
    }
}

impl std::fmt::Write for NumBuf {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        self.push(s);
        Ok(())
    }
}

/// Number::toString(10): the shortest digits that round-trip, laid out as
/// ECMA-262 says (no exponent from 1e-6 up to 1e21).
pub fn number_to_string(d: f64) -> String {
    number_ascii(d).as_str().to_owned()
}

/// [`number_to_string`] on the stack: no allocation (`"" + 1.5` made five
/// strings, then its UTF-16).
pub(crate) fn number_ascii(d: f64) -> NumBuf {
    use std::fmt::Write;
    let mut out = NumBuf::new();
    if d.is_nan() {
        out.push("NaN");
        return out;
    }
    if d == 0.0 {
        out.push("0");
        return out;
    }
    if d.is_infinite() {
        out.push(if d > 0.0 { "Infinity" } else { "-Infinity" });
        return out;
    }
    // An integer below 2^53: its own digits are the shortest.
    if d.fract() == 0.0 && d.abs() < 9007199254740992.0 {
        let _ = write!(out, "{}", d as i64);
        return out;
    }
    if d < 0.0 {
        out.push("-");
        let rest = number_ascii(-d);
        out.push(rest.as_str());
        return out;
    }
    // `{:e}` gives the shortest round-trip digits, `d1.d2…dke<x>`, but
    // where two k-digit strings are equally close to `d` (2^-25 is
    // 2.98023223876953125e-8 exactly) it rounds up, and ECMA-262 wants the
    // even one. `{:.*e}` rounds `d` to k digits exactly, ties to even: the
    // closest k-digit string. It is the one to print if it round-trips;
    // it may not (2^-24 is 5.9604644775390625e-8, and only ...063e-8 reads
    // back as it: the interval of a power of two is narrower below), and
    // then the shortest string is the closest that does.
    let mut shortest = NumBuf::new();
    let _ = write!(shortest, "{d:e}");
    let k = shortest.as_str().split_once('e').unwrap().0.bytes().filter(u8::is_ascii_digit).count();
    let mut closest = NumBuf::new();
    let _ = write!(closest, "{d:.*e}", k - 1);
    let e = if closest.as_str() != shortest.as_str() && closest.as_str().parse::<f64>() == Ok(d) {
        closest.as_str()
    } else {
        shortest.as_str()
    };
    let (mantissa, exp) = e.split_once('e').unwrap();
    let mut digits = NumBuf::new();
    for c in mantissa.bytes().filter(u8::is_ascii_digit) {
        digits.bytes[digits.len] = c;
        digits.len += 1;
    }
    let digits = digits.as_str().trim_end_matches('0');
    let k = digits.len() as i32;
    // d = 0.d1…dk × 10^n
    let n = exp.parse::<i32>().unwrap() + 1;
    if k <= n && n <= 21 {
        out.push(digits);
        out.zeros((n - k) as usize);
    } else if 0 < n && n <= 21 {
        out.push(&digits[..n as usize]);
        out.push(".");
        out.push(&digits[n as usize..]);
    } else if -6 < n && n <= 0 {
        out.push("0.");
        out.zeros((-n) as usize);
        out.push(digits);
    } else {
        out.push(&digits[..1]);
        if k > 1 {
            out.push(".");
            out.push(&digits[1..]);
        }
        let _ = write!(out, "e{}{}", if n - 1 < 0 { '-' } else { '+' }, (n - 1).abs());
    }
    out
}

/// A value of a VM's in the host's hands: what its runs and operations
/// return, and what they take. It is valid until the VM's next run
/// ([`Vm::run`], [`Vm::run_module`]) or next operation that enters the
/// VM, where JavaScript may run: [`Local::get`], [`set`](Local::set),
/// [`get_keyed`](Local::get_keyed), [`set_keyed`](Local::set_keyed),
/// [`has_property`](Local::has_property),
/// [`delete_property`](Local::delete_property),
/// [`set_prototype`](Local::set_prototype),
/// [`instance_of`](Local::instance_of),
/// [`for_in_keys`](Local::for_in_keys), [`to_number`](Local::to_number),
/// [`call_other`](Local::call_other),
/// [`construct_other`](Local::construct_other) and
/// [`Vm::uncaught_message`]. A collection in one frees the cells nothing
/// in the VM refers to and moves others, and the host's copy is not a
/// root. Kept past that, a value is held as a [`Global`], and read again
/// ([`Global::local`]) after each run or operation. The others enter
/// nothing and end no `Local`, whatever they return: those that make a
/// value ([`Local::string`], [`try_string`](Local::try_string),
/// [`try_string_with`](Local::try_string_with), [`Local::object`],
/// [`Local::array`]: no collection runs outside a run or an operation,
/// the heap grows), [`Local::type_of`], [`Local::string_units`],
/// [`display`], [`Vm::thrown`], [`Vm::intern`] and `Global`'s.
///
/// A `Local` is its value and a tag: a number its VM draws anew, from a
/// counter of the process, as each run or such operation begins. Every
/// entry compares the tag with the VM's (one compare; a primitive has
/// none and is valid anywhere) and panics on another: a `Local` of
/// another VM, of a VM dropped, or kept too long, whether a collection
/// freed its cell or not, and whatever was made at its address since
/// (#359; a check of the heap couldn't tell that one, #323). The values
/// an operation is given are roots through it, but stale after it like
/// the others: the rule is the same for all, and doesn't depend on
/// whether a collection ran.
///
/// ```
/// use cloison::vm::{Global, Local, Vm, display};
/// let mut vm = Vm::new();
/// let o = vm.run(&cloison::js::compile("({a: {b: 7}})").unwrap()).unwrap();
/// let a = vm.intern("a");
/// let inner = o.get(&mut vm, a).unwrap();
/// let b = vm.intern("b");
/// assert_eq!(display(inner.get(&mut vm, b).unwrap(), &vm), "7");
/// // `o` is stale by now: a `get` may run a getter.
/// let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| display(o, &vm)));
/// assert!(r.is_err());
/// // Primitives never are.
/// assert_eq!(display(Local::from(3), &vm), "3");
/// ```
///
/// There is no other way to make one of a cell, nor to give the VM a raw
/// [`Value`]:
///
/// ```compile_fail,E0308
/// let vm = cloison::vm::Vm::new();
/// cloison::vm::display(cloison::value::Value::from_i32(1), &vm);
/// ```
///
/// ```compile_fail,E0451
/// let v = cloison::value::Value::from_i32(1);
/// let l = cloison::vm::Local { v, stamp: 0 };
/// ```
///
/// ```compile_fail,E0624
/// let mut vm = cloison::vm::Vm::new();
/// let k = vm.intern("k");
/// vm.get(cloison::value::Value::from_i32(1), k);
/// ```
///
/// ```compile_fail,E0624
/// let mut vm = cloison::vm::Vm::new();
/// vm.call_other(cloison::value::Value::UNDEFINED, cloison::value::Value::UNDEFINED, &[]);
/// ```
#[derive(Clone, Copy, Debug)]
pub struct Local {
    v: Value,
    /// Its VM's `Globals::stamp` as it was made; 0 for a primitive.
    stamp: u64,
}

impl From<i32> for Local {
    fn from(i: i32) -> Local {
        Local { v: Value::from_i32(i), stamp: 0 }
    }
}

impl From<f64> for Local {
    fn from(d: f64) -> Local {
        Local { v: Value::number(d), stamp: 0 }
    }
}

impl From<bool> for Local {
    fn from(b: bool) -> Local {
        Local { v: Value::from_bool(b), stamp: 0 }
    }
}

impl Local {
    /// `v` tagged with `stamp` (`Globals::stamp`), as the VM's values are
    /// tagged for the host: for a host function's call, which tags the
    /// frame's values as its callback asks for them (`crate::cx::HostCall`).
    #[inline]
    pub(crate) fn tagged(v: Value, stamp: u64) -> Local {
        Local { v, stamp: if v.is_cell() { stamp } else { 0 } }
    }

    pub const UNDEFINED: Local = Local { v: Value::UNDEFINED, stamp: 0 };
    pub const NULL: Local = Local { v: Value::NULL, stamp: 0 };

    /// The raw value: to look at (a number, a boolean, its bits to tell
    /// two apart). A cell's is its address as the `Local` was made, which
    /// no safe operation takes back.
    pub fn value(self) -> Value {
        self.v
    }

    /// [`Local::value`]'s bits.
    pub fn to_bits(self) -> u64 {
        self.v.to_bits()
    }

    /// A new string of `units` (UTF-16 code units). Panics past
    /// [`MAX_STRING_LEN`] units: [`Local::try_string`] throws instead.
    #[allow(clippy::disallowed_methods)] // (The VM's core: it roots what it makes itself.)
    pub fn string(vm: &mut Vm, units: &[u16]) -> Local {
        let v = vm.new_string(units);
        vm.local(v)
    }

    /// [`Local::string`], or a RangeError past [`MAX_STRING_LEN`] units
    /// (2^30, the longest string): for a string of any length.
    pub fn try_string(vm: &mut Vm, units: &[u16]) -> Result<Local> {
        let v = vm.try_new_string(units)?;
        Ok(vm.local(v))
    }

    /// A new string of `len` code units, which `fill` writes (they are
    /// zero before), or a RangeError past [`MAX_STRING_LEN`] units (`fill`
    /// not called).
    pub fn try_string_with(vm: &mut Vm, len: usize, fill: impl FnOnce(&mut [u16])) -> Result<Local> {
        // (Zeroed here, not in `Vm::new_string_with`: the runtime's own
        // fills write every unit, and the heap hands back what dead cells
        // left, which a host's fill writing some units only would leak.)
        let v = vm.try_new_string_with(len, |units| {
            units.fill(0);
            fill(units)
        })?;
        Ok(vm.local(v))
    }

    /// A new plain object with prototype `proto` (an object or null).
    #[allow(clippy::disallowed_methods)] // (The VM's core: it roots what it makes itself.)
    pub fn object(vm: &mut Vm, proto: Local) -> Local {
        let proto = vm.host_value(proto, "Local::object");
        assert!(
            proto.is_null() || crate::props::is_object(proto),
            "Local::object: a prototype neither an object nor null"
        );
        let o = vm.new_plain(proto);
        vm.local(object_value(o.ptr()))
    }

    /// A new empty array.
    #[allow(clippy::disallowed_methods)] // (The VM's core: it roots what it makes itself.)
    pub fn array(vm: &mut Vm) -> Local {
        let v = vm.new_array();
        vm.local(v)
    }

    /// `self[name]`, a name that spells a canonical array index (`"0"`,
    /// `"12"`) included: that is the element of the index, the answer
    /// `self[key]` gives for the same characters, and what JavaScript
    /// reads `o["0"]` as: a leading zero, a sign, a space, an exponent or
    /// 2^32 - 1 is a name and not an index, as it is for `o["01"]`.
    pub fn get(self, vm: &mut Vm, name: Atom) -> Result<Local> {
        let name = vm.host_atom(name, "Local::get");
        // (The key before the receiver, and `Vm::index_key_of` makes a
        // number and nothing in the heap: so nothing collects between the
        // receiver being taken and the operation it was taken for, which
        // is the rule a take has to keep.)
        let key = vm.index_key_of(name);
        let o = vm.host_value(self, "Local::get");
        let v = match key {
            Some(key) => vm.host_op(|vm| vm.get_keyed(o, key))?,
            None => vm.host_op(|vm| vm.get(o, name))?,
        };
        Ok(vm.local(v))
    }

    /// `self[name] = value`, a name that spells a canonical array index
    /// included: see [`Local::get`].
    pub fn set(self, vm: &mut Vm, name: Atom, value: Local) -> Result<()> {
        let name = vm.host_atom(name, "Local::set");
        let key = vm.index_key_of(name);
        let (o, v) = (vm.host_value(self, "Local::set"), vm.host_value(value, "Local::set"));
        match key {
            Some(key) => vm.host_op(|vm| vm.set_keyed(o, key, v)),
            None => vm.host_op(|vm| vm.set(o, name, v)),
        }
    }

    /// `self[key]`.
    pub fn get_keyed(self, vm: &mut Vm, key: Local) -> Result<Local> {
        let (o, k) = (vm.host_value(self, "Local::get_keyed"), vm.host_value(key, "Local::get_keyed"));
        let v = vm.host_op(|vm| vm.get_keyed(o, k))?;
        Ok(vm.local(v))
    }

    /// `self[key] = value`.
    pub fn set_keyed(self, vm: &mut Vm, key: Local, value: Local) -> Result<()> {
        let what = "Local::set_keyed";
        let (o, k, v) = (vm.host_value(self, what), vm.host_value(key, what), vm.host_value(value, what));
        vm.host_op(|vm| vm.set_keyed(o, k, v))
    }

    /// `key in self`: whether it or its prototypes have the property or
    /// element `key`.
    pub fn has_property(self, vm: &mut Vm, key: Local) -> Result<bool> {
        let (o, k) = (vm.host_value(self, "Local::has_property"), vm.host_value(key, "Local::has_property"));
        vm.host_op(|vm| vm.has_property(o, k))
    }

    /// `delete self[key]`: false for what can't be deleted.
    pub fn delete_property(self, vm: &mut Vm, key: Local) -> Result<bool> {
        let (o, k) = (vm.host_value(self, "Local::delete_property"), vm.host_value(key, "Local::delete_property"));
        vm.host_op(|vm| vm.delete_property(o, k))
    }

    /// `Reflect.setPrototypeOf(self, proto)`: false where the spec's
    /// SetPrototypeOf returns false -- `self` not extensible, a cycle,
    /// an immutable prototype (`Object.prototype`'s), or a proxy whose
    /// `setPrototypeOf` trap refuses -- and a TypeError if `self` is no
    /// object or `proto` is neither an object nor null.
    /// `Reflect`'s, not `Object.setPrototypeOf`'s, which throws where
    /// this returns false and returns its argument where this throws.
    pub fn set_prototype(self, vm: &mut Vm, proto: Local) -> Result<bool> {
        let (o, p) = (vm.host_value(self, "Local::set_prototype"), vm.host_value(proto, "Local::set_prototype"));
        // (Inside the operation, as every other check of an operation's
        // is: an argument it refuses is still an operation of the host's,
        // and it ends the life of the `Local`s and of the last error as
        // one it accepted does. Checked outside, a refusal left both
        // alive and this one operation answered `Vm::thrown` with the
        // error before it.)
        vm.host_op(|vm| {
            if !crate::props::is_object(o) {
                return Err(Error::type_error(format!("{} is not an object", crate::vm::shown(o))));
            }
            if !(p.is_null() || crate::props::is_object(p)) {
                return Err(Error::type_error("Object prototype may only be an Object or null"));
            }
            vm.set_prototype(o, p)
        })
    }

    /// `self instanceof f`.
    pub fn instance_of(self, vm: &mut Vm, f: Local) -> Result<bool> {
        let (v, f) = (vm.host_value(self, "Local::instance_of"), vm.host_value(f, "Local::instance_of"));
        vm.host_op(|vm| vm.instance_of(v, f))
    }

    /// The keys a `for (k in self)` visits, as an array of strings.
    pub fn for_in_keys(self, vm: &mut Vm) -> Result<Local> {
        let o = vm.host_value(self, "Local::for_in_keys");
        let v = vm.host_op(|vm| vm.for_in_keys(o))?;
        Ok(vm.local(v))
    }

    /// ECMAScript ToNumber: a string parsed, an object through its
    /// `@@toPrimitive`, `valueOf` or `toString`, a Symbol's or a BigInt's
    /// TypeError the error.
    pub fn to_number(self, vm: &mut Vm) -> Result<f64> {
        let v = vm.host_value(self, "Local::to_number");
        vm.host_op(|vm| vm.to_number(v))
    }

    /// `self.call(this, ...args)`: a function of JavaScript's, a native,
    /// a bound function or a proxy. A TypeError if it isn't callable.
    pub fn call_other(self, vm: &mut Vm, this: Local, args: &[Local]) -> Result<Local> {
        let (f, this) = (vm.host_value(self, "Local::call_other"), vm.host_value(this, "Local::call_other"));
        let v = vm.host_args(args, "Local::call_other", |vm, args| {
            vm.host_op(|vm| {
                vm.poll_interrupt()?;
                vm.call_other(f, this, args)
            })
        })?;
        Ok(vm.local(v))
    }

    /// `new self(...args)`: a function of JavaScript's, a class, or a
    /// native that constructs (`Array`, `Object`). A TypeError if it is
    /// not a constructor.
    pub fn construct_other(self, vm: &mut Vm, args: &[Local]) -> Result<Local> {
        let f = vm.host_value(self, "Local::construct_other");
        let v = vm.host_args(args, "Local::construct_other", |vm, args| {
            vm.host_op(|vm| {
                vm.poll_interrupt()?;
                vm.construct_other(f, args)
            })
        })?;
        Ok(vm.local(v))
    }

    /// `typeof self`, a string.
    pub fn type_of(self, vm: &mut Vm) -> Local {
        let v = vm.host_value(self, "Local::type_of");
        let s = vm.type_of_own(v);
        vm.local(s)
    }

    /// Its code units if it is a string, borrowed from the VM: the
    /// collector may move the string at the next allocation, which needs
    /// `&mut Vm`, and dropping the VM frees it. A cons string's units (a
    /// concatenation's, see `Vm::new_cons`) are copied out of its pieces,
    /// not made flat: that would allocate, which a shared borrow mustn't
    /// (it would move the string another call's slice reads), and
    /// outside a run, in no VM's heap (#70).
    ///
    /// ```no_run
    /// use cloison::vm::{Local, Vm};
    /// let mut vm = Vm::new();
    /// let s = Local::string(&mut vm, &[0x61; 3]);
    /// assert_eq!(s.string_units(&vm).as_deref(), Some(&[0x61; 3][..]));
    /// ```
    ///
    /// The units can't outlive the VM (#69):
    ///
    /// ```compile_fail,E0597
    /// use cloison::vm::{Local, Vm};
    /// let units = {
    ///     let mut vm = Vm::new();
    ///     let s = Local::string(&mut vm, &[0x61; 64]);
    ///     s.string_units(&vm).unwrap()
    /// };
    /// ```
    ///
    /// Nor live across an allocation, a run or an operation:
    ///
    /// ```compile_fail,E0502
    /// use cloison::vm::{Local, Vm};
    /// let mut vm = Vm::new();
    /// let s = Local::string(&mut vm, &[0x61; 64]);
    /// let units = s.string_units(&vm).unwrap();
    /// Local::string(&mut vm, &[0x62; 64]);
    /// assert_eq!(units[0], 0x61);
    /// ```
    ///
    /// ```compile_fail,E0502
    /// use cloison::vm::{Local, Vm};
    /// let mut vm = Vm::new();
    /// let s = Local::string(&mut vm, &[0x61; 64]);
    /// let units = s.string_units(&vm).unwrap();
    /// vm.run(&cloison::js::compile("1").unwrap()).unwrap();
    /// assert_eq!(units[0], 0x61);
    /// ```
    pub fn string_units(self, vm: &Vm) -> Option<std::borrow::Cow<'_, [u16]>> {
        units_in_place(vm.host_value(self, "Local::string_units"))
    }

    /// Words of in-object storage if it is an object, else 0 (for tests).
    pub fn inline_capacity(self, vm: &Vm) -> u32 {
        let v = vm.host_value(self, "Local::inline_capacity");
        if !crate::props::is_object(v) {
            return 0;
        }
        unsafe { (*Obj::of(v).shape()).capacity.get() }
    }
}

/// The slots of a VM's [`Global`]s: roots, which a collection marks and,
/// moving their cells, updates (`Vm::each_root_slot`); a slot freed holds
/// `undefined` until a new `Global` takes it. Shared with the `Global`s,
/// which free their slots as they drop, the VM or not still there; and
/// the `Global`s' tag of their VM.
pub(crate) struct Globals {
    pub(crate) slots: RefCell<Vec<Value>>,
    free: RefCell<Vec<u32>>,
    /// What the host's [`Local`]s of the VM are tagged with, and checked
    /// against: a number no other VM has or had, and a new one from each
    /// run and each operation that may run JavaScript (`Vm::host_enter`),
    /// which is when a collection may free or move what the host holds.
    /// (Here for [`Global::local`], which has no VM at hand.)
    stamp: std::cell::Cell<u64>,
}

impl Default for Globals {
    fn default() -> Globals {
        Globals { slots: Default::default(), free: Default::default(), stamp: std::cell::Cell::new(next_stamp()) }
    }
}

impl Globals {
    /// `v`, of the VM's, for the host: tagged as the VM's are now.
    #[inline]
    fn local(&self, v: Value) -> Local {
        Local { v, stamp: if v.is_cell() { self.stamp.get() } else { 0 } }
    }
}

/// Who chooses when queued jobs execute. Automatic preserves standalone behavior.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum JobPolicy {
    #[default]
    Automatic,
    HostControlled,
}

/// What a host that owns the job queue answers about a job the engine is
/// making ([`Vm::set_job_host`]).
///
/// The one question so far is the incumbent global, which the HTML event
/// loop needs to attribute a job to the settings object that was current
/// when the job's callback was made, and which a host reads back off a
/// dequeued job with [`Vm::job_incumbent_global`].
pub trait JobHost {
    /// The incumbent global now, as a root of the VM's, or `None` for
    /// none. A host whose incumbent changes keeps a [`Global`] per
    /// settings object and hands back a clone of the current one, which
    /// takes a slot and frees it again.
    ///
    /// Answering with a `Global` rather than making a value is the whole
    /// contract: the engine asks this while it is building a job, with
    /// cells of its own in hand that a collection would move, so the
    /// answer may not run JavaScript and may not allocate in the heap.
    /// Cloning a `Global` does neither -- it is a slot of the VM's that a
    /// collection rewrites. A `Global` of another VM is a panic.
    ///
    /// A [`Local`] this makes, with [`Global::local`], dies when it
    /// returns, as one made in any other callback of the host's does: the
    /// JavaScript that resumes here collects and moves cells, so a `Local`
    /// put away in the host's own state would otherwise be read where the
    /// cell used to be. Keep a value as a `Global`.
    fn incumbent_global(&self) -> Option<Global>;
}

/// A dequeued job, rooted until consumed or dropped. Dropping it abandons
/// the job without running it, so any promise waiting on it never settles.
/// Tokens belong to one VM and cannot be cloned or sent to another thread.
///
/// ```compile_fail,E0277
/// fn send<T: Send>(_: T) {}
/// fn check(t: cloison::vm::JobToken) { send(t); }
/// ```
///
/// ```compile_fail,E0277
/// fn share<T: Sync>(_: &T) {}
/// fn check(t: &cloison::vm::JobToken) { share(t); }
/// ```
///
/// ```compile_fail,E0277
/// fn dup<T: Clone>(_: &T) {}
/// fn check(t: &cloison::vm::JobToken) { dup(t); }
/// ```
pub struct JobToken {
    globals: std::rc::Rc<Globals>,
    tag: i32,
    realm: u32,
    slots: [u32; crate::promise::JOB_VALUES],
}

impl JobToken {
    fn from_record(globals: &std::rc::Rc<Globals>, record: [Value; crate::promise::JOB]) -> JobToken {
        let tag = record[0].as_i32_unchecked();
        let realm = record[crate::promise::JOB - 1].as_i32_unchecked() as u32;
        let mut all = globals.slots.borrow_mut();
        let mut free = globals.free.borrow_mut();
        let slots = std::array::from_fn(|i| {
            let v = record[i + 1];
            match free.pop() {
                Some(idx) => {
                    all[idx as usize] = v;
                    idx
                }
                None => {
                    all.push(v);
                    all.len() as u32 - 1
                }
            }
        });
        JobToken { globals: globals.clone(), tag, realm, slots }
    }

    pub(crate) fn is_of(&self, vm: &Vm) -> bool {
        std::rc::Rc::ptr_eq(&self.globals, &vm.globals)
    }

    /// The realm the job runs in, as [`HandleScope::job_realm`] hands it
    /// out: the index alone, which names a realm of this token's VM.
    pub(crate) fn realm_index(&self) -> u32 {
        self.realm
    }

    /// Its value words, read from the slots that root them.
    fn values(&self) -> [Value; crate::promise::JOB_VALUES] {
        let all = self.globals.slots.borrow();
        std::array::from_fn(|i| all[self.slots[i] as usize])
    }

    /// Whether this is one of the engine's own jobs -- a promise reaction
    /// or a `PromiseResolveThenableJob` -- rather than one the host
    /// enqueued with [`Vm::enqueue_host_job`]. A host that installs its
    /// own queue holds both kinds in one FIFO order and has to tell them
    /// apart to drive them (`IsJSMicroTask`).
    ///
    /// Needs no VM: it is the job's own kind, and a token of another VM
    /// answers about itself.
    pub fn is_engine_job(&self) -> bool {
        crate::promise::is_engine_tag(self.tag)
    }

    fn record(&self) -> [Value; crate::promise::JOB] {
        let all = self.globals.slots.borrow();
        let mut out = [Value::UNDEFINED; crate::promise::JOB];
        out[0] = Value::from_i32(self.tag);
        for (i, &slot) in self.slots.iter().enumerate() {
            out[i + 1] = all[slot as usize];
        }
        out[crate::promise::JOB - 1] = Value::from_i32(self.realm as i32);
        out
    }
}

impl Drop for JobToken {
    fn drop(&mut self) {
        let mut all = self.globals.slots.borrow_mut();
        let mut free = self.globals.free.borrow_mut();
        for &slot in &self.slots {
            all[slot as usize] = Value::UNDEFINED;
            free.push(slot);
        }
    }
}

impl fmt::Debug for JobToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JobToken")
            .field("tag", &self.tag)
            .field("realm", &self.realm)
            .field("slots", &self.slots)
            .finish()
    }
}

/// How [`Vm::run_job`] or [`HandleScope::run_job`](crate::handles::HandleScope::run_job)
/// failed.
///
/// If execution was refused before running the job (another VM's token, a
/// poisoned VM, or a call during JavaScript or another checkpoint),
/// [`RunJobError::Refused`] returns the unconsumed [`JobToken`] alongside the
/// error. If the job ran and threw, [`RunJobError::Failed`] carries the error
/// and the token is consumed.
///
/// ```compile_fail,E0277
/// fn send<T: Send>(_: T) {}
/// fn check(e: cloison::vm::RunJobError) { send(e); }
/// ```
///
/// ```compile_fail,E0277
/// fn share<T: Sync>(_: &T) {}
/// fn check(e: &cloison::vm::RunJobError) { share(e); }
/// ```
#[derive(Debug)]
pub enum RunJobError<E = Error> {
    /// Execution was refused before the job ran; the unconsumed token is returned.
    Refused { token: JobToken, error: E },
    /// The job ran and threw; the token was consumed.
    Failed(E),
}

impl<E> RunJobError<E> {
    /// The underlying error.
    pub fn error(&self) -> &E {
        match self {
            RunJobError::Refused { error, .. } | RunJobError::Failed(error) => error,
        }
    }

    /// Consume this error and return the underlying error, dropping any refused token.
    pub fn into_error(self) -> E {
        match self {
            RunJobError::Refused { error, .. } | RunJobError::Failed(error) => error,
        }
    }

    /// The unconsumed token if execution was refused before running the job.
    pub fn token(&self) -> Option<&JobToken> {
        match self {
            RunJobError::Refused { token, .. } => Some(token),
            RunJobError::Failed(_) => None,
        }
    }

    /// Consume this error and return the unconsumed token if execution was refused.
    pub fn into_token(self) -> Option<JobToken> {
        match self {
            RunJobError::Refused { token, .. } => Some(token),
            RunJobError::Failed(_) => None,
        }
    }
}

impl<E: fmt::Display> fmt::Display for RunJobError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self.error(), f)
    }
}

impl<E: std::error::Error + 'static> std::error::Error for RunJobError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.error())
    }
}

/// A value the host keeps from a VM across its runs and operations: a
/// root of the VM's while it lasts, where a collection finds it and
/// updates it as it moves the cell (#142). (A [`Local`] is valid only
/// until the next run or operation.) Of the VM that made it only: what
/// [`Global::local`] gives is refused by another, as [`Global::new`]
/// refuses another's `Local`. Dropped, its slot is free, its value no
/// longer kept.
///
/// ```
/// use cloison::vm::{Global, Vm, display};
/// let mut vm = Vm::new();
/// let o = vm.run(&cloison::js::compile("({k: 'v'.repeat(3)})").unwrap()).unwrap();
/// let o = Global::new(&vm, o);
/// vm.run(&cloison::js::compile("for (var i = 0; i < 1e6; i++) var x = {i: [i]};").unwrap()).unwrap();
/// let k = vm.intern("k");
/// assert_eq!(display(o.local().get(&mut vm, k).unwrap(), &vm), "vvv");
/// ```
pub struct Global {
    globals: std::rc::Rc<Globals>,
    slot: u32,
}

impl Global {
    /// `v`, of `vm`, kept: a `Local` still valid, from the last run or
    /// operation of `vm`'s. Panics if it is stale or another VM's.
    pub fn new(vm: &Vm, v: Local) -> Global {
        Global::hold(&vm.globals, vm.host_value(v, "Global::new"))
    }

    /// `v` in a slot of `globals`'s.
    fn hold(globals: &std::rc::Rc<Globals>, v: Value) -> Global {
        let mut slots = globals.slots.borrow_mut();
        let slot = match globals.free.borrow_mut().pop() {
            Some(i) => {
                slots[i as usize] = v;
                i
            }
            None => {
                slots.push(v);
                slots.len() as u32 - 1
            }
        };
        Global { globals: globals.clone(), slot }
    }

    /// The value, where it is now (a collection may have moved it), for
    /// its VM's operations until the next run or operation: a [`Local`]
    /// as any, read again after each. (Without the VM, so that it reads
    /// in the arguments of an operation, which borrows the VM: `f.local()
    /// .call_other(&mut vm, this.local(), &[])`. Its VM dropped, it is a
    /// `Local` of no VM.)
    pub fn local(&self) -> Local {
        self.globals.local(self.globals.slots.borrow()[self.slot as usize])
    }

    /// Whether `vm` is the VM that made it.
    pub fn is_of(&self, vm: &Vm) -> bool {
        std::rc::Rc::ptr_eq(&self.globals, &vm.globals)
    }

    /// The raw value in this slot (for callers that already checked
    /// [`Global::is_of`]).
    pub(crate) fn raw_value(&self) -> Value {
        self.globals.slots.borrow()[self.slot as usize]
    }
}

impl Clone for Global {
    /// Another slot holding the value.
    fn clone(&self) -> Global {
        let v = self.globals.slots.borrow()[self.slot as usize];
        Global::hold(&self.globals, v)
    }
}

impl Drop for Global {
    fn drop(&mut self) {
        self.globals.slots.borrow_mut()[self.slot as usize] = Value::UNDEFINED;
        self.globals.free.borrow_mut().push(self.slot);
    }
}

impl fmt::Debug for Global {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Global({})", self.slot)
    }
}

/// What a run ([`Vm::run`], `Vm::enter`, [`Vm::run_module`]) found as it
/// entered, back as it leaves, on return or unwinding (#143): the native
/// stack's limit; the outermost's base (the collector's roots are below
/// it), then none and the marker paused, as between runs; the `WeakRef`
/// targets kept for the job, dropped. A panic (the heap limit's) skips
/// what the code it ran puts back as it returns, which unwinding puts
/// back too: the VM stack's free top (`native_top`: a later run would
/// take itself for nested), the scopes keeping cells from moving
/// (`unmovable`: evacuation would stay off for good) and the handles
/// they root, the direct `eval`s' scopes in use, the realm current (its
/// fields swapped back), the atoms natives hold, a call's pending
/// arguments, `new.target` and callee, the error pending and a
/// conversion's; and its frames' open upvalues and mapped `arguments`
/// (from the VM stack's top it found), which they leave as a return
/// would, with their registers' values (the next run's frames reuse the
/// registers). JS state the panic
/// left half done stays so: a generator running for good, a module
/// evaluating, the promise jobs queued (the next run's to run). Out of a
/// collection, its heap half collected, the VM is poisoned instead (see
/// [`Vm::poisoned`]) and only the fields are put back, no cell touched.
struct RunState {
    vm: *mut Vm,
    outer: bool,
    native_top: *mut Value,
    native_limit: usize,
    in_js: bool,
    draining_jobs: bool,
    unmovable: u32,
    handles: usize,
    held_args: usize,
    cleanup_frames: usize,
    eval_depth: usize,
    realm: u32,
    held: (usize, bool, u64),
    pending_args: (*const Value, usize),
    new_target: Value,
    native_new_target: (Value, Value),
    constructing: bool,
    callee: *mut Object,
}

impl RunState {
    /// `vm` entered for a run whose frame `here` is in: its native stack's
    /// limit from there, and if it is the outermost, its base.
    fn new(vm: &mut Vm, here: usize) -> RunState {
        let outer = vm.heap.gc.stack_base == 0;
        let (in_js, draining_jobs) = (vm.in_js, vm.draining_jobs);
        let saved = (vm.native_top, vm.native_limit, vm.unmovable, vm.handles.len(), vm.eval_depth, vm.realm);
        let held = (vm.held_atoms.len(), vm.holding, vm.held_serial);
        let call = (vm.pending_args, vm.new_target, vm.native_new_target, vm.constructing, vm.callee);
        // (A run inside one keeps the limit the outer run set: the native
        // stack is the one stack, and a fresh budget taken from deeper in
        // it is no budget at all. Zero is "no run yet": what the outermost
        // puts back as it ends.)
        if vm.native_limit == 0 {
            vm.native_limit = crate::stack::limit(here, crate::interp::NATIVE_STACK);
        }
        if outer {
            vm.heap.gc.stack_base = here & !7;
            vm.host_enter();
        }
        RunState {
            vm,
            outer,
            native_top: saved.0,
            native_limit: saved.1,
            in_js,
            draining_jobs,
            unmovable: saved.2,
            handles: saved.3,
            held_args: vm.held_args.len(),
            cleanup_frames: vm.cleanup_frames.len(),
            eval_depth: saved.4,
            realm: saved.5,
            held,
            pending_args: call.0,
            new_target: call.1,
            native_new_target: call.2,
            constructing: call.3,
            callee: call.4,
        }
    }

    /// What the run's code would have put back as it returned, the run
    /// unwinding (see [`RunState`]).
    fn unwound(&self, vm: &mut Vm) {
        vm.eval_depth = self.eval_depth;
        (vm.pending_args, vm.new_target, vm.native_new_target) =
            (self.pending_args, self.new_target, self.native_new_target);
        (vm.constructing, vm.callee) = (self.constructing, self.callee);
        vm.held_atoms.truncate(self.held.0);
        (vm.holding, vm.held_serial) = (self.held.1, self.held.2);
        (vm.osr_regs, vm.redo_call, vm.store_failed) = (std::ptr::null_mut(), false, false);
        (vm.conv_redo, vm.conv_replays, vm.conv_thrown, vm.conv_error) = (false, false, false, None);
        vm.error = None;
        if vm.heap.gc.unfinished {
            return;
        }
        if vm.realm != self.realm {
            crate::realm::enter(vm, self.realm);
        }
        // (A nested run's frames are from the VM stack's free top it
        // found: `Vm::enter`'s, the stack's base. The review of #162.)
        let level = if self.native_top.is_null() { vm.stack.as_mut_ptr() } else { self.native_top };
        vm.close_upvalues(level);
    }
}

impl Drop for RunState {
    fn drop(&mut self) {
        let vm = unsafe { &mut *self.vm };
        if std::thread::panicking() {
            self.unwound(vm);
        }
        debug_assert!(std::thread::panicking() || (vm.unmovable == self.unmovable && vm.native_top == self.native_top));
        vm.native_top = self.native_top;
        vm.unmovable = self.unmovable;
        // (The run's own executions have ended, whether it returned or is
        // unwinding: see `Vm::run_js`. A panic unwinding out of a job's
        // drain leaves `Vm::draining` nothing to put back, so this does.)
        (vm.in_js, vm.draining_jobs) = (self.in_js, self.draining_jobs);
        vm.handles.truncate(self.handles);
        vm.held_args.truncate(self.held_args);
        vm.cleanup_frames.truncate(self.cleanup_frames);
        // (ClearKeptObjects, at the end of the job: not at the end of a
        // run inside one, whose caller is suspended in the frames below
        // and whose `WeakRef` targets this would stop keeping in the
        // middle of its job -- found by review on 2026-12-15. The same
        // boundary the jobs themselves wait for, see `Vm::at_job_boundary`.)
        if vm.at_job_boundary() {
            vm.kept_alive.clear();
        }
        vm.native_limit = self.native_limit;
        if self.outer {
            vm.heap.gc.stack_base = 0;
            vm.pause_marker();
            // (A `Mu`'s work unwound: none is left.)
            #[cfg(feature = "gc-check")]
            {
                vm.no_collect = 0;
            }
        }
    }
}

/// A VM moved, swapped or replaced during its run, found by `what` (see
/// [`Vm::entered`]). An abort, not a panic, whether or not the message
/// can be written: unwinding would put the run's
/// state back in the VM now in its place, and compiled code, which keeps
/// a panic till it has left, would run on with the addresses of the VM's
/// fields where it was.
#[cold]
#[inline(never)]
pub(crate) fn moved_running(what: &str) -> ! {
    // (Not `eprintln!`, which panics if the write fails, stderr closed or
    // full: the unwinding this is here to prevent.)
    use std::io::Write;
    let _ =
        writeln!(std::io::stderr(), "cloison: a Vm was moved or replaced during its run (found by {what}): aborting");
    std::process::abort();
}

impl Drop for Vm {
    fn drop(&mut self) {
        // (A VM a run entered, dropped: a native took it out of its
        // `&mut Vm`, `std::mem::replace` or a swap, and drops it while it
        // runs, #357. Its VM stack, which the native's arguments are a
        // slice of, and its heap would be freed under the native, before
        // `Vm::run_native` checks on its return. A VM running in place is
        // borrowed by its run, and one moved during a run is still
        // `entered_at` its entry: whether it moved or not, nothing of it
        // is torn down.)
        if !self.entered_at.is_null() {
            moved_running("its drop")
        }
        // Unbind mutually-referencing JIT versions first: a panicking
        // finalizer below must not skip releasing them, and no
        // `FinalizeCx` operation needs executable JIT code.
        self.unbind_versions();
        // Pause the background marker/sweeper thread and capture the
        // full poison state (including any marker-thread panic) *before*
        // dropping the marker, which discards the panic record.
        if let Some(m) = &self.heap.gc.marker {
            m.pause();
        }
        let poisoned = self.poisoned();
        self.heap.gc.marker = None;
        if !poisoned {
            let dead = std::mem::take(&mut self.host_data);
            self.heap.gc.host_external_attached = 0;
            self.finalize_host_data(dead);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `own_construct` puts the parked `new.target` aside and gives it
    /// back: a construct the host drives is its own, not the one whose
    /// callback asked for it.
    ///
    /// The window this closes cannot be reached from outside the crate
    /// today -- `cx::host_trampoline` takes the parked entry as it
    /// enters a host constructor, which clears it for anything nested --
    /// so the mechanism is tested here rather than through a script. It
    /// stays because the correctness of a nested construct should not
    /// rest on that ordering: a native that parks an entry without
    /// taking it, with a host callback running inside, would reopen it.
    #[test]
    fn own_construct_puts_the_parked_new_target_aside() {
        let mut vm = Vm::new();
        let outer = (Value::number(1.0), Value::number(2.0));
        vm.native_new_target = outer;
        let inside = vm.own_construct(|vm| vm.native_new_target);
        assert_eq!(inside, (Value::EMPTY, Value::EMPTY), "nothing parked inside");
        assert_eq!(vm.native_new_target, outer, "and the outer entry is back");
    }

    /// A native making a string past the longest through `new_string_with`
    /// (a builder that didn't check), which leaves the RangeError for its
    /// caller to throw: `fill` isn't called.
    fn too_long(vm: &mut Vm, _: Value, _: Args<'_>) -> Result<Value> {
        Ok(vm.mu().new_string_with(MAX_STRING_LEN + 1, |_| unreachable!()).v())
    }

    /// `new_string_with`'s backstop (#65): from a native, a RangeError its
    /// caller throws, caught by the `try` around the call, nothing left
    /// pending past it; `try_new_string_with` throws it itself.
    #[test]
    fn strings_past_the_longest_throw() {
        let mut vm = Vm::new();
        let g = vm.global_obj();
        vm.define_native(g, "tooLong", too_long, 0, crate::jit::Ty::Any, false);
        let src = r#"
var out = [];
try { tooLong(); out.push("none"); } catch (e) { out.push(e.name); }
try { [1].map(tooLong); out.push("none"); } catch (e) { out.push(e.name); }
out.push("after");
out.join();"#;
        let m = crate::js::compile(src).unwrap();
        let r = vm.run_raw(&m).map(display_raw);
        assert_eq!(r.as_deref(), Ok("RangeError,RangeError,after"));
        assert!(!vm.conv_failed());
        let r = vm.try_new_string_with(MAX_STRING_LEN + 1, |_| unreachable!());
        assert_eq!(r.map(display_raw).map_err(|e| e.0), Err("RangeError: Invalid string length".to_string()));
        assert_eq!(vm.try_new_string(&[b'x' as u16]).map(display_raw).ok().as_deref(), Some("x"));
    }

    /// Outside a run nothing would throw what the backstop leaves: a
    /// panic (an embedder's string; see `Vm::try_new_string`).
    #[test]
    #[should_panic(expected = "outside a run")]
    fn strings_past_the_longest_panic_outside_a_run() {
        let mut vm = Vm::new();
        let _ = vm.mu().new_string_with(MAX_STRING_LEN + 1, |_| unreachable!());
    }

    use std::panic::{AssertUnwindSafe, catch_unwind};

    fn cons(vm: &mut Vm) -> Value {
        let src = "'x'.repeat(40) + 'y'.repeat(40)";
        let s = vm.run_raw(&crate::js::compile(src).unwrap()).unwrap();
        assert!(Obj::of(s).elems().is_null());
        s
    }

    /// A run, or a host's operation, that unwinds leaves the VM running
    /// before it running again, and its heap's owner as before (#70).
    #[test]
    fn unwinding_restores_the_running_vm() {
        let mut a = Vm::new();
        let mut b = Vm::new();
        let r = catch_unwind(AssertUnwindSafe(|| b.enter(|_| panic!("unwinding"))));
        assert!(r.is_err());
        assert!(crate::interp::current_vm().is_null());
        assert!(crate::heap::owner(b.global as usize).is_null());
        let pa: *mut Vm = &mut a;
        a.enter(|a| {
            let r = catch_unwind(AssertUnwindSafe(|| b.enter(|_| panic!("unwinding"))));
            assert!(r.is_err());
            assert!(std::ptr::eq(crate::interp::current_vm(), pa));
            let r = catch_unwind(AssertUnwindSafe(|| b.host(&[], &[], |_| -> Result<()> { panic!("unwinding") })));
            assert!(r.is_err());
            assert!(std::ptr::eq(crate::interp::current_vm(), pa));
            assert!(std::ptr::eq(crate::heap::owner(a.global as usize), pa));
            assert!(crate::heap::owner(b.global as usize).is_null());
            Ok(Value::UNDEFINED)
        })
        .unwrap();
        assert!(crate::interp::current_vm().is_null());
        // What `enter` entered, it left (#143).
        assert!(b.heap.gc.stack_base == 0 && b.native_top.is_null() && b.unmovable == 0);
        // And what `host` entered.
        let mut c = Vm::new();
        let r = catch_unwind(AssertUnwindSafe(|| {
            c.host(&[], &[], |c| -> Result<()> {
                c.conv_thrown = true;
                panic!("unwinding")
            })
        }));
        assert!(r.is_err());
        assert!(c.native_top.is_null() && c.unmovable == 0 && !c.conv_thrown && c.handles.is_empty());
        assert!(crate::interp::current_vm().is_null());
    }

    /// `addr(o)`: where object `o` is.
    fn addr(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
        Ok(Value::number(as_object(a[0]) as usize as f64))
    }

    /// A run a panic unwinds out of, the heap limit reached in a handle
    /// scope (`JSON.parse`'s) with an upvalue open, under the embedder's
    /// `catch_unwind`, leaves the VM as between runs: no native stack base
    /// or VM stack top, no scope keeping cells still nor handles, the
    /// upvalue closed, nothing pending; the next run is the outermost, and
    /// its collections move cells (#143). (Interpreted: under the JIT, a
    /// panic in a runtime call aborts. Evacuation off for the first run:
    /// the limit is reached by the script, not by a collection's copies.)
    #[test]
    fn a_run_unwinding_leaves_the_vm_between_runs() {
        let mut vm = Vm::new();
        vm.set_tier_back_edges(i64::MAX);
        vm.heap.gc.set_evacuate(false);
        vm.heap.limit_growth(32 << 20);
        let src = r#"
            var a = [];
            globalThis.count = function () { return a.length; };
            for (;;) a.push(JSON.parse('[[1, 2, 3], {"x": [4, 5]}, "six"]'));"#;
        let m = crate::js::compile(src).unwrap();
        let r = catch_unwind(AssertUnwindSafe(|| vm.run_raw(&m)));
        let msg = r.err().and_then(|p| p.downcast_ref::<String>().cloned());
        assert!(msg.is_some_and(|m| m.contains("out of memory")));
        assert!(!vm.poisoned() && crate::interp::current_vm().is_null());
        assert_eq!((vm.heap.gc.stack_base, vm.unmovable, vm.handles.len(), vm.open_upvalues.len()), (0, 0, 0, 0));
        assert!(vm.native_top.is_null() && vm.native_limit == 0 && vm.error.is_none() && !vm.conv_thrown);
        assert!(vm.kept_alive.is_empty() && vm.mapped_args.is_empty() && vm.eval_depth == 0);
        vm.heap.limit_growth(usize::MAX);
        vm.set_gc_evacuate_all();
        let g = vm.global_obj();
        vm.define_native(g, "addr", addr, 1, crate::jit::Ty::Any, false);
        let src = r#"
            var os = [], at = [], moved = false;
            for (var i = 0; i < 200; i++) { os.push({k: 'v'.repeat(3)}); at.push(addr(os[i])); }
            for (var i = 0; i < 4; i++) {
              $262.gc();
              for (var j = 0; j < os.length; j++) moved = moved || addr(os[j]) != at[j];
            }
            [count() > 1000, moved, os[199].k].join()"#;
        let r = vm.run_raw(&crate::js::compile(src).unwrap()).map(display_raw);
        assert_eq!(r.as_deref(), Ok("true,true,vvv"));
        assert_eq!((vm.heap.gc.stack_base, vm.unmovable), (0, 0));
    }

    /// With the JIT on: the heap limit reached in a runtime call compiled
    /// code made (a push growing the elements, an object out of a full
    /// chunk, a call through the runtime, a constructor's, a run nested in
    /// a native's) unwinds out of the run as in the interpreter, not
    /// aborting the process: the panic is kept till the code left (#324).
    /// The way out runs nothing more: an exit with objects scalar
    /// replacement didn't allocate doesn't allocate them, on a heap the
    /// panic may have left mid-way through a collection (the review of
    /// #324). Collections not moving cells, the default ones, all of them
    /// moving what they can, and the warm tier's code: a panic out of a
    /// collection moving cells poisons the VM, else it runs again after.
    #[test]
    fn a_panic_under_compiled_code_unwinds_out_of_the_run() {
        let srcs = [
            "(function () { var a = []; for (;;) a.push({x: [1, 2, 3]}); })();",
            "var a = []; for (;;) a.push(1.5);",
            "function mk(i) { return {i: i, s: [i, i]}; } var a = []; for (var i = 0; ; i++) a.push(mk(i));",
            "function f(o) { var a = []; for (var i = 0; i < 1000; i++) a.push(o); return a; } \
             var all = []; for (;;) all.push(f.call(null, {}));",
            "var a = []; for (var i = 0; ; i++) { var o = {}; o['k' + (i & 7)] = i; o.q = o; a.push(o); }",
            // `o` and its `inner` scalar replaced, live at the exit of the
            // concatenation's runtime call.
            "function Inner() { this.x = 7; } function Outer(v) { this.v = v; this.inner = new Inner(); } \
             function f(n, w) { var s = 0; for (var i = 0; i < n; i++) { var o = new Outer(i); w = w + i; \
             s += o.inner.x + o.v; } return s > 0 ? w : ''; } \
             var w = ''; for (;;) w = f(1000, w);",
            // In a constructor, inlined; one with a loop, called directly.
            "function P(i) { this.a = [i, i]; this.o = {i: i}; } var all = []; for (var i = 0; ; i++) all.push(new P(i));",
            "function Q(n) { this.a = []; for (var j = 0; j < n; j++) this.a.push({j: j}); } \
             var all = []; for (;;) all.push(new Q(4));",
            // In a function with a loop, called directly: its exit leaves
            // its caller's code too (`direct_exit`).
            "function fill(a, n) { for (var j = 0; j < n; j++) a.push({j: j}); return a; } \
             var all = []; for (;;) all.push(fill([], 4));",
            // In runtime calls that had no way to leave (#358): making
            // `arguments`, the frame's own and an inlined frame's, and a
            // closure of the frame's registers; two cons strings made
            // flat to compare them.
            "function f() { var s = 0; for (var j = 0; j < 2; j++) s += j; return arguments; } \
             function run() { var all = []; for (;;) all.push(f(1, 2, 3, 4, 5, 6, 7, 8)); } run();",
            "function f() { return arguments; } \
             function run() { var all = []; for (;;) all.push(f(1, 2, 3, 4, 5, 6, 7, 8)); } run();",
            "function f(i) { var k = i; return function () { return k; }; } \
             function run() { var all = []; for (;;) all.push(f(1)); } run();",
            "var p = 'p'.repeat(4000), q = 'q'.repeat(4000), all = [], n = 0; \
             function f(a, b) { return a === b; } \
             for (;;) { var a = p + q, b = p + q; if (f(a, b)) n++; all.push(a, b); }",
            // In a run nested in a native's (`$262.evalScript`), called
            // from compiled code.
            "var all = []; function g() { $262.evalScript('for (var j = 0; j < 20000; j++) all.push({j: j, a: [j]});'); } \
             for (;;) g();",
        ];
        // (The warm tier, tiering up early, calls functions with loops
        // directly: an exit in one leaves its caller too, `direct_exit`;
        // and constructors through `cloison_rt_construct`.)
        for evacuate in 0..4 {
            for src in srcs {
                let mut vm = Vm::new();
                match evacuate {
                    0 => vm.heap.gc.set_evacuate(false),
                    1 => {}
                    2 => vm.set_gc_evacuate_all(),
                    _ => {
                        vm.set_warm_tier(true);
                        vm.set_tier_back_edges(2);
                    }
                }
                vm.heap.limit_growth(32 << 20);
                let m = crate::js::compile(src).unwrap();
                let r = catch_unwind(AssertUnwindSafe(|| vm.run_raw(&m)));
                let msg = r.err().and_then(|p| p.downcast_ref::<String>().cloned());
                assert!(msg.is_some_and(|m| m.contains("out of memory")), "{evacuate} {src}");
                assert!(crate::interp::current_vm().is_null() && !crate::jit::panic_pending(), "{evacuate} {src}");
                assert!(vm.native_top.is_null() && vm.error.is_none(), "{evacuate} {src}");
                vm.heap.limit_growth(usize::MAX);
                let again = crate::js::compile("var s = 0; for (var i = 0; i < 100000; i++) s += [i][0]; s").unwrap();
                if vm.poisoned() {
                    assert!(evacuate != 0, "{src}");
                    assert!(vm.run_raw(&again).is_err_and(|e| e.0.contains("poisoned")), "{evacuate} {src}");
                    continue;
                }
                assert_eq!(vm.run_raw(&again).map(display_raw).as_deref(), Ok("4999950000"), "{evacuate} {src}");
                vm.verify_heap();
            }
        }
    }

    thread_local! {
        /// Calls of `mark()` (below) on the thread.
        static MARKS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    }

    /// `mark()`: a native compiled code calls, counted.
    fn mark(_: &mut Vm, _: Value, _: Args<'_>) -> Result<Value> {
        MARKS.with(|m| m.set(m.get() + 1));
        Ok(Value::UNDEFINED)
    }

    /// A panic in a runtime call whose result compiled code used at once,
    /// with no way to leave (#358: `typeof`, `arguments`, a closure
    /// capturing registers, closing upvalues, `===` on two strings, a
    /// `new` settling its constructor's shape), unwinds out of the run as
    /// the others' (#324), not aborting the process, and the code does
    /// nothing with the value the call gave in its place: no store to the
    /// heap, no call of a native, no further instruction of a caller, no
    /// return to the host. Each script counts `before` what it is about to
    /// do and, `after`, what it did (a field written, a global, `mark()`
    /// called); the panic, made at the `nth` call of the runtime function
    /// by compiled code, leaves one thing begun and nothing done after it.
    /// In the hot tier (where every case is to reach its call) and the
    /// warm one, the call in the code entered, in a function it inlines,
    /// and in one it calls directly.
    #[test]
    fn a_panic_in_a_runtime_call_used_at_once_does_nothing_more() {
        use crate::jit::Failpoint::{self, *};
        // (`o.n` counts in step with `after`; `g` keeps what was made.)
        let head = "var before = 0, after = 0, o = {n: 0, v: undefined}; \
                    var x = ['same', 'text'].join(' '), y = ['same', 'text'].join(' '), z = ['same', 'texu'].join(' '); ";
        let cases: &[(Failpoint, &str)] = &[
            // The fused test and jump, either way, then the test's value.
            (
                StrictEq,
                "function f(a, b) { before++; if (a === b) { o.n++; mark(); } else { mark(); o.n++; } after++; } \
              for (var i = 0; i < 30000; i++) f(x, i & 1 ? y : z);",
            ),
            (
                StrictEq,
                "function f(a, b) { before++; if (a !== b) { o.n++; mark(); } else { mark(); o.n++; } after++; } \
              for (var i = 0; i < 30000; i++) f(x, i & 1 ? y : z);",
            ),
            (
                StrictEq,
                "function f(a, b) { before++; var r = a === b; o.v = r; o.n++; mark(); after++; return r; } \
              for (var i = 0; i < 30000; i++) f(x, i & 1 ? y : z);",
            ),
            // In a function with a loop, called directly: returned from.
            (
                StrictEq,
                "function f(a, b) { before++; var r = false; for (var j = 0; j < 2; j++) r = a === b; return r; } \
              function run() { for (var i = 0; i < 30000; i++) { o.v = f(x, i & 1 ? y : z); o.n++; mark(); after++; } } run();",
            ),
            (
                TypeOf,
                "function f(v) { before++; var t = typeof v; o.v = t; o.n++; mark(); after++; return t; } \
              var vs = [1, 'a', {}, undefined, f, 1.5, null, true]; \
              for (var i = 0; i < 30000; i++) f(vs[i & 7]);",
            ),
            (
                TypeOf,
                "function f(v) { before++; var t; for (var j = 0; j < 2; j++) t = typeof v; return t; } \
              var vs = [1, 'a', {}, undefined, f, 1.5, null, true]; \
              function run() { for (var i = 0; i < 30000; i++) { o.v = f(vs[i & 7]); o.n++; mark(); after++; } } run();",
            ),
            // The frame's own `arguments` (made as it is entered: counted
            // by its caller), then an inlined frame's.
            (
                CreateArguments,
                "function f() { var s = 0; for (var j = 0; j < 2; j++) s += j; var g = arguments; \
              o.v = g; o.n++; mark(); after++; return g; } \
              function run() { for (var i = 0; i < 30000; i++) { before++; f(i, 1, 2); } } run();",
            ),
            (
                CreateArguments,
                "function f() { var s = 0; for (var j = 0; j < 2; j++) s += j; return arguments; } \
              function run() { for (var i = 0; i < 30000; i++) { before++; o.v = f(i, 1, 2); o.n++; mark(); after++; } } run();",
            ),
            (
                ArgumentsOf,
                "function f() { var g = arguments; o.v = g; o.n++; mark(); after++; return g; } \
              function run() { for (var i = 0; i < 30000; i++) { before++; f(i, 1, 2); } } run();",
            ),
            (
                ArgumentsOf,
                "function f() { return arguments; } \
              function run() { for (var i = 0; i < 30000; i++) { before++; o.v = f(i, 1, 2); o.n++; mark(); after++; } } run();",
            ),
            (
                CreateClosureLocal,
                "function f(i) { before++; var k = i; var g = function () { return k; }; \
              o.v = g; o.n++; mark(); after++; return g; } \
              for (var i = 0; i < 30000; i++) f(i);",
            ),
            (
                CreateClosureLocal,
                "function f(i) { before++; var k = i; return function () { return k; }; } \
              function run() { for (var i = 0; i < 30000; i++) { o.v = f(i); o.n++; mark(); after++; } } run();",
            ),
            // The function is done; its caller isn't to go on.
            (
                CloseUpvalues,
                "function f(i) { before++; var k = i; return function () { return k; }; } \
              for (var i = 0; i < 30000; i++) { o.v = f(i); o.n++; mark(); after++; }",
            ),
            (
                CloseUpvalues,
                "function f(i) { before++; var k = i; return function () { return k; }; } \
              function run() { for (var i = 0; i < 30000; i++) { o.v = f(i); o.n++; mark(); after++; } } run();",
            ),
            (
                CloseUpvalues,
                "function F(i) { before++; var k = i; this.g = function () { return k; }; } \
              function run() { for (var i = 0; i < 30000; i++) { o.v = new F(i); o.n++; mark(); after++; } } run();",
            ),
            // (Objects of two shapes: one shape settled, the hot tier's
            // code skips the call.)
            (
                ConstructDone,
                "function Q(n, f) { before++; this.a = 0; for (var j = 0; j < n; j++) this.a += j; if (f) this.b = 1; } \
              function run() { for (var i = 0; i < 30000; i++) { o.v = new Q(2, i & 1); o.n++; mark(); after++; } } run();",
            ),
            (
                ConstructDone,
                "function Q(n, f) { before++; this.a = 0; for (var j = 0; j < n; j++) this.a += j; if (f) this.b = 1; } \
              for (var i = 0; i < 30000; i++) { o.v = new Q(2, i & 1); o.n++; mark(); after++; }",
            ),
        ];
        let observe = crate::js::compile("[before - after, o.n - after, after].join()").unwrap();
        let again = crate::js::compile("var s = 0; for (var i = 0; i < 100000; i++) s += [i][0]; s").unwrap();
        let mut reached = std::collections::HashSet::new();
        for (k, &(point, src)) in cases.iter().enumerate() {
            for warm in [false, true] {
                for nth in [1, 2, 3, 50, 2000] {
                    let mut vm = Vm::new();
                    if warm {
                        vm.set_warm_tier(true);
                        vm.set_tier_back_edges(2);
                    }
                    let g = vm.global_obj();
                    vm.define_native(g, "mark", mark, 0, crate::jit::Ty::Any, false);
                    MARKS.with(|m| m.set(0));
                    let m = crate::js::compile(&format!("{head}{src}")).unwrap();
                    crate::jit::fail_at(Some((point, nth)));
                    let r = catch_unwind(AssertUnwindSafe(|| vm.run(&m)));
                    let calls = crate::jit::failpoint_calls();
                    let calls_after = crate::jit::calls_after_failpoint();
                    crate::jit::fail_at(None);
                    let at = format!("case {k} ({point:?}), warm {warm}, call {nth}");
                    assert!(crate::interp::current_vm().is_null() && !crate::jit::panic_pending(), "{at}");
                    assert!(vm.native_top.is_null() && vm.error.is_none() && !vm.poisoned(), "{at}");
                    let state = vm.run(&observe).map(|v| display(v, &vm)).unwrap();
                    let marks = MARKS.with(|m| m.get());
                    match r {
                        // (Fewer calls than `nth` from compiled code: none
                        // failed.)
                        Ok(r) => {
                            assert!(r.is_ok() && calls < nth, "{at}: {calls}");
                            assert_eq!((state.as_str(), marks), ("0,0,30000", 30000), "{at}");
                        }
                        Err(p) => {
                            let msg = p.downcast_ref::<String>().cloned().unwrap_or_default();
                            assert_eq!(msg, format!("failpoint {point:?}"), "{at}");
                            let after: u32 = state.rsplit(',').next().unwrap().parse().unwrap();
                            assert_eq!((state.as_str(), marks), (&*format!("1,0,{after}"), after), "{at}");
                            // (No runtime call with a failpoint after it.)
                            assert_eq!(calls_after, 0, "{at}");
                            reached.insert((k, warm, nth));
                        }
                    }
                    assert_eq!(vm.run(&again).map(|v| display(v, &vm)).as_deref(), Ok("4999950000"), "{at}");
                    vm.verify_heap();
                }
            }
        }
        // Every case made its runtime call from the hot tier's code, at
        // its first call and at a late one (but the frame's own
        // `arguments`: its function is inlined by then, its `arguments`
        // made as `ArgumentsOf`'s cases have them), and from the warm
        // tier's, at its first.
        for (k, &(point, _)) in cases.iter().enumerate() {
            for nth in [1, 2000] {
                let called = reached.contains(&(k, false, nth)) || (point == CreateArguments && nth != 1);
                assert!(called, "case {k} ({point:?}): no call {nth} from hot code");
            }
            assert!(reached.contains(&(k, true, 1)), "case {k} ({point:?}): no call from warm code");
        }
    }

    /// A panic in a runtime call a compiled regular expression makes (a
    /// class, a case fold, astral ranges, for what its code doesn't test
    /// itself) unwinds out of the run too, the match made of the call's
    /// stand-in answer never seen: nothing is stored after it. The code
    /// stops matching at the panic: with two alternatives, the first's
    /// call panicking, the second's (a call too) isn't made, as the
    /// stand-in answer, taken for a mismatch, had the code try it.
    #[test]
    fn a_panic_under_a_compiled_regexp_unwinds_out_of_the_run() {
        use crate::jit::Failpoint::*;
        let cases = [
            (RxWide, "var re = /[\u{e0}-\u{ff}]+z/iu, s = '\u{c9}\u{e9}z';"),
            (RxFold, "var re = /\u{e9}z/iu, s = 'a\u{c9}z';"),
            (RxAstral, "var re = /[\u{1F600}-\u{1F64F}]z/u, s = 'a\u{1F601}z';"),
            // The second alternative's unit past ASCII calls the runtime.
            (RxFold, "var re = /\u{e9}x|[\u{e0}-\u{ff}]y/iu, s = '\u{c9}y';"),
            (RxWide, "var re = /[\u{e0}-\u{ff}]x|\u{e9}y/iu, s = '\u{c9}y';"),
            // (A negated class: no surrogate pair's half, `rx_alone`.)
            (RxWide, "var re = /[^a-z]x|\u{e9}y/iu, s = '\u{c9}y';"),
            (RxAstral, "var re = /[\u{1F600}-\u{1F64F}]x|\u{1F601}|\u{e9}/iu, s = '\u{1F601}';"),
        ];
        for (point, decl) in cases {
            for nth in [1, 2, 500] {
                let mut vm = Vm::new();
                let src = format!(
                    "{decl} var before = 0, after = 0, o = {{v: null}}; \
                     function f() {{ before++; var m = re.exec(s); o.v = m; after++; return m; }} \
                     for (var i = 0; i < 5000; i++) f();"
                );
                let m = crate::js::compile(&src).unwrap();
                crate::jit::fail_at(Some((point, nth)));
                let r = catch_unwind(AssertUnwindSafe(|| vm.run(&m)));
                let calls_after = crate::jit::calls_after_failpoint();
                crate::jit::fail_at(None);
                let msg = r.err().and_then(|p| p.downcast_ref::<String>().cloned());
                assert_eq!(msg, Some(format!("failpoint {point:?}")), "{decl} call {nth}");
                assert_eq!(calls_after, 0, "{decl} call {nth}: the code matched on after the panic");
                assert!(crate::interp::current_vm().is_null() && !crate::jit::panic_pending(), "{point:?} {nth}");
                assert!(vm.native_top.is_null() && vm.error.is_none() && !vm.poisoned(), "{point:?} {nth}");
                let state =
                    crate::js::compile("[before - after, o.v === null || o.v[0].length > 1, re.test(s)].join()");
                let state = vm.run(&state.unwrap()).map(|v| display(v, &vm));
                assert_eq!(state.as_deref(), Ok("1,true,true"), "{decl} {nth}");
                vm.verify_heap();
            }
        }
    }

    /// A heap limit set on the VM: what the builtins know won't fit in it
    /// throws a RangeError before it is made, what fits is made.
    #[test]
    fn results_past_the_heap_limit_throw() {
        let mut vm = Vm::new();
        vm.set_heap_limit(64 << 20);
        let src = "function err(f) { try { f(); return 'none'; } catch (e) { return e.constructor.name; } }\n\
                   [err(() => Array.from({length: 2 ** 24})), err(() => 'x'.repeat(2 ** 26)),\n\
                    err(() => 'x'.padStart(2 ** 26)), err(() => new Array(2 ** 26).join('x')),\n\
                    Array.from({length: 2 ** 20}).length, 'x'.repeat(2 ** 20).length].join()";
        let r = vm.run(&crate::js::compile(src).unwrap()).map(|v| display(v, &vm));
        assert_eq!(r.as_deref(), Ok("RangeError,RangeError,RangeError,RangeError,1048576,1048576"));
        // `split`'s captures of a custom `exec` result: read one by one
        // where a read is seen (a getter), the RangeError once the array
        // must grow past the room, not first.
        let src = "var reads = 0, n = 0; RegExp.prototype.exec = function () { if (n++) return null;\n\
                   this.lastIndex = 1; return {length: 2 ** 53, get 1() { reads++; return 'c'; }}; };\n\
                   var e; try { 'xx'.split(/x/); } catch (x) { e = x.constructor.name; } [e, reads].join()";
        let r = vm.run(&crate::js::compile(src).unwrap()).map(|v| display(v, &vm));
        assert_eq!(r.as_deref(), Ok("RangeError,1"));
        // Array.from and toReversed the same way.
        let src = "var reads = 0, o = {length: 2 ** 24, get 0() { reads++; return 1; }, get 16777215() { reads++; return 1; }}, out = [];\n\
                   for (var f of [() => Array.from(o), () => Array.prototype.toReversed.call(o)])\n\
                   try { f(); } catch (x) { out.push(x.constructor.name); } out.push(reads); out.join()";
        let r = vm.run(&crate::js::compile(src).unwrap()).map(|v| display(v, &vm));
        assert_eq!(r.as_deref(), Ok("RangeError,RangeError,2"));
    }

    /// ToBoolean, the one runtime call compiled code makes with no way to
    /// leave after it (#358), has nothing to panic in: a cons string is
    /// told by its length, not made flat (which allocates).
    #[test]
    fn to_boolean_makes_no_string_flat() {
        let mut vm = Vm::new();
        let s = cons(&mut vm);
        let empty = vm.run_raw(&crate::js::compile("var e = ''; e + e").unwrap()).unwrap();
        vm.heap.limit_growth(0);
        assert!(crate::interp::to_boolean(s) && !crate::interp::to_boolean(empty));
        assert!(Obj::of(s).elems().is_null());
        // In compiled code (`jtofalse`'s runtime call) as well.
        let src = "var s = 'x'.repeat(40) + 'y'.repeat(40), n = 0; \
                   function f(v) { if (v) n++; return !v; } \
                   for (var i = 0; i < 30000; i++) f(i & 1 ? s : ''); n";
        let mut vm = Vm::new();
        let n = vm.run(&crate::js::compile(src).unwrap()).map(|v| display(v, &vm));
        assert_eq!(n.as_deref(), Ok("15000"));
        let s = vm.run_raw(&crate::js::compile("s").unwrap()).unwrap();
        assert!(Obj::of(s).elems().is_null());
    }

    /// `squeeze()`: no more fresh blocks.
    fn squeeze(vm: &mut Vm, _: Value, _: Args<'_>) -> Result<Value> {
        vm.heap.limit_growth(0);
        Ok(Value::UNDEFINED)
    }

    /// A panic out of a collection (the heap limit reached copying cells
    /// out) poisons the VM: its heap half collected, its runs and the
    /// host's operations fail, and it drops (#143).
    #[test]
    fn a_collection_unwinding_poisons_the_vm() {
        let mut vm = Vm::new();
        vm.set_tier_back_edges(i64::MAX);
        vm.set_gc_evacuate_all();
        let g = vm.global_obj();
        vm.define_native(g, "squeeze", squeeze, 0, crate::jit::Ty::Any, false);
        let src = "var a = []; for (var i = 0; i < 200000; i++) a.push({i: i}); squeeze(); $262.gc();";
        let m = crate::js::compile(src).unwrap();
        let r = catch_unwind(AssertUnwindSafe(|| vm.run_raw(&m)));
        let msg = r.err().and_then(|p| p.downcast_ref::<String>().cloned());
        assert!(msg.is_some_and(|m| m.contains("out of memory")));
        assert!(vm.poisoned());
        assert_eq!((vm.heap.gc.stack_base, vm.unmovable), (0, 0));
        assert!(vm.native_top.is_null() && crate::interp::current_vm().is_null());
        let poisoned = |r: Result<Value>| r.is_err_and(|e| e.0.contains("poisoned"));
        assert!(poisoned(vm.run_raw(&crate::js::compile("1").unwrap())));
        let (o, k) = (vm.global_object().value(), vm.intern("a"));
        assert!(poisoned(vm.get(o, k)));
        assert!(matches!(vm.run_module("nowhere.mjs"), Err(ModuleError::Thrown(e)) if e.0.contains("poisoned")));
        assert!(!vm.jobs_pending());
        assert!(vm.dequeue_job().is_none());
        assert!(vm.enqueue_host_job(Local::UNDEFINED).is_err_and(|e| e.0.contains("poisoned")));
        assert!(vm.run_next_job().is_err_and(|e| e.0.contains("poisoned")));
        assert!(vm.checkpoint().is_err_and(|e| e.0.contains("poisoned")));
    }

    /// A record pushed as one widens the elements' type for all of its
    /// words exactly as a store of each word would. Nothing else in the
    /// tree notices if it does not -- these arrays are the engine's own,
    /// no compiled code reads their elements, and the verifier passes
    /// either way -- so this is what holds `vm::push_words` and
    /// `Vm::store_element` to the same shape.
    #[test]
    fn a_record_pushed_as_one_widens_the_elements_type() {
        let mut vm = Vm::new();
        // (Everything the record names made before the record: nothing
        // here collects, and nothing is taken across an allocation.)
        let w = vm.string_constant(&[b'w' as u16]);
        // take: nothing in a push reaches a safepoint, so no cell moves
        // between here and the last use of these.
        let o = vm.mu().new_array().v();
        // take: as `o`.
        let (a, b) = (vm.mu().new_array().v(), vm.mu().new_array().v());
        // Mixed, so the type has to widen past any one of them: an int, a
        // double, an object, undefined, a string, a boolean.
        let r = [Value::from_i32(1), Value::from_f64(1.5), o, Value::UNDEFINED, w, Value::TRUE];
        push_words(&mut vm, Obj::of(a), &r);
        // The same words, one store each, through the path a script takes.
        array_push(&mut vm, b, &r).expect("push");
        let (ea, eb) = (Obj::of(a).shape().live().elems, Obj::of(b).shape().live().elems);
        assert_eq!(ea, eb, "a record as one and a word at a time give the same elements type");
        assert_ne!(ea, crate::object::FieldType::None, "the type widened for the values stored");
        assert_eq!(Obj::of(a).elems_len(), 6);
        // And the words are the words.
        let back: Vec<Value> = (0..6).map(|i| Obj::of(a).elem(i)).collect();
        assert_eq!(back, r.to_vec(), "every word of the record, in order");
    }

    #[test]
    fn host_jobs_reject_poisoned_vm_and_in_finalize() {
        let mut vm = Vm::new();
        vm.set_job_policy(JobPolicy::HostControlled);
        let m = crate::js::compile("Promise.resolve().then(() => 1); Promise.resolve().then(() => 2);").unwrap();
        vm.run(&m).unwrap();
        let token = vm.dequeue_job().unwrap();
        let held = vm.dequeue_job().unwrap();
        assert!(!vm.jobs_pending());
        // The queries answer while the VM is usable.
        assert!(vm.job_promise(&held).is_some());
        // Finalize guard rejects dequeue and checkpoint operations, and
        // the queries that read a token's words.
        vm.heap.gc.in_finalize = 1;
        assert!(catch_unwind(AssertUnwindSafe(|| vm.dequeue_job())).is_err());
        assert!(catch_unwind(AssertUnwindSafe(|| vm.run_next_job())).is_err());
        assert!(catch_unwind(AssertUnwindSafe(|| vm.checkpoint())).is_err());
        assert!(catch_unwind(AssertUnwindSafe(|| vm.enqueue_host_job(Local::UNDEFINED))).is_err());
        assert!(catch_unwind(AssertUnwindSafe(|| vm.job_promise(&held))).is_err());
        assert!(catch_unwind(AssertUnwindSafe(|| vm.job_incumbent_global(&held))).is_err());
        vm.heap.gc.in_finalize = 0;
        // Poisoned VM fails safely without touching the half-collected
        // queue, or the cells a token's words name.
        vm.heap.gc.unfinished = true;
        assert!(!vm.jobs_pending());
        assert!(vm.dequeue_job().is_none());
        assert!(vm.job_promise(&held).is_none());
        assert!(vm.job_incumbent_global(&held).is_none());
        vm.heap.gc.unfinished = false;
        assert!(vm.job_promise(&held).is_some(), "the token is unharmed once the VM is usable again");
        vm.heap.gc.unfinished = true;
        drop(held);
        let err = vm.run_job(token).unwrap_err();
        assert!(err.error().0.contains("poisoned"));
        let recovered = err.into_token().expect("poisoned VM refusal must return token");
        vm.with_handles(|s| {
            let err = s.run_job(recovered).unwrap_err();
            assert!(err.error().message().contains("poisoned"));
            assert!(err.into_token().is_some());
        });
        assert!(vm.enqueue_host_job(Local::UNDEFINED).is_err_and(|e| e.0.contains("poisoned")));
        assert!(vm.run_next_job().is_err_and(|e| e.0.contains("poisoned")));
        assert!(vm.checkpoint().is_err_and(|e| e.0.contains("poisoned")));
    }

    /// `boom(panics)`: if `panics`, a conversion's state left pending (a
    /// redo asked, replays checked, an error), then a panic.
    fn boom(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
        if a.first() == Some(&Value::TRUE) {
            (vm.conv_redo, vm.conv_replays, vm.conv_thrown) = (true, true, true);
            vm.conv_error = Some(Error::type_error("stale"));
            panic!("boom");
        }
        Ok(Value::UNDEFINED)
    }

    /// A run unwinding with frames of its own and of a script it runs
    /// (`$262.evalScript`) holding open upvalues and mapped `arguments`,
    /// a conversion's state pending, leaves them as returns would (the
    /// review of #162): the closures and `arguments` objects kept read and
    /// write their variables, collections moving cells, as after the same
    /// run returning. The outermost run, and one nested in `Vm::enter`
    /// (its frames from `enter`'s VM stack top).
    #[test]
    fn unwinding_closes_frames_as_returns() {
        let setup = |panics: bool| {
            let inner = format!(
                "function f(c) {{ keep.push(function (v) {{ if (v !== undefined) c = v; return c; }}, arguments); \
                 arguments[0] = 'c1'; boom({panics}); }} f('c0');"
            );
            let src = format!(
                "var keep = []; \
                 function outer(a, b) {{ keep.push(function () {{ return a + b; }}, arguments); b = 'b1'; \
                 $262.evalScript({inner:?}); }} \
                 outer('a0', 'b0');"
            );
            crate::js::compile(&src).unwrap()
        };
        let observe = crate::js::compile(
            "for (var i = 0; i < 3; i++) { var junk = []; for (var j = 0; j < 1e4; j++) junk.push({j: j}); $262.gc(); } \
             var r = [keep[0](), keep[1][0], keep[1][1], keep[1].length]; \
             keep[1][0] = 'A'; r.push(keep[0](), keep[2](), keep[3][0]); \
             keep[2]('c2'); r.push(keep[2](), keep[3][0]); keep[3][0] = 'c3'; r.push(keep[2](), keep[3][0]); \
             r.join()",
        )
        .unwrap();
        let fresh = || {
            let mut vm = Vm::new();
            vm.set_tier_back_edges(i64::MAX);
            let g = vm.global_obj();
            vm.define_native(g, "boom", boom, 1, crate::jit::Ty::Any, false);
            vm
        };
        let between = |vm: &Vm| {
            assert!(!vm.conv_redo && !vm.conv_replays && !vm.conv_thrown && vm.conv_error.is_none());
            assert!(vm.open_upvalues.is_empty() && vm.mapped_args.is_empty() && vm.native_top.is_null());
        };
        let mut reference = fresh();
        reference.run_raw(&setup(false)).unwrap();
        reference.set_gc_evacuate_all();
        let expected = reference.run_raw(&observe).map(display_raw).unwrap();
        // (After the frames returned: the variables' last values, and
        // `arguments` still aliasing those the closures captured, #163;
        // SpiderMonkey's and JSC's.)
        assert_eq!(expected, "a0b1,a0,b1,2,Ab1,c1,c1,c2,c2,c3,c3");

        let mut vm = fresh();
        assert!(catch_unwind(AssertUnwindSafe(|| vm.run_raw(&setup(true)))).is_err());
        between(&vm);
        vm.set_gc_evacuate_all();
        assert_eq!(vm.run_raw(&observe).map(display_raw).as_deref(), Ok(&*expected));
        vm.verify_heap();

        let mut vm = fresh();
        let r = vm.enter(|vm| {
            assert!(catch_unwind(AssertUnwindSafe(|| vm.run_raw(&setup(true)))).is_err());
            assert!(vm.heap.gc.stack_base != 0 && vm.open_upvalues.is_empty() && vm.mapped_args.is_empty());
            assert!(!vm.conv_failed() && !vm.conv_redo && !vm.conv_replays);
            vm.set_gc_evacuate_all();
            vm.run_raw(&observe)
        });
        assert_eq!(r.map(display_raw).as_deref(), Ok(&*expected));
        between(&vm);
        assert_eq!(vm.heap.gc.stack_base, 0);
        vm.verify_heap();
    }

    /// A cons string isn't made flat by its VM while another VM's run is
    /// nested in its own: that one is running, not its owner (#70).
    #[test]
    fn a_string_is_made_flat_only_by_the_vm_running() {
        let mut a = Vm::new();
        let mut b = Vm::new();
        let s = cons(&mut a);
        let r = a.enter(|_| {
            let r = catch_unwind(AssertUnwindSafe(|| {
                b.enter(|_| Ok(Value::from_i32(string_units(s).unwrap().len() as i32)))
            }));
            Ok(Value::from_bool(r.is_err()))
        });
        assert_eq!(r.unwrap(), Value::TRUE);
        let n = a.enter(|_| Ok(Value::from_i32(string_units(s).unwrap().len() as i32))).unwrap();
        assert_eq!(n, Value::from_i32(80));
    }

    /// With one VM, as before #222: an atom used before a VM's first
    /// marking is kept by it (the grace then reached back to the VM's
    /// start, `from - 1` the epoch it began in, nothing else marking), and
    /// freed by the next.
    #[test]
    fn an_atom_unused_since_the_marking_before_is_freed() {
        let mut a = Vm::new();
        let gc = crate::js::compile("$262.gc()").unwrap();
        let x = a.intern_name("unusedSinceTheMarkingBefore");
        a.run_raw(&gc).unwrap();
        assert_eq!(a.atoms[x.0 as usize].as_deref(), Some("unusedSinceTheMarkingBefore"));
        a.run_raw(&gc).unwrap();
        assert!(a.atoms[x.0 as usize].as_deref() != Some("unusedSinceTheMarkingBefore"));
    }

    /// An atom used since its heap's marking before is kept by the next,
    /// however many markings other heaps made between, which advance the
    /// process's code epoch too (#222).
    #[test]
    fn an_atom_used_since_the_marking_before_is_kept() {
        let mut a = Vm::new();
        let mut b = Vm::new();
        let gc = crate::js::compile("$262.gc()").unwrap();
        a.run_raw(&gc).unwrap();
        let x = a.intern_name("usedSinceTheMarkingBefore");
        b.run_raw(&gc).unwrap();
        b.run_raw(&gc).unwrap();
        a.run_raw(&gc).unwrap();
        assert_eq!(a.atoms[x.0 as usize].as_deref(), Some("usedSinceTheMarkingBefore"));
        // Unused since, the marking after frees it.
        a.run_raw(&gc).unwrap();
        a.run_raw(&gc).unwrap();
        assert!(a.atoms[x.0 as usize].as_deref() != Some("usedSinceTheMarkingBefore"));
    }

    /// A typed array's `length` getter found in a prototype whose getter
    /// slot is out of line (#329): `Vm::typed_lengths` kept the prototype's
    /// address while collections moved it (only its props array was
    /// pinned), and the next miss put the old copy in an inline cache,
    /// which the JIT then read. (Collections from the VM's making on, as
    /// `CLOISON_GC_VERIFY` has them: which ones move the prototype depends
    /// on the schedule.) What V8, SpiderMonkey and JavaScriptCore give.
    #[test]
    fn typed_length_holders_moved_are_not_kept_by_address() {
        let src = r#"
const TAP = Object.getPrototypeOf(Uint8Array.prototype);
const d = Object.getOwnPropertyDescriptor(TAP, 'length');
const P = {};
for (let i = 0; i < 20; i++) P['k' + i] = i;
Object.defineProperty(P, 'length', d);
Object.setPrototypeOf(P, TAP);
const ta = new Uint8Array(7);
Object.setPrototypeOf(ta, P);
function f(t) { return t.length; }
let sum = 0;
for (let i = 0; i < 100; i++) sum += f(ta);
let keep = [];
for (let r = 0; r < 200; r++) {
  let junk = [];
  for (let i = 0; i < 2000; i++) junk.push({ a: i, b: [i] });
  keep.push(junk[r]);
}
const g = new Function('t', 'let s = 0; for (let i = 0; i < 200000; i++) { s += t.length; if ((i & 1023) == 0) s += [i].length; } return s;');
sum += g(ta);
for (let r = 0; r < 50; r++) {
  let junk = [];
  for (let i = 0; i < 2000; i++) junk.push({ a: i, b: [i] });
  sum += g(ta);
}
sum;
"#;
        let module = crate::js::compile(src).unwrap();
        let mut heap = crate::heap::Heap::new();
        heap.gc.set_evacuate_all();
        heap.gc.verify = 64 << 10;
        heap.budget = heap.gc.budget();
        let mut vm = Vm::with_heap(heap);
        assert_eq!(vm.run_raw(&module).map(display_raw).as_deref(), Ok("71410696"));
    }

    /// `known(ta, p)`: what `Vm::typed_lengths` gives for typed array
    /// `ta`: 0 nothing, 1 prototype `p`, 2 another address.
    fn known(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
        let r = match vm.known_typed_length(Obj::of(a[0])) {
            None => 0,
            Some(h) if h == Obj::of(a[1]) => 1,
            Some(_) => 2,
        };
        Ok(Value::from_i32(r))
    }

    /// What a collection moving cells does to the VM's caches of addresses
    /// (`gc::Evacuation`).
    fn forget(vm: &mut Vm, _: Value, _: Args<'_>) -> Result<Value> {
        vm.forget_lookups();
        Ok(Value::UNDEFINED)
    }

    /// The same as the test above (#329), whatever the collections'
    /// schedule: what `Vm::typed_lengths` knows goes with the other caches
    /// of addresses a collection moving cells forgets (else the holder
    /// would be known at its old address). (A collection could also drop
    /// it as shapes died, so `forget_lookups` is called alone.)
    #[test]
    fn typed_lengths_are_forgotten_with_the_lookups() {
        let src = r#"
const TAP = Object.getPrototypeOf(Uint8Array.prototype);
const P = {};
for (let i = 0; i < 20; i++) P['k' + i] = i;
Object.defineProperty(P, 'length', Object.getOwnPropertyDescriptor(TAP, 'length'));
Object.setPrototypeOf(P, TAP);
const ta = new Uint8Array(7);
Object.setPrototypeOf(ta, P);
function f(t) { return t.length; }
for (let i = 0; i < 100; i++) f(ta);
const before = known(ta, P);
forget();
before + "," + known(ta, P);
"#;
        let module = crate::js::compile(src).unwrap();
        let mut vm = Vm::new();
        vm.set_tier_back_edges(i64::MAX);
        let g = vm.global_obj();
        vm.define_native(g, "known", known, 2, crate::jit::Ty::Any, false);
        vm.define_native(g, "forget", forget, 0, crate::jit::Ty::Any, false);
        assert_eq!(vm.run_raw(&module).map(display_raw).as_deref(), Ok("1,0"));
    }

    thread_local! {
        /// The VM the natives below swap the running one with.
        static OTHER: std::cell::RefCell<Option<Vm>> = const { std::cell::RefCell::new(None) };
    }

    /// The running VM swapped with the other, as safe code may through a
    /// native's `&mut Vm`.
    fn swap_with_other(vm: &mut Vm) {
        OTHER.with(|o| std::mem::swap(vm, o.borrow_mut().as_mut().unwrap()));
    }

    /// `swap()`: the running VM swapped with another.
    fn swap_vm(vm: &mut Vm, _: Value, _: Args<'_>) -> Result<Value> {
        swap_with_other(vm);
        Ok(Value::UNDEFINED)
    }

    /// What a native that dropped the running VM tells, on the standard
    /// output, if it goes on past the drop.
    const AFTER_DROP: &str = "cloison-test: past the drop";

    /// Tell [`AFTER_DROP`], then read `args`, which the VM dropped held.
    fn past_the_drop(args: &[Value]) -> Result<Value> {
        use std::io::Write;
        let mut out = std::io::stdout();
        let _ = writeln!(out, "{AFTER_DROP}").and_then(|()| out.flush());
        Ok(Value::number(args.iter().filter(|v| v.is_cell()).count() as f64))
    }

    /// `replace(...)`: a new VM put in the running one's place
    /// (`std::mem::replace`'s short form), the one running dropped, then
    /// the arguments read (a slice of its VM stack).
    fn replace_vm(vm: &mut Vm, _: Value, args: Args<'_>) -> Result<Value> {
        drop(std::mem::take(vm));
        past_the_drop(&args)
    }

    /// `swapDrop(...)`: the swap, then the VM that was running, now in
    /// the other's place, dropped, and the arguments read.
    fn swap_vm_and_drop(vm: &mut Vm, _: Value, args: Args<'_>) -> Result<Value> {
        swap_with_other(vm);
        drop(OTHER.with(|o| o.borrow_mut().take()));
        past_the_drop(&args)
    }

    /// `swapPanic()`: the swap, then a panic.
    fn swap_vm_and_panic(vm: &mut Vm, _: Value, _: Args<'_>) -> Result<Value> {
        swap_with_other(vm);
        panic!("after the swap")
    }

    /// `swapGet()`: the swap, then an operation on the VM now in the
    /// running one's place, a getter's call: the operation of a VM
    /// between runs, which it is. (An exit if it fails: not the abort
    /// the test expects.)
    fn swap_vm_and_get(vm: &mut Vm, _: Value, _: Args<'_>) -> Result<Value> {
        swap_with_other(vm);
        let (g, k) = (vm.global_object().value(), vm.intern("got"));
        let r = vm.get(g, k);
        if r.as_ref().ok().map(|&v| display_raw(v)).as_deref() != Some("100000") {
            eprintln!("the getter: {r:?}");
            std::process::exit(1);
        }
        r
    }

    /// `swapUse()`: the swap, then an operation on the VM that was
    /// running, where it is now.
    fn swap_vm_and_use(vm: &mut Vm, _: Value, _: Args<'_>) -> Result<Value> {
        swap_with_other(vm);
        OTHER.with(|o| {
            let mut o = o.borrow_mut();
            let o = o.as_mut().unwrap();
            let (g, k) = (o.global_object().value(), o.intern("got"));
            o.get(g, k)
        })
    }

    /// `swapBack()`: the swap, and the swap back: the running VM is where
    /// it was as the native returns.
    fn swap_vm_and_back(vm: &mut Vm, _: Value, _: Args<'_>) -> Result<Value> {
        swap_with_other(vm);
        swap_with_other(vm);
        Ok(Value::number(1.0))
    }

    /// `swapGetSwap()`: the swap, then a getter of the VM now in the
    /// running one's place which calls that VM's `swap()`: the first VM
    /// is back in its place, under the getter's frames.
    fn swap_vm_and_get_swap(vm: &mut Vm, _: Value, _: Args<'_>) -> Result<Value> {
        swap_with_other(vm);
        let (g, k) = (vm.global_object().value(), vm.intern("swapsBack"));
        vm.get(g, k)
    }

    /// A run of hot code calling native `name` (one of the above) midway,
    /// from compiled code if `jit`: its result.
    fn run_swapping(name: &str, jit: bool) -> Result<String> {
        // (`swapsBack`, after its swap: names and objects the VM it runs
        // in then, were it another, wouldn't have.)
        const GETTER: &str = r#"
            Object.defineProperty(globalThis, 'got', {get() {
                var a = []; for (var i = 0; i < 1e5; i++) a.push({i});
                return a.length;
            }});
            Object.defineProperty(globalThis, 'swapsBack', {get() {
                var o = {}; for (var i = 0; i < 3000; i++) o['only_in_the_other_' + i] = i;
                var before = Object.keys(o)[2999];
                swap();
                var ks = []; for (var k in o) ks.push(k);
                var b = []; for (var i = 0; i < 1e5; i++) b.push({i, s: 'x' + i, ['q' + i % 100]: o});
                return before + ks[2999] + b.length;
            }});"#;
        let mut other = Vm::new();
        let og = other.global_obj();
        other.define_native(og, "swap", swap_vm, 0, crate::jit::Ty::Any, false);
        other.run(&crate::js::compile(GETTER).unwrap()).unwrap();
        OTHER.with(|o| *o.borrow_mut() = Some(other));
        let mut vm = Box::new(Vm::new());
        if !jit {
            vm.set_tier_back_edges(i64::MAX);
        }
        let g = vm.global_obj();
        let natives: [(&str, NativeFn); 8] = [
            ("swap", swap_vm),
            ("replace", replace_vm),
            ("swapPanic", swap_vm_and_panic),
            ("swapGet", swap_vm_and_get),
            ("swapUse", swap_vm_and_use),
            ("swapBack", swap_vm_and_back),
            ("swapGetSwap", swap_vm_and_get_swap),
            ("swapDrop", swap_vm_and_drop),
        ];
        for (n, f) in natives {
            vm.define_native(g, n, f, 0, crate::jit::Ty::Any, false);
        }
        let src = format!(
            r#"{GETTER}
            function mk(i) {{ return {{a: i, b: i + 1}}; }}
            function cnt(n) {{ var s = 0; for (var i = 0; i < n; i++) s += mk(i).b; return s; }}
            function f(k) {{
                var r = cnt(1000);
                if (k == 150) r += {name}(mk(1), 'a'.repeat(50), [k]) | 0;
                return r + cnt(1000);
            }}
            var r = 0; for (var k = 0; k < 300; k++) r += f(k);
            r"#
        );
        let r = vm.run(&crate::js::compile(&src).unwrap()).map(|v| display(v, &vm));
        OTHER.with(|o| *o.borrow_mut() = None);
        r
    }

    /// `run_swapping(name, jit)` in a child process, which must abort
    /// with `found` as what found the VM moved (test `test`), and nothing
    /// have panicked before (but the native, if `panics`): the run didn't
    /// go on. And the same with a standard error that can't be written
    /// (full): reporting mustn't panic, which would unwind through the
    /// run. (A panic is told on the standard output, by a hook: the run
    /// that goes on, or unwinds, with the wrong VM may well abort too.)
    fn swapping_aborts(test: &str, name: &str, jit: bool, found: &str, panics: bool) {
        use std::io::Write;
        use std::os::unix::process::ExitStatusExt;
        const PANICKED: &str = "cloison-test: a panic";
        if std::env::var_os("CLOISON_TEST_ABORTS").is_some() {
            std::panic::set_hook(Box::new(|_| {
                let mut out = std::io::stdout();
                let _ = writeln!(out, "{PANICKED}").and_then(|()| out.flush());
            }));
            let _ = run_swapping(name, jit);
            return;
        }
        let child = |stderr: Option<std::fs::File>| {
            let mut c = std::process::Command::new(std::env::current_exe().unwrap());
            c.args([&format!("vm::tests::{test}"), "--exact", "--nocapture", "--test-threads=1"]);
            c.env("CLOISON_TEST_ABORTS", "1");
            if let Some(f) = stderr {
                c.stderr(f);
            }
            c.output().unwrap()
        };
        let aborted = |out: &std::process::Output| {
            let (err, said) = (String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
            assert_eq!(out.status.signal(), Some(libc::SIGABRT), "{err}");
            assert_eq!(said.contains(PANICKED), panics, "{err}");
            assert!(!said.contains(AFTER_DROP), "{err}");
        };
        let out = child(None);
        aborted(&out);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains(&format!("moved or replaced during its run (found by {found})")), "{err}");
        if cfg!(target_os = "linux") {
            let full = std::fs::OpenOptions::new().write(true).open("/dev/full").unwrap();
            aborted(&child(Some(full)));
        }
    }

    /// A native that swaps the running VM with another through its `&mut
    /// Vm` aborts the process as it returns (#357: the run went on with
    /// the other VM in the place its frames, its compiled code and
    /// `interp::current_vm` name, to an out-of-bounds panic or a
    /// segmentation fault).
    #[test]
    fn a_native_swapping_the_running_vm_aborts() {
        swapping_aborts("a_native_swapping_the_running_vm_aborts", "swap", false, "a native", false);
    }

    /// The same, the native called from compiled code.
    #[test]
    fn a_native_swapping_the_running_vm_aborts_compiled_code() {
        swapping_aborts("a_native_swapping_the_running_vm_aborts_compiled_code", "swap", true, "a native", false);
    }

    /// A native that replaces the running VM and drops it aborts the
    /// process in the drop: past it, it would read its arguments in the
    /// VM stack freed (the abort as it returns came too late).
    #[test]
    fn a_native_replacing_the_running_vm_aborts() {
        swapping_aborts("a_native_replacing_the_running_vm_aborts", "replace", true, "its drop", false);
    }

    /// The same, interpreted.
    #[test]
    fn a_native_replacing_the_running_vm_aborts_interpreted() {
        swapping_aborts("a_native_replacing_the_running_vm_aborts_interpreted", "replace", false, "its drop", false);
    }

    /// The same of a native that swaps the running VM with another, then
    /// drops it where it moved.
    #[test]
    fn a_native_dropping_the_running_vm_it_swapped_aborts() {
        swapping_aborts("a_native_dropping_the_running_vm_it_swapped_aborts", "swapDrop", true, "its drop", false);
    }

    /// The same of one that panics after the swap: unwinding would put the
    /// run's state back in the other VM.
    #[test]
    fn a_native_swapping_the_running_vm_aborts_unwinding() {
        swapping_aborts("a_native_swapping_the_running_vm_aborts_unwinding", "swapPanic", false, "a native", true);
    }

    /// Until the native returns, the VM it put in the running one's place
    /// isn't taken for it: its operations enter it, as between runs.
    #[test]
    fn a_vm_swapped_in_is_not_the_running_one() {
        swapping_aborts("a_vm_swapped_in_is_not_the_running_one", "swapGet", true, "a native", false);
    }

    /// And the running one, where the native moved it, isn't entered
    /// again: that would drop the code its frames run (`Vm::rehome`).
    #[test]
    fn a_running_vm_moved_is_not_entered_again() {
        swapping_aborts("a_running_vm_moved_is_not_entered_again", "swapUse", true, "a run entering it", false);
    }

    /// The VM swapped in can swap the first back, from a native of its
    /// own, called by its getter that the first VM's native ran: the VM
    /// in place is then one entered there, but not the one that native
    /// was given, whose frames would run on with the first VM (an
    /// out-of-bounds panic in `Vm::atom_name`).
    #[test]
    fn a_vm_swapped_in_swapping_back_aborts() {
        swapping_aborts("a_vm_swapped_in_swapping_back_aborts", "swapGetSwap", false, "a native", false);
    }

    /// The same, from compiled code.
    #[test]
    fn a_vm_swapped_in_swapping_back_aborts_compiled_code() {
        swapping_aborts("a_vm_swapped_in_swapping_back_aborts_compiled_code", "swapGetSwap", true, "a native", false);
    }

    /// A native that swaps the running VM back before it returns did
    /// nothing: the run goes on.
    #[test]
    fn a_native_swapping_the_running_vm_back_runs_on() {
        for jit in [false, true] {
            assert_eq!(run_swapping("swapBack", jit).as_deref(), Ok("300300001"));
        }
    }

    /// What looks recursive: what a function calls by name, a
    /// method's too (`<visit>`), and not the fields named as functions
    /// (`a.P |= 1`, as minified code's), nor a global read for a
    /// property (`C.parent`), nor a method named as others (`add`).
    #[test]
    fn recursive_functions_follow_calls_only() {
        let m = crate::js::compile(
            r#"
function fib(n) { return n < 2 ? n : fib(n - 1) + fib(n - 2); }
function isEven(n) { return n == 0 || isOdd(n - 1); }
function isOdd(n) { return n != 0 && isEven(n - 1); }
function P(a) { a.Q |= 1; }
function Q(a) { a.P |= 1; return P(a); }
function C(a) { C.parent.call(this, a); }
var o = {};
o.visit = function (n) { if (n) this.visit(n.next); };
o.R = function (a) { return a.R; };
function Bag() {}
Bag.prototype.add = function (x) {};
function Steps() {}
Steps.prototype.add = function (x) { this.bag.add(x); };"#,
        )
        .unwrap();
        let recursive = recursive_functions(&m);
        let names: Vec<&str> =
            (m.functions.iter().zip(recursive)).filter(|(_, r)| *r).map(|(f, _)| f.name.as_str()).collect();
        assert_eq!(names, ["fib", "isEven", "isOdd", "<visit>"]);
    }
}
