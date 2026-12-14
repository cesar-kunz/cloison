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
//! The engine has one such place of its own, where a guard keeps a
//! pointer taken from a `&mut Vm` argument its caller goes on using; it
//! is known, Miri reports it, and it is tracked separately. A layer meant
//! for hundreds of host callbacks must not add more.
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
//!   payload's fields — across an operation of its own.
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

use std::cell::UnsafeCell;

use crate::handles::HandleScope;
use crate::vm::Vm;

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
