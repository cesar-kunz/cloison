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
use std::cell::{Cell, UnsafeCell};
use std::rc::Rc;
use std::sync::atomic::AtomicU32;

use crate::handles::HandleScope;
use crate::raw::{Live, ObjectPtr};
use crate::value::Value;
use crate::vm::{Global, Local, Vm};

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

    /// Whether this VM is currently running its host finalization pass
    /// ([`HostFinalizer`]).
    pub fn is_finalizing(&self) -> bool {
        // SAFETY: reads a single plain `u32` counter on the VM while
        // nothing runs or mutates it concurrently (`RawCx` is `!Sync`).
        unsafe { self.vm() }.is_finalizing()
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
    /// `new.target` if `new` called it, and `EMPTY` if a plain call did:
    /// taken from the VM by the trampoline, so a callback that never
    /// asks does not leave the flag set for the next call. A host
    /// function that is not a constructor
    /// ([`crate::handles::HandleScope::host_function`]) never sees
    /// anything else here, `new` of one being a `TypeError` before the
    /// callback runs.
    new_target: Value,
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

    /// Whether `new` called it rather than an ordinary call, which only
    /// a host constructor
    /// ([`crate::handles::HandleScope::host_constructor`]) is ever asked.
    /// Unlike the engine's own natives, which take the flag and so may
    /// ask but once, this reads a value the call carries: ask as often
    /// as you like.
    pub fn is_construct(&self) -> bool {
        self.new_target != Value::EMPTY
    }

    /// `new.target`: the constructor `new` named -- this function, or
    /// the subclass whose `super()` reached it -- and `undefined` for an
    /// ordinary call. Its `prototype` is already on the instance the
    /// call carries as [`HostCall::this`], so a callback that fills that
    /// in and returns it need not read this at all; one that makes an
    /// object of its own, which overrides the instance, reads it to give
    /// that object the right prototype.
    pub fn new_target(&self) -> Local {
        if self.new_target == Value::EMPTY { Local::UNDEFINED } else { Local::tagged(self.new_target, self.stamp) }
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
    let callee_v = crate::object::object_value(callee.ptr());
    // (Taken here, not in the callback: the flag is one call's, and a
    // callback that never asks would otherwise leave it set.)
    let new_target = if vm.is_construct() { vm.host_new_target(callee_v) } else { Value::EMPTY };
    // A constructor is given the instance as `this`, made from
    // `new.target`'s `prototype` as OrdinaryCreateFromConstructor says
    // (§10.1.13), falling back to `%Object.prototype%` of the
    // constructor's realm. Without it a host would have to build the
    // object, read `new.target.prototype` and set it on every call, and
    // one that returned a plain object -- the obvious thing to write --
    // would get an instance of nothing: `new F() instanceof F` false and
    // its interface's methods missing.
    let sc = crate::brand::Scope::new(vm);
    let mut instance = None;
    let this = if new_target == Value::EMPTY {
        this
    } else {
        let default = crate::object::object_value(vm.object_prototype);
        let proto = if new_target != callee_v {
            // (Taken, not read: taking is how a native tells the
            // construct path that the prototype is its own doing, and
            // the instance here has it already. It also gives the realm
            // fallback for a `prototype` that is not an object.)
            vm.take_new_target(callee, default)?
        } else {
            // (`new F()`: no `new.target` was parked, F being its own.)
            let a = vm.a_prototype;
            let p = vm.get(callee_v, a)?;
            if crate::props::is_object(p) {
                p
            } else {
                // take: stored as the new object's prototype at once.
                crate::realm::default_proto(vm, callee_v, default)?.take()
            }
        };
        // (`proto` across an allocation that may collect: rooted.)
        let proto = sc.root(proto);
        let o = vm.mu().new_plain(proto.peek()).root(&sc);
        let v = o.peek();
        instance = Some(o);
        v
    };
    let call = HostCall { this, args: a.slice(), callee: callee_v, stamp: vm.stamp(), new_target };
    let epoch = vm.termination_epoch;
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
    if vm.termination_epoch != epoch {
        return Err(crate::vm::Error::termination());
    }
    // (Checked as any value the host gives an operation: stale if the
    // callback made it and then ran something, another VM's if it came
    // from elsewhere. An error's thrown value is checked the same way,
    // and dropped rather than refused: see `Vm::host_thrown_error`.)
    match r {
        Ok(l) => {
            let v = vm.host_value(l, "a host function's result");
            // What a constructor returns is `new`'s value only when it
            // is an object, and the instance otherwise (§10.2.2 step
            // 13): `function F() { return 42 }` gives an F, not 42. A
            // callback that returns an object of its own keeps that
            // object's prototype, which is what an explicit object
            // return does in JavaScript too.
            match instance {
                // (Read back from its handle: a collection during the
                // callback may have moved it.)
                Some(o) if !crate::props::is_object(v) => Ok(o.peek()),
                _ => Ok(v),
            }
        }
        Err(e) => Err(vm.host_thrown_error(e)),
    }
}

/// A host object's finalizer: run once, on the VM's thread, after a
/// full marking finds the object dead (and on [`Vm::drop`] for any
/// still live).
///
/// Unlike a payload's `Drop`, it receives a [`FinalizeCx`] (not a
/// [`RawCx`]) and a [`FinalizeHandle`] naming the dead object's payload,
/// so it runs when the JavaScript wrapper dies even if the host still
/// holds an `Rc` clone of the payload, and can update host state on
/// live [`Global`]s of the same VM (for example, clearing an owner slot
/// on a sibling that outlived its owner).
///
/// The pass runs at the end of a full collection, after weak references
/// are cleared and before storage is reused. While it runs, the hook
/// may not allocate on the GC heap, collect, open a [`HandleScope`],
/// run JavaScript or resurrect the dead cell: the types enforce the
/// last three at compile time, and `Vm::is_finalizing` enforces the
/// rest at run time.
///
/// If a finalizer panics, unwinding aborts the pass: remaining hooks in
/// that pass do not run, the remaining dead payloads drop while
/// `is_finalizing()` is still `true`, and (when inside a collection)
/// the VM is left [`poisoned`](Vm::poisoned).
pub type HostFinalizer = fn(&FinalizeCx<'_>, &FinalizeHandle<'_>);

/// The VM, as a [`HostFinalizer`] sees it: non-allocating, non-script,
/// and bound to the finalizer call.
///
/// Neither [`HandleScope`], `run`, `call` nor `construct` exists on it;
/// it exposes only operations on live [`Global`]s of this VM that never
/// allocate or run JavaScript.
///
/// A `FinalizeCx` cannot escape its hook or cross threads:
///
/// ```compile_fail,E0521
/// use cloison::cx::{FinalizeCx, FinalizeHandle};
/// thread_local!(static KEPT: std::cell::Cell<Option<&'static FinalizeCx<'static>>> = const { std::cell::Cell::new(None) });
/// fn escape(cx: &FinalizeCx<'_>, _: &FinalizeHandle<'_>) {
///     KEPT.with(|k| k.set(Some(cx)));
/// }
/// ```
///
/// ```compile_fail,E0277
/// fn assert_send<T: Send>() {}
/// assert_send::<cloison::cx::FinalizeCx<'static>>();
/// ```
pub struct FinalizeCx<'a> {
    cx: &'a RawCx,
}

impl !Send for FinalizeCx<'_> {}
impl !Sync for FinalizeCx<'_> {}

impl FinalizeCx<'_> {
    #[inline]
    fn vm(&self) -> &Vm {
        // SAFETY: no operation of the VM's runs concurrently while this
        // borrow lives; `FinalizeCx` exposes no reentrant operation.
        unsafe { self.cx.vm() }
    }

    #[inline]
    #[allow(clippy::mut_from_ref)]
    fn vm_mut(&self) -> &mut Vm {
        // SAFETY: derived for one non-reentrant operation and dropped
        // before returning; `FinalizeCx` is `!Sync` and no other
        // reference to the VM is live.
        unsafe { self.cx.vm_mut() }
    }

    /// Always `true`: this context is handed out only inside a host
    /// finalizer pass.
    pub fn is_finalizing(&self) -> bool {
        self.vm().is_finalizing()
    }

    /// Total live host external bytes currently accounted on this VM
    /// (dead wrappers pruned by this collection have already been
    /// credited back).
    pub fn external_bytes(&self) -> usize {
        self.vm().external_bytes()
    }

    /// The payload of a live host object or host function held in `g`,
    /// cloned out: `None` for any other value, and for a `T` that is
    /// not the type it was made with. Panics if `g` belongs to another
    /// VM.
    pub fn host_data<T: 'static>(&self, g: &Global) -> Option<Rc<T>> {
        let vm = self.vm();
        assert!(g.is_of(vm), "FinalizeCx::host_data: a Global of another VM");
        vm.host_data_of(g.raw_value()).cloned()?.downcast::<T>().ok()
    }

    /// How many host slots a live object held in `g` has: 0 for
    /// anything else. Panics if `g` belongs to another VM.
    pub fn host_slots(&self, g: &Global) -> usize {
        let vm = self.vm();
        assert!(g.is_of(vm), "FinalizeCx::host_slots: a Global of another VM");
        vm.host_slots(g.raw_value())
    }

    /// Clear slot `i` of a live host object held in `g` to `undefined`
    /// without allocating. Panics if `g` belongs to another VM or is
    /// not a host object with more than `i` slots.
    pub fn clear_host_slot(&self, g: &Global, i: usize) {
        let v = {
            let vm = self.vm();
            assert!(g.is_of(vm), "FinalizeCx::clear_host_slot: a Global of another VM");
            g.raw_value()
        };
        self.vm_mut().set_host_slot(v, i, Value::UNDEFINED);
    }
}

/// The dead host object a [`HostFinalizer`] is cleaning up.
///
/// The JavaScript cell itself is already unreachable (and may already
/// be freed or queued for sweeping), so this handle carries only the
/// host payload that outlived it: no [`Local`],
/// [`ScopedLocal`](crate::handles::ScopedLocal) or [`Global`] can be
/// obtained from it, and the dead object cannot be resurrected.
///
/// A `FinalizeHandle` cannot escape its hook or cross threads:
///
/// ```compile_fail,E0521
/// use cloison::cx::{FinalizeCx, FinalizeHandle};
/// thread_local!(static KEPT: std::cell::Cell<Option<&'static FinalizeHandle<'static>>> = const { std::cell::Cell::new(None) });
/// fn escape(_: &FinalizeCx<'_>, h: &FinalizeHandle<'_>) {
///     KEPT.with(|k| k.set(Some(h)));
/// }
/// ```
///
/// ```compile_fail,E0277
/// fn assert_send<T: Send>() {}
/// assert_send::<cloison::cx::FinalizeHandle<'static>>();
/// ```
pub struct FinalizeHandle<'a> {
    host: &'a HostData,
}

impl !Send for FinalizeHandle<'_> {}
impl !Sync for FinalizeHandle<'_> {}

impl FinalizeHandle<'_> {
    /// The dead object's payload, if it has type `T`.
    pub fn data<T: 'static>(&self) -> Option<&T> {
        self.host.data.downcast_ref::<T>()
    }

    /// A cloned [`Rc`] of the dead object's payload, if it has type `T`.
    pub fn data_rc<T: 'static>(&self) -> Option<Rc<T>> {
        Rc::clone(&self.host.data).downcast::<T>().ok()
    }

    /// The external bytes attributed to this dead object before it was
    /// reclaimed (already credited back to the VM's total).
    pub fn external_bytes(&self) -> usize {
        self.host.external_bytes.get()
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
    /// finalizes and drops it.
    pub(crate) mark: AtomicU32,
    /// What the host put there, which the host may hold a clone of (see
    /// the [module](self)).
    pub(crate) data: Rc<dyn Any>,
    /// Optional owner-thread cleanup hook run when a full collection
    /// finds the object dead (or when the VM drops while it is live).
    pub(crate) finalize: Option<HostFinalizer>,
    /// Off-heap bytes attributed to this wrapper by the host (never
    /// read by the background marker thread; credited back in
    /// `Vm::prune_host_data`).
    pub(crate) external_bytes: Cell<usize>,
}

impl Vm {
    /// Run the finalizer of each dead host object in `dead` (keeping
    /// every box owned until all hooks return) and then drop the boxes.
    ///
    /// Both the hooks and the payload drops run with `in_finalize`
    /// raised so that any attempt to allocate in the GC heap, collect,
    /// open a handle scope or enter a host operation fails loudly. If a
    /// hook panics, remaining hooks in `dead` do not run; `dead` drops
    /// while `in_finalize` is still raised before the guard resets it.
    #[expect(clippy::vec_box, reason = "each box's address was held by the dead object")]
    pub(crate) fn finalize_host_data(&mut self, dead: Vec<Box<HostData>>) {
        if dead.is_empty() {
            return;
        }
        self.heap.gc.in_finalize += 1;
        let p: *mut Vm = self;
        /// Restores `in_finalize` as the pass returns or unwinds.
        struct Finish(*mut Vm);
        impl Drop for Finish {
            fn drop(&mut self) {
                // SAFETY: `self.0` is the VM this pass was entered
                // with, alive for the pass; no hook runs after this.
                let vm = unsafe { &mut *self.0 };
                vm.heap.gc.in_finalize -= 1;
                // Advance the host stamp as the pass ends so any `Local`
                // a finalizer obtained through `Global::local()` cannot
                // outlive the pass (e.g., across a subsequent evacuation
                // in a two-pass collection).
                if vm.heap.gc.in_finalize == 0 {
                    vm.host_returned();
                }
            }
        }
        let _finish = Finish(p);
        // (Bound after `_finish` so that even on unwind `dead` drops
        // while `in_finalize` is still raised.)
        let dead = dead;
        for d in &dead {
            if let Some(f) = d.finalize {
                // SAFETY: `p` is the VM this pass was entered with and
                // is not used through `self` again; `FinalizeCx` holds
                // `&RawCx` (`UnsafeCell<Vm>`) and borrows nothing across
                // operations.
                let cx = FinalizeCx { cx: unsafe { RawCx::from_ptr(p) } };
                let handle = FinalizeHandle { host: d };
                f(&cx, &handle);
            }
        }
        drop(dead);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn js(src: &str) -> crate::asm::Checked {
        crate::js::compile(src).expect("compile")
    }

    #[cfg(any(debug_assertions, feature = "gc-check"))]
    #[test]
    #[should_panic(expected = "allocation inside a host finalizer")]
    fn finalizer_allocation_panics_in_checked_build() {
        fn bad(cx: &FinalizeCx<'_>, _: &FinalizeHandle<'_>) {
            let _ = cx.vm_mut().heap.alloc(16);
        }
        let mut vm = Vm::new();
        vm.with_handles(|s| {
            s.scope(|t, _| {
                t.host_object_with_finalizer(Rc::new(1u32), 0, bad);
            });
            s.run(&js("$262.gc()")).unwrap();
        });
    }

    #[test]
    #[should_panic(expected = "collection inside a host finalizer")]
    fn finalizer_nested_collection_panics() {
        fn bad(cx: &FinalizeCx<'_>, _: &FinalizeHandle<'_>) {
            cx.vm_mut().collect_full_now();
        }
        let mut vm = Vm::new();
        vm.with_handles(|s| {
            s.scope(|t, _| {
                t.host_object_with_finalizer(Rc::new(1u32), 0, bad);
            });
            s.run(&js("$262.gc()")).unwrap();
        });
    }

    #[test]
    #[should_panic(expected = "HandleScope opened inside a host finalizer")]
    fn finalizer_opening_handle_scope_panics() {
        fn bad(cx: &FinalizeCx<'_>, _: &FinalizeHandle<'_>) {
            cx.cx.scope(|_| {});
        }
        let mut vm = Vm::new();
        vm.with_handles(|s| {
            s.scope(|t, _| {
                t.host_object_with_finalizer(Rc::new(1u32), 0, bad);
            });
            s.run(&js("$262.gc()")).unwrap();
        });
    }

    #[test]
    fn finalizer_sees_weak_entries_already_cleared() {
        struct Seen(Cell<Option<usize>>);
        fn check(cx: &FinalizeCx<'_>, h: &FinalizeHandle<'_>) {
            let s = h.data::<Seen>().expect("payload");
            s.0.set(Some(cx.vm().weak_entry_count()));
        }
        let mut vm = Vm::new();
        let seen = Rc::new(Seen(Cell::new(None)));
        vm.with_handles(|s| {
            s.run(&js("var wm = new WeakMap();")).unwrap();
            s.scope(|t, _| {
                let o = t.host_object_with_finalizer(Rc::clone(&seen), 0, check);
                let g = t.global_object();
                let k = t.intern("tmp");
                t.set(g, k, o).unwrap();
                t.run(&js("wm.set(tmp, {v: 1}); delete globalThis.tmp;")).unwrap();
            });
            // Clobber frame registers and run a full collection.
            s.run(&js("for (var i = 0; i < 1e4; i++) var x = {i}; $262.gc();")).unwrap();
        });
        assert_eq!(seen.0.get(), Some(0), "weak map entry was cleared before finalizer ran");
    }

    #[test]
    fn panicking_finalizer_in_vm_drop_still_releases_compiled_versions() {
        fn boom(_: &FinalizeCx<'_>, _: &FinalizeHandle<'_>) {
            panic!("finalizer panic during Vm::drop");
        }
        let before = crate::jit::alive_versions();
        let mut vm = Vm::new();
        vm.set_tier_back_edges(1);
        let m = js(r#"
            function a(n) { return n <= 0 ? 1 : b(n - 1); }
            function b(n) { return n <= 0 ? 2 : a(n - 1); }
            var total = 0;
            for (var i = 0; i < 400; i++) total += a(10);
            total
        "#);
        vm.with_handles(|s| {
            let r = s.run(&m).unwrap();
            assert_eq!(s.to_number(r).unwrap(), 400.0);
            let o = s.host_object_with_finalizer(Rc::new(1u32), 0, boom);
            let g = s.global_object();
            let k = s.intern("keep");
            s.set(g, k, o).unwrap();
        });
        // (When JIT is enabled, `a` and `b` have compiled versions whose
        // direct-call sites mutually hold each other until `unbind_versions`.)
        let had_jit = crate::jit::alive_versions() > before;
        if std::env::var_os("CLOISON_NO_JIT").is_none() {
            assert!(had_jit, "mutually calling functions should have compiled versions");
            assert!(vm.jit_bound_direct_calls("a") > 0, "`a` should bind a direct call to `b`");
            assert!(vm.jit_bound_direct_calls("b") > 0, "`b` should bind a direct call to `a`");
        }
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(vm)));
        assert!(res.is_err(), "teardown finalizer panicked");
        assert_eq!(crate::jit::alive_versions(), before, "all compiled versions released despite panicking finalizer");
    }

    #[test]
    fn live_external_bytes_pace_geometrically_without_thrashing() {
        let mut vm = Vm::new();
        let before = vm.heap.gc.count;
        let kept = vm.with_handles(|s| {
            let mut kept = Vec::new();
            // 120 live 1 MiB wrappers: crosses the 64 MiB initial threshold
            // once (doubling it to 128 MiB) and must not collect again for
            // wrappers 65..120.
            for _ in 0..120 {
                s.scope(|t, _| {
                    let o = t.host_object(Rc::new(1u32));
                    t.add_host_external_bytes(o, 1 << 20);
                    kept.push(t.persist(o));
                });
            }
            kept
        });
        assert_eq!(vm.external_bytes(), 120 << 20);
        assert_eq!(vm.heap.gc.count - before, 1, "exactly one collection when crossing 64 MiB with live wrappers");
        // Adding 8 more crosses 128 MiB and triggers the second collection.
        vm.with_handles(|s| {
            for _ in 0..8 {
                let o = s.host_object(Rc::new(1u32));
                s.add_host_external_bytes(o, 1 << 20);
            }
        });
        assert_eq!(vm.heap.gc.count - before, 2, "second collection at doubled 128 MiB threshold");
        drop(kept);
    }
}
