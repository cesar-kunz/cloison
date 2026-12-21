//! Handle scopes: values the host holds rooted, across runs and
//! operations, until the scope ends (#369).
//!
//! A [`Local`] is a value valid until the VM's next run or operation
//! that may run JavaScript, checked at each entry by its tag (#359). A
//! [`Global`] keeps one for as long as the host likes. Between the two,
//! a [`HandleScope`] keeps every value it hands out, a
//! [`ScopedLocal`], for as long as the scope is open:
//!
//! ```
//! use cloison::object::Atom;
//! use cloison::vm::Vm;
//! let make = cloison::js::compile("({answer: 41})").unwrap();
//! let churn = cloison::js::compile("for (var i = 0; i < 1e5; i++) var x = {i: [i]}; $262.gc();").unwrap();
//! let mut vm = Vm::new();
//! let n = vm.with_handles(|s| {
//!     let object = s.run(&make).map_err(|e| s.owned_error(e))?;
//!     let key = s.string("answer").map_err(|e| s.owned_error(e))?;
//!     // JavaScript that allocates and collects: `object` and `key` are
//!     // roots of the scope's, updated as the collector moves them.
//!     s.run(&churn).map_err(|e| s.owned_error(e))?;
//!     let answer = s.get_keyed(object, key).map_err(|e| s.owned_error(e))?;
//!     s.to_number(answer).map_err(|e| s.owned_error(e))
//! });
//! assert_eq!(n.unwrap(), 41.0);
//! ```
//!
//! Which to use:
//! - a [`Local`] for a value used at once, read again after each
//!   operation (no root, no cost but a compare);
//! - a scope for the values of a sequence of operations, rooted until it
//!   ends: one slot each (their memory and their cells' kept until the
//!   scope ends, so a loop that makes many opens a scope per round, see
//!   [`HandleScope::scope`]);
//! - a [`Global`] for a value kept past the scope, across calls of the
//!   host's ([`HandleScope::persist`], [`HandleScope::local`]).
//!
//! The scope's identity is a lifetime, `'s`, that the closure
//! [`Vm::with_handles`] runs takes for any one: a brand. It is invariant,
//! so the `ScopedLocal<'s>` of one scope is of no other's type, nor can
//! it leave the closure (its result's type is chosen outside it). The
//! scope gives no `&mut Vm`: the VM can't be swapped or dropped under it.
//!
//! Each case that doesn't compile below fails with E0521 ("borrowed data
//! escapes outside of closure", the note naming `ScopedLocal<'s>` as
//! invariant over `'s`), and is followed by the same code made right,
//! which compiles: the brand is what each one breaks.
//!
//! A `ScopedLocal` escaping its scope:
//!
//! ```compile_fail,E0521
//! let mut vm = cloison::vm::Vm::new();
//! let mut kept = None;
//! vm.with_handles(|s| kept = Some(s.global_object()));
//! ```
//!
//! ```
//! let mut vm = cloison::vm::Vm::new();
//! let mut kept = None;
//! vm.with_handles(|s| {
//!     let g = s.global_object();
//!     kept = Some(s.persist(g));
//! });
//! ```
//!
//! Kept in a `static`:
//!
//! ```compile_fail,E0521
//! use cloison::handles::ScopedLocal;
//! static KEPT: std::sync::Mutex<Option<ScopedLocal<'static>>> = std::sync::Mutex::new(None);
//! let mut vm = cloison::vm::Vm::new();
//! vm.with_handles(|s| *KEPT.lock().unwrap() = Some(s.global_object()));
//! ```
//!
//! ```
//! thread_local!(static KEPT: std::cell::RefCell<Option<cloison::vm::Global>> = Default::default());
//! let mut vm = cloison::vm::Vm::new();
//! vm.with_handles(|s| {
//!     let g = s.global_object();
//!     KEPT.with(|k| *k.borrow_mut() = Some(s.persist(g)));
//! });
//! ```
//!
//! Given to the scope of another VM's, both open:
//!
//! ```compile_fail,E0521
//! let (mut a, mut b) = (cloison::vm::Vm::new(), cloison::vm::Vm::new());
//! a.with_handles(|sa| {
//!     let x = sa.global_object();
//!     b.with_handles(|sb| sb.display(x));
//! });
//! ```
//!
//! ```
//! let (mut a, mut b) = (cloison::vm::Vm::new(), cloison::vm::Vm::new());
//! a.with_handles(|sa| {
//!     let x = sa.global_object();
//!     b.with_handles(|sb| {
//!         let y = sb.global_object();
//!         sb.display(y)
//!     });
//!     sa.display(x)
//! });
//! ```
//!
//! Or to an inner scope of the same VM's without [`Lift`]:
//!
//! ```compile_fail,E0521
//! let mut vm = cloison::vm::Vm::new();
//! vm.with_handles(|s| {
//!     let x = s.global_object();
//!     s.scope(|inner, _| inner.display(x));
//! });
//! ```
//!
//! ```
//! let mut vm = cloison::vm::Vm::new();
//! vm.with_handles(|s| {
//!     let x = s.global_object();
//!     s.scope(|inner, up| inner.display(up.lift(x)));
//! });
//! ```
//!
//! An outer scope rooting while an inner one is open (the inner one's
//! end would cut that root, its slot going to the next value rooted):
//!
//! ```compile_fail,E0501
//! let mut vm = cloison::vm::Vm::new();
//! vm.with_handles(|outer| {
//!     outer.scope(|inner, _| {
//!         inner.array();
//!         outer.array();
//!     });
//! });
//! ```
//!
//! ```
//! let mut vm = cloison::vm::Vm::new();
//! vm.with_handles(|outer| {
//!     let a = outer.escape_scope(|inner, _| Ok(inner.array())).unwrap();
//!     let b = outer.array();
//!     assert_eq!(outer.display(a), outer.display(b));
//! });
//! ```
//!
//! The VM replaced under an open scope (its slots then the other's):
//!
//! ```compile_fail,E0499
//! use cloison::vm::Vm;
//! let mut vm = Vm::new();
//! vm.with_handles(|s| {
//!     s.array();
//!     vm = Vm::new();
//! });
//! ```
//!
//! A `ScopedLocal` made up (its fields are private), or a raw value
//! given for one, doesn't compile either:
//!
//! ```compile_fail,E0451
//! let l = cloison::handles::ScopedLocal { slot: 0, brand: std::marker::PhantomData };
//! ```
//!
//! ```compile_fail,E0308
//! let mut vm = cloison::vm::Vm::new();
//! vm.with_handles(|s| s.display(cloison::value::Value::from_i32(1)));
//! ```
//!
//! A [`Lift`] kept past its inner scope, to be used in another:
//!
//! ```compile_fail,E0521
//! let mut vm = cloison::vm::Vm::new();
//! vm.with_handles(|s| {
//!     let mut kept = None;
//!     s.scope(|_, up| kept = Some(up));
//! });
//! ```
//!
//! ```
//! let mut vm = cloison::vm::Vm::new();
//! vm.with_handles(|s| {
//!     let x = s.global_object();
//!     for _ in 0..2 {
//!         s.scope(|inner, up| inner.display(up.lift(x)));
//!     }
//! });
//! ```
//!
//! A value of one inner scope used in its sibling:
//!
//! ```compile_fail,E0521
//! let mut vm = cloison::vm::Vm::new();
//! vm.with_handles(|s| {
//!     let mut first = None;
//!     s.scope(|a, _| first = Some(a.global_object()));
//!     s.scope(|b, _| b.display(first.unwrap()));
//! });
//! ```
//!
//! ```
//! let mut vm = cloison::vm::Vm::new();
//! vm.with_handles(|s| {
//!     let first = s.escape_scope(|a, _| Ok(a.global_object())).unwrap();
//!     s.scope(|b, up| b.display(up.lift(first)));
//! });
//! ```
//!
//! A string's units are copied out, not borrowed from the heap: the
//! scope is reached through a context that borrows nothing (see
//! [`crate::cx`]), so nothing would stop the string from moving under a
//! slice of it. The value itself is read again from its slot, which the
//! collector updates:
//!
//! ```
//! let m = cloison::js::compile("'x'.repeat(64)").unwrap();
//! let mut vm = cloison::vm::Vm::new();
//! vm.with_handles(|s| {
//!     let x = s.run(&m).unwrap();
//!     let units = s.string_units(x).unwrap();
//!     s.run(&m).unwrap();
//!     assert_eq!(units, s.string_units(x).unwrap());
//! });
//! ```
//!
//! While several `ScopedLocal`s live across operations, each borrowing
//! the scope only for its call:
//!
//! ```
//! let mut vm = cloison::vm::Vm::new();
//! let shown = vm.with_handles(|s| {
//!     let a = s.run(&cloison::js::compile("[1, 2]").unwrap()).unwrap();
//!     let b = s.run(&cloison::js::compile("[3]").unwrap()).unwrap();
//!     let (concat, join, length) = (s.intern("concat"), s.intern("join"), s.intern("length"));
//!     let f = s.get(a, concat).unwrap();
//!     let c = s.call(f, a, &[b]).unwrap();
//!     let j = s.get(c, join).unwrap();
//!     let text = s.call(j, c, &[]).unwrap();
//!     let n = s.get(a, length).unwrap();
//!     (s.display(text), s.to_number(n).unwrap(), s.string_of(text))
//! });
//! assert_eq!(shown, ("1,2,3".into(), 2.0, Some("1,2,3".into())));
//! ```
//!
//! How the roots work: a scope's values are slots of the VM's `handles`,
//! from the depth the scope found as it opened (its watermark) to the
//! top, which its drop truncates back to, on return and on unwinding. A
//! `ScopedLocal` is a slot's index, read again at each use: the slots
//! are roots every collection marks and, moving their cells, updates
//! (`Vm::mark_roots`, `Vm::each_root_slot`), and an index survives the
//! vector's reallocation. Runs and operations truncate `handles` to the
//! depth they found, which is above the scope's. No cell is kept from
//! moving while a scope is open: only the host operations do, as they
//! did, while they run.

use std::borrow::Cow;
use std::marker::PhantomData;

use crate::cx::RawCx;
use crate::object::Atom;
use crate::value::Value;
use crate::vm::{Error, Global, Local, Vm};

/// A scope's identity: `'s`, invariant.
type Brand<'s> = PhantomData<fn(&'s ()) -> &'s ()>;

/// A value of a [`HandleScope`]'s, rooted while it is open: valid across
/// runs and operations, moved with its cell, of that scope only.
#[derive(Clone, Copy, Debug)]
pub struct ScopedLocal<'s> {
    slot: usize,
    brand: Brand<'s>,
}

// A slot of a scope of this thread's VM's: of no use on another, and kept
// on this one as a value is (see `Vm`'s "Threads").
impl !Send for ScopedLocal<'_> {}
impl !Sync for ScopedLocal<'_> {}

/// What a scope's operation threw: the error, and its value, rooted in
/// the scope (an object thrown is reached, and read, as any value of the
/// scope's).
#[derive(Debug)]
pub struct ScopedError<'s> {
    error: Error,
    thrown: Option<ScopedLocal<'s>>,
}

impl<'s> ScopedError<'s> {
    /// Whether execution was stopped by an interrupt.
    pub fn is_terminated(&self) -> bool {
        self.error.is_terminated()
    }

    /// The value thrown: none for the VM's own errors (see
    /// [`message`](Self::message)).
    pub fn thrown(&self) -> Option<ScopedLocal<'s>> {
        self.thrown
    }

    /// The error's own message, made as it left the VM without running
    /// JavaScript (see [`Vm::uncaught_message`]). The full one, an
    /// object's `toString` run, is [`HandleScope::error_message`]'s.
    pub fn message(&self) -> &str {
        &self.error.0
    }
}

impl std::fmt::Display for ScopedError<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.error.0)
    }
}

/// A property key rooted in a [`HandleScope`]: an array index, a
/// non-index string [`Atom`], or a rooted symbol handle.
///
/// Keys returned by [`HandleScope`] methods ([`HandleScope::root_key`],
/// [`HandleScope::own_property_keys`], [`HandleScope::own_property_keys_ordinary`],
/// [`HandleScope::to_property_key`]) root both symbol handles and name
/// atoms for the lifetime of the scope so neither can be reclaimed or
/// reused while the scope is open.
#[derive(Clone, Copy, Debug)]
pub enum ScopedPropertyKey<'s> {
    Index(u32),
    Name(Atom),
    Symbol(ScopedLocal<'s>),
}

/// A property descriptor whose value/getter/setter handles are rooted in
/// a [`HandleScope`], preserving absent fields (ECMA-262 §6.2.6).
#[derive(Clone, Copy, Default, Debug)]
pub struct ScopedPropertyDescriptor<'s> {
    pub value: Option<ScopedLocal<'s>>,
    pub writable: Option<bool>,
    pub get: Option<ScopedLocal<'s>>,
    pub set: Option<ScopedLocal<'s>>,
    pub enumerable: Option<bool>,
    pub configurable: Option<bool>,
}

impl<'s> ScopedPropertyDescriptor<'s> {
    /// A complete data descriptor.
    pub fn data(value: ScopedLocal<'s>, writable: bool, enumerable: bool, configurable: bool) -> Self {
        ScopedPropertyDescriptor {
            value: Some(value),
            writable: Some(writable),
            get: None,
            set: None,
            enumerable: Some(enumerable),
            configurable: Some(configurable),
        }
    }

    /// A complete accessor descriptor.
    pub fn accessor(
        get: Option<ScopedLocal<'s>>,
        set: Option<ScopedLocal<'s>>,
        enumerable: bool,
        configurable: bool,
    ) -> Self {
        ScopedPropertyDescriptor {
            value: None,
            writable: None,
            get,
            set,
            enumerable: Some(enumerable),
            configurable: Some(configurable),
        }
    }

    /// Whether any accessor field (`get` or `set`) is present.
    pub fn is_accessor(&self) -> bool {
        self.get.is_some() || self.set.is_some()
    }

    /// Whether any data field (`value` or `writable`) is present.
    pub fn is_data(&self) -> bool {
        self.value.is_some() || self.writable.is_some()
    }

    /// Whether neither data nor accessor fields are present.
    pub fn is_generic(&self) -> bool {
        !self.is_accessor() && !self.is_data()
    }
}

/// What a scope's operations give: a value of the scope's, or what was
/// thrown.
pub type ScopedResult<'s, T = ScopedLocal<'s>> = std::result::Result<T, ScopedError<'s>>;

/// The values of an outer scope, `'s`, for a scope open in it, `'i`
/// (see [`HandleScope::scope`]): theirs are slots below the inner one's,
/// alive as long as it is.
#[derive(Clone, Copy)]
pub struct Lift<'s, 'i> {
    brand: PhantomData<(Brand<'s>, Brand<'i>)>,
}

impl<'s, 'i> Lift<'s, 'i> {
    /// `l`, of the outer scope, for the inner one.
    pub fn lift(self, l: ScopedLocal<'s>) -> ScopedLocal<'i> {
        ScopedLocal { slot: l.slot, brand: PhantomData }
    }
}

/// A scope of roots of a VM's for the host (see the [module](self)):
/// what its operations return stays valid until it ends.
/// A realm of a VM, as the host names it
/// ([`HandleScope::create_realm`]): an index, valid for the VM's life,
/// since a VM only ever gains realms. (The engine's own `realm::Realm`
/// is the intrinsics themselves, which this does not expose.)
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Realm {
    /// The serial of the VM that made it: a realm is an index into that
    /// VM's own list, so another VM's index names an unrelated realm,
    /// or none.
    vm: u64,
    index: u32,
}

pub struct HandleScope<'vm, 's> {
    /// The VM, reached as the raw layer reaches it (see [`crate::cx`]): a
    /// reference to it is derived for one operation and dropped, never
    /// held across a call into it, so a callback the VM calls may reach
    /// the same VM again.
    cx: &'vm RawCx,
    /// The depth of `vm.handles` it found, and leaves.
    base: usize,
    /// The depth of `vm.handle_atoms` it found, and leaves.
    atom_base: usize,
    /// Which scope of the open ones it is (`Vm::host_scopes`): it roots
    /// only while it is the innermost.
    depth: usize,
    brand: Brand<'s>,
}

impl Drop for HandleScope<'_, '_> {
    fn drop(&mut self) {
        let (base, atom_base, depth) = (self.base, self.atom_base, self.depth);
        let vm = self.vm_mut();
        vm.host_scopes = depth - 1;
        vm.handles.truncate(base);
        vm.handle_atoms.truncate(atom_base);
    }
}

impl Vm {
    /// `f` given a new [`HandleScope`] of this VM's, its values dropped
    /// as it returns or unwinds.
    pub fn with_handles<R>(&mut self, f: impl for<'s> FnOnce(&mut HandleScope<'_, 's>) -> R) -> R {
        self.enter_raw(|cx| HandleScope::on(cx, f))
    }

    /// The roots the open handle scopes hold, with the VM's own (for
    /// tests and measurements).
    #[doc(hidden)]
    pub fn handle_depth(&self) -> usize {
        self.handles.len()
    }
}

impl HandleScope<'_, '_> {
    /// The depth of a scope opened in this one, which only the innermost
    /// open scope may do: were an outer one to open a sub-scope, that
    /// sub-scope's `Drop` would leave `Vm::host_scopes` below the scope
    /// that is really innermost, and `root_value`'s assert would stop
    /// catching the slots being truncated under it (which is the bug it
    /// is there for). Numbered from the VM's count, as `on` numbers one,
    /// so that `Drop` puts back what it found.
    fn open(&mut self) -> usize {
        let depth = self.depth;
        let vm = self.vm_mut();
        assert!(vm.host_scopes == depth, "HandleScope: opening a scope while a scope opened in it is open");
        vm.host_scopes = depth + 1;
        depth + 1
    }

    /// `f` given a new scope on `cx`, its values dropped as it returns or
    /// unwinds: what [`RawCx::scope`] and [`Vm::with_handles`] are.
    pub(crate) fn on<R>(cx: &RawCx, f: impl for<'s> FnOnce(&mut HandleScope<'_, 's>) -> R) -> R {
        // SAFETY: nothing of the VM's runs between here and the call.
        let vm = unsafe { cx.vm_mut() };
        assert_eq!(vm.heap.gc.in_finalize, 0, "HandleScope opened inside a host finalizer");
        let (base, atom_base, depth) = (vm.handles.len(), vm.handle_atoms.len(), vm.host_scopes + 1);
        vm.host_scopes = depth;
        f(&mut HandleScope { cx, base, atom_base, depth, brand: PhantomData })
    }
}

impl<'vm, 's> HandleScope<'vm, 's> {
    /// The VM, for one operation: derived here and dropped as it
    /// returns, never held across it (see [`crate::cx`]'s contract).
    #[inline]
    fn vm_mut(&mut self) -> &mut Vm {
        // SAFETY: `&mut self` is the scope, and through it the VM: no
        // other reference to it is in use here, and the operation this is
        // for drops it before returning.
        unsafe { self.cx.vm_mut() }
    }

    /// `v`, of this VM's, rooted as a new slot of the scope's.
    ///
    /// No collection runs between the operation that gave `v` and this:
    /// it is live, and a root from here. (A slot taken while a concurrent
    /// cycle's marking is under way, paused between runs, is marked by its
    /// final pause, which marks every root anew: `Vm::mark_roots`.)
    fn root_value(&mut self, v: Value) -> ScopedLocal<'s> {
        let depth = self.depth;
        let vm = self.vm_mut();
        // (A scope opened in this one is open: its end would truncate
        // `handles` below the slot taken here, so that the next value
        // rooted takes it and this handle reads that one's. The borrow
        // checker refuses it of a scope opened through
        // [`HandleScope::scope`], which borrows this one; it can't of one
        // a callback opened on the raw context, whose `&RawCx` borrows
        // nothing. See `Vm::host_scopes`.)
        assert!(vm.host_scopes == depth, "HandleScope: rooting while a scope opened in it is open");
        let slot = vm.handles.len();
        vm.handles.push(v);
        ScopedLocal { slot, brand: PhantomData }
    }

    /// Root atom `a` in this scope so `prune_atoms` cannot reclaim or
    /// reuse it while this scope is open.
    fn root_atom(&mut self, a: Atom) -> Atom {
        let depth = self.depth;
        let vm = self.vm_mut();
        assert!(vm.host_scopes == depth, "HandleScope: rooting while a scope opened in it is open");
        vm.root_handle_atom(a);
        a
    }

    /// The value in `l`'s slot now.
    #[inline]
    fn value(&self, l: ScopedLocal<'s>) -> Value {
        self.vm().handles[l.slot]
    }

    /// `l` as a [`Local`], valid until the next operation.
    #[inline]
    fn now(&self, l: ScopedLocal<'s>) -> Local {
        self.vm().local(self.value(l))
    }

    /// What an operation gave, rooted in the scope, or what it threw.
    fn publish(&mut self, r: crate::vm::Result<Local>) -> ScopedResult<'s> {
        match r {
            Ok(l) => Ok(self.root_value(l.value())),
            Err(e) => Err(self.error(e)),
        }
    }

    /// [`HandleScope::publish`] for an operation giving no value.
    fn done<T>(&mut self, r: crate::vm::Result<T>) -> ScopedResult<'s, T> {
        r.map_err(|e| self.error(e))
    }

    /// Error `e`, the VM's last, its value rooted in the scope.
    fn error(&mut self, mut e: Error) -> ScopedError<'s> {
        let thrown = self.vm().thrown(&e).map(|l| l.value());
        let thrown = thrown.map(|v| self.root_value(v));
        // (Its value is the slot's from here.)
        e.1 = None;
        ScopedError { error: e, thrown }
    }

    /// The VM, to look at: the crate's own, as nothing borrowed from it
    /// may leave a scope's method (see [`crate::cx`]). A `&Vm` would:
    /// `&RawCx` borrows nothing, so a callback, or the same frame, can
    /// open another scope on the context and run JavaScript while it
    /// lives, which `&Vm` promises nothing does.
    fn vm(&self) -> &Vm {
        // SAFETY: `&self` is the scope, and through it the VM: its
        // operations take `&mut self`, so none runs while this lives, and
        // this reference doesn't leave the crate.
        unsafe { self.cx.vm() }
    }

    /// The roots this scope and those below it hold, with the VM's own
    /// (for tests and measurements; see [`Vm::handle_depth`]).
    #[doc(hidden)]
    pub fn handle_depth(&self) -> usize {
        self.vm().handles.len()
    }

    /// [`Vm::intern`].
    pub fn intern(&mut self, name: &str) -> Atom {
        self.vm_mut().intern(name)
    }

    /// `l`, a [`Local`] of this VM's still valid (a primitive, say:
    /// `Local::from(3)`), rooted in the scope.
    pub fn root(&mut self, l: Local) -> ScopedLocal<'s> {
        let v = self.vm().host_value(l, "HandleScope::root");
        self.root_value(v)
    }

    /// `l` as a [`Local`], for the API of those: valid until the VM's
    /// next run or operation, as any.
    pub fn unrooted(&self, l: ScopedLocal<'s>) -> Local {
        self.now(l)
    }

    /// `l` kept past the scope, as a [`Global`].
    pub fn persist(&mut self, l: ScopedLocal<'s>) -> Global {
        Global::new(self.vm(), self.now(l))
    }

    /// `g`'s value, rooted in the scope. Panics if `g` is another VM's:
    /// two VMs' globals may have the same slot number, which tells
    /// nothing.
    pub fn local(&mut self, g: &Global) -> ScopedLocal<'s> {
        assert!(g.is_of(self.vm()), "HandleScope::local: a Global of another VM");
        let v = g.local().value();
        self.root_value(v)
    }

    /// The global object.
    pub fn global_object(&mut self) -> ScopedLocal<'s> {
        let v = self.vm().global_object().value();
        self.root_value(v)
    }

    /// Choose who schedules checkpoints; switching does not drain jobs.
    pub fn set_job_policy(&mut self, policy: crate::vm::JobPolicy) {
        self.vm_mut().set_job_policy(policy);
    }

    /// The current checkpoint policy.
    pub fn job_policy(&self) -> crate::vm::JobPolicy {
        self.vm().job_policy()
    }

    /// Whether jobs remain in the shared queue or ready `Atomics.waitAsync`
    /// waiters are waiting to settle.
    pub fn jobs_pending(&self) -> bool {
        self.vm().jobs_pending()
    }

    /// Append a callable to the shared queue, invoked without arguments.
    pub fn enqueue_host_job(&mut self, callback: ScopedLocal<'s>) -> ScopedResult<'s, ()> {
        let callback = self.now(callback);
        let r = self.vm_mut().enqueue_host_job(callback);
        self.done(r)
    }

    /// Transfer the next job into an independently rooted token without execution.
    /// Dropping the token abandons the job, so any promise waiting on it never settles.
    /// Returns `None` if the queue is empty, if the VM is poisoned, or while
    /// JavaScript or another checkpoint is running.
    pub fn dequeue_job(&mut self) -> Option<crate::vm::JobToken> {
        self.vm_mut().dequeue_job()
    }

    /// Consume a token and execute it once, leaving newly queued jobs pending.
    /// If execution is refused before the job runs, [`RunJobError::Refused`](crate::vm::RunJobError::Refused)
    /// returns the unconsumed token alongside the scoped error.
    pub fn run_job(
        &mut self,
        token: crate::vm::JobToken,
    ) -> std::result::Result<(), crate::vm::RunJobError<ScopedError<'s>>> {
        match self.vm_mut().run_job(token) {
            Ok(()) => Ok(()),
            Err(crate::vm::RunJobError::Refused { token, error }) => {
                Err(crate::vm::RunJobError::Refused { token, error: self.error(error) })
            }
            Err(crate::vm::RunJobError::Failed(error)) => Err(crate::vm::RunJobError::Failed(self.error(error))),
        }
    }

    /// Execute one job, returning false only when the queue is empty.
    pub fn run_next_job(&mut self) -> ScopedResult<'s, bool> {
        let r = self.vm_mut().run_next_job();
        self.done(r)
    }

    /// Run a host checkpoint without waiting for external events.
    pub fn checkpoint(&mut self) -> ScopedResult<'s, ()> {
        let r = self.vm_mut().checkpoint();
        self.done(r)
    }

    /// [`Vm::run`]: its completion value, or what it threw.
    pub fn run(&mut self, module: &crate::asm::Checked) -> ScopedResult<'s> {
        let r = self.vm_mut().run(module);
        self.publish(r)
    }

    /// [`Vm::run_owned`].
    pub fn run_owned(&mut self, module: crate::asm::Checked) -> ScopedResult<'s> {
        let r = self.vm_mut().run_owned(module);
        self.publish(r)
    }

    /// A new string of `s`, or a RangeError past the longest.
    pub fn string(&mut self, s: &str) -> ScopedResult<'s> {
        let units: Vec<u16> = s.encode_utf16().collect();
        self.string_utf16(&units)
    }

    /// A new string of `units` (UTF-16 code units), or a RangeError past
    /// the longest.
    pub fn string_utf16(&mut self, units: &[u16]) -> ScopedResult<'s> {
        let r = Local::try_string(self.vm_mut(), units);
        self.publish(r)
    }

    /// A new plain object with prototype `proto` (an object or null).
    pub fn object(&mut self, proto: ScopedLocal<'s>) -> ScopedLocal<'s> {
        let proto = self.now(proto);
        let o = Local::object(self.vm_mut(), proto);
        self.root_value(o.value())
    }

    /// A new empty array.
    pub fn array(&mut self) -> ScopedLocal<'s> {
        let a = Local::array(self.vm_mut());
        self.root_value(a.value())
    }

    /// A function object of the host's, rooted in the scope: JavaScript
    /// calling it calls `f`, with the context of the VM and the call (see
    /// [`crate::cx::HostFn`]). `name` is what it reports as its name and
    /// `nparams` its `length`.
    ///
    /// It is a plain function: `new` of it is a `TypeError`, as of an
    /// arrow or a method, and it is of no realm but this one's. For one
    /// `new` may call, see [`HandleScope::host_constructor`]. Each call reaches `f` through the function object, so
    /// one callback may stand behind many functions, telling them apart
    /// by their properties or by their data
    /// ([`HandleScope::host_function_with`]).
    pub fn host_function(&mut self, name: &str, nparams: u32, f: crate::cx::HostFn) -> ScopedLocal<'s> {
        let o = self.vm_mut().host_function(name, f, nparams);
        self.root_value(crate::object::object_value(o.ptr()))
    }

    /// [`HandleScope::host_function`] carrying `data`: the state of a
    /// callback, which is a bare `fn` and has no environment of its own.
    /// It reads it back with [`HandleScope::host_data`] of the function
    /// it was called as ([`crate::cx::HostCall::callee`]), so one
    /// callback may stand behind many functions that differ only in
    /// their data.
    ///
    /// The data lives as long as the function's code, which a collection
    /// frees once no object calls it (two collections after the last one
    /// died, and longer where the JIT holds that code). Its `Drop` runs
    /// in that collection, under the same rule as a host object's
    /// payload: see [`HandleScope::host_object`], which also says what a
    /// clone the host keeps means.
    pub fn host_function_with<T: 'static>(
        &mut self,
        name: &str,
        nparams: u32,
        f: crate::cx::HostFn,
        data: std::rc::Rc<T>,
    ) -> ScopedLocal<'s> {
        let o = self.vm_mut().host_function_with(name, f, nparams, Some(data));
        self.root_value(crate::object::object_value(o.ptr()))
    }

    /// A realm of this VM: its own global object and intrinsics, in the
    /// one heap, as a second `Document` of a browser's is. Compiled code
    /// runs in each, a cross-realm call switching realms where the call
    /// countdown already hung.
    ///
    /// Making the first extra realm drops compiled code once (the code
    /// epoch is bumped) and forgets the lookup tables, since both may
    /// have taken one realm for granted. A VM never loses a realm, so
    /// the handle stays good for the VM's life.
    ///
    /// ```
    /// use cloison::vm::Vm;
    /// let mut vm = Vm::new();
    /// vm.with_handles(|s| {
    ///     let r = s.create_realm();
    ///     let k = s.intern("shared");
    ///     // A global of its own: what is set in one is not in the other.
    ///     s.with_realm(r, |s| {
    ///         let g = s.global_object();
    ///         let v = s.root(cloison::vm::Local::from(1.0));
    ///         s.set(g, k, v).expect("set");
    ///     });
    ///     let g = s.global_object();
    ///     let here = s.get(g, k).expect("get");
    ///     assert_eq!(s.display(here), "undefined");
    ///     let there = s.global_of(r);
    ///     let got = s.get(there, k).expect("get");
    ///     assert_eq!(s.display(got), "1");
    /// });
    /// ```
    pub fn create_realm(&mut self) -> Realm {
        let vm = self.vm_mut();
        Realm { vm: vm.serial, index: crate::realm::create(vm) }
    }

    /// Create a new realm whose global object is a host object of `class`
    /// carrying `data` (with standard intrinsics installed onto it before
    /// its resolve/exotic hooks activate). When `class` uses
    /// [`crate::cx::ProtoPolicy::FromRealm`] (and has no `get_prototype`
    /// trap), the callback runs inside the newly initialized realm to
    /// choose the global's prototype and any error is returned. Panics if
    /// `class` belongs to another VM.
    pub fn create_realm_with_host_global<T: 'static>(
        &mut self,
        class: &crate::cx::HostClass,
        data: std::rc::Rc<T>,
    ) -> ScopedResult<'s, Realm> {
        let vm = self.vm_mut();
        assert!(class.is_of(vm), "create_realm_with_host_global: a HostClass of another VM");
        let index = match crate::realm::create_with_host_global(vm, std::rc::Rc::clone(&class.inner), data) {
            Ok(i) => i,
            Err(e) => return Err(self.error(e)),
        };
        Ok(Realm { vm: vm.serial, index })
    }

    /// The realm `token`'s job runs in, which in every case is the realm
    /// of the function the job will call (GetFunctionRealm of it): the
    /// handler for a promise reaction, the `then` for a thenable job, and
    /// the callback for a host job -- *not* the realm that was current
    /// when the host enqueued it, which is only the same realm when the
    /// callback was made there. A callable with no realm of its own, a
    /// revoked proxy, and a reaction resumed through a coroutine fall back
    /// as `promise::job_realm` says. [`HandleScope::job_global`] is the
    /// global object of it, which is what a host asks a queued job for
    /// (`GetExecutionGlobalFromJSMicroTask`).
    ///
    /// Panics if `token` belongs to another VM.
    pub fn job_realm(&mut self, token: &crate::vm::JobToken) -> Realm {
        let vm = self.vm_mut();
        assert!(token.is_of(vm), "HandleScope::job_realm: a job token of another VM");
        Realm { vm: vm.serial, index: token.realm_index() }
    }

    /// The global object of the realm [`HandleScope::job_realm`] names.
    pub fn job_global(&mut self, token: &crate::vm::JobToken) -> ScopedLocal<'s> {
        // (Named here as well as in `job_realm`, which it goes through:
        // a panic should name the operation the host called.)
        assert!(token.is_of(self.vm_mut()), "HandleScope::job_global: a job token of another VM");
        let r = self.job_realm(token);
        self.global_of(r)
    }

    /// The incumbent global the host gave when `token`'s job was made:
    /// see [`Vm::job_incumbent_global`](crate::vm::Vm::job_incumbent_global).
    pub fn job_incumbent_global(&mut self, token: &crate::vm::JobToken) -> Option<ScopedLocal<'s>> {
        let g = self.vm_mut().job_incumbent_global(token)?;
        Some(self.root(g))
    }

    /// [`Vm::set_job_host`](crate::vm::Vm::set_job_host).
    pub fn set_job_host(&mut self, host: std::rc::Rc<dyn crate::vm::JobHost>) {
        self.vm_mut().set_job_host(host);
    }

    /// The object `token`'s job will settle, if it has one -- any object,
    /// not necessarily a promise: see
    /// [`Vm::job_promise`](crate::vm::Vm::job_promise).
    pub fn job_promise(&mut self, token: &crate::vm::JobToken) -> Option<ScopedLocal<'s>> {
        let p = self.vm_mut().job_promise(token)?;
        Some(self.root(p))
    }

    /// The currently entered realm, including the VM's initial realm.
    pub fn current_realm(&self) -> Realm {
        let vm = self.vm();
        Realm { vm: vm.serial, index: vm.realm }
    }

    /// `r`'s index in this VM, or a panic if `r` is another VM's: a
    /// realm is an index, so a foreign one would name an unrelated realm
    /// of this VM or none, and `realm::enter` swaps the current realm
    /// out before it indexes, so an index out of range would leave the
    /// VM with no realm installed.
    fn realm_index(&mut self, r: Realm) -> u32 {
        if r.vm != self.vm_mut().serial {
            panic!("a Realm of another VM: a realm handle belongs to the VM whose create_realm made it");
        }
        r.index
    }

    /// `r`'s global object.
    pub fn global_of(&mut self, r: Realm) -> ScopedLocal<'s> {
        let i = self.realm_index(r);
        let g = crate::realm::intrinsic(self.vm_mut(), i, |vm| crate::object::object_value(vm.global));
        self.root_value(g)
    }

    /// Set the global environment's `this` value for realm `r`: what
    /// top-level `this`, a sloppy call with no receiver and an indirect
    /// eval give, and `r`'s `globalThis`.
    ///
    /// The realm's `globalThis` is redefined to `receiver`, because
    /// ECMA-262 19.1.1 makes that property the realm's
    /// `[[GlobalThisValue]]`, and because SpiderMonkey, V8 and
    /// JavaScriptCore all have the engine, not the embedder, guarantee it:
    /// in each, `globalThis` is a stored data property (writable,
    /// non-enumerable, configurable) of the global object whose value is
    /// the this-value, and in SpiderMonkey with a WindowProxy global it is
    /// the proxy rather than the Window. None of the three re-derives it:
    /// a script that assigns `globalThis = 5` leaves `this !== globalThis`
    /// there as here, so this redefines the property once, at the moment
    /// the this-value is set, and never again.
    ///
    /// Install a receiver before any script runs in the realm, as those
    /// engines do -- there the this-value is fixed when the global is
    /// made. Afterwards the redefinition can fail: a script may have made
    /// the property non-configurable and non-writable (`Object.freeze` of
    /// the global), and then this returns a `TypeError` and changes
    /// nothing, the receiver included.
    ///
    /// Changing the value invalidates compiled code that embedded the old
    /// one, but not a frame already running in the realm: that frame keeps
    /// the receiver it entered with as its `this`, where ECMA-262 9.1.1.4.11
    /// GetThisBinding would read the new one. Its declarations are not
    /// affected -- a direct `eval` of such a frame still declares its `var`s
    /// on the global object, since the call site says that its declaration
    /// environment is the global environment record rather than leaving it
    /// to be recognised from the stale receiver (`js::ast::EVAL_GLOBAL_DECL`).
    /// Nor does a value already taken from it change: besides a running
    /// frame's `this`, a top-level arrow of an earlier run captured that
    /// run's `this` into a binding of its own (`js::codegen`'s `%this`) and
    /// answers with it when called later. Where the host must not diverge
    /// from GetThisBinding, keep one receiver and change what it forwards
    /// to, as a WindowProxy does to navigate, rather than replacing it.
    ///
    /// The global object remains the storage for global bindings, so
    /// the top-level lexicals stay off the receiver while `var`s reach it.
    /// A WindowProxy is a host class whose `get`, `set`, `has` and
    /// `get_prototype` traps forward to the Window it names
    /// ([`HandleScope::register_class`]), which is what lets the host
    /// navigate without the receiver's identity changing; the example here
    /// uses a JavaScript `Proxy` only because it is the shortest object
    /// that forwards.
    ///
    /// ```
    /// use cloison::vm::Vm;
    /// let mut vm = Vm::new();
    /// vm.with_handles(|s| {
    ///     let realm = s.create_realm();
    ///     s.with_realm(realm, |s| {
    ///         let proxy = s.run(&cloison::js::compile("new Proxy(globalThis, {})").unwrap()).unwrap();
    ///         s.set_global_this(realm, proxy).unwrap();
    ///         // `globalThis` is the receiver, with no second call:
    ///         let same = s.run(&cloison::js::compile("this === globalThis").unwrap()).unwrap();
    ///         assert_eq!(s.display(same), "true");
    ///     });
    /// });
    /// ```
    pub fn set_global_this(&mut self, r: Realm, receiver: ScopedLocal<'s>) -> ScopedResult<'s, ()> {
        let i = self.realm_index(r);
        if !crate::props::is_object(self.value(receiver)) {
            return Err(self.error(Error::type_error("global this value must be an object")));
        }
        // Interning may allocate, so the receiver's address is taken after it.
        let name = self.intern("globalThis");
        // Through the host's door: `r`'s global may itself be a host object
        // with a `define_own_property` trap, and a host installs a receiver
        // with no JavaScript running, where a trap has no frame to be called
        // from.
        let defined = {
            let value = self.value(receiver);
            let vm = self.vm_mut();
            let outer = crate::realm::enter(vm, i);
            let g = crate::object::object_value(vm.global);
            let d = crate::props::Desc::data(value, true, false, true);
            let done = vm.host_define_property(g, crate::vm::Key::Name(name), &d, false);
            crate::realm::enter(vm, outer);
            done
        };
        match defined {
            Ok(true) => {}
            Ok(false) => {
                return Err(self.error(Error::type_error(
                    "global this value: the realm's globalThis property cannot be redefined",
                )));
            }
            Err(e) => return Err(self.error(e)),
        }
        // The define ran a host operation, which takes a new stamp and may
        // have collected: the receiver is read back from its handle.
        let value = self.value(receiver);
        let vm = self.vm_mut();
        let outer = crate::realm::enter(vm, i);
        vm.global_receiver.0 = value;
        vm.bump_code_epoch();
        crate::realm::enter(vm, outer);
        Ok(())
    }

    /// Runs `f` with `r` current, and leaves the realm that was current
    /// before it current again -- on the way out of a throw too, the
    /// restoring being this call's and not the closure's.
    ///
    /// A value made in `r` outlives the call: it is of this heap, and a
    /// handle of this scope roots it as any other. What belongs to `r`
    /// rather than to the heap is its intrinsics, so an error thrown
    /// inside is `r`'s `TypeError` and not the outer realm's, which is
    /// what a browser wants of an iframe.
    ///
    /// One thing realms do not yet divide is the module graph: a module
    /// is loaded and evaluated once for the whole VM, keyed by its path,
    /// so importing it in a second realm reuses the first realm's
    /// instance -- its `globalThis` and its mutable exports with it.
    /// That is older than this entry point and reachable without it,
    /// through `ShadowRealm.prototype.importValue`, and the specification
    /// gives each realm a module map of its own. A host that needs
    /// separate documents needs that fixed first.
    pub fn with_realm<R>(&mut self, r: Realm, f: impl FnOnce(&mut Self) -> R) -> R {
        let i = self.realm_index(r);
        let old = crate::realm::enter(self.vm_mut(), i);
        let out = f(self);
        crate::realm::enter(self.vm_mut(), old);
        out
    }

    /// [`HandleScope::host_function`] that `new` may call: what a
    /// binding layer makes for an interface's constructor.
    ///
    /// It stays callable without `new`, as a native of the engine's own
    /// is (`Array(3)` and `new Array(3)` both work), so a callback that
    /// means to require `new` asks
    /// [`crate::cx::HostCall::is_construct`] and throws, as the
    /// built-ins do. What `new` of it evaluates to is the object the
    /// callback returns, and the instance the engine made for it when
    /// the callback returns anything else, as section 10.2.2 says of a
    /// constructor's return.
    /// The callback is given the instance as `this`
    /// ([`crate::cx::HostCall::this`]), made from `new.target`'s
    /// `prototype` as JavaScript makes a constructor's (§10.1.13), so a
    /// callback that fills it in and returns it -- or returns nothing in
    /// particular -- yields an object of the interface, with its
    /// methods. Returning an object of its own instead overrides the
    /// instance, prototype and all, exactly as an explicit object return
    /// does in a JavaScript constructor. `new.target` itself is
    /// [`crate::cx::HostCall::new_target`].
    ///
    /// Unlike a function of JavaScript's it has no `prototype` property
    /// of its own, so `new C()` gives an instance of `%Object.prototype%`
    /// and `class S extends C {}` fails until the host defines one. That
    /// is deliberate: an interface's prototype object is the binding
    /// layer's to make, and allocating one per constructor that the host
    /// then replaces would be waste.
    ///
    /// ```
    /// use cloison::{handles::HandleScope, vm::{Error, Vm}};
    /// let mut vm = Vm::new();
    /// vm.with_handles(|s| {
    ///     let c = s.host_constructor("Thing", 1, |_, call| {
    ///         if !call.is_construct() {
    ///             return Err(Error::type_error("Constructor Thing requires 'new'"));
    ///         }
    ///         Ok(call.arg(0))
    ///     });
    ///     let g = s.global_object();
    ///     let k = s.intern("Thing");
    ///     s.set(g, k, c).expect("set");
    ///     let r = s.run(&cloison::js::compile("(new Thing({v: 7})).v").unwrap()).expect("new");
    ///     assert_eq!(s.display(r), "7");
    ///     // Called without `new`, the callback above refuses. (The
    ///     // value is read through a variable: a script ending in a
    ///     // block completes with `undefined` in this engine.)
    ///     let src = "var out; try { Thing() } catch (e) { out = e.message } out";
    ///     let t = s.run(&cloison::js::compile(src).unwrap()).expect("caught in JavaScript");
    ///     assert_eq!(s.display(t), "Constructor Thing requires 'new'");
    /// });
    /// ```
    pub fn host_constructor(&mut self, name: &str, nparams: u32, f: crate::cx::HostFn) -> ScopedLocal<'s> {
        let o = self.vm_mut().host_constructor_with(name, f, nparams, None);
        self.root_value(crate::object::object_value(o.ptr()))
    }

    /// [`HandleScope::host_constructor`] carrying `data`, as
    /// [`HandleScope::host_function_with`] does.
    pub fn host_constructor_with<T: 'static>(
        &mut self,
        name: &str,
        nparams: u32,
        f: crate::cx::HostFn,
        data: std::rc::Rc<T>,
    ) -> ScopedLocal<'s> {
        let o = self.vm_mut().host_constructor_with(name, f, nparams, Some(data));
        self.root_value(crate::object::object_value(o.ptr()))
    }

    /// An object of the host's carrying `data`, rooted in the scope: what
    /// a binding layer makes to stand for something of its own (see
    /// [`crate::cx`]).
    ///
    /// To JavaScript it is an ordinary object -- `typeof` "object", not
    /// callable, properties as any other's -- of `Object.prototype`
    /// until the host gives it one of its own
    /// ([`HandleScope::set_prototype`], to carry its methods). What it
    /// has besides is the payload, which only the host can see and only
    /// through [`HandleScope::host_data`].
    ///
    /// The engine drops its reference to the payload when a full
    /// collection finds the object dead, which runs the payload's `Drop`
    /// if the host holds no clone of its own: the one finalizer this API
    /// has. Two things follow. It runs at the next full collection
    /// rather than when the object dies, which may be much later and may
    /// be never. And it runs inside that collection, at its end: the
    /// payload may release a resource, and may drop what it holds of the
    /// VM's (a [`crate::vm::Global`], say, which is what a binding
    /// layer's payload usually holds), but must not reach the VM or run
    /// JavaScript -- and a `Drop` that panics panics in a collection,
    /// which a release build (`panic = "abort"`) ends the process for.
    /// See `Vm::prune_host_data` and "Weak references, finalization" in
    /// `docs/gc.md`. A host with teardown that needs ordering keeps a
    /// clone and drops it itself.
    ///
    /// One shape of payload is never dropped: one holding a
    /// [`crate::vm::Global`] of a function that captures this object. A
    /// `Global`'s slot is a root whether or not anything else reaches it,
    /// so the marking reaches the function, the function's upvalue
    /// reaches this object, this object keeps its payload, and the
    /// payload keeps the `Global` -- a cycle through two languages, of
    /// which neither collector sees the whole. A listener closing over
    /// the node it is on is exactly that shape, and a reference that is
    /// traced rather than rooted is what collects it: keep such a
    /// callback in a slot of the wrapper
    /// ([`HandleScope::host_object_with_slots`]) and only what the host
    /// owns in the payload.
    ///
    /// ```
    /// use std::cell::Cell;
    /// use std::rc::Rc;
    ///
    /// struct Counter(Cell<u32>);
    ///
    /// let mut vm = cloison::vm::Vm::new();
    /// let shown = vm.with_handles(|s| {
    ///     let counter = Rc::new(Counter(Cell::new(0)));
    ///     let o = s.host_object(Rc::clone(&counter));
    ///     // (What the host put there, read back through the object.)
    ///     s.host_data::<Counter>(o).unwrap().0.set(7);
    ///     assert_eq!(counter.0.get(), 7);
    ///     // (And an ordinary object to JavaScript.)
    ///     let g = s.global_object();
    ///     let name = s.intern("node");
    ///     s.set(g, name, o).unwrap();
    ///     let r = s.run(&cloison::js::compile("node.tag = 'div', typeof node + ' ' + node.tag").unwrap()).unwrap();
    ///     s.string_of(r)
    /// });
    /// assert_eq!(shown.as_deref(), Some("object div"));
    /// ```
    pub fn host_object<T: 'static>(&mut self, data: std::rc::Rc<T>) -> ScopedLocal<'s> {
        let o = self.vm_mut().host_object(data);
        self.root_value(crate::object::object_value(o.ptr()))
    }

    /// [`HandleScope::host_object`] with `slots` slots of its own for
    /// JavaScript values: where a binding layer keeps what its wrapper
    /// refers to -- a listener, a cached attribute, the wrapper of
    /// another of the host's things.
    ///
    /// A slot is the host's second kind of reference, beside
    /// [`crate::vm::Global`], and the one that can be part of a cycle
    /// and still die. A `Global`'s slot is a root: what it names is kept
    /// whatever else reaches it, which is right for a reference the host
    /// itself owns (a table of its own, a task's). A host object's slot
    /// is traced from the object instead, as any reference between
    /// objects is: what it names is kept while that object is
    /// reachable, and dies with it. So the shape
    /// [`HandleScope::host_object`] cannot collect -- a listener
    /// closing over the node it is on -- is collected when the listener
    /// sits in a slot of that node's wrapper, the marking reaching it
    /// only through the wrapper.
    ///
    /// They are the host's alone: JavaScript sees no property for them,
    /// and nothing of the engine's reads one. Their number is fixed here
    /// and read back with [`HandleScope::host_slots`]; each starts
    /// `undefined`.
    ///
    /// ```
    /// use std::rc::Rc;
    /// let mut vm = cloison::vm::Vm::new();
    /// let kept = vm.with_handles(|s| {
    ///     let o = s.host_object_with_slots(Rc::new("node"), 2);
    ///     let f = s.run(&cloison::js::compile("(function l() { return 1 })").unwrap()).unwrap();
    ///     s.set_host_slot(o, 0, f);
    ///     s.run(&cloison::js::compile("for (var i = 0; i < 1e5; i++) var x = {i};").unwrap()).unwrap();
    ///     let l = s.host_slot(o, 0);
    ///     let r = s.call(l, o, &[]).unwrap();
    ///     s.display(r)
    /// });
    /// assert_eq!(kept, "1");
    /// ```
    pub fn host_object_with_slots<T: 'static>(&mut self, data: std::rc::Rc<T>, slots: usize) -> ScopedLocal<'s> {
        let o = self.vm_mut().host_object_with_slots(data, slots);
        self.root_value(crate::object::object_value(o.ptr()))
    }

    /// [`HandleScope::host_object_with_slots`] with an owner-thread
    /// finalizer (`finalize`), run once when a full collection finds
    /// the object dead (and on [`Vm::drop`] if it is still live).
    ///
    /// Unlike the payload's `Drop`, `finalize` runs when the JavaScript
    /// wrapper dies even if the host still holds an `Rc` clone of
    /// `data`, and receives a [`crate::cx::FinalizeCx`] that can
    /// inspect or clear host slots on live [`Global`]s of the same VM
    /// without allocating or running script (see
    /// [`crate::cx::HostFinalizer`]).
    ///
    /// ```
    /// use std::cell::Cell;
    /// use std::rc::Rc;
    /// use cloison::cx::{FinalizeCx, FinalizeHandle};
    ///
    /// struct Node { finalized: Cell<u32> }
    ///
    /// fn on_finalize(_: &FinalizeCx<'_>, h: &FinalizeHandle<'_>) {
    ///     let n = h.data::<Node>().unwrap();
    ///     n.finalized.set(n.finalized.get() + 1);
    /// }
    ///
    /// let mut vm = cloison::vm::Vm::new();
    /// let node = Rc::new(Node { finalized: Cell::new(0) });
    /// vm.with_handles(|s| {
    ///     s.scope(|t, _| {
    ///         t.host_object_with_finalizer(Rc::clone(&node), 0, on_finalize);
    ///     });
    ///     s.run(&cloison::js::compile("for (var i = 0; i < 1e5; i++) var x = {i}; $262.gc();").unwrap()).unwrap();
    /// });
    /// assert_eq!(node.finalized.get(), 1);
    /// ```
    pub fn host_object_with_finalizer<T: 'static>(
        &mut self,
        data: std::rc::Rc<T>,
        slots: usize,
        finalize: crate::cx::HostFinalizer,
    ) -> ScopedLocal<'s> {
        let o = self.vm_mut().host_object_with(data, slots, Some(finalize));
        self.root_value(crate::object::object_value(o.ptr()))
    }

    /// How many slots of its own `o` has
    /// ([`HandleScope::host_object_with_slots`]): 0 for a host object
    /// made without any, and for anything else -- so a host asks this
    /// before it reads one.
    pub fn host_slots(&self, o: ScopedLocal<'s>) -> usize {
        self.vm().host_slots(self.value(o))
    }

    /// Slot `i` of `o`'s ([`HandleScope::host_object_with_slots`]),
    /// rooted in the scope. Panics unless `o` is a host object with more
    /// than `i` slots, as indexing does.
    pub fn host_slot(&mut self, o: ScopedLocal<'s>, i: usize) -> ScopedLocal<'s> {
        let v = self.vm().host_slot(self.value(o), i);
        self.root_value(v)
    }

    /// Slot `i` of `o`'s set to `v` ([`HandleScope::host_slot`]). Panics
    /// under the same conditions.
    pub fn set_host_slot(&mut self, o: ScopedLocal<'s>, i: usize, v: ScopedLocal<'s>) {
        let (o, v) = (self.value(o), self.value(v));
        self.vm_mut().set_host_slot(o, i, v);
    }

    /// Register an immutable [`crate::cx::HostClass`] bound to this VM.
    pub fn register_class(&mut self, spec: crate::cx::HostClassSpec) -> crate::cx::HostClass {
        self.vm_mut().register_host_class(spec)
    }

    /// Create a host object of registered `class` carrying `data`, using
    /// the class's [`crate::cx::ProtoPolicy`] (or `null` if `class` has a
    /// dynamic `get_prototype` trap).
    pub fn new_host_object<T: 'static>(
        &mut self,
        class: &crate::cx::HostClass,
        data: std::rc::Rc<T>,
    ) -> ScopedResult<'s> {
        let r = self.vm_mut().host_object_of_class(class, data, None);
        match r {
            Ok(o) => Ok(self.root_value(crate::object::object_value(o.ptr()))),
            Err(e) => Err(self.error(e)),
        }
    }

    /// Create a host object of registered `class` carrying `data` with
    /// explicit initial prototype `proto` (must be an object or `null`;
    /// ignored when `class` installs a dynamic `get_prototype` trap).
    pub fn new_host_object_with_proto<T: 'static>(
        &mut self,
        class: &crate::cx::HostClass,
        data: std::rc::Rc<T>,
        proto: ScopedLocal<'s>,
    ) -> ScopedLocal<'s> {
        let p = self.value(proto);
        let o = self
            .vm_mut()
            .host_object_of_class(class, data, Some(p))
            .expect("explicit prototype does not invoke FromRealm");
        self.root_value(crate::object::object_value(o.ptr()))
    }

    /// The [`crate::cx::HostClass`] of `o`, if `o` is a host object made
    /// with one.
    pub fn host_class_of(&self, o: ScopedLocal<'s>) -> Option<crate::cx::HostClass> {
        let v = self.value(o);
        self.vm().host_class_of_val(v).map(|inner| crate::cx::HostClass { inner: std::rc::Rc::clone(inner) })
    }

    /// Whether `o` is a host object of `class` (O(1) pointer identity).
    /// Panics if `class` belongs to another VM.
    pub fn host_class_is(&self, o: ScopedLocal<'s>, class: &crate::cx::HostClass) -> bool {
        let vm = self.vm();
        assert!(class.is_of(vm), "HandleScope::host_class_is: a HostClass of another VM");
        vm.host_class_of_val(self.value(o)).is_some_and(|c| std::rc::Rc::ptr_eq(c, &class.inner))
    }

    /// Unwrap `o`'s payload as `Rc<T>` only if `o` is a host object of
    /// `class` (checked by pointer identity before downcasting). Panics
    /// if `class` belongs to another VM.
    pub fn host_data_of_class<T: 'static>(
        &self,
        o: ScopedLocal<'s>,
        class: &crate::cx::HostClass,
    ) -> Option<std::rc::Rc<T>> {
        if !self.host_class_is(o, class) {
            return None;
        }
        self.host_data::<T>(o)
    }

    /// The payload of a host object ([`HandleScope::host_object`]) or a
    /// host function ([`HandleScope::host_function_with`]), cloned out:
    /// `None` for any other value, and for a `T` that is not the type it
    /// was made with.
    ///
    /// Cloned, where a borrow would be shorter-lived than it looks:
    /// nothing borrowed from the VM leaves a scope's method (see
    /// [`crate::cx`]), and a reference into the payload would be a
    /// reference across any JavaScript the host runs next -- which may
    /// be the collection that drops the engine's own reference. With an
    /// `Rc` what the host holds is the host's; interior mutability
    /// (`Cell`, `RefCell`) is the host's own business, as in anything
    /// else an `Rc` holds.
    pub fn host_data<T: 'static>(&self, o: ScopedLocal<'s>) -> Option<std::rc::Rc<T>> {
        let v = self.value(o);
        self.vm().host_data_of(v).cloned()?.downcast::<T>().ok()
    }

    /// Off-heap bytes currently attributed to host object `o` (`0` for
    /// anything else).
    pub fn host_external_bytes(&self, o: ScopedLocal<'s>) -> usize {
        self.vm().host_external_bytes(self.value(o))
    }

    /// Attribute `bytes` more off-heap memory to host object `o` (such as
    /// a Rust buffer held behind the payload), pacing full collections so
    /// dead wrappers holding large off-heap allocations are reclaimed even
    /// without JavaScript allocations.
    ///
    /// The attached bytes are credited back automatically when `o` is
    /// collected. May trigger a full collection and invalidates unrooted
    /// [`Local`]s. Panics if `o` is not a host object.
    ///
    /// The host is responsible for choosing an honest byte count:
    /// inaccurate reporting can distort collection pacing in either
    /// direction (underreporting delays collection, and overreporting
    /// live memory raises the geometric threshold for subsequent
    /// garbage), though it cannot compromise memory safety.
    pub fn add_host_external_bytes(&mut self, o: ScopedLocal<'s>, bytes: usize) {
        let v = self.value(o);
        self.vm_mut().add_host_external_bytes(v, bytes);
    }

    /// Subtract up to `bytes` off-heap memory previously attributed to
    /// host object `o` (clamped to `o`'s recorded count). Never collects.
    /// Panics if `o` is not a host object.
    pub fn remove_host_external_bytes(&mut self, o: ScopedLocal<'s>, bytes: usize) {
        let v = self.value(o);
        self.vm_mut().remove_host_external_bytes(v, bytes);
    }

    /// Set the off-heap bytes attributed to host object `o` to `bytes`.
    /// May trigger a full collection if the count increased, and
    /// invalidates unrooted [`Local`]s. Panics if `o` is not a host
    /// object.
    pub fn set_host_external_bytes(&mut self, o: ScopedLocal<'s>, bytes: usize) {
        let v = self.value(o);
        self.vm_mut().set_host_external_bytes(v, bytes);
    }

    /// Adjust VM-wide unattached off-heap bytes by `delta` (clamped at
    /// zero), returning the VM's new total [`external_bytes`](Self::external_bytes).
    /// May trigger a full collection on positive adjustments and
    /// invalidates unrooted [`Local`]s.
    pub fn adjust_external_bytes(&mut self, delta: isize) -> usize {
        self.vm_mut().adjust_external_bytes(delta)
    }

    /// Total live off-heap bytes currently accounted on this VM (attached
    /// to host objects plus unattached).
    pub fn external_bytes(&self) -> usize {
        self.vm().external_bytes()
    }

    /// Run a full garbage collection now, reclaiming unreachable cells
    /// and finalizing dead host objects. Invalidates unrooted [`Local`]s.
    /// Does nothing if the VM is poisoned.
    ///
    /// ```
    /// use std::cell::Cell;
    /// use std::rc::Rc;
    ///
    /// struct Buf { dropped: Rc<Cell<u32>> }
    /// impl Drop for Buf {
    ///     fn drop(&mut self) { self.dropped.set(self.dropped.get() + 1); }
    /// }
    ///
    /// let mut vm = cloison::vm::Vm::new();
    /// let dropped = Rc::new(Cell::new(0));
    /// vm.with_handles(|s| {
    ///     s.scope(|t, _| {
    ///         let o = t.host_object(Rc::new(Buf { dropped: Rc::clone(&dropped) }));
    ///         t.add_host_external_bytes(o, 1 << 20);
    ///     });
    ///     s.collect_garbage();
    /// });
    /// assert_eq!(dropped.get(), 1);
    /// assert_eq!(vm.external_bytes(), 0);
    /// ```
    pub fn collect_garbage(&mut self) {
        self.vm_mut().collect_garbage();
    }

    /// A thread-safe handle to request an interrupt or termination on this VM.
    pub fn interrupt_handle(&self) -> crate::vm::InterruptHandle {
        self.vm().interrupt_handle()
    }

    /// Clear any pending interrupt or termination request that has not yet
    /// been observed by the VM thread.
    pub fn clear_interrupt(&mut self) {
        self.vm_mut().clear_interrupt();
    }

    /// Whether execution on this VM has been terminated.
    pub fn terminated(&self) -> bool {
        self.vm().terminated()
    }

    /// Clear a sticky termination state so this VM can execute new scripts and
    /// host operations again (see [`Vm::clear_termination`]).
    pub fn clear_termination(&mut self) -> crate::vm::Result<()> {
        self.vm_mut().clear_termination()
    }

    /// Root a [`crate::cx::PropertyKey`] in this scope.
    pub fn root_key(&mut self, k: crate::cx::PropertyKey) -> ScopedPropertyKey<'s> {
        match k {
            crate::cx::PropertyKey::Index(i) => ScopedPropertyKey::Index(i),
            crate::cx::PropertyKey::Name(a) => {
                self.vm().check_host_atom(a, "HandleScope::root_key");
                ScopedPropertyKey::Name(self.root_atom(a))
            }
            crate::cx::PropertyKey::Symbol(l) => ScopedPropertyKey::Symbol(self.root(l)),
        }
    }

    /// Extract a [`crate::cx::PropertyKey`] tagged with the VM's current
    /// stamp from a rooted [`ScopedPropertyKey`].
    pub fn unrooted_key(&self, k: ScopedPropertyKey<'s>) -> crate::cx::PropertyKey {
        match k {
            ScopedPropertyKey::Index(i) => crate::cx::PropertyKey::Index(i),
            ScopedPropertyKey::Name(a) => crate::cx::PropertyKey::Name(a),
            ScopedPropertyKey::Symbol(s) => crate::cx::PropertyKey::Symbol(self.unrooted(s)),
        }
    }

    /// Root a [`crate::cx::PropertyDescriptor`] in this scope.
    pub fn root_descriptor(&mut self, d: crate::cx::PropertyDescriptor) -> ScopedPropertyDescriptor<'s> {
        ScopedPropertyDescriptor {
            value: d.value.map(|l| self.root(l)),
            writable: d.writable,
            get: d.get.map(|l| self.root(l)),
            set: d.set.map(|l| self.root(l)),
            enumerable: d.enumerable,
            configurable: d.configurable,
        }
    }

    /// Extract a [`crate::cx::PropertyDescriptor`] tagged with the VM's
    /// current stamp from a rooted [`ScopedPropertyDescriptor`].
    pub fn unrooted_descriptor(&self, d: ScopedPropertyDescriptor<'s>) -> crate::cx::PropertyDescriptor {
        crate::cx::PropertyDescriptor {
            value: d.value.map(|s| self.unrooted(s)),
            writable: d.writable,
            get: d.get.map(|s| self.unrooted(s)),
            set: d.set.map(|s| self.unrooted(s)),
            enumerable: d.enumerable,
            configurable: d.configurable,
        }
    }

    /// Convert a JavaScript value `v` to a [`ScopedPropertyKey`] (ECMA-262
    /// `ToPropertyKey`).
    pub fn to_property_key(&mut self, v: ScopedLocal<'s>) -> ScopedResult<'s, ScopedPropertyKey<'s>> {
        let raw = self.value(v);
        let vm = self.vm_mut();
        let k = if !vm.running() { vm.host_to_property_key(raw) } else { crate::intrinsics::to_property_key(vm, raw) };
        match k {
            Ok(key) => Ok(self.internal_key_to_scoped(key)),
            Err(e) => Err(self.error(e)),
        }
    }

    /// Convert a [`ScopedPropertyKey`] to its JavaScript string or symbol
    /// value.
    pub fn key_to_value(&mut self, k: ScopedPropertyKey<'s>) -> ScopedLocal<'s> {
        match k {
            ScopedPropertyKey::Index(i) => {
                let v = self.vm_mut().key_string(crate::vm::Key::Index(i));
                self.root_value(v)
            }
            ScopedPropertyKey::Name(a) => {
                self.vm().check_host_atom(a, "HandleScope::key_to_value");
                let v = self.vm_mut().atom_string(a);
                self.root_value(v)
            }
            ScopedPropertyKey::Symbol(s) => s,
        }
    }

    /// The string representation of a non-symbol [`ScopedPropertyKey`], or
    /// `None` for a symbol key.
    pub fn key_string(&self, k: ScopedPropertyKey<'s>) -> Option<String> {
        match k {
            ScopedPropertyKey::Index(i) => Some(i.to_string()),
            ScopedPropertyKey::Name(a) => {
                let vm = self.vm();
                vm.check_host_atom(a, "HandleScope::key_string");
                Some(vm.atom_name(a).to_string())
            }
            ScopedPropertyKey::Symbol(_) => None,
        }
    }

    /// The UTF-16 code units of a non-symbol [`ScopedPropertyKey`]
    /// (preserving lone surrogates), or `None` for a symbol key.
    pub fn key_utf16(&self, k: ScopedPropertyKey<'s>) -> Option<Vec<u16>> {
        match k {
            ScopedPropertyKey::Index(i) => Some(i.to_string().encode_utf16().collect()),
            ScopedPropertyKey::Name(a) => {
                let vm = self.vm();
                vm.check_host_atom(a, "HandleScope::key_utf16");
                let mut u = Vec::new();
                crate::js::lex::string_units(vm.atom_name(a), &mut u);
                Some(u)
            }
            ScopedPropertyKey::Symbol(_) => None,
        }
    }

    fn scoped_key_to_internal(&mut self, k: ScopedPropertyKey<'s>, who: &str) -> ScopedResult<'s, crate::vm::Key> {
        let hk = self.unrooted_key(k);
        let r = crate::host_exotic::host_key_to_internal(self.vm_mut(), hk, who);
        self.done(r)
    }

    fn internal_key_to_scoped(&mut self, k: crate::vm::Key) -> ScopedPropertyKey<'s> {
        match k {
            crate::vm::Key::Index(i) => ScopedPropertyKey::Index(i),
            crate::vm::Key::Name(a) => match crate::symbol::atom_symbol(self.vm(), a) {
                Some(sym) => ScopedPropertyKey::Symbol(self.root_value(sym)),
                None => ScopedPropertyKey::Name(self.root_atom(a)),
            },
        }
    }

    fn internal_desc_to_scoped(&mut self, d: crate::props::Desc) -> ScopedPropertyDescriptor<'s> {
        ScopedPropertyDescriptor {
            value: d.value.map(|v| self.root_value(v)),
            writable: d.writable,
            get: d.get.map(|v| self.root_value(v)),
            set: d.set.map(|v| self.root_value(v)),
            enumerable: d.enumerable,
            configurable: d.configurable,
        }
    }

    /// `Reflect.getOwnPropertyDescriptor(o, key)`: preserves absent fields
    /// and invokes proxy/host traps.
    pub fn get_own_property_descriptor(
        &mut self,
        o: ScopedLocal<'s>,
        key: ScopedPropertyKey<'s>,
    ) -> ScopedResult<'s, Option<ScopedPropertyDescriptor<'s>>> {
        let k = self.scoped_key_to_internal(key, "HandleScope::get_own_property_descriptor")?;
        let raw = self.value(o);
        let r = self.vm_mut().host_get_own_property(raw, k, false);
        match r {
            Ok(Some(d)) => Ok(Some(self.internal_desc_to_scoped(d))),
            Ok(None) => Ok(None),
            Err(e) => Err(self.error(e)),
        }
    }

    /// Read an ordinary own property descriptor directly from `o`,
    /// bypassing proxy and host traps (for inspecting own expandos stored
    /// on a host object).
    pub fn get_own_property_ordinary(
        &mut self,
        o: ScopedLocal<'s>,
        key: ScopedPropertyKey<'s>,
    ) -> ScopedResult<'s, Option<ScopedPropertyDescriptor<'s>>> {
        let k = self.scoped_key_to_internal(key, "HandleScope::get_own_property_ordinary")?;
        let raw = self.value(o);
        let r = self.vm_mut().host_get_own_property(raw, k, true);
        match r {
            Ok(Some(d)) => Ok(Some(self.internal_desc_to_scoped(d))),
            Ok(None) => Ok(None),
            Err(e) => Err(self.error(e)),
        }
    }

    /// `Reflect.defineProperty(o, key, desc)`: returns `Ok(true)` if
    /// defined, `Ok(false)` if rejected without throwing, and `Err` if a
    /// trap or validation threw.
    pub fn define_property(
        &mut self,
        o: ScopedLocal<'s>,
        key: ScopedPropertyKey<'s>,
        desc: &ScopedPropertyDescriptor<'s>,
    ) -> ScopedResult<'s, bool> {
        let k = self.scoped_key_to_internal(key, "HandleScope::define_property")?;
        let hd = self.unrooted_descriptor(*desc);
        let d = match crate::host_exotic::host_desc_to_internal(self.vm(), &hd, false, "HandleScope::define_property") {
            Ok(d) => d,
            Err(e) => return Err(self.error(e)),
        };
        let raw = self.value(o);
        let r = self.vm_mut().host_define_property(raw, k, &d, false);
        self.done(r)
    }

    /// Define an ordinary own property directly on `o`, bypassing proxy
    /// and host traps (for storing own expandos or resolving lazy
    /// properties directly on a host object).
    pub fn define_own_property_ordinary(
        &mut self,
        o: ScopedLocal<'s>,
        key: ScopedPropertyKey<'s>,
        desc: &ScopedPropertyDescriptor<'s>,
    ) -> ScopedResult<'s, bool> {
        let k = self.scoped_key_to_internal(key, "HandleScope::define_own_property_ordinary")?;
        let hd = self.unrooted_descriptor(*desc);
        let d = match crate::host_exotic::host_desc_to_internal(
            self.vm(),
            &hd,
            false,
            "HandleScope::define_own_property_ordinary",
        ) {
            Ok(d) => d,
            Err(e) => return Err(self.error(e)),
        };
        let raw = self.value(o);
        let r = self.vm_mut().host_define_property(raw, k, &d, true);
        self.done(r)
    }

    /// Delete an ordinary own property directly from `o`, bypassing proxy
    /// and host traps.
    pub fn delete_own_property_ordinary(
        &mut self,
        o: ScopedLocal<'s>,
        key: ScopedPropertyKey<'s>,
    ) -> ScopedResult<'s, bool> {
        let k = self.scoped_key_to_internal(key, "HandleScope::delete_own_property_ordinary")?;
        let raw = self.value(o);
        let r = self.vm_mut().host_delete_ordinary(raw, k);
        self.done(r)
    }

    /// `Reflect.ownKeys(o)`: indices, strings, then symbols, through traps.
    pub fn own_property_keys(&mut self, o: ScopedLocal<'s>) -> ScopedResult<'s, Vec<ScopedPropertyKey<'s>>> {
        let raw = self.value(o);
        let keys = match self.vm_mut().host_own_keys(raw, false) {
            Ok(ks) => ks,
            Err(e) => return Err(self.error(e)),
        };
        Ok(keys.into_iter().map(|k| self.internal_key_to_scoped(k)).collect())
    }

    /// Ordinary own keys of `o` (indices, strings, then symbols),
    /// bypassing proxy and host traps.
    pub fn own_property_keys_ordinary(&mut self, o: ScopedLocal<'s>) -> ScopedResult<'s, Vec<ScopedPropertyKey<'s>>> {
        let raw = self.value(o);
        let keys = match self.vm_mut().host_own_keys(raw, true) {
            Ok(ks) => ks,
            Err(e) => return Err(self.error(e)),
        };
        Ok(keys.into_iter().map(|k| self.internal_key_to_scoped(k)).collect())
    }

    /// `Reflect.getPrototypeOf(o)`.
    pub fn get_prototype(&mut self, o: ScopedLocal<'s>) -> ScopedResult<'s> {
        let raw = self.value(o);
        let r = self.vm_mut().host_get_prototype(raw);
        match r {
            Ok(v) => Ok(self.root_value(v)),
            Err(e) => Err(self.error(e)),
        }
    }

    /// `Reflect.isExtensible(o)`.
    pub fn is_extensible(&mut self, o: ScopedLocal<'s>) -> ScopedResult<'s, bool> {
        let raw = self.value(o);
        let r = self.vm_mut().host_is_extensible(raw);
        self.done(r)
    }

    /// `Reflect.preventExtensions(o)`.
    pub fn prevent_extensions(&mut self, o: ScopedLocal<'s>) -> ScopedResult<'s, bool> {
        let raw = self.value(o);
        let r = self.vm_mut().host_prevent_extensions(raw);
        self.done(r)
    }

    /// `Array.isArray(v)`.
    pub fn is_array(&mut self, v: ScopedLocal<'s>) -> ScopedResult<'s, bool> {
        let raw = self.value(v);
        let r = self.vm_mut().host_is_array(raw);
        self.done(r)
    }

    /// Whether any JavaScript `Proxy` has been made on this VM.
    #[doc(hidden)]
    pub fn proxies_active(&self) -> bool {
        self.vm().proxies_active()
    }

    /// Whether any JavaScript `Proxy` has become a prototype on this VM.
    #[doc(hidden)]
    pub fn proxy_protos_active(&self) -> bool {
        self.vm().proxy_protos_active()
    }

    /// `Reflect.setPrototypeOf(o, proto)`, `proto` an object or null:
    /// false where the spec's SetPrototypeOf returns false -- `o` not
    /// extensible, a cycle, an immutable prototype, or a proxy whose
    /// `setPrototypeOf` trap refuses (see [`crate::vm::Local::set_prototype`]).
    pub fn set_prototype(&mut self, o: ScopedLocal<'s>, proto: ScopedLocal<'s>) -> ScopedResult<'s, bool> {
        let (o, proto) = (self.now(o), self.now(proto));
        let r = o.set_prototype(self.vm_mut(), proto);
        self.done(r)
    }

    /// `o[name]`, an index-like name (`"0"`) reading the element of that
    /// index as JavaScript does: see [`Local::get`](crate::vm::Local::get).
    pub fn get(&mut self, o: ScopedLocal<'s>, name: Atom) -> ScopedResult<'s> {
        let o = self.now(o);
        let r = o.get(self.vm_mut(), name);
        self.publish(r)
    }

    /// `o[name] = value`, an index-like name included: see
    /// [`Local::get`](crate::vm::Local::get).
    pub fn set(&mut self, o: ScopedLocal<'s>, name: Atom, value: ScopedLocal<'s>) -> ScopedResult<'s, ()> {
        let (o, value) = (self.now(o), self.now(value));
        let r = o.set(self.vm_mut(), name, value);
        self.done(r)
    }

    /// `o[key]`.
    pub fn get_keyed(&mut self, o: ScopedLocal<'s>, key: ScopedLocal<'s>) -> ScopedResult<'s> {
        let (o, key) = (self.now(o), self.now(key));
        let r = o.get_keyed(self.vm_mut(), key);
        self.publish(r)
    }

    /// `o[key] = value`.
    pub fn set_keyed(
        &mut self,
        o: ScopedLocal<'s>,
        key: ScopedLocal<'s>,
        value: ScopedLocal<'s>,
    ) -> ScopedResult<'s, ()> {
        let (o, key, value) = (self.now(o), self.now(key), self.now(value));
        let r = o.set_keyed(self.vm_mut(), key, value);
        self.done(r)
    }

    /// `key in o`.
    pub fn has_property(&mut self, o: ScopedLocal<'s>, key: ScopedLocal<'s>) -> ScopedResult<'s, bool> {
        let (o, key) = (self.now(o), self.now(key));
        let r = o.has_property(self.vm_mut(), key);
        self.done(r)
    }

    /// `delete o[key]`.
    pub fn delete_property(&mut self, o: ScopedLocal<'s>, key: ScopedLocal<'s>) -> ScopedResult<'s, bool> {
        let (o, key) = (self.now(o), self.now(key));
        let r = o.delete_property(self.vm_mut(), key);
        self.done(r)
    }

    /// `v instanceof f`.
    pub fn instance_of(&mut self, v: ScopedLocal<'s>, f: ScopedLocal<'s>) -> ScopedResult<'s, bool> {
        let (v, f) = (self.now(v), self.now(f));
        let r = v.instance_of(self.vm_mut(), f);
        self.done(r)
    }

    /// The keys a `for (k in o)` visits, as an array of strings.
    pub fn for_in_keys(&mut self, o: ScopedLocal<'s>) -> ScopedResult<'s> {
        let o = self.now(o);
        let r = o.for_in_keys(self.vm_mut());
        self.publish(r)
    }

    /// ECMAScript ToNumber.
    pub fn to_number(&mut self, v: ScopedLocal<'s>) -> ScopedResult<'s, f64> {
        let v = self.now(v);
        let r = v.to_number(self.vm_mut());
        self.done(r)
    }

    /// `typeof v`, a string.
    pub fn type_of(&mut self, v: ScopedLocal<'s>) -> ScopedLocal<'s> {
        let v = self.now(v);
        let t = v.type_of(self.vm_mut());
        self.root_value(t.value())
    }

    /// `f.call(this, ...args)` (see [`Local::call_other`]).
    pub fn call(&mut self, f: ScopedLocal<'s>, this: ScopedLocal<'s>, args: &[ScopedLocal<'s>]) -> ScopedResult<'s> {
        let (f, this) = (self.now(f), self.now(this));
        let r = self.with_args(args, |vm, args| f.call_other(vm, this, args));
        self.publish(r)
    }

    /// `new f(...args)`: a function of JavaScript's, a class, or a native
    /// that constructs (`Array`, `Object`). A TypeError if it is not a
    /// constructor -- an arrow, a generator or an async function -- as
    /// `new` is in JavaScript (see [`Local::construct_other`]).
    pub fn construct(&mut self, f: ScopedLocal<'s>, args: &[ScopedLocal<'s>]) -> ScopedResult<'s> {
        let f = self.now(f);
        let r = self.with_args(args, |vm, args| vm.own_construct(|vm| f.construct_other(vm, args)));
        self.publish(r)
    }

    /// `g` given the [`Local`]s of `args` (on the stack up to 8).
    fn with_args<T>(&mut self, args: &[ScopedLocal<'s>], g: impl FnOnce(&mut Vm, &[Local]) -> T) -> T {
        let mut few = [Local::UNDEFINED; 8];
        if args.len() <= few.len() {
            for (to, &a) in few.iter_mut().zip(args) {
                *to = self.now(a);
            }
            return g(self.vm_mut(), &few[..args.len()]);
        }
        let many: Vec<Local> = args.iter().map(|&a| self.now(a)).collect();
        g(self.vm_mut(), &many)
    }

    /// `String(v)` without running JavaScript (see [`crate::vm::display`]).
    pub fn display(&self, v: ScopedLocal<'s>) -> String {
        crate::vm::display(self.now(v), self.vm())
    }

    /// `v`'s code units if it is a string, copied out.
    ///
    /// Copied, where [`Local::string_units`] borrows the VM: a slice into
    /// the heap may not leave a scope's method, as a `&Vm` may not (see
    /// [`HandleScope::vm`] and [`crate::cx`]) — nothing stops a callback,
    /// or the same frame, from opening another scope on the raw context
    /// and running JavaScript that moves or frees the string.
    pub fn string_units(&self, v: ScopedLocal<'s>) -> Option<Vec<u16>> {
        crate::vm::units_in_place(self.value(v)).map(Cow::into_owned)
    }

    /// `v`'s text if it is a string, copied out (lone surrogates
    /// replaced).
    pub fn string_of(&self, v: ScopedLocal<'s>) -> Option<String> {
        self.string_units(v).map(|u| String::from_utf16_lossy(&u))
    }

    /// `e`'s full message: an object thrown, its `toString` run (as an
    /// operation: the VM's last error stays its last, as for
    /// [`Vm::uncaught_message`]), else the error's own.
    pub fn error_message(&mut self, e: &ScopedError<'s>) -> String {
        match e.thrown {
            Some(t) => {
                let v = self.value(t);
                let own = e.error.0.clone();
                self.vm_mut().message_of(v, &own)
            }
            None => e.error.0.clone(),
        }
    }

    /// `e` as an [`Error`] that outlives the scope: its full message (see
    /// [`HandleScope::error_message`]), no value.
    ///
    /// Taking the message runs the thrown value's `toString`, which may
    /// be the host's or a script's, so this moves the stamp: a [`Local`]
    /// taken before it is stale after it, as after any operation. It
    /// moves even where the `toString` is the built-in one and nothing
    /// of the script's runs -- telling those apart means looking the
    /// method up, which can itself run an accessor, and a staleness rule
    /// that holds only sometimes is worth less than a strict one. A
    /// callback that holds values across a `map_err` of this roots them
    /// in the scope (`ScopedLocal`, which carries no stamp).
    pub fn owned_error(&mut self, e: ScopedError<'s>) -> Error {
        if e.error.is_terminated() {
            return e.error;
        }
        let message = self.error_message(&e);
        Error(message, None, 0)
    }

    /// `e` as an [`Error`] that outlives the scope, keeping the value it
    /// threw: what a host function returns to pass on the exception the
    /// JavaScript it called threw, which the script then catches as the
    /// very object it threw (`catch (x) { x === thrown }`).
    /// [`owned_error`](HandleScope::owned_error) keeps the text instead,
    /// for a host that wants a diagnostic and no value.
    ///
    /// Identity is what makes a thrown value worth passing on: a DOM
    /// exception, a value a script threw through a binding, anything a
    /// `catch` compares or reads properties of. The message is the
    /// error's own, taken without running JavaScript, so this moves no
    /// stamp.
    ///
    /// The value is read back from the slot that roots it and vouched
    /// for as this VM's (`Vm::host_rethrow`), which is what lets a
    /// callback's error carry a cell at all. An operation of the host's
    /// after this takes that back, so a callback does this as the last
    /// thing it does with the error.
    pub fn rethrow(&mut self, e: ScopedError<'s>) -> Error {
        match e.thrown {
            Some(t) => {
                let v = self.value(t);
                self.vm_mut().host_rethrow(e.error.0, v)
            }
            None => e.error,
        }
    }

    /// `f` given a scope open in this one, whose values are dropped as it
    /// returns or unwinds (for a loop that makes many: the roots of each
    /// round go with it), and `lift` for this one's values there.
    pub fn scope<R>(&mut self, f: impl for<'i> FnOnce(&mut HandleScope<'_, 'i>, Lift<'s, 'i>) -> R) -> R {
        let base = self.vm().handles.len();
        let atom_base = self.vm().handle_atoms.len();
        let depth = self.open();
        f(&mut HandleScope { cx: self.cx, base, atom_base, depth, brand: PhantomData }, Lift { brand: PhantomData })
    }

    /// [`HandleScope::scope`] whose result, a value or what was thrown,
    /// is rooted in this one as the inner scope ends: in a slot taken
    /// before it opened (below its watermark), copied there with no
    /// collection between.
    pub fn escape_scope(
        &mut self,
        f: impl for<'i> FnOnce(&mut HandleScope<'_, 'i>, Lift<'s, 'i>) -> ScopedResult<'i>,
    ) -> ScopedResult<'s> {
        let to = self.root_value(Value::UNDEFINED);
        let base = self.vm().handles.len();
        let atom_base = self.vm().handle_atoms.len();
        let depth = self.open();
        let mut inner = HandleScope { cx: self.cx, base, atom_base, depth, brand: PhantomData };
        let r = f(&mut inner, Lift { brand: PhantomData });
        let (from, r) = match r {
            Ok(l) => (Some(l.slot), Ok(())),
            Err(e) => (e.thrown.map(|t| t.slot), Err(e.error)),
        };
        if let Some(from) = from {
            let v = inner.vm().handles[from];
            inner.vm_mut().handles[to.slot] = v;
        }
        drop(inner);
        match r {
            Ok(()) => Ok(to),
            Err(error) => Err(ScopedError { error, thrown: from.map(|_| to) }),
        }
    }
}
