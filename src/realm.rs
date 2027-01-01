//! Realms: each its own global object and intrinsics, in the one heap.
//!
//! The current realm's intrinsics are the `Vm`'s own fields (the global
//! object, the builtins' prototypes, the shapes made from them, …), which
//! the runtime and the interpreter read as they always do. Every other
//! realm's are kept in a [`Realm`], and a call of a function made in
//! another realm (its `Code::realm`, or a builtin's object's, its code
//! being every realm's: see [`of_function`]) swaps them in for the call
//! and back after: so what a function makes, throws or looks up is its
//! own realm's.
//!
//! Until a second realm is made (`$262.createRealm`, a `ShadowRealm`)
//! every such comparison holds, the only realm being the current one.
//! A call of a bytecode function reaches another realm's only through
//! `interp::enter_compiled`, which swaps the realms around the frame.
//! What sends it there: the interpreter's frame entries compare the
//! callee's realm with the current one (`interp`'s `enter!`,
//! `enter_fast!`, `enter_slow` and `run_new_frame_js`); a tail call to
//! another realm is refused a step earlier, by `interp::tail_callee`; and
//! compiled code neither calls nor inlines a callee of another realm,
//! which `jit`'s `direct_target` and `inlinable` decide as it is compiled
//! and `CallSite::dispatched` for a site bound after. Compiled code is
//! entered in its own realm alone (`jit::vm_start`, `jit::vm_run`): so
//! what it reads of the `Vm` is its realm's, as it was where it was
//! compiled.

use crate::brand::Args;
use crate::brand::Fresh;
use crate::object::{Atom, Class, FieldType, Obj, Object, Shape, object_value};
use crate::raw::{Live, ObjectPtr};
use crate::value::Value;
use crate::vm::{Code, Error, Result, Vm};

/// The realm of code that runs in its caller's (a proxy's trampoline).
pub(crate) const NONE: u32 = u32::MAX;

/// The realm of a native's code that every realm's function object of it
/// has (`Vm::native_code`): no realm's number, so that a comparison of a
/// code's realm made where the object's ([`of_function`]) should be takes
/// the function for another realm's, which is slow and never wrong.
pub(crate) const SHARED: u32 = u32::MAX - 1;

/// Function object `o`'s realm: its code's, or where the code is every
/// realm's its own. [`NONE`] for one that runs in its caller's.
#[inline(always)]
pub(crate) fn of_function(o: Obj) -> u32 {
    let r = o.code().live().realm;
    if r == SHARED { native_realm(o) } else { r }
}

/// The realm native function object `o` was given.
#[inline(always)]
fn native_realm(o: Obj) -> u32 {
    debug_assert!(o.class() == Class::Native);
    // SAFETY: a native function's cell has the word (`layout::EXTRA_WORDS`).
    let w = unsafe { *Object::aux(o.ptr()) };
    debug_assert!(w != 0, "a native function with no realm");
    w.wrapping_sub(1)
}

/// Give native function object `o`, just made, code `code` and realm
/// `realm` (kept plus one: 0 is an object not given any).
///
/// # Safety
/// `o` must be a new `Class::Native` object, its code not set yet.
#[inline(always)]
pub(crate) unsafe fn init_native(o: *mut Object, code: *const Code, realm: u32) {
    unsafe {
        *Object::aux(o) = realm.wrapping_add(1);
        (*o).code.init(code);
    }
}

/// A realm field: what it roots, and how it pairs with another realm's
/// (for [`counterpart`]).
trait Field {
    fn trace(&self, _: &mut Vec<Value>) {}
    /// Its references as slots, for a collection that moves cells.
    fn slots(&mut self, _: &mut dyn FnMut(crate::gc::Root)) {}
    fn pairs(&self, _: &Self, _: &mut dyn FnMut(Value, Value)) {}
    /// The shapes it holds, which a full marking keeps (see `Shape::mark`).
    fn shapes(&self, _: &mut Vec<*const Shape>) {}
}

impl Field for *mut Object {
    fn slots(&mut self, f: &mut dyn FnMut(crate::gc::Root)) {
        f(crate::gc::Root::Object(self))
    }
    fn trace(&self, out: &mut Vec<Value>) {
        if !self.is_null() {
            out.push(object_value(*self));
        }
    }
    fn pairs(&self, other: &Self, f: &mut dyn FnMut(Value, Value)) {
        if !self.is_null() && !other.is_null() {
            f(object_value(*self), object_value(*other));
        }
    }
}

impl Field for Obj {
    fn slots(&mut self, f: &mut dyn FnMut(crate::gc::Root)) {
        // SAFETY: the slot goes to the collector, which writes there only
        // where the cell moved.
        f(crate::gc::Root::Object(&mut unsafe { crate::object::obj_slots(std::slice::from_mut(self)) }[0]))
    }
    fn trace(&self, out: &mut Vec<Value>) {
        out.push(object_value(self.ptr()));
    }
    fn pairs(&self, other: &Self, f: &mut dyn FnMut(Value, Value)) {
        f(object_value(self.ptr()), object_value(other.ptr()));
    }
}

/// A host receiver is rooted like a value but is not an intrinsic that
/// can be substituted with another realm's counterpart.
pub(crate) struct GlobalReceiver(pub(crate) Value);

impl Field for GlobalReceiver {
    fn trace(&self, out: &mut Vec<Value>) {
        Field::trace(&self.0, out);
    }
    fn slots(&mut self, f: &mut dyn FnMut(crate::gc::Root)) {
        Field::slots(&mut self.0, f);
    }
}

impl Field for Value {
    fn slots(&mut self, f: &mut dyn FnMut(crate::gc::Root)) {
        f(crate::gc::Root::Value(self))
    }
    fn trace(&self, out: &mut Vec<Value>) {
        if self.is_cell() {
            out.push(*self);
        }
    }
    fn pairs(&self, other: &Self, f: &mut dyn FnMut(Value, Value)) {
        if self.is_cell() && other.is_cell() {
            f(*self, *other);
        }
    }
}

impl<T: Field> Field for Vec<T> {
    fn slots(&mut self, f: &mut dyn FnMut(crate::gc::Root)) {
        self.iter_mut().for_each(|x| x.slots(f));
    }
    fn shapes(&self, out: &mut Vec<*const Shape>) {
        self.iter().for_each(|x| x.shapes(out));
    }
    fn trace(&self, out: &mut Vec<Value>) {
        self.iter().for_each(|x| x.trace(out));
    }
    fn pairs(&self, other: &Self, f: &mut dyn FnMut(Value, Value)) {
        self.iter().zip(other).for_each(|(a, b)| a.pairs(b, f));
    }
}

impl<T: Field, const N: usize> Field for [T; N] {
    fn slots(&mut self, f: &mut dyn FnMut(crate::gc::Root)) {
        self.iter_mut().for_each(|x| x.slots(f));
    }
    fn shapes(&self, out: &mut Vec<*const Shape>) {
        self.iter().for_each(|x| x.shapes(out));
    }
    fn trace(&self, out: &mut Vec<Value>) {
        self.iter().for_each(|x| x.trace(out));
    }
    fn pairs(&self, other: &Self, f: &mut dyn FnMut(Value, Value)) {
        self.iter().zip(other).for_each(|(a, b)| a.pairs(b, f));
    }
}

impl Field for (Value, crate::regexp::Captures) {
    fn slots(&mut self, f: &mut dyn FnMut(crate::gc::Root)) {
        self.0.slots(f);
    }
    fn trace(&self, out: &mut Vec<Value>) {
        self.0.trace(out);
    }
}

type MatchShape = (FieldType, *const Shape, *const Shape, *const Shape, *const Shape);
impl Field for *const Shape {
    fn shapes(&self, out: &mut Vec<*const Shape>) {
        if !self.is_null() {
            out.push(*self);
        }
    }
}
impl Field for *const Code {}
impl Field for i32 {}
impl Field for bool {}
impl Field for u8 {}
impl Field for (u32, u32) {}
impl Field for Option<u32> {}
impl Field for (*const Shape, *const Shape) {
    fn shapes(&self, out: &mut Vec<*const Shape>) {
        self.0.shapes(out);
        self.1.shapes(out);
    }
}
impl Field for MatchShape {
    fn shapes(&self, out: &mut Vec<*const Shape>) {
        [self.1, self.2, self.3, self.4].shapes(out);
    }
}
impl Field for crate::jit::HashSet<Atom> {}

macro_rules! realm_fields {
    ($($name:ident: $t:ty = $blank:expr => $($path:ident).+;)*) => {
        /// A realm's intrinsics, while another realm is current (see the
        /// module docs).
        pub(crate) struct Realm {
            $($name: $t,)*
        }

        impl Realm {
            fn blank() -> Realm {
                Realm { $($name: $blank,)* }
            }

            /// The cells it holds, for the collector.
            pub(crate) fn trace(&self, out: &mut Vec<Value>) {
                $(Field::trace(&self.$name, out);)*
            }

            /// The cells it holds, as slots (see `gc::Root`).
            pub(crate) fn slots(&mut self, f: &mut dyn FnMut(crate::gc::Root)) {
                $(Field::slots(&mut self.$name, f);)*
            }

            /// The shapes it holds.
            pub(crate) fn shapes(&self, out: &mut Vec<*const Shape>) {
                $(Field::shapes(&self.$name, out);)*
            }

            /// The names it declares (see `Vm::prune_atoms`).
            pub(crate) fn declared_atoms(&self, f: &mut dyn FnMut(Atom)) {
                for set in [&self.declared, &self.lexical_declared, &self.script_declared] {
                    set.iter().for_each(|&a| f(a));
                }
            }

            /// Each of its intrinsics with `other`'s same one.
            fn pairs(&self, other: &Realm, f: &mut dyn FnMut(Value, Value)) {
                $(Field::pairs(&self.$name, &other.$name, f);)*
            }
        }

        /// The cells the current realm's intrinsics hold, for the
        /// collector: all of them (`Vm::named_roots` named some by hand
        /// and missed others, `Math.sqrt` and `RegExp.prototype.exec`
        /// among them, which compiled code and the builtins compare
        /// callees with: once deleted, a cell freed and another made at
        /// its address would have passed for it).
        pub(crate) fn current_trace(vm: &Vm, out: &mut Vec<Value>) {
            $(Field::trace(&vm.$($path).+, out);)*
        }

        /// [`current_trace`]'s cells as slots (see `gc::Root`).
        pub(crate) fn current_slots(vm: &mut Vm, f: &mut dyn FnMut(crate::gc::Root)) {
            $(Field::slots(&mut vm.$($path).+, f);)*
        }

        /// The shapes the current realm's intrinsics hold.
        pub(crate) fn current_shapes(vm: &Vm, out: &mut Vec<*const Shape>) {
            $(Field::shapes(&vm.$($path).+, out);)*
        }

        /// Exchange the VM's current intrinsics with `r`'s.
        fn swap(vm: &mut Vm, r: &mut Realm) {
            $(std::mem::swap(&mut vm.$($path).+, &mut r.$name);)*
        }
    };
}

const NULL: *mut Object = std::ptr::null_mut();
const NO_SHAPE: *const Shape = std::ptr::null();

realm_fields! {
    global: *mut Object = NULL => global;
    global_receiver: GlobalReceiver = GlobalReceiver(Value::EMPTY) => global_receiver;
    global_lexicals: *mut Object = NULL => global_lexicals;
    object_prototype: *mut Object = NULL => object_prototype;
    function_prototype: *mut Object = NULL => function_prototype;
    array_prototype: *mut Object = NULL => array_prototype;
    string_prototype: *mut Object = NULL => string_prototype;
    number_prototype: *mut Object = NULL => number_prototype;
    boolean_prototype: *mut Object = NULL => boolean_prototype;
    bigint_prototype: *mut Object = NULL => bigint_prototype;
    date_prototype: *mut Object = NULL => date_prototype;
    regexp_prototype: *mut Object = NULL => regexp_prototype;
    array_buffer_prototype: *mut Object = NULL => array_buffer_prototype;
    array_fn: *mut Object = NULL => array_fn;
    regexp_constructor: *mut Object = NULL => regexp_constructor;
    eval_function: *mut Object = NULL => eval_function;
    thrower: *mut Object = NULL => thrower;
    has_instance_fn: *mut Object = NULL => has_instance_fn;
    shared_atomics: *mut Object = NULL => shared_atomics;
    function_call_fn: *mut Object = NULL => function_call_fn;
    function_apply_fn: *mut Object = NULL => function_apply_fn;
    array_push_fn: *mut Object = NULL => array_push_fn;
    typed_array_prototype: *mut Object = NULL => typed_array_prototype;
    array_pop_fn: *mut Object = NULL => array_pop_fn;
    get_named_via_fn: *mut Object = NULL => get_named_via_fn;
    char_code_at_fn: *mut Object = NULL => char_code_at_fn;
    from_char_code_fn: *mut Object = NULL => from_char_code_fn;
    math_sqrt_fn: *mut Object = NULL => math_sqrt_fn;
    math_pow_fn: *mut Object = NULL => math_pow_fn;
    math_max_fn: *mut Object = NULL => math_max_fn;
    math_min_fn: *mut Object = NULL => math_min_fn;
    math_abs_fn: *mut Object = NULL => math_abs_fn;
    shared_prototype: *mut Object = NULL => shared.prototype;
    shared_constructor: *mut Object = NULL => shared.constructor;
    error_prototypes: Vec<Obj> = Vec::new() => error_prototypes;
    typed_prototypes: Vec<Obj> = Vec::new() => typed_prototypes;
    typed_constructors: Vec<Obj> = Vec::new() => typed_constructors;
    collection_prototypes: Vec<Obj> = Vec::new() => collection_prototypes;
    promise_roots: Vec<*mut Object> = Vec::new() => promise_roots;
    iterator_roots: Vec<Obj> = Vec::new() => iterator_roots;
    symbol_roots: Vec<Obj> = Vec::new() => symbol_roots;
    iter_bits: u8 = 0 => iter_bits;
    iter_epoch: Option<u32> = None => iter_epoch;
    shadow_roots: Vec<Obj> = Vec::new() => shadow_roots;
    temporal_protos: Vec<*mut Object> = Vec::new() => temporal.protos;
    temporal_ctors: Vec<*mut Object> = Vec::new() => temporal.ctors;
    intl_roots: Vec<*mut Object> = Vec::new() => intl_roots;
    regexp_fns: [*mut Object; crate::vm::REGEXP_FNS] = [NULL; crate::vm::REGEXP_FNS] => regexp_fns;
    dispose_roots: Vec<Value> = Vec::new() => dispose_roots;
    abstract_source: Vec<Value> = Vec::new() => modules.abstract_source;
    bound_fns: [*mut Object; 2] = [NULL; 2] => bound_fns;
    from_async_helper: Value = Value::UNDEFINED => from_async_helper;
    legacy_match: (Value, crate::regexp::Captures) = (Value::EMPTY, Vec::new()) => legacy_match;
    legacy_input: Value = Value::EMPTY => legacy_input;
    legacy_valid: bool = true => legacy_valid;
    function_shape: *const Shape = NO_SHAPE => function_shape;
    method_shape: *const Shape = NO_SHAPE => method_shape;
    generator_function_shape: *const Shape = NO_SHAPE => generator_function_shape;
    async_function_shape: *const Shape = NO_SHAPE => async_function_shape;
    async_generator_function_shape: *const Shape = NO_SHAPE => async_generator_function_shape;
    array_shape: *const Shape = NO_SHAPE => array_shape;
    proto_object_shape: *const Shape = NO_SHAPE => proto_object_shape;
    arguments_shape: *const Shape = NO_SHAPE => arguments_shape;
    mapped_arguments_shape: *const Shape = NO_SHAPE => mapped_arguments_shape;
    iter_result_shape: *const Shape = NO_SHAPE => iter_result_shape;
    strict_arguments_callee: Value = Value::UNDEFINED => strict_arguments_callee;
    strict_arguments_shape: *const Shape = NO_SHAPE => strict_arguments_shape;
    regexp_proto_shape: *const Shape = NO_SHAPE => regexp_proto_shape;
    regexp_slots: [i32; crate::vm::REGEXP_FNS] = [0; crate::vm::REGEXP_FNS] => regexp_slots;
    regexp_relied: (u32, u32) = (0, 0) => regexp_relied;
    regexp_species_shapes: (*const Shape, *const Shape) = (NO_SHAPE, NO_SHAPE) => regexp_species_shapes;
    regexp_species_slots: [i32; 2] = [0; 2] => regexp_species_slots;
    regexp_species_getter: Value = Value::UNDEFINED => regexp_species_getter;
    regexp_shapes: (*const Shape, *const Shape) = (NO_SHAPE, NO_SHAPE) => regexp_shapes;
    match_shapes: Vec<MatchShape> = Vec::new() => match_shapes;
    declared: crate::jit::HashSet<Atom> = Default::default() => declared;
    lexical_declared: crate::jit::HashSet<Atom> = Default::default() => lexical_declared;
    script_declared: crate::jit::HashSet<Atom> = Default::default() => script_declared;
}

/// Make the current realm `r` (unless it is, or `r` is [`NONE`]): the
/// realm that was.
pub(crate) fn enter(vm: &mut Vm, r: u32) -> u32 {
    let old = vm.realm;
    if r != old && r != NONE {
        unsafe {
            let from: *mut Realm = &mut *vm.realms[old as usize];
            swap(vm, &mut *from);
            let to: *mut Realm = &mut *vm.realms[r as usize];
            swap(vm, &mut *to);
        }
        vm.realm = r;
        // (Its arrays are another family; the protector's bits are its own.)
        vm.iter_guard.fast = 0;
    }
    old
}

/// `f` run in realm `r`: what it throws made an object of `r`'s (an error
/// of the runtime's own is a message until caught, which would make it
/// one of the catching realm's).
pub(crate) fn run_in<T>(vm: &mut Vm, r: u32, f: impl FnOnce(&mut Vm) -> Result<T>) -> Result<T> {
    if r == vm.realm || r == NONE {
        return f(vm);
    }
    let old = enter(vm, r);
    let out = f(vm).map_err(|e| own_error(vm, e));
    enter(vm, old);
    out
}

/// Error `e` with its value made in the current realm.
pub(crate) fn own_error(vm: &mut Vm, e: Error) -> Error {
    if e.is_terminated() || e.1.is_some() || e.0.starts_with("unsupported") || is_callers(&e) {
        return e;
    }
    let v = crate::builtins::caught(vm, &e);
    Error(e.0, Some(v), 0)
}

/// Whether `e` is a derived constructor's bad result's (`intrinsics::
/// derived_return`): thrown once the constructor's frame is gone, an
/// error of its caller's realm.
fn is_callers(e: &Error) -> bool {
    e.0 == crate::intrinsics::DERIVED_RESULT || e.0 == crate::intrinsics::DERIVED_THIS
}

/// [`own_error`] for the error a frame left in `vm.error`.
pub(crate) fn own_pending_error(vm: &mut Vm) {
    if let Some(e) = vm.error.take() {
        vm.error = Some(own_error(vm, e));
    }
}

/// A new realm, with its intrinsics: its number.
pub(crate) fn create(vm: &mut Vm) -> u32 {
    create_with(vm, None)
}

/// A new realm whose global object is a `Class::Host` instance of `class`
/// carrying `data`: its number. If `class` uses `ProtoPolicy::FromRealm`
/// (and has no dynamic `get_prototype` trap), the callback runs inside the
/// newly initialized realm to compute the global's prototype and errors
/// are propagated (the initialized realm slot is retained in case host
/// code persisted objects or functions from it before failing).
pub(crate) fn create_with_host_global(
    vm: &mut Vm,
    class: std::rc::Rc<crate::cx::HostClassInner>,
    data: std::rc::Rc<dyn std::any::Any>,
) -> crate::vm::Result<u32> {
    let from_realm = if class.traps.get_prototype.is_none()
        && let crate::cx::ProtoPolicy::FromRealm(f) = class.proto
    {
        Some(f)
    } else {
        None
    };
    let r = create_with(vm, Some((class, data)));
    if let Some(f) = from_realm {
        run_in(vm, r, |vm| vm.host_set_global_proto_from_realm(f))?;
    }
    Ok(r)
}

fn create_with(
    vm: &mut Vm,
    host_global: Option<(std::rc::Rc<crate::cx::HostClassInner>, std::rc::Rc<dyn std::any::Any>)>,
) -> u32 {
    if vm.realms.is_empty() {
        // The first realm's slot (blank while it is current). Code compiled
        // when this was the only realm may have taken that for granted
        // (`jit::typed_lengths_standard`, say): dropped, to be compiled
        // again under the rules for several.
        vm.realms.push(Box::new(Realm::blank()));
        vm.bump_code_epoch();
        // And the lookup tables: an entry of theirs is keyed by a shape,
        // which names the realm of the chain it was read through -- except
        // for a primitive cell's, whose properties come from whichever
        // realm is current (`Vm::realm_primitive` keeps those out from
        // here on, but the table may hold some already).
        vm.forget_lookups();
    }
    let r = vm.realms.len() as u32;
    vm.realms.push(Box::new(Realm::blank()));
    // (What the realms share, which installing would make anew.)
    let kept = (vm.proxy_codes, vm.to_primitive_defined, vm.has_instance_defined);
    let old = enter(vm, r);
    vm.init_realm_with(host_global);
    enter(vm, old);
    (vm.proxy_codes, vm.to_primitive_defined, vm.has_instance_defined) = kept;
    r
}

/// The value of `f` read in realm `r`.
pub(crate) fn intrinsic<T>(vm: &mut Vm, r: u32, f: impl FnOnce(&Vm) -> T) -> T {
    let old = enter(vm, r);
    let v = f(vm);
    enter(vm, old);
    v
}

/// GetFunctionRealm(f): the realm of function `f` (a bound function's,
/// a proxy's target's); the current one for anything else.
pub(crate) fn function_realm(vm: &mut Vm, f: Value) -> Result<u32> {
    // (One realm: the walk only for a revoked proxy's TypeError, step
    // 4.a.)
    if vm.realms.is_empty() && !vm.proxies_exist {
        return Ok(vm.realm);
    }
    // (A loop down a chain of bound functions and proxies, as long as
    // memory lets it be: not a call a link.)
    let mut f = f;
    loop {
        if !f.is_cell() {
            return Ok(vm.realm);
        }
        let o = Obj::of(f);
        match o.class() {
            Class::Function | Class::Native => {
                if crate::proxy::is_proxy(vm, o) {
                    f = crate::proxy::target(o)?;
                } else if let Some(t) = vm.bound_target(f) {
                    f = t;
                } else {
                    let r = of_function(o);
                    return Ok(if r == NONE { vm.realm } else { r });
                }
            }
            Class::Proxy => f = crate::proxy::target(o)?,
            _ => return Ok(vm.realm),
        }
    }
}

/// Intrinsic `v` of some realm's, realm `r`'s same one (`v` if it is no
/// intrinsic: not a field of a realm's).
pub(crate) fn counterpart(vm: &mut Vm, v: Value, r: u32) -> Value {
    if vm.realms.is_empty() || r == NONE {
        return v;
    }
    let cur = vm.realm as usize;
    let mut found = None;
    unsafe {
        // (The current realm's intrinsics in its slot meanwhile.)
        let slot: *mut Realm = &mut *vm.realms[cur];
        swap(vm, &mut *slot);
        let to = &*vm.realms[r as usize];
        for (k, other) in vm.realms.iter().enumerate() {
            if k != r as usize && found.is_none() {
                other.pairs(to, &mut |a, b| {
                    if found.is_none() && a == v {
                        found = Some(b);
                    }
                });
            }
        }
        swap(vm, &mut *slot);
    }
    found.unwrap_or(v)
}

/// GetPrototypeFromConstructor's fallback: `default` (an intrinsic of the
/// current realm's) of constructor `c`'s realm.
#[inline(always)]
pub(crate) fn default_proto(vm: &mut Vm, c: Value, default: Value) -> Result<Fresh<'_>> {
    default_proto_raw(vm, c, default).map(Fresh::new)
}

fn default_proto_raw(vm: &mut Vm, c: Value, default: Value) -> Result<Value> {
    if vm.realms.is_empty() && !vm.proxies_exist {
        return Ok(default);
    }
    let r = function_realm(vm, c)?;
    Ok(if r == vm.realm { default } else { counterpart(vm, default, r) })
}

/// `$262.createRealm()`: a new realm's `$262`.
pub(crate) fn host_create_realm(vm: &mut Vm, _: Value, _: Args<'_>) -> Result<Value> {
    let r = create(vm);
    let a = vm.intern_name("$262");
    let g = intrinsic(vm, r, |vm| vm.global);
    vm.get(object_value(g), a)
}

/// Whether `o` is some realm's `%Object.prototype%`, an immutable
/// prototype exotic object (§10.4.7).
pub(crate) fn is_object_prototype(vm: &Vm, o: *mut crate::object::Object) -> bool {
    o == vm.object_prototype
        || vm.realms.iter().enumerate().any(|(i, r)| i != vm.realm as usize && r.object_prototype == o)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn global_receiver_follows_the_realm_and_script_entry() {
        let mut vm = Vm::new();
        let first = object_value(vm.global);
        let second_realm = create(&mut vm);
        let old = enter(&mut vm, second_realm);
        let receiver = vm.run(&crate::js::compile("({})").unwrap()).unwrap().value();
        vm.global_receiver.0 = receiver;
        let script = crate::js::compile("this").unwrap();
        assert_eq!(vm.run(&script).unwrap().value(), receiver);
        let sloppy = crate::js::compile("function f() { return this; } f()").unwrap();
        assert_eq!(vm.run(&sloppy).unwrap().value(), receiver);
        enter(&mut vm, old);
        assert_eq!(vm.global_this(), first);
        enter(&mut vm, second_realm);
        assert_eq!(vm.global_this(), receiver);
    }

    /// Every intrinsic of the current realm is a root of every collection.
    #[test]
    fn the_current_realms_intrinsics_are_roots() {
        let vm = Vm::new();
        let roots: std::collections::HashSet<u64> = vm.named_roots().iter().map(|v| v.to_bits()).collect();
        let mut current = Vec::new();
        current_trace(&vm, &mut current);
        assert!(current.len() > 50);
        for v in current {
            assert!(roots.contains(&v.to_bits()), "{v:?} is no root");
        }
        assert!(roots.contains(&object_value(vm.math_sqrt_fn).to_bits()));
    }

    /// The named roots as slots name the same cells as the named roots.
    #[test]
    fn the_named_roots_slots_are_the_named_roots() {
        let mut vm = Vm::new();
        // (Cells: `named_roots` has a few values that aren't, which marking
        // skips.)
        let roots: std::collections::BTreeSet<u64> =
            vm.named_roots().iter().filter(|v| v.is_cell()).map(|v| v.to_bits()).collect();
        let mut slots = std::collections::BTreeSet::new();
        vm.named_root_slots(&mut |r| unsafe {
            match r {
                crate::gc::Root::Value(a) if (*a).is_cell() => {
                    slots.insert((*a).to_bits());
                }
                crate::gc::Root::Object(a) if !(*a).is_null() => {
                    slots.insert(object_value(*a).to_bits());
                }
                _ => {}
            }
        });
        assert!(roots.len() > 100);
        assert_eq!(roots, slots);
    }
}
