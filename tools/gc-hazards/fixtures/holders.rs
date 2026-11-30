//! The hazard analysis' fixtures for "held by" (tools/gc-hazards/src/main.rs,
//! `Slot`): scripts/gc-hazards.sh analyzes this file as a crate of its own,
//! with the annotations of holders.annotations, and checks the hazards
//! found against holders.expected.
#![allow(dead_code, clippy::all)]

/// Stand-ins for the engine's types and functions, by path.
pub mod value {
    #[derive(Clone, Copy)]
    pub struct Value(pub usize);
}

pub mod object {
    #[derive(Clone, Copy)]
    pub struct Obj(pub *mut crate::value::Value);
}

pub mod vm {
    /// Two holders it roots, read through it.
    pub struct Vm {
        pub root: crate::object::Obj,
        pub other: crate::object::Obj,
    }
}

pub mod gc {
    impl crate::vm::Vm {
        #[inline(never)]
        pub fn collect(&mut self) {
            std::hint::black_box(0);
        }
    }
}

pub mod brand {
    /// A scope: what it roots is rooted while it lives.
    pub struct Scope(u8);

    impl Scope {
        #[inline(never)]
        pub fn new(_vm: &mut crate::vm::Vm) -> Scope {
            Scope(0)
        }

        #[inline(never)]
        pub fn root(&self, v: crate::value::Value) -> crate::value::Value {
            v
        }
    }
}

pub mod layout {
    #[inline(never)]
    pub unsafe fn store_word(p: *mut crate::value::Value, v: crate::value::Value) {
        unsafe { *p = v }
    }
}

use object::Obj;
use value::Value;

/// A read and a write of one slot, the first, whatever their integers.
#[inline(never)]
pub fn read(o: Obj, a: u32, b: u32) -> Value {
    std::hint::black_box((a, b));
    unsafe { *o.0 }
}

#[inline(never)]
pub fn write(o: Obj, a: u32, b: u32, v: Value) {
    std::hint::black_box((a, b));
    unsafe { layout::store_word(o.0, v) }
}

/// Reported: the write is over what was read, though their integers
/// differ in every position, so nothing holds `x` across the
/// collection.
pub fn overwritten(o: Obj, vm: &mut vm::Vm) {
    let x = read(o, 0, 10);
    write(o, 1, 11, Value(0));
    vm.collect();
    std::hint::black_box(x);
}

/// A read and a write of slot `i`, annotated `slot` (holders.annotations).
#[inline(never)]
pub fn get(o: Obj, i: usize) -> Value {
    unsafe { *o.0.add(i) }
}

#[inline(never)]
pub fn set(o: Obj, i: usize, v: Value) {
    unsafe { layout::store_word(o.0.add(i), v) }
}

/// Not reported: slots 0 and 1, which the annotations say apart.
pub fn apart(o: Obj, vm: &mut vm::Vm) {
    let x = get(o, 0);
    set(o, 1, Value(0));
    vm.collect();
    std::hint::black_box(x);
}

/// Reported: the same slot.
pub fn same(o: Obj, vm: &mut vm::Vm) {
    let x = get(o, 0);
    set(o, 0, Value(0));
    vm.collect();
    std::hint::black_box(x);
}

/// Reported: an annotated read, a write that isn't (its integer proves
/// nothing).
pub fn unproven(o: Obj, vm: &mut vm::Vm) {
    let x = get(o, 0);
    write(o, 1, 11, Value(0));
    vm.collect();
    std::hint::black_box(x);
}

// Past 64 calls: the reads the rule numbers are bits of a `u64`.

/// Its statements twice.
macro_rules! twice {
    ($($s:tt)*) => { $($s)* $($s)* };
}

/// Reported: as `overwritten`, after 65 other calls.
pub fn many_calls(o: Obj, vm: &mut vm::Vm) {
    twice! { twice! { twice! { twice! { twice! { twice! { std::hint::black_box(0u32); } } } } } }
    std::hint::black_box(0u32);
    let x = read(o, 0, 10);
    write(o, 1, 11, Value(0));
    vm.collect();
    std::hint::black_box(x);
}

/// Reported: after 65 other reads out of a holder, past which one is not
/// held but fresh (conservative: a store over it would make it so).
pub fn many_reads(o: Obj, vm: &mut vm::Vm) {
    twice! { twice! { twice! { twice! { twice! { twice! { std::hint::black_box(read(o, 1, 0)); } } } } } }
    std::hint::black_box(read(o, 1, 0));
    let x = read(o, 0, 10);
    write(o, 1, 11, Value(0));
    vm.collect();
    std::hint::black_box(x);
}

// Stores the rule must see though no integer names their slot, or they
// are made out of sight: in a callee, a closure, through a pointer.

/// A slot read and written with no integer argument.
#[inline(never)]
pub fn first(o: Obj) -> Value {
    unsafe { *o.0 }
}

#[inline(never)]
pub fn set_first(o: Obj, v: Value) {
    unsafe { layout::store_word(o.0, v) }
}

/// Reported: no integer on either call names a slot, so the store may be
/// over what was read.
pub fn unnamed(o: Obj, vm: &mut vm::Vm) {
    let x = first(o);
    set_first(o, Value(0));
    vm.collect();
    std::hint::black_box(x);
}

/// A helper that stores into a fixed slot of its argument, taking no
/// integer (as a flag's `bool`).
#[inline(never)]
pub fn clear(o: Obj, _flag: bool) {
    write(o, 0, 0, Value(0));
}

/// Reported: the store is in a callee given no integer.
pub fn wrapped(o: Obj, vm: &mut vm::Vm) {
    let x = read(o, 0, 0);
    clear(o, true);
    vm.collect();
    std::hint::black_box(x);
}

/// Not reported: the store is into another holder.
pub fn wrapped_other(o: Obj, p: Obj, vm: &mut vm::Vm) {
    let x = read(o, 0, 0);
    clear(p, true);
    vm.collect();
    std::hint::black_box(x);
}

/// The holder a holder's first slot is.
#[inline(never)]
pub fn next(o: Obj) -> Obj {
    unsafe { *(o.0 as *mut Obj) }
}

/// Not reported: a walk down a chain (as up a prototype chain), each
/// holder read out of the one before, and stored into: not over the
/// slot it was read out of, which is the one before's, though one local
/// holds both.
pub fn walk(o: Obj, vm: &mut vm::Vm) {
    let mut p = o;
    for _ in 0..3 {
        p = next(p);
        clear(p, true);
        vm.collect();
        std::hint::black_box(p);
    }
}

/// Reported: the holder reached twice through the `Vm`, two locals.
pub fn via_vm(vm: &mut vm::Vm) {
    let x = read(vm.root, 0, 0);
    write(vm.root, 0, 0, Value(0));
    vm.collect();
    std::hint::black_box(x);
}

/// Not reported: another field of the `Vm`, another holder.
pub fn via_vm_other(vm: &mut vm::Vm) {
    let x = read(vm.root, 0, 0);
    write(vm.other, 0, 0, Value(0));
    vm.collect();
    std::hint::black_box(x);
}

/// Runs a closure (as `handle_scope` and `Scope::with` do).
#[inline(never)]
pub fn with<F: FnOnce()>(f: F) {
    f()
}

/// Reported: the store in a closure run by a generic helper.
pub fn in_closure(o: Obj, vm: &mut vm::Vm) {
    let x = read(o, 0, 0);
    with(|| write(o, 0, 0, Value(0)));
    vm.collect();
    std::hint::black_box(x);
}

/// Reported: the store in a closure called directly.
pub fn closure_direct(o: Obj, vm: &mut vm::Vm) {
    let x = read(o, 0, 0);
    let f = || write(o, 0, 0, Value(0));
    f();
    vm.collect();
    std::hint::black_box(x);
}

/// Reported: the store in a closure that moves its holder in.
pub fn closure_move(o: Obj, vm: &mut vm::Vm) {
    let x = read(o, 0, 0);
    with(move || write(o, 0, 0, Value(0)));
    vm.collect();
    std::hint::black_box(x);
}

/// Not reported: the closure stores into another holder.
pub fn closure_other(o: Obj, p: Obj, vm: &mut vm::Vm) {
    let x = read(o, 0, 0);
    with(|| write(p, 0, 0, Value(0)));
    vm.collect();
    std::hint::black_box(x);
}

/// Reported: the holder copied into another local before the store.
pub fn copied_holder(o: Obj, vm: &mut vm::Vm) {
    let x = read(o, 0, 0);
    let p = Obj(o.0);
    write(p, 0, 0, Value(0));
    vm.collect();
    std::hint::black_box(x);
}

/// A table of writers: `write` is made a pointer of this type.
pub type Writer = fn(Obj, u32, u32, Value);
pub static WRITERS: [Writer; 1] = [write];

/// Reported: a store through a pointer, which may be `write`.
pub fn by_pointer(o: Obj, vm: &mut vm::Vm, w: Writer) {
    let x = read(o, 0, 0);
    w(o, 0, 0, Value(0));
    vm.collect();
    std::hint::black_box(x);
}

/// A pointer type nothing is made of: whatever it calls, conservatively
/// a store into every cell it is given.
pub type Unknown = fn(Obj, bool);

/// Reported: a store through a pointer the crate makes none of.
pub fn by_unknown_pointer(o: Obj, vm: &mut vm::Vm, w: Unknown) {
    let x = read(o, 0, 0);
    w(o, true);
    vm.collect();
    std::hint::black_box(x);
}

/// Reads only: made a pointer of its own type.
#[inline(never)]
pub fn peek(o: Obj, _flag: u8) -> Value {
    unsafe { *o.0 }
}

pub type Reader = fn(Obj, u8) -> Value;
pub static READERS: [Reader; 1] = [peek];

/// Not reported: a pointer of a type made only of functions that store
/// nothing.
pub fn by_reader(o: Obj, vm: &mut vm::Vm, r: Reader) {
    let x = read(o, 0, 0);
    std::hint::black_box(r(o, 0));
    vm.collect();
    std::hint::black_box(x);
}

/// A word its holder is made with and never stored over, annotated
/// `fixed` (holders.annotations).
#[inline(never)]
pub fn fixed_word(o: Obj) -> Value {
    unsafe { *o.0.add(1) }
}

/// Not reported: no store into its holder takes out a fixed word.
pub fn kept(o: Obj, vm: &mut vm::Vm) {
    let x = fixed_word(o);
    clear(o, true);
    vm.collect();
    std::hint::black_box(x);
}

/// Not reported: two holders out of one slice, each as rooted as it, but
/// not the same.
pub fn two_of(hs: &[Obj], vm: &mut vm::Vm) {
    let x = read(hs[0], 0, 0);
    clear(hs[1], true);
    vm.collect();
    std::hint::black_box(x);
}

/// Reported (in the closure): a holder captured, read and stored over.
pub fn inside(o: Obj, vm: &mut vm::Vm) {
    with(|| {
        let x = read(o, 0, 0);
        write(o, 0, 0, Value(0));
        vm.collect();
        std::hint::black_box(x);
    });
}

/// Stores into its holder after rooting what it read out of it (as
/// `dispose::start_async_raw` does), which roots the holder too in the
/// analysis' terms (as rooted as the same parameter).
#[inline(never)]
pub fn take_rooted(o: Obj, vm: &mut vm::Vm) {
    let sc = brand::Scope::new(vm);
    let r = sc.root(read(o, 0, 0));
    write(o, 0, 0, Value(0));
    std::hint::black_box(r);
}

/// Reported: `take_rooted` still writes into `o`.
pub fn rooted_first(o: Obj, vm: &mut vm::Vm) {
    let x = read(o, 0, 0);
    take_rooted(o, vm);
    vm.collect();
    std::hint::black_box(x);
}
