//! The raw context: the VM reached re-entrantly, by pointer, for a host
//! whose callbacks run while the VM is running.
//!
//! [`crate::handles`]' scopes are the safe veneer. What they were built
//! on was a `&mut Vm`: one scope borrowing the VM for as long as it is
//! open, its operations borrowing it again. A host that only drives the
//! VM from outside wants exactly that, and [`Vm::with_handles`] still
//! gives it. A host the VM calls back into cannot have
//! it: its natives, traps, hooks and finalizers are C-shaped functions
//! reached while an operation of its own is already running, so the
//! `&mut Vm` it would need is the one that call is holding. Nesting them
//! as closures is not an option either — a browser's bindings are
//! hundreds of such functions, generated.
//!
//! So the layer below the scopes is the VM behind a [`RawCx`], which the
//! host holds as `&RawCx` and never as `&mut`: a shared reference whose
//! whole content is an `UnsafeCell`, which asserts nothing about aliasing
//! and so may be held, and used, while the VM runs under it.
//! [`Vm::enter_raw`] is the way in from an owned VM: the `&mut Vm` is
//! given up for the call, so the contract below holds at the entry
//! itself. [`RawCx::scope`] opens a [`HandleScope`] on a context, so
//! everything the scopes offer is reachable with `&RawCx` alone:
//!
//! ```
//! let mut vm = cloison::vm::Vm::new();
//! let answer = vm.enter_raw(|cx| {
//!     cx.scope(|s| {
//!         let o = s.run(&cloison::js::compile("({answer: 42})").unwrap()).unwrap();
//!         let key = s.intern("answer");
//!         let v = s.get(o, key).unwrap();
//!         s.to_number(v).unwrap()
//!     })
//! });
//! assert_eq!(answer, 42.0);
//! ```
//!
//! # The contract
//!
//! **No `&mut Vm` is live across a call into the VM.** Nothing in this
//! layer stores one: each operation derives its reference, makes one call
//! that may reenter, and drops it; the next operation derives another. A
//! host that holds a reference, a `RefCell` guard or a slice of the VM's
//! storage across a call into the VM breaks it, whatever the borrow
//! checker said — the second entry will write through its own reference
//! to the same VM.
//!
//! This is what the VM already does internally, and why: `Vm::host` runs
//! the host's operations through a `*mut Vm` and passes nothing else
//! down, because what it runs reaches the VM through
//! `interp::current_vm`. The raw layer makes that reachable, and names
//! its rule.
//!
//! # A context is handed down, never fetched
//!
//! There is deliberately no way to ask for "the context of the VM running
//! on this thread". A context is derived from the reference the engine
//! already holds — `Vm::enter_raw`'s `&mut Vm`, or the one a callback was
//! called with — and passed down from there, so every reference to the VM
//! in play descends from one root.
//!
//! Fetching one instead, from `interp::current_vm`, would make a tag
//! foreign to the `&mut Vm` the engine's own frames hold, which both of
//! Rust's aliasing models forbid: a reference argument carries a
//! protector for the call, and deriving a second `&mut` to the same place
//! through an unrelated root is undefined behaviour on the spot, whether
//! or not the first is used again, and `UnsafeCell` does not change it.
//! The engine does this itself, in one place with many users: a guard
//! keeps a pointer taken from a `&mut Vm` argument its caller goes on
//! using, and the fifty-odd `&mut *current_vm()` sites then work through
//! that one root. It is known, Miri reports it, and it is tracked
//! separately. So the reasoning here is about what this layer adds, not
//! a claim that every reference to a running VM descends from the
//! context the host was handed: once a callback runs JavaScript, the
//! engine's own root is in play too. A layer meant for hundreds of host
//! callbacks must not add a third.
//!
//! This is also how the engines a host comes from work: SpiderMonkey's
//! `JSContext*`, V8's `Isolate*` and QuickJS's `JSContext*` are all
//! parameters of every callback, never thread-locals the callback looks
//! up.
//!
//! # What the shared reference gives up, and what replaces it
//!
//! `&mut Vm` was a proof: while a scope held one, nothing else could run
//! the VM, so a scope could hand out a `&Vm` or a slice of a string's
//! code units and the borrow checker would refuse any operation until it
//! was dropped. `&RawCx` borrows nothing and proves nothing — a callback,
//! or the same frame, can open a second scope on the context and run
//! JavaScript. Two rules replace it, both enforced here rather than by
//! the type system:
//!
//! - **Nothing borrowed from the VM leaves a scope's method.** There is
//!   no public `&Vm`, and [`HandleScope::string_units`] copies the code
//!   units out where [`crate::vm::Local::string_units`] borrows them: a
//!   slice into the heap has nothing to stop the string from moving under
//!   it. What a scope gives back is a copy, a `ScopedLocal` (a slot
//!   number, read again at each use) or a [`crate::vm::Global`].
//! - **Only the innermost open scope roots.** A scope's end truncates the
//!   slots back to its own watermark, so an outer scope rooting while an
//!   inner one is open would lose that root as the inner one ends. The
//!   borrow checker refuses it of a scope opened through
//!   [`HandleScope::scope`], which borrows the outer one; it cannot of
//!   one a callback opened on the context, so [`HandleScope`] counts the
//!   open scopes (`Vm::host_scopes`) and panics instead.
//!
//! # What a host may do with a `&RawCx`
//!
//! - open scopes, as many and as nested as it likes, each closed before
//!   the callback that opened it returns, and each rooting only while it
//!   is the innermost;
//! - keep it for the call it was given in, and pass it down its own
//!   frames, as the engines it comes from pass their context;
//! - give it to a callback of its own, which may open scopes on it and
//!   reenter.
//!
//! What it may not do:
//!
//! - keep one past the call it was given in (it names the VM that called,
//!   and nothing says the next call is of the same VM);
//! - send one to another thread (`RawCx` is neither `Send` nor `Sync`, as
//!   everything that holds a cell is: see `Vm`'s "Threads");
//! - hold anything borrowed from the VM — a string's code units, a
//!   payload's fields — across an operation of its own;
//! - catch a panic raised inside a callback. The engine's own frames
//!   survive one (`jit::unwinding` contains a panic from a runtime call,
//!   and a callback runs behind one), but they survive it by unwinding:
//!   a callback that catches its own panic and returns goes on in a VM
//!   whose operation was abandoned half-done. A host that swallowed the
//!   staleness panic this way saw the enclosing run fail with an
//!   unrelated TypeError and the process end in a double free. (A build
//!   with `panic = "abort"`, which this crate's release profile is,
//!   cannot do it at all.)
//!
//! # The host's own data
//!
//! A binding layer's objects stand for something of the host's: a DOM
//! node, a file, a handle. So an object the host makes carries one
//! payload of the host's
//! ([`host_object`](crate::handles::HandleScope::host_object)), and a
//! function it makes may carry one too
//! ([`host_function_with`](crate::handles::HandleScope::host_function_with)).
//! The function's is how a callback — a bare `fn` with no environment —
//! finds its state: it takes the function it was called as
//! ([`HostCall::callee`]) and reads its data
//! ([`host_data`](crate::handles::HandleScope::host_data)), so one
//! callback may stand behind many functions that differ only in theirs.
//!
//! An object the host makes may carry slots of its own too
//! ([`host_object_with_slots`](crate::handles::HandleScope::host_object_with_slots)),
//! which hold values of JavaScript's and nothing else: what the host's
//! thing refers to — a listener, a cached attribute, the wrapper of
//! another of its things. They are the host's second kind of reference
//! into the heap, and the difference from a [`crate::vm::Global`] is
//! which of them survives a cycle. A `Global` is a root: what it names is
//! kept whatever else reaches it, which is what a reference the host
//! itself owns should be. A slot is traced from the object holding it, as
//! a reference from one object to another is: what it names is kept while
//! that object is reachable, and dies with it. So a listener closing over
//! the very node whose wrapper holds it — the commonest shape a binding
//! layer has — is collected when it is in a slot and kept for good when
//! it is a `Global` in the payload.
//!
//! The payload is handed over, and handed back, as an `Rc`, never as a
//! borrow. That is this module's first rule (nothing borrowed from the
//! VM leaves a scope's method), and here it also settles when the
//! payload dies: the engine drops its own reference when the object
//! naming it does not survive a full marking (`Vm::prune_host_data`,
//! beside the compiled patterns' `Vm::prune_regexps`), and the host's
//! `Drop` runs then if the host holds no clone of its own. A host that
//! wants to change what it put there puts a `Cell` or a `RefCell` in it,
//! as it would in anything an `Rc` holds.
//!
//! A value the host holds is rooted as it always was: in a scope's slot,
//! in a [`crate::vm::Global`], or in nothing at all if nothing collects
//! before it is read. The raw context changes how the VM is reached, not
//! what keeps a cell alive. What it changes about collection is that a
//! host operation made from a callback is the engine's own operation,
//! nested in the frames running: it doesn't take the VM stack from its
//! base as an operation between runs does (`Vm::host`), it bumps the
//! stamp that makes every outstanding [`crate::vm::Local`] stale, and it
//! leaves `Vm::callee` naming its own last call.

use std::any::Any;
use std::cell::UnsafeCell;
use std::rc::Rc;
use std::sync::atomic::AtomicU32;

use crate::handles::HandleScope;
use crate::raw::{Live, ObjectPtr};
use crate::value::Value;
use crate::vm::{Local, Vm};

/// A VM reached by pointer, for a host that the VM calls back into (see
/// the [module](self)): held as `&RawCx`, never as `&mut`.
///
/// It is the VM itself, behind an `UnsafeCell`: a `*mut RawCx` is a
/// `*mut Vm`, which is what a C-shaped callback can carry as its context
/// word.
#[repr(transparent)]
pub struct RawCx(UnsafeCell<Vm>);

// What holds a cell, or reaches one, stays on its thread (see `Vm`'s
// "Threads"). A `RawCx` is a VM.
impl !Send for RawCx {}
impl !Sync for RawCx {}

impl RawCx {
    /// `f` given a new [`HandleScope`] on this context, its values
    /// dropped as it returns or unwinds: [`Vm::with_handles`] for a host
    /// that has no `&mut Vm` to open one with.
    ///
    /// A scope opened in a callback the VM called is nested in whatever
    /// the engine holds below it: its slots are taken above them and
    /// given back before the callback returns. It roots only while it is
    /// the innermost open scope (see the [module](self)).
    pub fn scope<R>(&self, f: impl for<'s> FnOnce(&mut HandleScope<'_, 's>) -> R) -> R {
        HandleScope::on(self, f)
    }

    /// The VM, to look at. Nothing may run or collect while it is
    /// borrowed, which is why neither this nor what a scope gives of it
    /// is public: `&RawCx` borrows nothing, so nothing stops another
    /// scope on the context from running JavaScript meanwhile.
    ///
    /// # Safety
    ///
    /// No operation of the VM's may run while the reference lives.
    #[inline]
    pub(crate) unsafe fn vm(&self) -> &Vm {
        // SAFETY: the caller's.
        unsafe { &*self.0.get() }
    }

    /// The VM, for one call into it: derived here, dropped as the call
    /// returns, never stored (see the [module](self)'s contract).
    ///
    /// # Safety
    ///
    /// No other reference to the VM may be used while this one lives:
    /// the caller holds it across one call and drops it.
    #[inline]
    #[allow(clippy::mut_from_ref)] // (The point of the type: see the module.)
    pub(crate) unsafe fn vm_mut(&self) -> &mut Vm {
        // SAFETY: the caller's.
        unsafe { &mut *self.0.get() }
    }

    /// The context of the VM at `p`.
    ///
    /// # Safety
    ///
    /// `p` names a live VM that stays where it is for `'a`.
    #[inline]
    pub(crate) unsafe fn from_ptr<'a>(p: *mut Vm) -> &'a RawCx {
        // SAFETY: the caller's. `RawCx` is `repr(transparent)` over an
        // `UnsafeCell<Vm>`, itself `repr(transparent)`: the pointer is
        // the VM's, and the reference it gives covers the whole of it as
        // an interior-mutable range.
        unsafe { &*p.cast::<RawCx>() }
    }
}

impl Vm {
    /// `f` given this VM as a [`RawCx`]: the entry to the raw layer from
    /// an owned VM (see [`crate::cx`]).
    ///
    /// The `&mut Vm` is given up for the call — `f` holds the context,
    /// which borrows nothing — so a callback the VM calls under it may
    /// reach the same VM again through a context passed down to it. The
    /// VM is borrowed for the call all the same, so nothing else can
    /// move, replace or drop it meanwhile, and the context the closure
    /// gets descends from that borrow rather than from a root of its own
    /// (see the [module](crate::cx)).
    pub fn enter_raw<R>(&mut self, f: impl FnOnce(&RawCx) -> R) -> R {
        let p: *mut Vm = self;
        // SAFETY: the VM is alive and borrowed for the call, so it stays
        // where it is; `f` cannot keep the reference (it names the
        // borrow's lifetime, and `RawCx` is not `Send`).
        f(unsafe { RawCx::from_ptr(p) })
    }
}

/// A host function's callback: what JavaScript calls (see
/// [`crate::handles::HandleScope::host_function`]).
///
/// It is given the context of the VM that called it, and its call. What
/// it returns is the function's value, or what it throws
/// ([`crate::vm::Error::type_error`] and its like, or an error made from
/// a value a scope threw). A callback of C's shape: no `&mut Vm`, no
/// lifetime to thread, so a host may have hundreds of them, generated.
///
/// ```
/// use cloison::cx::{HostCall, RawCx};
/// use cloison::vm::{Local, Result};
///
/// fn twice(cx: &RawCx, call: &HostCall<'_>) -> Result<Local> {
///     cx.scope(|s| {
///         // (Rooted first: `to_number` may run a `valueOf`, which collects.)
///         let n = s.root(call.arg(0));
///         let n = s.to_number(n).map_err(|e| s.owned_error(e))?;
///         Ok(Local::from(n * 2.0))
///     })
/// }
///
/// let mut vm = cloison::vm::Vm::new();
/// let n = vm.with_handles(|s| {
///     let f = s.host_function("twice", 1, twice);
///     let g = s.global_object();
///     let name = s.intern("twice");
///     s.set(g, name, f).unwrap();
///     let r = s.run(&cloison::js::compile("twice(21)").unwrap()).unwrap();
///     s.to_number(r).unwrap()
/// });
/// assert_eq!(n, 42.0);
/// ```
pub type HostFn = fn(&RawCx, &HostCall<'_>) -> crate::vm::Result<crate::vm::Local>;

/// What JavaScript called a host function with: its receiver, its
/// arguments and the function itself, as
/// [`Local`](crate::vm::Local)s of the VM.
///
/// They are the call's frame, rooted for as long as it runs, and they
/// are tagged as the VM's values are *now*: an operation of the host's
/// makes them stale, as it makes any `Local` stale, so a callback that
/// does anything with the VM roots what it needs in a scope first
/// (`s.root(call.arg(0))`).
pub struct HostCall<'a> {
    this: Value,
    args: &'a [Value],
    /// The function object called: `Vm::callee` as the call is made (see
    /// [`HostCall::callee`]).
    callee: Value,
    /// What the VM's values are tagged with (`Vm::stamp`) as the call
    /// is made, so that [`HostCall::this`], [`HostCall::arg`] and
    /// [`HostCall::callee`] give `Local`s this VM accepts until the
    /// callback's first operation and not after it.
    ///
    /// Deliberately strict: where the arguments lie in the VM stack a
    /// collection updates those words, so reading one again would be
    /// sound, and the engine's own natives do exactly that (`map` reads
    /// its arguments after each call of its callback). But they lie
    /// there only when the caller's frame holds them; reached through
    /// `apply`, a bound function or a Rust caller's slice they are
    /// copied into `vm.handles` (`interp::with_args_on_stack`), where a
    /// re-read is wrong. One stamp cannot tell those apart, and a rule
    /// that holds only on some call paths is worse than a strict one, so
    /// a callback that needs an argument after an operation roots it
    /// first -- `s.root(call.arg(0))` -- as it would any value it keeps.
    /// began.
    stamp: u64,
}

// The call's values are the VM's, and stay on its thread (see `Vm`'s
// "Threads").
impl !Send for HostCall<'_> {}
impl !Sync for HostCall<'_> {}

impl HostCall<'_> {
    /// The receiver (`this`), as the call passed it: a host function
    /// behaves like a strict one. A primitive receiver is not boxed
    /// (`f.call(5)` gives the number 5, not a `Number` object), and
    /// `undefined` or `null` is not replaced by the global object. That
    /// is what a strict function of JavaScript's sees, and the opposite
    /// of what a host function templated on V8 is given by default, so
    /// a host porting one substitutes the global itself if it wants it.
    pub fn this(&self) -> Local {
        Local::tagged(self.this, self.stamp)
    }

    /// The function being called: what the host made, so what carries
    /// its data ([`crate::handles::HandleScope::host_data`]). It is how
    /// a callback finds its own state, and the reason one callback may
    /// stand behind many functions.
    pub fn callee(&self) -> Local {
        Local::tagged(self.callee, self.stamp)
    }

    /// How many arguments the call passed.
    pub fn len(&self) -> usize {
        self.args.len()
    }

    /// Whether it passed none.
    pub fn is_empty(&self) -> bool {
        self.args.is_empty()
    }

    /// Argument `i`, `undefined` past the last (as JavaScript's own
    /// functions read theirs).
    pub fn arg(&self, i: usize) -> Local {
        match self.args.get(i) {
            Some(&v) => Local::tagged(v, self.stamp),
            None => Local::UNDEFINED,
        }
    }
}

/// The native of every function the host made (`Vm::host_function`): it
/// reads the callback from the function being called (`Vm::callee`,
/// which every call of a native sets) and calls it with a context of its
/// own `&mut Vm`, which it gives up for the call — the contract of this
/// module, held at the one place the host crosses into the VM.
pub(crate) fn host_trampoline(vm: &mut Vm, this: Value, a: crate::brand::Args<'_>) -> crate::vm::Result<Value> {
    let callee = vm.callee_obj();
    let f = callee.code().live().host.expect("a host function's callback");
    let call = HostCall { this, args: a.slice(), callee: crate::object::object_value(callee.ptr()), stamp: vm.stamp() };
    let p: *mut Vm = vm;
    /// The call, ended as the callback returns or unwinds: what it was
    /// handed, what it made and the error it was given stop being this
    /// VM's (`Vm::host_returned`). A panic of the host's is not to be
    /// caught (see this module's rules), but a VM that outlives one must
    /// not hand its stale values out either.
    struct Called(*mut Vm);
    impl Drop for Called {
        fn drop(&mut self) {
            // SAFETY: the VM this trampoline was called with, alive for
            // the call this outlives; the callback has returned, so
            // nothing of its own holds it.
            unsafe { &mut *self.0 }.host_returned();
        }
    }
    // (Dropped after the call's result is read, below: declared first.)
    let _called = Called(p);
    // SAFETY: the VM is alive and entered (a native of its own is
    // running); the context descends from the `&mut Vm` this was called
    // with, which is not used again, so this layer adds no second root
    // (the engine's own, which the JavaScript a callback runs works
    // through, is the one the module names).
    let r = f(unsafe { RawCx::from_ptr(p) }, &call);
    // SAFETY: the callback has returned, so nothing of its own holds the
    // VM; `p` is the reference this was called with.
    let vm = unsafe { &mut *p };
    // (Checked as any value the host gives an operation: stale if the
    // callback made it and then ran something, another VM's if it came
    // from elsewhere. An error's thrown value is checked the same way,
    // and dropped rather than refused: see `Vm::host_thrown_error`.)
    match r {
        Ok(l) => Ok(vm.host_value(l, "a host function's result")),
        Err(e) => Err(vm.host_thrown_error(e)),
    }
}

/// A host's data, as the VM holds it for the object naming it
/// ([`Class::Host`](crate::layout::Class::Host)): boxed, so the address
/// in that object's `code` word stays put while the VM's table of them
/// grows, and marked where a compiled pattern is (`Vm::prune_host_data`).
pub(crate) struct HostData {
    /// The marking it was last found live in, by a host object holding
    /// it (as a `Code`'s and a `regexp::Regex`'s `mark`, and written by
    /// the marker thread too): a full marking that does not find it
    /// drops it.
    pub(crate) mark: AtomicU32,
    /// What the host put there, which the host may hold a clone of (see
    /// the [module](self)).
    pub(crate) data: Rc<dyn Any>,
}
