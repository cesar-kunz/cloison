//! Runtime helpers that bytecode calls through `Intrinsic(id, first, n)`:
//! `acc = INTRINSICS[id](r[first..first + n])`. What the front end
//! desugars newer syntax into (spread, templates, computed keys, …), slow
//! paths all: compiled code calls the common ones through the runtime
//! ([`runs_compiled`]) and leaves before the others.

use crate::brand::{Args, Fresh, Scope};
use crate::interp::to_string_units;
use crate::js::ast::{
    EVAL_ARGS, EVAL_BLOCK_SCOPED, EVAL_BOXED, EVAL_CATCH, EVAL_CONST, EVAL_FIELD, EVAL_GLOBAL_DECL, EVAL_HOME,
    EVAL_IMPORT, EVAL_LIVE_THIS, EVAL_NAME, EVAL_NEW_TARGET, EVAL_PRIVATE, EVAL_STRICT, EVAL_THIS,
};
use crate::object::{Class, Obj, as_object, object_value};
use crate::props::Desc;
use crate::raw::{Live, ObjectPtr};
use crate::value::Value;
use crate::vm::{Error, Key, Result, Vm};
use std::ops::ControlFlow;

pub(crate) type Intrinsic = fn(&mut Vm, &[Value]) -> Result<Value>;

/// The intrinsics, by name: the index is the id.
pub(crate) const INTRINSICS: &[(&str, Intrinsic)] = &[
    ("hole", hole),
    ("spread", spread),
    ("call_spread", call_spread),
    ("construct_spread", construct_spread),
    ("template", template),
    ("template_part", template_part),
    ("template_object", template_object),
    ("define_field", define_field),
    ("name_function", name_function),
    ("define_getter", define_getter),
    ("define_setter", define_setter),
    ("throw_const", throw_const),
    ("bind_this", bind_this),
    ("property_key", property_key),
    ("literal_proto", literal_proto),
    ("throw_invalid_target", throw_invalid_target),
    ("class_setup", class_setup),
    ("define_method", define_method),
    ("super_get", super_get),
    ("super_ref_base", super_ref_base),
    ("super_ref_key", super_ref_key),
    ("super_get_at", super_get_at),
    ("super_set_at", super_set_at),
    ("super_set_at_sloppy", super_set_at_sloppy),
    ("super_call", super_call),
    ("derived_return", derived_return),
    ("strict_eval", strict_eval),
    ("class_call_check", class_call_check),
    ("get_iterator", get_iterator),
    ("iterator_step", iterator_step),
    ("iterator_close", iterator_close),
    ("iterator_close_quiet", iterator_close_quiet),
    ("pattern_step", pattern_step),
    ("iterator_rest", iterator_rest),
    ("require_coercible", require_coercible),
    ("object_rest", object_rest),
    ("direct_eval", direct_eval),
    ("direct_eval_bound", direct_eval_bound),
    ("eval_env", eval_env),
    ("null_object", null_object),
    ("to_object", to_object),
    ("with_set_strict", with_set_strict),
    ("with_has", with_has),
    ("with_has_again", with_has_again),
    ("throw_not_defined", throw_not_defined),
    ("global_resolvable", global_resolvable),
    ("scope_delete", scope_delete),
    ("map_arguments_to_scope", map_arguments_to_scope),
    ("scope_var", scope_var),
    ("generator_mode", generator_mode),
    ("delegate_step", delegate_step),
    ("delegate_done", delegate_done),
    ("delegate_yield", |vm, a| Ok(crate::generator::yield_as_is(vm, a[0], a[1]))),
    ("throw_delete", throw_delete),
    ("throw_super_delete", throw_super_delete),
    ("exp", exp),
    ("copy_data_properties", copy_data_properties),
    ("private_name", private_name),
    ("private_get", private_get),
    ("private_set", private_set),
    ("private_define", private_define),
    ("private_method", private_method),
    ("private_has", private_has),
    ("async_gen_yield", async_gen_yield),
    ("async_iterator_method", async_iterator_method_or_sync),
    ("async_iterator_sync", async_iterator_sync),
    ("get_async_iterator", get_async_iterator),
    ("async_iterator_next", async_iterator_next),
    ("async_iterator_value", async_iterator_value),
    ("async_iterator_close", async_iterator_close),
    ("async_iterator_closed", async_iterator_closed),
    ("async_iterator_close_quiet", async_iterator_close_quiet),
    ("async_delegate_step", async_delegate_step),
    ("async_delegate_closed", async_delegate_closed),
    ("async_from_sync_done", async_from_sync_done),
    ("eval_scope", eval_scope),
    ("eval_scope_get", eval_scope_get),
    ("eval_scope_flush", eval_scope_flush),
    ("eval_annex_b", eval_annex_b),
    ("annex_b_start", annex_b_start),
    ("annex_b_skipped", annex_b_skipped),
    ("bigint", crate::bigint::literal),
    ("dispose_new", |vm, _| crate::dispose::new_state(vm, false).map(Fresh::take)),
    ("dispose_add", dispose_add),
    ("dispose_run", dispose_run),
    ("dispose_run_async", dispose_run_async),
    ("dispose_step", |vm, a| crate::dispose::dispose_step(vm, a[0]).map(Value::from_bool)),
    ("dispose_pending", |_, a| Ok(crate::dispose::dispose_pending(a[0]))),
    ("dispose_threw", |vm, a| {
        crate::dispose::dispose_threw(vm, a[0], a[1]);
        Ok(Value::UNDEFINED)
    }),
    ("dynamic_import", |vm, a| crate::module::dynamic_import(vm, a[0], a[1], a[2], a[3]).map(Fresh::take)),
    ("import_meta", |vm, a| crate::module::import_meta(vm, a[0]).map(Fresh::take)),
    ("pattern_skip", pattern_skip),
    // Whether `[f]` is the builtin `eval`: a call of `eval` in tail position
    // is a direct eval if so, else a tail call (see `js::codegen`).
    ("is_eval", |vm, a| Ok(Value::from_bool(a[0].is_cell() && as_object(a[0]) == vm.eval_function))),
    ("decorator_metadata", crate::decorators::decorator_metadata),
    ("decorate_elements", crate::decorators::decorate_elements),
    ("decorate_class", crate::decorators::decorate_class),
    ("decorated_init", crate::decorators::decorated_init),
    ("decorated_extra", crate::decorators::decorated_extra),
    ("decorated_get", crate::decorators::decorated_get),
    ("super_call_n", super_call_n),
    ("derived_this", derived_this),
    ("leave_cleanup", |vm, a| {
        if a.first().is_some_and(|v| v.is_int32() && vm.is_cleanup_handler(v.as_i32_unchecked() as u32)) {
            Err(Error::termination())
        } else {
            Ok(Value::UNDEFINED)
        }
    }),
];

/// `using x = v` (`[state, v, async]`): `v` added to the statement list's
/// resources, and the binding's value.
fn dispose_add(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    crate::dispose::add_resource(vm, a[0], a[1], a[2] == Value::TRUE)?;
    Ok(a[1])
}

/// A statement list with `using` declarations ended (`[state, threw,
/// error]`): its resources disposed of, what that throws (or `error`,
/// else) thrown.
fn dispose_run(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let completion = if a[1] == Value::TRUE { Err(Error::thrown(a[2])) } else { Ok(Value::UNDEFINED) };
    crate::dispose::dispose_resources(vm, a[0], completion).map(Fresh::take)
}

/// As [`dispose_run`] with `await using` declarations: their disposal's
/// run, for the statement list to step through (`dispose_step`,
/// `dispose_pending`, `dispose_threw`) with awaits of its own, or
/// `undefined` if there is nothing to dispose of (no await then; `error`
/// thrown, if any).
fn dispose_run_async(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    if crate::dispose::is_empty(a[0]) {
        return if a[1] == Value::TRUE { Err(Error::thrown(a[2])) } else { Ok(Value::UNDEFINED) };
    }
    crate::dispose::start_async(vm, a[0], a[1] == Value::TRUE, a[2]).map(Fresh::take)
}

/// The id of the intrinsic `name`.
pub fn id(name: &str) -> u8 {
    INTRINSICS.iter().position(|(n, _)| *n == name).unwrap_or_else(|| panic!("no intrinsic {name}")) as u8
}

/// Whether the intrinsic `id` only throws, on a path the code generator
/// branches to when an error is due (`require_coercible`'s source `null`
/// or `undefined`, a strict `delete` that failed), and reads nothing of
/// its frame but its registers. Compiled code exits before one as before
/// any other, but a function is no slower to compile for having one: it
/// counts neither as [`crate::bytecode::Op::Intrinsic`] for when its
/// calls enter compiled code nor against inlining it.
///
/// `vm::ops` counts any intrinsic a `Throw` follows in straight-line code
/// as cold too (whatever it is: `template_object`, `private_get`, a
/// direct `eval`). What that promises: such a function may be inlined or
/// called directly, and the intrinsic, reached there, runs in the
/// interpreter after an exit, in the frame the exit wrote (`jit::
/// materialize`, `jit::direct_exit`): its registers, code, caller, `new`
/// flag and function (written by a closure's or a code's guard, or the
/// direct call). An intrinsic reading more of its frame than that (the
/// arguments past the parameters, an inlined frame's `arguments`) must not
/// be counted cold so.
pub(crate) fn is_cold(id: u8) -> bool {
    matches!(INTRINSICS[id as usize].0, "require_coercible" | "throw_delete")
}

/// Whether compiled code calls the intrinsic `id` through the runtime
/// (`jit::rt_intrinsic`) rather than exiting before it: one that reads
/// its arguments alone, nothing of its frame (its header, `arguments`,
/// the code: not `template_object`, whose cache tells the codes using
/// it), and writes `acc` alone, but `pattern_skip`, which steps
/// `IteratorOpen`'s state in its two registers as `IteratorNext` does.
/// Such a function is no slower to compile or enter for having one.
pub(crate) fn runs_compiled(id: u8) -> bool {
    matches!(
        INTRINSICS.get(id as usize).map(|i| i.0),
        Some(
            "spread"
                | "call_spread"
                | "construct_spread"
                | "template"
                | "template_part"
                | "define_field"
                | "name_function"
                | "throw_const"
                | "property_key"
                | "literal_proto"
                | "define_method"
                | "class_call_check"
                | "super_call"
                | "super_call_n"
                | "derived_return"
                | "derived_this"
                | "get_iterator"
                | "iterator_step"
                | "iterator_close"
                | "iterator_close_quiet"
                | "pattern_step"
                | "pattern_skip"
                | "iterator_rest"
                | "require_coercible"
                | "object_rest"
                | "to_object"
                | "throw_delete"
                | "exp"
                | "copy_data_properties"
        )
    )
}

/// Whether intrinsic `id` steps `IteratorOpen`'s state in place, as
/// `IteratorNext` does (see [`pattern_skip`]).
pub(crate) fn steps_state(id: u8) -> bool {
    id == PATTERN_SKIP
}

/// The id of intrinsic `name`, found as the program compiles (for the
/// runtime's tests of an id, without a lookup by name each time).
const fn const_id(name: &str) -> u8 {
    let mut i = 0;
    while i < INTRINSICS.len() {
        let (n, k) = (INTRINSICS[i].0.as_bytes(), name.as_bytes());
        if n.len() == k.len() {
            let mut j = 0;
            while j < n.len() && n[j] == k[j] {
                j += 1;
            }
            if j == n.len() {
                return i as u8;
            }
        }
        i += 1;
    }
    panic!("no such intrinsic")
}

/// `pattern_skip`'s id.
pub(crate) const PATTERN_SKIP: u8 = const_id("pattern_skip");
/// `iterator_close`'s id.
pub(crate) const ITERATOR_CLOSE: u8 = const_id("iterator_close");
/// `iterator_close_quiet`'s id.
pub(crate) const ITERATOR_CLOSE_QUIET: u8 = const_id("iterator_close_quiet");
/// `super_call_n`'s id.
pub(crate) const SUPER_CALL_N: u8 = const_id("super_call_n");
/// `derived_this`'s id.
pub(crate) const DERIVED_THIS_ID: u8 = const_id("derived_this");

fn arg(a: &[Value], i: usize) -> Value {
    a.get(i).copied().unwrap_or(Value::UNDEFINED)
}

/// ToString, its errors thrown.
pub(crate) fn to_string(vm: &mut Vm, v: Value) -> Result<Value> {
    if crate::vm::string_len(v).is_some() {
        return Ok(v);
    }
    let units = to_string_units(v);
    if vm.conv_thrown {
        return Err(vm.take_conv_error());
    }
    Ok(vm.mu().new_string(&units).v())
}

/// ToPropertyKey, its errors thrown.
pub(crate) fn to_property_key(vm: &mut Vm, v: Value) -> Result<Key> {
    let v = if v.is_cell() && !crate::vm::is_string(v) && !crate::symbol::is_symbol(v) {
        let p = crate::interp::to_primitive_string(v);
        if vm.conv_thrown {
            return Err(vm.take_conv_error());
        }
        if crate::symbol::is_symbol(p) {
            return Ok(vm.property_key(p));
        }
        // take: a primitive's string, keyed at once.
        vm.to_string_b(p)?.take()
    } else {
        v
    };
    Ok(vm.property_key(v))
}

/// `[…, , …]`: the array one longer, with a hole.
fn hole(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let arr = a[0];
    let n = crate::far::array_length(Obj::of(arr));
    let a_length = vm.a_length;
    vm.put_key(arr, Key::Name(a_length), Value::number(n as f64 + 1.0))?;
    Ok(arr)
}

/// `…x` into array `a[0]`: each value `a[1]` iterates over appended.
fn spread(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let arr = a[0];
    if crate::symbol::append_dense(vm, arr, a[1]) {
        return Ok(arr);
    }
    crate::collections::iterate(vm, a[1], |vm, v| crate::vm::array_push(vm, arr, &[v]).map(|_| ()))?;
    Ok(arr)
}

/// The elements of array `arr` (made by the front end: dense, its own).
#[inline(always)]
fn elements(vm: &mut Vm, arr: Value) -> Result<Fresh<'_, Vec<Value>>> {
    elements_raw(vm, arr).map(Fresh::new)
}

fn elements_raw(vm: &mut Vm, arr: Value) -> Result<Vec<Value>> {
    let n = Obj::of(arr).elems_len();
    (0..n).map(|i| vm.get_keyed_b(arr, Value::from_i32(i as i32)).map(Fresh::take)).collect()
}

/// `f(…args)` with `this`: `[f, this, args]`.
fn call_spread(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    // take: given at once to the call, which roots its arguments.
    let args = elements(vm, a[2])?.take();
    vm.call_b(a[0], a[1], &args).map(Fresh::take)
}

/// `new f(…args)`: `[f, args]`.
fn construct_spread(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    // take: given at once to the construction, which roots its arguments.
    let args = elements(vm, a[1])?.take();
    construct(vm, a[0], &args)
}

/// Whether `f` can be `new`ed.
pub(crate) fn is_constructor(f: Value) -> bool {
    if !f.is_cell() {
        return false;
    }
    let o = Obj::of(f);
    match o.class() {
        Class::Function => o.code().live().constructor(),
        Class::Native => o.code().live().constructs,
        Class::Host => crate::host_exotic::is_construct_host(o),
        _ => false,
    }
}

/// `new f(…args)`, from the runtime.
pub(crate) fn construct(vm: &mut Vm, f: Value, args: &[Value]) -> Result<Value> {
    construct_with(vm, f, &args, f)
}

/// `new f(…args)` with `new.target` `nt`: a bytecode function's `this`
/// made from `nt.prototype` (a derived class's left to `super()`).
pub(crate) fn construct_with(vm: &mut Vm, f: Value, args: &[Value], nt: Value) -> Result<Value> {
    // (A conversion's pending error thrown, the constructor not run: see
    // `interp::call_function`.)
    if vm.conv_failed() && !vm.conv_redo {
        return Err(vm.take_conv_error());
    }
    // (Its arguments on the VM stack before `new.target`'s `prototype` is
    // read, which may run a getter: see `interp::with_args_on_stack`.)
    // (`f` and `nt`, which may be Rust's alone, read after code runs:
    // rooted.)
    {
        let held = Scope::new(vm);
        let _held = held.roots([f, nt]);
        crate::interp::with_args_on_stack(vm, args, |vm, args| construct_with_on(vm, f, args, nt))
    }
}

/// The `this` a bytecode constructor `o` starts with for `new.target`
/// `nt`: the hole for a derived class's (`super()` makes it), else an
/// object of `nt`'s `prototype`.
pub(crate) fn this_for(vm: &mut Vm, o: Obj, nt: Value) -> Result<Value> {
    Ok(if o.code().live().kind == 3 {
        Value::HOLE
    } else if nt == object_value(o.ptr()) {
        vm.construct_this(o)
    } else {
        let sc_proto = Scope::new(vm);
        let proto = prototype_of_target(vm, nt)?.root(&sc_proto);
        vm.mu().new_plain(proto.peek()).v()
    })
}

/// [`construct_with`], `args` on the VM stack (or no cell moving).
fn construct_with_on(vm: &mut Vm, f: Value, args: &[Value], nt: Value) -> Result<Value> {
    if f.is_cell() && Obj::of(f).class() == Class::Function {
        let o = Obj::of(f);
        let code = o.code().live();
        if !code.constructor() {
            return Err(Error::type_error(format!("{} is not a constructor", crate::vm::shown(f))));
        }
        let uses_new_target = code.uses_new_target;
        let this = this_for(vm, o, nt)?;
        if uses_new_target {
            vm.new_target = nt;
        }
        // take: only new_target is reset before its use.
        let r = vm.call_b(f, this, args).map(Fresh::take);
        vm.new_target = Value::EMPTY;
        let r = r?;
        return Ok(if crate::props::is_object(r) { r } else { this });
    }
    if !is_constructor(f) {
        return Err(Error::type_error(format!("{} is not a constructor", crate::vm::shown(f))));
    }
    if Obj::of(f).class() == Class::Host {
        let r = vm.construct_host_with_target(f, args, nt);
        return if vm.conv_failed() { Err(vm.take_conv_error()) } else { r };
    }
    // (A proxy's trampoline takes `new.target`.)
    if vm.proxies_exist && crate::proxy::is_proxy(vm, Obj::of(f)) {
        vm.new_target = nt;
    }
    let derived = std::mem::replace(&mut vm.derived_construct, if nt != f { f } else { Value::UNDEFINED });
    let outer =
        std::mem::replace(&mut vm.native_new_target, if nt != f { (f, nt) } else { (Value::EMPTY, Value::EMPTY) });
    let r = vm.construct_other(f, args);
    let r = if vm.conv_failed() { Err(vm.take_conv_error()) } else { r };
    vm.derived_construct = derived;
    // (Unless the constructor read the target's prototype itself.)
    let taken = nt != f && vm.native_new_target.0 != f;
    vm.native_new_target = outer;
    let r = r?;
    // (A builtin subclassed: its object gets the subclass's prototype, or
    // keeps the builtin's if that isn't an object.)
    if nt != f && !taken && crate::props::is_object(r) {
        let a = vm.a_prototype;
        // (`r`, held across the getter: rooted.)
        let sc = Scope::new(vm);
        let _r = sc.root(r);
        let sc_proto = Scope::new(vm);
        let proto = vm.get_atom_b(nt, a)?.root(&sc_proto);
        if crate::props::is_object(proto.peek()) {
            vm.set_prototype_of(Obj::of(r), proto.peek());
        } else if !vm.realms.is_empty() {
            // (The builtin's prototype of `nt`'s realm.)
            let own = unsafe { (*Obj::of(r).shape()).proto };
            // take: set as the prototype at once.
            let p = {
                let held = Scope::new(vm);
                let _held = held.roots([r]);
                crate::realm::default_proto(vm, nt, own).map(Fresh::take)
            }?;
            if p != own {
                vm.set_prototype_of(Obj::of(r), p);
            }
        }
        // (A view's buffer checked again after: the spec reads the
        // prototype first, and its getter may have detached or shrunk it.)
        let o = Obj::of(r);
        let class = o.class();
        // (A subclass's `RegExp` has no legacy features: see
        // `builtins::note_legacy`.)
        if class == Class::RegExp {
            unsafe { (*o.ptr()).flags |= crate::object::LEGACY_DISABLED };
        }
        if matches!(class, Class::TypedArray | Class::DataView) {
            if crate::typed::is_detached(crate::typed::buffer_of(o)) {
                return Err(Error::type_error("Cannot construct a view on a detached ArrayBuffer"));
            }
            let fits = if class == Class::TypedArray {
                crate::typed::ta_length(o).is_some()
            } else {
                crate::typed::view_byte_length(o).is_some()
            };
            if !fits {
                return Err(Error::range_error("The view is out of its buffer's bounds"));
            }
        }
    }
    Ok(r)
}

/// `nt.prototype` if an object, else `Object.prototype`.
#[inline(always)]
fn prototype_of_target(vm: &mut Vm, nt: Value) -> Result<Fresh<'_>> {
    prototype_of_target_raw(vm, nt).map(Fresh::new)
}

/// A bytecode function's `prototype` if an object: its slot 0, a data
/// property it can't lose (see `Vm::ctor_root`).
pub(crate) fn function_prototype(f: Value) -> Option<Value> {
    if f.is_cell() && Obj::of(f).class() == Class::Function {
        let p = Obj::of(f).slot_value(crate::layout::slots_offset(Class::Function) as i32);
        if crate::props::is_object(p) {
            return Some(p);
        }
    }
    None
}

fn prototype_of_target_raw(vm: &mut Vm, nt: Value) -> Result<Value> {
    if let Some(p) = function_prototype(nt) {
        return Ok(p);
    }
    let a = vm.a_prototype;
    let p = vm.get_atom_b(nt, a)?;
    if crate::props::is_object(p.peek()) {
        return Ok(p.peek());
    }
    let op = object_value(vm.object_prototype);
    crate::realm::default_proto(vm, nt, op).map(Fresh::take)
}

/// A template literal: `[s0, e1, s1, e2, …]`, each substitution's
/// ToString between the strings.
fn template(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    // (Room for the strings, and for an int32's digits per substitution:
    // most are strings and small integers, a cell's address or a key's
    // parts, joined without a string made for each.)
    let room: usize = a.iter().map(|&v| crate::vm::string_len(v).unwrap_or(11)).sum();
    let mut units: Vec<u16> = Vec::with_capacity(room.min(1 << 12));
    for (i, &v) in a.iter().enumerate() {
        if i % 2 == 0 {
            crate::vm::push_string(&mut units, v)?;
        } else if v.is_int32() {
            let i = v.as_i32_unchecked();
            let (mut digits, mut at, mut n) = ([0u16; 11], 11, i.unsigned_abs());
            loop {
                at -= 1;
                digits[at] = b'0' as u16 + (n % 10) as u16;
                n /= 10;
                if n == 0 {
                    break;
                }
            }
            if i < 0 {
                at -= 1;
                digits[at] = b'-' as u16;
            }
            units.extend_from_slice(&digits[at..]);
        } else {
            let s = template_string(vm, v)?;
            crate::vm::push_string(&mut units, s.peek())?;
        }
    }
    Ok(vm.mu().new_string(&units).v())
}

/// A template literal's substitution `[e]` as its ToString, before the
/// next one is evaluated (as the literal's evaluation orders them).
fn template_part(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    template_string(vm, a[0]).map(Fresh::take)
}

#[inline(always)]
fn template_string(vm: &mut Vm, v: Value) -> Result<Fresh<'_>> {
    template_string_raw(vm, v).map(Fresh::new)
}

fn template_string_raw(vm: &mut Vm, v: Value) -> Result<Value> {
    if !v.is_cell() || crate::vm::string_len(v).is_some() {
        if v.is_cell() || v.is_number() || v.is_bool() || v.is_undefined() || v.is_null() {
        } else {
            // (A symbol.)
            return Err(Error::type_error("Cannot convert a Symbol value to a string"));
        }
    }
    vm.to_string_b(v).map(Fresh::take)
}

/// A tagged template's strings array: `[site, cooked0, raw0, …]` (or for
/// a long one, `[site, cooked, raw]` arrays of them), one array per site
/// (`site` a number unique to it), frozen, with its frozen `raw` array.
/// `[site]` alone: the site's array if made already, else `undefined` (a
/// long one's arrays made only then).
fn template_object(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let site = a[0].as_number().unwrap_or(0.0) as u64;
    let code = vm.intrinsic_code;
    if let Some((o, codes)) = vm.template_cache.get_mut(&site) {
        if !codes.contains(&code) {
            codes.push(code);
        }
        return Ok(object_value(*o));
    }
    if a.len() == 1 {
        return Ok(Value::UNDEFINED);
    }
    let (strings, raw) = if a.len() == 3 && crate::props::is_object(a[1]) {
        (a[1], a[2])
    } else {
        let sc_strings = Scope::new(vm);
        let strings = vm.mu().new_array().root(&sc_strings);
        // raw: only calls that don't collect follow (allocation, stores, filling it).
        let raw = vm.mu().new_array().raw();
        for pair in a[1..].chunks(2) {
            crate::vm::array_push(vm, strings.v(), &[pair[0]])?;
            crate::vm::array_push(vm, raw.v(), &[pair[1]])?;
        }
        (strings.v(), raw.v())
    };
    vm.seal(Obj::of(raw), true);
    let a_raw = vm.intern_name("raw");
    let d = Desc {
        value: Some(raw),
        writable: Some(false),
        enumerable: Some(false),
        configurable: Some(false),
        ..Default::default()
    };
    vm.define_own_property(Obj::of(strings), Key::Name(a_raw), &d)?;
    vm.seal(Obj::of(strings), true);
    vm.template_cache.insert(site, (as_object(strings), vec![code]));
    Ok(strings)
}

/// `{[k]: v}`: `[o, k, v]`.
fn define_field(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let key = to_property_key(vm, a[1])?;
    vm.create_data_property(a[0], key, a[2])?;
    Ok(a[0])
}

/// `[f, k]` of `{ [k]: function () {} }`: the anonymous function or class
/// `f` named after property key `k` (ECMA-262 SetFunctionName), a class
/// before its elements are defined; returns `f`.
fn name_function(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let key = to_property_key(vm, a[1])?;
    set_function_name(vm, a[0], key, "")?;
    Ok(a[0])
}

fn define_accessor(vm: &mut Vm, a: &[Value], set: bool) -> Result<Value> {
    let key = to_property_key(vm, a[1])?;
    let f = arg(a, 2);
    // (A literal's are all computed; a class's only with the flag.)
    if arg(a, 3).is_undefined() || a[3] == Value::TRUE {
        set_function_name(vm, f, key, if set { "set" } else { "get" })?;
    }
    let d = Desc {
        get: (!set).then_some(f),
        set: set.then_some(f),
        enumerable: Some(arg(a, 3).is_undefined()),
        configurable: Some(true),
        ..Default::default()
    };
    if !vm.define_own_property(Obj::of(a[0]), key, &d)? {
        return Err(Error::type_error("Cannot redefine a non-configurable property"));
    }
    Ok(a[0])
}

/// `{get [k]() {…}}`: `[o, k, f]` (a fourth argument: not enumerable,
/// a class's).
fn define_getter(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    define_accessor(vm, a, false)
}

fn define_setter(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    define_accessor(vm, a, true)
}

/// An assignment to a `const`: `[name]`.
/// ToPropertyKey of `[k]`: a string or a symbol.
fn property_key(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let key = to_property_key(vm, a[0])?;
    Ok(vm.key_value(key))
}

/// An object literal's `__proto__: v`, `[o, v]`: `o`'s prototype `v` if an
/// object or null (else nothing).
fn literal_proto(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let (o, v) = (a[0], a[1]);
    if crate::props::is_object(v) || v.is_null() {
        vm.set_prototype_of(Obj::of(o), v);
    }
    Ok(o)
}

/// A call assigned to (see `Gen::invalid_target`).
fn throw_invalid_target(_: &mut Vm, _: &[Value]) -> Result<Value> {
    Err(Error::reference_error("Invalid left-hand side in assignment"))
}

/// The name of a derived class's constructor's `this` binding, as a
/// direct `eval`'s code sees it.
const THIS_BINDING: [u16; 5] = [b'%' as u16, b't' as u16, b'h' as u16, b'i' as u16, b's' as u16];

/// `super()` in a direct `eval`'s code: `[old, new]`, the constructor's
/// `this` binding and the new object, `new` if `old` isn't bound yet
/// (ECMA-262 BindThisValue, step 2).
fn bind_this(_: &mut Vm, a: &[Value]) -> Result<Value> {
    if a[0] != Value::HOLE {
        return Err(Error::reference_error("Super constructor may only be called once"));
    }
    Ok(a[1])
}

fn throw_const(_: &mut Vm, a: &[Value]) -> Result<Value> {
    let n = String::from_utf16_lossy(crate::vm::string_units(a[0]).unwrap_or(&[]));
    Err(Error::type_error(format!("Assignment to constant variable '{n}'.")))
}

/// A class being made: `[heritage, F]` (heritage `HOLE` if none): sets
/// up `F.prototype` and `F`'s prototype; returns `F.prototype`.
fn class_setup(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let (h, f) = (a[0], a[1]);
    let function_proto = object_value(vm.function_prototype);
    let (proto_parent, ctor_parent) = if h == Value::HOLE {
        (object_value(vm.object_prototype), function_proto)
    } else if h.is_null() {
        (Value::NULL, function_proto)
    } else if !is_constructor(h) {
        return Err(Error::type_error(format!(
            "Class extends value {} is not a constructor or null",
            crate::vm::shown(h)
        )));
    } else {
        let a_prototype = vm.a_prototype;
        let p = vm.get_atom_b(h, a_prototype)?;
        if !(p.peek().is_null() || crate::props::is_object(p.peek())) {
            return Err(Error::type_error(format!(
                "Class extends value does not have valid prototype property {}",
                crate::vm::shown(p.peek())
            )));
        }
        (p.peek(), h)
    };
    let sc_proto = Scope::new(vm);
    let proto = vm.mu().new_plain(proto_parent).root(&sc_proto);
    let a_constructor = vm.intern_name("constructor");
    let d = Desc::data(f, true, false, true);
    vm.define_own_property(Obj::of(proto.v()), Key::Name(a_constructor), &d)?;
    let a_prototype = vm.a_prototype;
    let d = Desc::data(proto.v(), false, false, false);
    vm.define_own_property(Obj::of(f), Key::Name(a_prototype), &d)?;
    vm.set_prototype_of(Obj::of(f), ctor_parent);
    Ok(proto.v())
}

/// A class's method: `[o, key, f, computed]`, not enumerable (a computed
/// key's function named after it).
fn define_method(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let key = to_property_key(vm, a[1])?;
    if a[3] == Value::TRUE {
        set_function_name(vm, a[2], key, "")?;
    }
    let d = Desc::data(a[2], true, false, true);
    if !vm.define_own_property(Obj::of(a[0]), key, &d)? {
        return Err(Error::type_error("Cannot redefine a non-configurable property"));
    }
    Ok(a[0])
}

/// Name function `f` after property key `key`, `prefix` first.
pub(crate) fn set_function_name(vm: &mut Vm, f: Value, key: Key, prefix: &str) -> Result<()> {
    let k = vm.key_value(key);
    let mut units: Vec<u16> = prefix.encode_utf16().collect();
    if !prefix.is_empty() {
        units.push(b' ' as u16);
    }
    if crate::symbol::is_symbol(k) {
        // `[description]`.
        let d = crate::symbol::description(k);
        if let Some(n) = crate::vm::string_len(d) {
            crate::vm::check_string_len(units.len() + n + 2)?;
            units.push(b'[' as u16);
            crate::vm::push_string(&mut units, d)?;
            units.push(b']' as u16);
        }
    } else {
        let s = vm.to_string_b(k)?;
        crate::vm::push_string(&mut units, s.peek())?;
    }
    // raw: only calls that don't collect follow (allocation, stores, the VM's fields).
    let name = vm.mu().new_string(&units).raw();
    let a_name = vm.a_name;
    let d = Desc::data(name.v(), false, false, true);
    vm.define_own_property(Obj::of(f), Key::Name(a_name), &d)?;
    Ok(())
}

/// `o[key]` from `start` on, accessors called with `receiver`.
pub(crate) fn get_from(vm: &mut Vm, start: Value, key: Key, receiver: Value) -> Result<Value> {
    let mut o = start;
    while crate::props::is_object(o) {
        if Obj::of(o).class() == Class::TypedArray
            && let Some(v) = crate::typed::element_get(vm, Obj::of(o), key)
        {
            return Ok(v);
        }
        if let Some(d) = vm.own_property(Obj::of(o), key) {
            if d.get.is_some() || d.set.is_some() {
                return match d.get {
                    Some(g) if !g.is_undefined() => vm.call_getter_at(g, Obj::of(o), key, receiver),
                    _ => Ok(Value::UNDEFINED),
                };
            }
            return Ok(d.value.unwrap_or(Value::UNDEFINED));
        }
        o = unsafe { (*Obj::of(o).shape()).proto };
    }
    if o.is_cell() {
        // (A string's prototype chain.)
        return vm.get_key_b(o, key).map(Fresh::take);
    }
    Ok(Value::UNDEFINED)
}

/// The prototype of home object `home` (where `super` looks).
fn super_base(home: Value) -> Result<Value> {
    if !crate::props::is_object(home) {
        return Err(Error::type_error("'super' keyword unexpected here"));
    }
    Ok(unsafe { (*Obj::of(home).shape()).proto })
}

/// `super[key]`: `[home, key, this]`.
fn super_get(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let base = super_base(a[0])?;
    // (The key's conversion may change the home's prototype: `base`
    // rooted across it.)
    let key = {
        let held = Scope::new(vm);
        let _held = held.roots([base]);
        to_property_key(vm, a[1])
    }?;
    if base.is_null() {
        return Err(Error::type_error("Cannot read properties of null (reading a super property)"));
    }
    // (Through a proxy on the chain: its trap.)
    if crate::props::is_object(base) {
        return crate::proxy::generic_get(vm, base, key, a[2]);
    }
    get_from(vm, base, key, a[2])
}

/// OrdinarySet from `base` (a proxy on its chain: the proxy's [[Set]]).
fn super_store(vm: &mut Vm, base: Value, key: Key, v: Value, this: Value) -> Result<bool> {
    if crate::props::is_object(base) {
        return crate::proxy::generic_set(vm, base, key, v, this);
    }
    ordinary_set(vm, base, key, v, this)
}

/// A super property reference's base, `[home]`: the home's prototype
/// when the reference is made (MakeSuperPropertyReference), for an
/// assignment that reads or writes it after code that may change it
/// (`Gen::super_ref`).
fn super_ref_base(_: &mut Vm, a: &[Value]) -> Result<Value> {
    super_base(a[0])
}

/// GetValue's conversion of a super property reference's key, `[base,
/// key]`, after the ToObject of its base, which throws for null: the
/// reference keeps the property key for its PutValue (ECMA-262
/// 6.2.5.5 step 3), which converts it no more.
fn super_ref_key(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    if a[0].is_null() {
        return Err(Error::type_error("Cannot read properties of null (reading a super property)"));
    }
    let key = to_property_key(vm, a[1])?;
    Ok(vm.key_value(key))
}

/// `super[key]` of a reference made before, `[base, key, this]` (the
/// key converted by GetValue: given as a property key, it converts
/// to itself, unseen).
fn super_get_at(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    // (GetValue's ToObject of the base, then the key's conversion.)
    if a[0].is_null() {
        return Err(Error::type_error("Cannot read properties of null (reading a super property)"));
    }
    let key = to_property_key(vm, a[1])?;
    let base = a[0];
    if crate::props::is_object(base) {
        return crate::proxy::generic_get(vm, base, key, a[2]);
    }
    get_from(vm, base, key, a[2])
}

/// `super[key] = v` of a reference made before, `[base, key, v, this]`:
/// whether it stored.
fn super_put_at(vm: &mut Vm, a: &[Value]) -> Result<bool> {
    // (PutValue's ToObject of the base, then the key's conversion.)
    if a[0].is_null() {
        return Err(Error::type_error("Cannot set properties of null (setting a super property)"));
    }
    let key = to_property_key(vm, a[1])?;
    super_store(vm, a[0], key, a[2], a[3])
}

/// [`super_put_at`] in strict code: a TypeError where it can't store.
fn super_set_at(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    if !super_put_at(vm, a)? {
        return Err(Error::type_error("Cannot assign to a read-only property"));
    }
    Ok(a[2])
}

/// [`super_put_at`] in sloppy code: failing silently.
fn super_set_at_sloppy(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    super_put_at(vm, a)?;
    Ok(a[2])
}

/// The spec's OrdinarySet: `key` looked up from `start`, stored as
/// `receiver`'s (a setter called on it); false where it can't be.
pub(crate) fn ordinary_set(vm: &mut Vm, start: Value, key: Key, v: Value, receiver: Value) -> Result<bool> {
    let mut o = start;
    while crate::props::is_object(o) {
        if Obj::of(o).class() == Class::TypedArray
            && let Some(r) = crate::typed::element_set(vm, Obj::of(o), key, v, receiver)?
        {
            return Ok(r);
        }
        if let Some(d) = vm.own_property(Obj::of(o), key) {
            if d.get.is_some() || d.set.is_some() {
                return match d.set {
                    Some(s) if !s.is_undefined() => vm.call_setter_at(s, Obj::of(o), key, receiver, v).map(|_| true),
                    _ => Ok(false),
                };
            }
            if d.writable == Some(false) {
                return Ok(false);
            }
            break;
        }
        o = unsafe { (*Obj::of(o).shape()).proto };
    }
    if !crate::props::is_object(receiver) {
        return Ok(false);
    }
    // (A proxy receiver's traps: `getOwnPropertyDescriptor`,
    // `defineProperty`.)
    let r = Obj::of(receiver);
    match crate::proxy::get_own_property(vm, r, key)? {
        Some(d) if d.get.is_some() || d.set.is_some() || d.writable == Some(false) => Ok(false),
        Some(_) => {
            let d = Desc { value: Some(v), ..Default::default() };
            crate::proxy::define_property(vm, r, key, &d)
        }
        None => crate::proxy::define_property(vm, r, key, &Desc::data(v, true, true, true)),
    }
}

/// `super(…args)`: `[parent, new.target, args, this]`, `parent` the
/// constructor called, read before the arguments ran (`Op::SuperConstructor`)
/// and checked a constructor after them (ECMA-262 13.3.7.1, step 5).
fn super_call(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let (parent, nt, this) = (a[0], a[1], a[3]);
    if !is_constructor(parent) {
        return Err(Error::type_error(format!(
            "Super constructor {} of anonymous class is not a constructor",
            crate::vm::shown(parent)
        )));
    }
    // take: given at once to the construction, which roots its arguments.
    let args = elements(vm, a[2])?.take();
    let r = construct_with(vm, parent, &args, nt)?;
    if this != Value::HOLE {
        return Err(Error::reference_error("Super constructor may only be called once"));
    }
    Ok(r)
}

/// `super(a, b, …)` with its arguments in registers (none spread):
/// `[parent, new.target, this, a, b, …]`, as [`super_call`]'s.
fn super_call_n(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    super_construct(vm, a[0], a[1], a[2], &a[3..])
}

/// `super(…args)` of `parent` with `new.target` `nt`, `this` (the
/// binding before the call) the hole unless bound already: the
/// construction's result. `args` on the VM stack.
pub(crate) fn super_construct(vm: &mut Vm, parent: Value, nt: Value, this: Value, args: &[Value]) -> Result<Value> {
    if !is_constructor(parent) {
        return Err(Error::type_error(format!(
            "Super constructor {} of anonymous class is not a constructor",
            crate::vm::shown(parent)
        )));
    }
    let r = construct_with(vm, parent, args, nt)?;
    if this != Value::HOLE {
        return Err(Error::reference_error("Super constructor may only be called once"));
    }
    Ok(r)
}

pub(crate) const DERIVED_RESULT: &str = "TypeError: Derived constructors may only return object or undefined";
pub(crate) const DERIVED_THIS: &str = "ReferenceError: Must call super constructor in derived class before accessing 'this' or returning from derived constructor";

/// What a derived class's constructor returns, `[v, this]`: `v` if an
/// object, else `this` (initialized: `super()` called).
fn derived_return(_: &mut Vm, a: &[Value]) -> Result<Value> {
    let (v, this) = (a[0], a[1]);
    if crate::props::is_object(v) {
        return Ok(v);
    }
    if !v.is_undefined() {
        return Err(Error(DERIVED_RESULT.into(), None, 0));
    }
    if this == Value::HOLE {
        return Err(Error(DERIVED_THIS.into(), None, 0));
    }
    Ok(this)
}

/// What a derived class's constructor returning `undefined` returns,
/// `[this]`: `this`, initialized (as [`derived_return`]'s).
fn derived_this(_: &mut Vm, a: &[Value]) -> Result<Value> {
    if a[0] == Value::HOLE {
        return Err(Error(DERIVED_THIS.into(), None, 0));
    }
    Ok(a[0])
}

/// A class constructor called without `new`: `[new.target]`.
fn class_call_check(_: &mut Vm, a: &[Value]) -> Result<Value> {
    if a[0].is_undefined() {
        return Err(Error::type_error("Class constructor cannot be invoked without 'new'"));
    }
    Ok(a[0])
}

/// `for … of`'s iterator: `[iterable]`.
fn get_iterator(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let it = crate::symbol::get_iterator(vm, a[0])?;
    crate::symbol::record(vm, it).map(Fresh::take)
}

/// `[record]` (`get_iterator`'s): its next value, or `HOLE` when done.
fn iterator_step(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let (it, next) = crate::symbol::record_parts(a[0]);
    Ok(crate::symbol::step_with(vm, it, next)?.unwrap_or(Value::HOLE))
}

/// A record's iterator (a record's or a value's: `undefined` once an
/// array pattern's is done).
fn iterator_of(r: Value) -> Value {
    if crate::props::is_object(r) { crate::symbol::record_parts(r).0 } else { r }
}

/// A `for … of` left early: `[record]`'s iterator closed.
fn iterator_close(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    if crate::symbol::is_open_state(a[0]) {
        return crate::symbol::open_state_close(vm, a).map(|()| Value::UNDEFINED);
    }
    crate::symbol::close(vm, iterator_of(a[0])).map(|()| Value::UNDEFINED)
}

/// Whether `for … in`'s key `k` is still to visit in `o` (`ForInHas`):
/// the object (if not a primitive, whose keys stay) still has it, not
/// deleted in the loop.
pub(crate) fn for_in_has(vm: &mut Vm, o: Value, k: Value) -> Result<bool> {
    if let Some(r) = for_in_has_fast(vm, o, k) {
        return Ok(r);
    }
    if !crate::props::is_object(o) {
        return Ok(true);
    }
    let obj = Obj::of(o);
    if crate::host_exotic::chain_has_exotic(vm, obj) {
        let key = vm.property_key(k);
        return crate::proxy::for_in_has_key(vm, obj, key);
    }
    vm.has_property(o, k)
}

/// [`for_in_has`] where it is quick to tell, as `has_property` would
/// (no proxy, a named key whose atom its string keeps, found): what
/// compiled code and the interpreter ask first, before each key. Calls
/// nothing, allocates nothing.
#[inline]
pub(crate) fn for_in_has_fast(vm: &Vm, o: Value, k: Value) -> Option<bool> {
    if !crate::props::is_object(o) {
        return Some(true);
    }
    let obj = Obj::of(o);
    if crate::host_exotic::chain_has_host_exotic(obj)
        || vm.proxies_exist && (vm.proxy_protos || crate::proxy::is_proxy(vm, obj))
        || obj.class() == Class::TypedArray
    {
        return None;
    }
    let a = Vm::cached_atom(k)?;
    // (A typed array on the chain ends a numeric name's lookup, which
    // `lookup` walks past: `has_property` asks it.)
    if vm.indices_protected && vm.maybe_numeric(a) {
        return None;
    }
    vm.lookup(obj, a).map(|_| true)
}

/// A `for … of` left by an exception: `[iterator]` closed, its own errors
/// ignored (the exception goes on).
fn iterator_close_quiet(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    if crate::symbol::is_open_state(a[0]) {
        let _ = crate::symbol::open_state_close(vm, a);
        return Ok(Value::UNDEFINED);
    }
    let _ = crate::symbol::close(vm, iterator_of(a[0]));
    Ok(Value::UNDEFINED)
}

/// An array pattern's step: `[iterator]` (`undefined` once done): its
/// next value, or `HOLE`.
fn pattern_step(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    if a[0].is_undefined() {
        return Ok(Value::HOLE);
    }
    iterator_step(vm, a)
}

/// An array pattern's elision: `[state]`, `IteratorOpen`'s, stepped
/// without reading a record's step's `value` (IteratorStep, ECMA-262
/// 8.6.2 `Elision`): `undefined`, or `HOLE` once done. A builtin's state
/// the interpreter steps itself, in its registers, as `IteratorNext` does
/// (one call per elision: see `op_intrinsic`); this can't.
pub(crate) fn pattern_skip(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    if a[0].is_undefined() {
        return Ok(Value::HOLE);
    }
    assert!(!crate::symbol::is_open_state(a[0]), "an elision's builtin step runs in place: see `op_intrinsic`");
    let (it, next) = crate::symbol::record_parts(a[0]);
    Ok(crate::symbol::step_done(vm, it, next)?.unwrap_or(Value::HOLE))
}

/// An array pattern's rest: `[iterator]`'s remaining values.
fn iterator_rest(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    // take: rooted below; nothing between collects.
    let out = vm.mu().new_array().v();
    if a[0].is_undefined() {
        return Ok(out);
    }
    // (`IteratorOpen`'s state, stepped on a copy on the native stack,
    // which pins what it holds: the pattern's is done after.)
    let mut st = [a[0], a[1]];
    // (`out`, held across the steps: rooted.)
    let held = Scope::new(vm);
    let _rooted = held.roots([out]);
    loop {
        let v = unsafe { crate::symbol::iterator_next(vm, st.as_mut_ptr())? };
        if v == Value::HOLE {
            return Ok(out);
        }
        crate::vm::array_push(vm, out, &[v])?;
    }
}

/// An object pattern's source: `[v]`, not `null` or `undefined`.
fn require_coercible(_: &mut Vm, a: &[Value]) -> Result<Value> {
    if a[0].is_undefined() || a[0].is_null() {
        return Err(Error::type_error(format!(
            "Cannot destructure '{}' as it is {}.",
            crate::vm::shown(a[0]),
            crate::vm::shown(a[0])
        )));
    }
    Ok(a[0])
}

/// An object pattern's rest: `[source, keys]`, a new object with
/// `source`'s own enumerable properties but those keys.
fn object_rest(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    // (A wrapper `src`, and `out`, held across conversions and getters:
    // rooted.)
    let sc = Scope::new(vm);
    let src = Obj::of(vm.to_obj_b(a[0])?.root(&sc).v());
    object_rest_of(vm, src, a[1]).map(Fresh::take)
}

/// [`object_rest`] of `src`, but the keys in array `keys`.
#[inline(always)]
fn object_rest_of(vm: &mut Vm, src: Obj, keys: Value) -> Result<Fresh<'_>> {
    object_rest_of_raw(vm, src, keys).map(Fresh::new)
}

fn object_rest_of_raw(vm: &mut Vm, src: Obj, keys: Value) -> Result<Value> {
    let excluded: Vec<Key> = {
        // take: the keys stay in `keys`, its caller's frame's.
        let ks = elements(vm, keys)?.take();
        let mut out = Vec::new();
        for k in ks {
            out.push(to_property_key(vm, k)?);
        }
        out
    };
    let sc = Scope::new(vm);
    let op = object_value(vm.object_prototype);
    let out = vm.mu().new_plain(op).root(&sc);
    for key in crate::proxy::own_keys(vm, src)? {
        if excluded.contains(&key)
            || !crate::proxy::get_own_property(vm, src, key)?.is_some_and(|d| d.enumerable == Some(true))
        {
            continue;
        }
        // take: given at once to the next call.
        let v = vm.get_key_b(object_value(src.ptr()), key)?.take();
        vm.create_data_property(out.v(), key, v)?;
    }
    Ok(out.v())
}

/// A direct `eval(source)`: `[eval, source, shape, this, flags
/// (`EVAL_STRICT`…), in parameters, scope for its declarations, (with
/// `EVAL_THIS`) the receiver, scopes…]`. Not the builtin `eval`: an
/// ordinary call, of the receiver (in a `with`, the object `eval` was
/// found on), with the arguments. Else `source` (a string) is compiled
/// for the scopes around it, outermost first, as `shape` tells (see
/// `parse::parse_pass`: `with`s' objects, scope objects, the function's
/// scope object, see `js::compile_direct_eval`), its `var`s and functions
/// (sloppy code's) made in the function's scope object first, and run
/// with the caller's `this`. The code is kept to run again for the same
/// source in the same kind of place (see `Vm::eval_cache`): only its
/// declarations are made at each run.
/// The object a direct `eval`'s declarations go to: the scope object its
/// call site passed (`a[6]`), or the global object where the site says
/// the declaration environment is the global environment record
/// (`EVAL_GLOBAL_DECL`).
///
/// A script's top-level `var`s belong to the global object: ECMA-262
/// 19.2.1.1 PerformEval takes varEnv from the running context's
/// VariableEnvironment, which for a script is the global environment
/// record, whose `[[ObjectRecord]]` is the global object and whose
/// `[[GlobalThisValue]]` is a separate field. The site passes register 0
/// there (see `js::codegen`), which holds that `[[GlobalThisValue]]`:
/// the global object itself until a host sets a receiver
/// (`HandleScope::set_global_this`), and then the receiver. So the
/// register cannot stand for the global object, and the flag says what
/// the register is, rather than this guessing it from the value: a
/// receiver the host replaces while the script's frame is live leaves
/// the old one in the register, which no comparison against the realm's
/// current `this` value would recognise.
fn eval_decl(vm: &Vm, a: &[Value], flags: u16) -> Value {
    if flags & EVAL_GLOBAL_DECL != 0 { object_value(vm.global) } else { a[6] }
}

fn direct_eval(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let chain = eval_shape(a[2])?;
    direct_eval_in(vm, a, chain)
}

/// [`direct_eval`] in the scopes `chain` (`a[2]` not read).
fn direct_eval_in(vm: &mut Vm, a: &[Value], chain: crate::vm::EvalChain) -> Result<Value> {
    let this = a[3];
    let flags = a[4].as_number().unwrap_or(0.0) as u16;
    let (strict, new_target, home) = (flags & EVAL_STRICT != 0, flags & EVAL_NEW_TARGET != 0, flags & EVAL_HOME != 0);
    let live_this = flags & EVAL_LIVE_THIS != 0;
    let field = flags & EVAL_FIELD != 0;
    let src = match eval_source(vm, a, flags)? {
        ControlFlow::Break(r) => return Ok(r),
        ControlFlow::Continue(src) => src,
    };
    // (The scopes around it, outermost first.)
    let scopes = a.get(eval_withs(flags)..).unwrap_or(&[]);
    let privates = eval_privates(vm, flags, chain, scopes, &[]);
    let Some(u) = crate::vm::string_units(src) else {
        return Ok(src);
    };
    // (A script's: the global object its function's scope object, whose
    // properties its code finds as globals, after the global scope's
    // block-scoped bindings, not as a `with`'s: see `parse_pass`.)
    let decl = eval_decl(vm, a, flags);
    let global = decl == object_value(vm.global);
    let place = crate::vm::EvalPlace::Direct { strict, new_target, chain, global, home, live_this, field };
    // (Not kept with private names, which the place doesn't tell.)
    let hash = Vm::eval_hash(u, place).filter(|_| privates.is_empty());
    // (`kept`: its caches stay when it has run.)
    let (code, own_strict, declared, plain_declared, function_names, annex_b, annex_b_decls, kept) =
        match vm.cached_eval(u, place, hash) {
            Some(e) => (
                e.code,
                e.own_strict,
                e.declared.clone(),
                e.plain_declared.clone(),
                e.function_names.clone(),
                e.annex_b.clone(),
                e.annex_b_decls.clone(),
                true,
            ),
            None => {
                let source: Box<[u16]> = u.into();
                let text = crate::js::lex::Source::from_units(u);
                let mut module = crate::js::compile_direct_eval_source(
                    &text,
                    strict,
                    new_target,
                    home,
                    live_this,
                    field,
                    &chain.text(),
                    global,
                    &[],
                    &privates,
                )
                .map_err(eval_error)?;
                let annex_b: std::rc::Rc<[crate::object::Atom]> =
                    module.annex_b.iter().map(|n| vm.intern_name(n)).collect();
                let annex_b_decls: std::rc::Rc<[crate::object::Atom]> =
                    module.annex_b_decls.iter().map(|n| vm.intern_name(n)).collect();
                // Strict code's `var`s are its own: in a scope object of its own.
                let own_strict = module.functions.get(module.script).is_some_and(|f| f.strict);
                let declared: std::rc::Rc<[crate::object::Atom]> =
                    std::mem::take(&mut module.declared).iter().map(|n| vm.intern_name(n)).collect();
                let plain_declared: std::rc::Rc<[crate::object::Atom]> =
                    std::mem::take(&mut module.plain_declared).iter().map(|n| vm.intern_name(n)).collect();
                let function_names: std::rc::Rc<[crate::object::Atom]> =
                    std::mem::take(&mut module.function_names).iter().map(|n| vm.intern_name(n)).collect();
                // (Its `var`s are the scope objects', not globals.)
                let code = vm.load(module);
                let e = crate::vm::EvalCode {
                    source,
                    place,
                    code,
                    own_strict,
                    declared: declared.clone(),
                    plain_declared: plain_declared.clone(),
                    function_names: function_names.clone(),
                    annex_b: annex_b.clone(),
                    annex_b_decls: annex_b_decls.clone(),
                    globals: None,
                    used: 0,
                    recent: true,
                };
                let kept = vm.keep_eval(hash, e);
                (code, own_strict, declared, plain_declared, function_names, annex_b, annex_b_decls, kept)
            }
        };
    // (In parameter expressions, a `var` by a parameter's name, or
    // `arguments`, is an error.)
    let params = eval_param_names(vm, a[5]);
    if !own_strict {
        param_clash(vm, &params, declared.iter().copied().filter(|n| !annex_b.contains(n)))?;
    }
    let sc_local = Scope::new(vm);
    let local = vm.mu().new_plain(Value::NULL).root(&sc_local);
    // (Declared in the function's scope object, under the scope objects
    // of the other bindings it sees: see `Gen::call`.)
    let target = if own_strict || !crate::props::is_object(decl) { local.v() } else { decl };
    // A `var` by a block-scoped binding's name (but a catch parameter's)
    // between the function's scope and the `eval` is an error. (Not Annex
    // B's of a function in a block, not made then: see `eval_annex_b`.)
    let inner: Vec<Value> =
        if target == decl && !declared.is_empty() { inner_scopes(chain, scopes) } else { Vec::new() };
    let blocked: Vec<_> = annex_b
        .iter()
        .copied()
        .filter(|&n| params.contains(&n) || inner.iter().any(|&s| annex_b_blocked(vm, s, Key::Name(n))))
        .collect();
    for &n in declared.iter().filter(|n| !annex_b.contains(n)) {
        for &s in &inner {
            let kind = binding_kind(vm, s, Key::Name(n)).unwrap_or(0);
            if kind & EVAL_BLOCK_SCOPED as i32 != 0 && kind & EVAL_CATCH as i32 == 0 {
                return Err(Error(
                    format!("SyntaxError: Identifier '{}' has already been declared", vm.atom_name(n)),
                    None,
                    0,
                ));
            }
        }
    }
    // (One of the global scope's, a script's top-level `let` and the
    // like, too: see `Vm::global_declarations`. But no `var` of Annex
    // B's function in a block by such a name, nor an error: see
    // `Vm::annex_b_skipped`.)
    let global_target = target == object_value(vm.global);
    let exotic_global = global_target && crate::host_exotic::is_exotic(vm, Obj::of(target));
    let skipped = |vm: &mut Vm, n| {
        blocked.contains(&n)
            || global_target
                && annex_b.contains(&n)
                && (vm.lexical_declared.contains(&n) || (!exotic_global && vm.annex_b_undefinable(n)))
    };
    for &n in declared.iter().filter(|_| global_target) {
        if vm.lexical_declared.contains(&n) && !skipped(vm, n) {
            return Err(Error(
                format!("SyntaxError: Identifier '{}' has already been declared", vm.atom_name(n)),
                None,
                0,
            ));
        }
    }
    let made: Vec<_> = declared.iter().copied().filter(|&n| !skipped(vm, n)).collect();
    let annex_b_skipped = if exotic_global {
        Some(vm.validate_exotic_global_declarations(
            &function_names,
            &plain_declared,
            &annex_b_decls,
            &blocked,
            true,
        )?)
    } else {
        for atom in made {
            if vm.own_property(Obj::of(target), Key::Name(atom)).is_none() {
                vm.create_data_property(target, Key::Name(atom), Value::UNDEFINED)?;
            }
        }
        None
    };
    let fenv = if crate::props::is_object(decl) { decl } else { local.v() };
    let envs = [Value::UNDEFINED, local.v(), fenv].into_iter().chain(scopes.iter().copied());
    // (Strict code's `var`s its own varEnv's, inside the parameters':
    // none blocked for its nested `eval`s.)
    let blocked = if own_strict { Vec::new() } else { params };
    let outer = std::mem::replace(&mut vm.eval_params_blocked, blocked);
    let r = vm.with_exotic_annex_b_skipped(annex_b_skipped, |vm| {
        vm.with_eval_envs(envs, |vm| crate::interp::run_script_with(vm, code, this, kept, std::ptr::null_mut()))
    });
    vm.eval_params_blocked = outer;
    r
}

/// The names a sloppy direct `eval`'s code in parameter expressions may
/// not declare a `var` by (`a[5]` of [`direct_eval`], separated by
/// spaces, see `Gen::call`): its function's parameters', and its
/// `arguments`, bound in an environment between the code's and its
/// varEnv (ES2026 10.2.11 FunctionDeclarationInstantiation, with
/// parameter expressions). In an `eval`'s code outside its functions
/// (`true`), that `eval`'s, [`Vm::eval_params_blocked`] while its code
/// runs: a nested `eval`'s varEnv is the same, past the same parameters
/// (ES2026 19.2.1.3 step 3.d). None elsewhere (`false`).
fn eval_param_names(vm: &mut Vm, names: Value) -> Vec<crate::object::Atom> {
    if names == Value::TRUE {
        return vm.eval_params_blocked.clone();
    }
    let Some(u) = crate::vm::string_units(names) else {
        return Vec::new();
    };
    let names = String::from_utf16_lossy(u);
    names.split(' ').filter(|n| !n.is_empty()).map(|n| vm.intern_name(n)).collect()
}

/// A SyntaxError if one of `declared`, the `var`s (and functions) of a
/// direct `eval`'s code, is one of `params` ([`eval_param_names`]): a
/// binding between the code and its varEnv has the name (ES2026
/// 19.2.1.3 EvalDeclarationInstantiation step 3.d).
fn param_clash(
    vm: &mut Vm,
    params: &[crate::object::Atom],
    mut declared: impl Iterator<Item = crate::object::Atom>,
) -> Result<()> {
    match declared.find(|n| params.contains(n)) {
        Some(n) if vm.atom_name(n) == "arguments" => {
            Err(Error("SyntaxError: 'arguments' declared by eval in a parameter expression".into(), None, 0))
        }
        Some(n) => {
            Err(Error(format!("SyntaxError: Identifier '{}' has already been declared", vm.atom_name(n)), None, 0))
        }
        None => Ok(()),
    }
}

/// The scopes a direct `eval`'s `shape` (`a[2]`, see [`direct_eval`])
/// describes: a short one's a number (see `Gen::call`).
fn eval_shape(shape: Value) -> Result<crate::vm::EvalChain> {
    if let Some(n) = shape.as_number() {
        return Ok(crate::vm::EvalChain::of_number(n as u32));
    }
    crate::vm::EvalChain::of(crate::vm::string_units(shape).unwrap_or(&[])).ok_or_else(too_many_scopes)
}

fn too_many_scopes() -> Error {
    Error("unsupported: a direct eval in more than 128 scopes".into(), None, 0)
}

/// The scope objects of bindings among a direct `eval`'s `scopes` inside
/// the function's scope object (`chain`'s `s` past its `d`).
fn inner_scopes(chain: crate::vm::EvalChain, scopes: &[Value]) -> Vec<Value> {
    let d = (0..chain.len as usize).find(|&i| chain.kind(i) == 'd').unwrap_or(0);
    (d + 1..scopes.len().min(chain.len as usize))
        .filter(|&i| chain.kind(i) == 's' && crate::props::is_object(scopes[i]))
        .map(|i| scopes[i])
        .collect()
}

/// The private names a direct `eval`'s code may use (PerformEval's
/// privateIdentifiers, ECMA-262 19.2.1.1), with `EVAL_PRIVATE`
/// in `flags`: those of the caller's classes, the bindings `#x` of its
/// scope objects of bindings among `scopes` (`chain`'s `s`, an enclosing
/// `eval`'s code's too) and of `bound` (see `Parser::eval_visible`'s
/// caller). No property of JS's own has such a name: none is an
/// identifier.
fn eval_privates(
    vm: &mut Vm,
    flags: u16,
    chain: crate::vm::EvalChain,
    scopes: &[Value],
    bound: &[(crate::js::ast::Name, u8, crate::js::ast::Name, usize)],
) -> Vec<crate::js::ast::Name> {
    let mut out: Vec<crate::js::ast::Name> = Vec::new();
    if flags & EVAL_PRIVATE == 0 {
        return out;
    }
    let mut add = |n: &str| {
        if n.starts_with('#') && !out.iter().any(|o| &**o == n) {
            out.push(n.into());
        }
    };
    for (n, ..) in bound {
        add(n);
    }
    for (i, &o) in scopes.iter().enumerate().take(chain.len as usize) {
        if chain.kind(i) != 's' || !crate::props::is_object(o) {
            continue;
        }
        for (key, _) in vm.own_keys(Obj::of(o)) {
            if let Key::Name(atom) = key {
                add(vm.atom_name(atom));
            }
        }
    }
    out
}

/// A direct `eval(source)` whose code sees the bindings around it as its
/// own upvalues: `direct_eval`'s arguments, then the site's bindings
/// function, its description (see `Gen::call`: the block-scoped count,
/// the function's upvalue count, then each binding's kind, `EVAL_CONST`…,
/// upvalue, place among the scopes and name) and its number. As V8 compiles an `eval`'s code for
/// the scopes around it (`DeserializeScopeChain`): no scope object of
/// accessors for them at each call (`eval_scope`), the code runs with the
/// bindings function as its frame's, and is kept by the site (see
/// `Vm::eval_cache`). An `eval` in its code would not see them so: that
/// code gets the scope object.
fn direct_eval_bound(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let (carrier, site, number) = (a[a.len() - 3], a[a.len() - 2], a[a.len() - 1]);
    let a = &a[..a.len() - 3];
    let this = a[3];
    let flags = a[4].as_number().unwrap_or(0.0) as u16;
    let (strict, new_target, home) = (flags & EVAL_STRICT != 0, flags & EVAL_NEW_TARGET != 0, flags & EVAL_HOME != 0);
    let live_this = flags & EVAL_LIVE_THIS != 0;
    let field = flags & EVAL_FIELD != 0;
    let src = match eval_source(vm, a, flags)? {
        ControlFlow::Break(r) => return Ok(r),
        ControlFlow::Continue(src) => src,
    };
    let Some(u) = crate::vm::string_units(src) else {
        return Ok(src);
    };
    let scopes = a.get(eval_withs(flags)..).unwrap_or(&[]);
    if u.windows(4).any(|w| w == [b'e' as u16, b'v' as u16, b'a' as u16, b'l' as u16]) {
        return eval_through_scope(vm, a, carrier, site);
    }
    let chain = eval_shape(a[2])?;
    let params = a[5] != Value::FALSE;
    let site_number = number.as_number().unwrap_or(0.0) as u64;
    let place = crate::vm::EvalPlace::Bound { strict, chain, site: site_number, params };
    let hash = Vm::eval_hash(u, place);
    let (code, own_strict, declared, kept) = match vm.cached_eval(u, place, hash) {
        Some(e) => (e.code, e.own_strict, e.declared.clone(), true),
        None => {
            let source: Box<[u16]> = u.into();
            let text = crate::js::lex::Source::from_units(u);
            let (_, nups, bindings) = site_bindings(site);
            let in_params: Vec<String> =
                eval_param_names(vm, a[5]).iter().map(|&n| vm.atom_name(n).to_string()).collect();
            let bound: Vec<(crate::js::ast::Name, u8, crate::js::ast::Name, usize)> = (0..nups)
                .map(|k| match bindings.iter().find(|b| b.2 == Some(k)) {
                    Some((name, kind, _, key, at)) => (name.as_str().into(), *kind as u8, key.as_str().into(), *at),
                    None => ("%none".into(), 0, "".into(), 0),
                })
                .collect();
            // (Its private names the site's, its own: kept by the site.)
            let privates = eval_privates(vm, flags, chain, scopes, &bound);
            let mut module = crate::js::compile_direct_eval_source(
                &text,
                strict,
                new_target,
                home,
                live_this,
                field,
                &chain.text(),
                false,
                &bound,
                &privates,
            )
            .map_err(eval_error)?;
            let own_strict = module.functions.get(module.script).is_some_and(|f| f.strict);
            // (Not Annex B's `var` of a function in a block by a
            // block-scoped binding's name, but a catch parameter's, nor
            // by a parameter's in parameter expressions: see
            // `eval_annex_b`.)
            let blocked = |n: &str| {
                module.annex_b.iter().any(|b| b == n)
                    && (in_params.iter().any(|p| p == n)
                        || bindings.iter().any(|(b, kind, ..)| {
                            b == n && kind & EVAL_BLOCK_SCOPED as i32 != 0 && kind & EVAL_CATCH as i32 == 0
                        }))
            };
            let declared: std::rc::Rc<[crate::object::Atom]> =
                module.declared.iter().filter(|n| !blocked(n)).map(|n| vm.intern_name(n)).collect();
            module.declared.clear();
            // (In parameter expressions, a `var` by a parameter's name, or
            // `arguments`, is an error; a `var` by a block-scoped
            // binding's name, but a catch parameter's, is: not Annex B's.)
            if !own_strict {
                let params = eval_param_names(vm, a[5]);
                param_clash(vm, &params, declared.iter().copied())?;
            }
            for &n in declared.iter().filter(|_| !own_strict) {
                let name = vm.atom_name(n);
                if !module.annex_b.iter().any(|b| *b == name)
                    && bindings.iter().any(|(b, kind, ..)| {
                        b == name && kind & EVAL_BLOCK_SCOPED as i32 != 0 && kind & EVAL_CATCH as i32 == 0
                    })
                {
                    return Err(Error(format!("SyntaxError: Identifier '{name}' has already been declared"), None, 0));
                }
            }
            let code = vm.load(module);
            let e = crate::vm::EvalCode {
                source,
                place,
                code,
                own_strict,
                declared: declared.clone(),
                plain_declared: std::rc::Rc::new([]),
                function_names: std::rc::Rc::new([]),
                annex_b: std::rc::Rc::new([]),
                annex_b_decls: std::rc::Rc::new([]),
                globals: None,
                used: 0,
                recent: true,
            };
            let kept = vm.keep_eval(hash, e);
            (code, own_strict, declared, kept)
        }
    };
    // (Strict code's own scope object: sloppy code's has none, see
    // `parse::parse_pass`.)
    let decl = eval_decl(vm, a, flags);
    let local = if own_strict || !crate::props::is_object(decl) {
        vm.mu().new_plain(Value::NULL).v()
    } else {
        Value::UNDEFINED
    };
    let target = if own_strict || !crate::props::is_object(decl) { local } else { decl };
    for &atom in declared.iter() {
        if vm.own_property(Obj::of(target), Key::Name(atom)).is_none() {
            vm.create_data_property(target, Key::Name(atom), Value::UNDEFINED)?;
        }
    }
    let fenv = if crate::props::is_object(decl) { decl } else { local };
    let envs = [Value::UNDEFINED, local, fenv].into_iter().chain(scopes.iter().copied());
    let params = if own_strict { Vec::new() } else { eval_param_names(vm, a[5]) };
    let outer = std::mem::replace(&mut vm.eval_params_blocked, params);
    let r = vm.with_eval_envs(envs, |vm| crate::interp::run_script_with(vm, code, this, kept, Obj::of(carrier).ptr()));
    vm.eval_params_blocked = outer;
    r
}

/// A direct `eval` site's binding (see [`site_bindings`]): its name, kind,
/// upvalue, variable and place.
type SiteBinding = (String, i32, Option<usize>, String, usize);

/// A direct `eval` site's description (see [`direct_eval_bound`]): its
/// block-scoped count, its bindings function's upvalue count, and each
/// binding's name, kind, upvalue (none, `-` written, for one whose value
/// `eval_scope` is given in registers), variable (a box's key) and place
/// among the scopes around the `eval` (how many of them are outside it).
fn site_bindings(site: Value) -> (usize, usize, Vec<SiteBinding>) {
    let text = crate::vm::source_text(crate::vm::string_units(site).unwrap_or(&[]));
    let mut lines = text.lines();
    let mut counts = lines.next().unwrap_or("").split(' ').map(|n| n.parse::<usize>().unwrap_or(0));
    let (nlex, nups) = (counts.next().unwrap_or(0), counts.next().unwrap_or(0));
    let bindings = lines
        .filter_map(|l| {
            let mut w = l.splitn(4, ' ');
            let (kind, up, at) = (w.next()?.parse().ok()?, w.next()?.parse().ok(), w.next()?.parse().ok()?);
            // (A boxed one's box's key after a tab: else its name.)
            let rest = w.next()?;
            let (name, key) = rest.split_once('\t').unwrap_or((rest, rest));
            Some((name.to_string(), kind, up, key.to_string(), at))
        })
        .collect();
    (nlex, nups, bindings)
}

/// [`direct_eval_bound`]'s `eval` through a scope object of its bindings'
/// accessors (`a` [`direct_eval`]'s arguments, `site` the description),
/// as `Gen::call` makes otherwise: `eval_scope`, then `direct_eval`, then
/// `eval_scope_flush`.
fn eval_through_scope(vm: &mut Vm, a: &[Value], carrier: Value, site: Value) -> Result<Value> {
    // (The scope objects and the eval's arguments are held in Rust across
    // the eval, which runs JS: the scope objects are handles, in `Vec`s
    // only until the eval's code runs with them, and no cell moves
    // meanwhile, see `Vm::handle_scope`. Rare: an eval in code an eval
    // runs.)
    vm.handle_scope(|vm| eval_through_scope_in(vm, a, carrier, site))
}

fn eval_through_scope_in(vm: &mut Vm, a: &[Value], carrier: Value, site: Value) -> Result<Value> {
    // (A scope object of the bindings at each place among the scopes,
    // before the scope there.)
    let flags = a[4].as_number().unwrap_or(0.0) as u16;
    let chain = eval_shape(a[2])?;
    let scopes = a.get(eval_withs(flags)..).unwrap_or(&[]);
    let bindings = site_bindings(site).2;
    let mut places: Vec<usize> = bindings.iter().map(|b| b.4).collect();
    places.sort_unstable();
    places.dedup();
    let mut da = a[..eval_withs(flags)].to_vec();
    let mut made = Vec::new();
    for i in 0..=scopes.len() {
        if places.contains(&i) {
            // take: rooted below; nothing between collects.
            let s = vm.mu().new_plain(Value::NULL).v();
            vm.handles.push(s);
            bound_accessors(vm, s, carrier, &bindings, i)?;
            made.push(s);
            da.push(s);
        }
        if let Some(&s) = scopes.get(i) {
            da.push(s);
        }
    }
    let r = direct_eval_in(vm, &da, chain.with_scopes(&places).ok_or_else(too_many_scopes)?)?;
    // (`r` held across the flushes' setters: rooted.)
    vm.handles.push(r);
    let keys: Vec<Key> = bindings.iter().map(|b| Key::Name(vm.intern_name(&b.0))).collect();
    let decl = eval_decl(vm, a, flags);
    for s in made {
        flush_scope(vm, s, decl, &keys)?;
    }
    Ok(r)
}

/// Where a direct `eval`'s with objects start in its arguments: past
/// the receiver, if any.
fn eval_withs(flags: u16) -> usize {
    7 + (flags & EVAL_THIS != 0) as usize
}

/// A direct `eval`'s source (`a[1]`, or with `EVAL_ARGS` the first of
/// the arguments in that array); or, its callee `a[0]` not the builtin
/// `eval`, what an ordinary call of it with the arguments returns, of the
/// receiver with `EVAL_THIS` (`a[7]`), else undefined.
fn eval_source(vm: &mut Vm, a: &[Value], flags: u16) -> Result<ControlFlow<Value, Value>> {
    let (f, src) = (a[0], a[1]);
    let builtin = f.is_cell() && as_object(f) == vm.eval_function;
    // take: the elements stay in `src`, the frame's.
    let args = if flags & EVAL_ARGS != 0 { elements(vm, src)?.take() } else { vec![src] };
    if !builtin {
        let this = if flags & EVAL_THIS != 0 { a[7] } else { Value::UNDEFINED };
        return vm.call_b(f, this, &args).map(|v| ControlFlow::Break(v.take()));
    }
    Ok(ControlFlow::Continue(args.first().copied().unwrap_or(Value::UNDEFINED)))
}

/// A direct `eval(source)` of a strict script's own: `[eval, source,
/// flags]` (`EVAL_ARGS`). As the builtin `eval`'s (indirect) of strict
/// code.
fn strict_eval(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let flags = a[2].as_number().unwrap_or(0.0) as u16 & EVAL_ARGS;
    let src = match eval_source(vm, a, flags)? {
        ControlFlow::Break(r) => return Ok(r),
        ControlFlow::Continue(src) => src,
    };
    let Some(u) = crate::vm::string_units(src) else {
        return Ok(src);
    };
    crate::builtins::global_eval(vm, u, true).map(Fresh::take)
}

/// An `eval`'s compile error (or `Function`'s, or a lazily compiled
/// function's), thrown: a `SyntaxError`, or a `RangeError` for code past
/// what the compiler supports (its limits: an Error object all the same,
/// as engines throw for theirs).
pub(crate) fn eval_error(e: String) -> Error {
    if e.contains("unsupported") {
        Error(format!("RangeError: {e}"), None, 0)
    } else {
        Error(format!("SyntaxError: {e}"), None, 0)
    }
}

/// Direct `eval`'s code's first instructions': `[k]` the caller's scope
/// object (0), the eval's own (1), a `with` object (2…).
fn eval_env(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let k = a[0].as_number().unwrap_or(0.0) as usize;
    let envs = vm.eval_depth.checked_sub(1).and_then(|d| vm.eval_envs.get(d));
    Ok(envs.and_then(|e| e.get(k).copied()).unwrap_or(Value::UNDEFINED))
}

/// A plain object without a prototype, with room for `[capacity]`
/// properties. (Made so, not given a null prototype afterwards: changing
/// a prototype drops every function's compiled code.)
fn null_object(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let capacity = a[0].as_number().unwrap_or(0.0) as u32;
    Ok(vm.mu().new_object_with(crate::object::Class::Plain, Value::NULL, capacity).v())
}

/// ToObject: `[v]` (a `with` statement's object).
fn to_object(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    Ok(object_value((vm.to_obj_b(a[0])?.take()).ptr()))
}

/// `[scope, name, value]`: a binding of a function's scope object, its
/// own (a parameter, `var` or function), not deletable. (Added so, not
/// made non-configurable afterwards: changing a property's attributes
/// drops every function's compiled code.)
fn scope_var(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let name = vm.property_key(a[1]);
    let d = Desc::data(a[2], true, true, false);
    vm.define_own_property(Obj::of(a[0]), name, &d)?;
    Ok(a[0])
}

/// `[name, o]`: whether a `with` over `o` binds `name` (HasBinding of an
/// object environment): `o` has it, and `o[Symbol.unscopables]` doesn't
/// say so.
fn with_has(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let (k, o) = (a[0], a[1]);
    if !vm.has_property(o, k)? {
        return Ok(Value::FALSE);
    }
    // (Found: `true`, or 1 where the object's GetBindingValue and
    // SetMutableBinding must ask again, a proxy's trap seeing it, see
    // `Gen::with_get`; without one, the answer can't have changed in a
    // way a sloppy read or write shows.)
    let found = |vm: &Vm| {
        if crate::host_exotic::chain_has_exotic(vm, Obj::of(o)) { Value::from_i32(1) } else { Value::TRUE }
    };
    let au = vm.intern_name(&format!("{}Symbol.unscopables", crate::symbol::SYMBOL_MARK));
    // take: rooted below once an object; the check doesn't collect.
    let u = vm.get_atom_b(o, au)?.take();
    if crate::props::is_object(u) {
        // (`u`, a getter's maybe, held across its proxy traps: rooted.)
        let sc = Scope::new(vm);
        let u = sc.root(u);
        let blocked = vm.get_keyed_b(u.peek(), k)?;
        return Ok(if crate::interp::to_boolean(blocked.peek()) { Value::FALSE } else { found(vm) });
    }
    Ok(found(vm))
}

/// SetMutableBinding's second HasProperty in sloppy code, `[k, o]`, after
/// code that may have changed `o`'s chain since `with_has` (a right-hand
/// side, a getter, a conversion): asked if a proxy is on the chain now,
/// whose trap sees it; else skipped, as nothing can see it (see
/// `Gen::with_set_sloppy`).
fn with_has_again(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let (k, o) = (a[0], a[1]);
    if crate::props::is_object(o) && crate::host_exotic::chain_has_exotic(vm, Obj::of(o)) {
        vm.has_property(o, k)?;
    }
    Ok(Value::UNDEFINED)
}

/// A mapped `arguments` object of a function with a direct `eval`, a
/// generator or an async function (`[arguments, scope, names]`, the
/// parameters' names each ended by a NUL): its elements mapped to the
/// scope object's properties of those names, where the function keeps its
/// parameters (see `Gen::function`), not to the registers; an empty name
/// for a parameter a later one of its name shadows, whose index is not
/// mapped.
fn map_arguments_to_scope(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let (o, env) = (as_object(a[0]), as_object(a[1]));
    let units = vm.string_units(a[2]).map(|u| u.into_owned()).unwrap_or_default();
    let mut names = Vec::new();
    let mut shadowed = Vec::new();
    for (i, n) in units.split(|&c| c == 0).take(units.iter().filter(|&&c| c == 0).count()).enumerate() {
        if n.is_empty() {
            shadowed.push(i);
            names.push(crate::object::Atom(0));
        } else {
            names.push(vm.intern_name(&String::from_utf16_lossy(n)));
        }
    }
    if let Some(m) = vm.mapped_args.iter_mut().rev().find(|m| m.o == o) {
        m.scope = (env, names);
        for i in shadowed {
            if let Some(on) = m.mapped.get_mut(i) {
                *on = false;
            }
        }
    }
    Ok(Value::UNDEFINED)
}

/// `delete name` of a binding a scope object has (`[name, o]`, see
/// `Gen::with_lookup`): deleted from the object on `o`'s chain that owns
/// it, as from its environment. A direct eval's scope object inherits
/// its function's variables, which can't be deleted.
fn scope_delete(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let key = to_property_key(vm, a[0])?;
    let mut o = a[1];
    while crate::props::is_object(o) {
        if vm.own_property(Obj::of(o), key).is_some() {
            return Ok(Value::from_bool(vm.delete_property(o, a[0])?));
        }
        o = unsafe { (*Obj::of(o).shape()).proto };
    }
    Ok(Value::TRUE)
}

/// Strict code's store to a `with` object's property: `[o, name, v]`,
/// a ReferenceError if `o` no longer has it.
fn with_set_strict(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let key = to_property_key(vm, a[1])?;
    if !vm.has_key(a[0], key)? {
        return Err(Error::reference_error(format!("{} is not defined", crate::vm::shown(a[1]))));
    }
    vm.put_key(a[0], key, a[2])?;
    Ok(a[2])
}

/// How generator `[g]` was resumed (`generator::NEXT`…); a mode given
/// for `g` is itself (`yield*`'s before its first resumption).
fn generator_mode(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    if a[0].is_number() {
        return Ok(a[0]);
    }
    Ok(crate::generator::mode(vm, a[0]))
}

/// `yield*`'s step: `[iterator, received, mode]`, the inner iterator's
/// `next`, `throw` or `return` called as the generator was resumed at the
/// `yield*`: `mode` is `next` for the first step, then the generator,
/// whose mode is read only here (no call per step to fetch it).
fn delegate_step(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let mode = generator_mode(vm, &a[2..])?;
    delegate_call(vm, a[0], a[1], mode.as_number().unwrap_or(0.0) as i32, false).map(Fresh::take)
}

/// An async generator's `yield*` step: `[iterator, received, mode,
/// sync]`, the mode the generator last resumed in at the `yield` (a sync
/// iterator's step AsyncFromSyncIterator's, a promise).
fn async_delegate_step(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let mode = a[2].as_number().unwrap_or(0.0) as i32;
    if a[3] == Value::TRUE {
        return async_from_sync_call(vm, a[0], Some(a[1]), mode).map(Fresh::take);
    }
    delegate_call(vm, a[0], a[1], mode, true).map(Fresh::take)
}

/// `[record]`, an async iterator's, after a `yield*`'s `throw` step: the
/// TypeError for the `throw` it has no method for if that step closed it
/// instead (its `return()`'s result awaited first: AsyncIteratorClose).
fn async_delegate_closed(_: &mut Vm, a: &[Value]) -> Result<Value> {
    if crate::symbol::sync_done(a[0]) {
        return Err(Error::type_error("The iterator does not provide a 'throw' method"));
    }
    Ok(Value::UNDEFINED)
}

/// `%AsyncFromSyncIteratorPrototype%`'s `next`, `throw` or `return`
/// (`mode`, with `received` if given) of sync iterator `record`: a
/// promise of the result's value (closing the iterator if it rejects,
/// but for a done result or a `return()`'s), its `done` kept in the
/// record (see [`async_from_sync_done`]); a rejection for what throws
/// (IfAbruptRejectPromise). (Not of an iterator result, though resolved
/// as by one: see `promise::resolve_iter_result`.)
#[inline(always)]
pub(crate) fn async_from_sync_call(
    vm: &mut Vm,
    record: Value,
    received: Option<Value>,
    mode: i32,
) -> Result<Fresh<'_>> {
    async_from_sync_call_raw(vm, record, received, mode).map(Fresh::new)
}

fn async_from_sync_call_raw(vm: &mut Vm, record: Value, received: Option<Value>, mode: i32) -> Result<Value> {
    let step = |vm: &mut Vm| -> Result<Value> {
        let (it, next) = crate::symbol::record_parts(record);
        let args = received.as_slice();
        let r = match mode {
            crate::generator::THROW | crate::generator::RETURN => {
                let atom = vm.intern_name(if mode == crate::generator::THROW { "throw" } else { "return" });
                let sc_m = Scope::new(vm);
                let m = vm.get_atom_b(it, atom)?.root(&sc_m);
                if m.peek().is_undefined() || m.peek().is_null() {
                    if mode == crate::generator::RETURN {
                        crate::symbol::set_sync_done(record, true);
                        return crate::promise::iter_result_promise(vm, received.unwrap_or(Value::UNDEFINED), record)
                            .map(Fresh::take);
                    }
                    crate::symbol::close(vm, it)?;
                    return Err(Error::type_error("The iterator does not provide a 'throw' method"));
                }
                vm.call_b(m.peek(), it, args)?.take()
            }
            _ => vm.call_b(next, it, args)?.take(),
        };
        if !crate::props::is_object(r) {
            return Err(Error::type_error(format!("Iterator result {} is not an object", crate::vm::shown(r))));
        }
        // (`r`, the step's result, held across its getters: rooted.)
        let sc = Scope::new(vm);
        let r = sc.root(r).v();
        let a_done = vm.a_done;
        let done = crate::interp::to_boolean(vm.get_atom_b(r, a_done)?.take());
        let a_value = vm.a_value;
        let sc_v = Scope::new(vm);
        let v = vm.get_atom_b(r, a_value)?.root(&sc_v);
        crate::symbol::set_sync_done(record, done);
        let close = if done || mode == crate::generator::RETURN { Value::UNDEFINED } else { it };
        crate::promise::async_from_sync(vm, v.peek(), record, close).map(Fresh::take)
    };
    match step(vm) {
        Ok(p) => Ok(p),
        Err(e) => crate::promise::rejected(vm, e).map(Fresh::take),
    }
}

/// `[record]`, a sync iterator's: whether its last step
/// ([`async_from_sync_call`]) was done, or 0 if its promise gave an
/// iterator result to read instead (`symbol::sync_result`).
fn async_from_sync_done(_: &mut Vm, a: &[Value]) -> Result<Value> {
    if crate::symbol::sync_result(a[0]) {
        return Ok(Value::from_i32(0));
    }
    Ok(Value::from_bool(crate::symbol::sync_done(a[0])))
}

/// `iterator.next(received)` (or with `mode`, `throw` or `return`): the
/// result, unchecked (see [`delegate_done`]). A `throw` with no method
/// closes the iterator, its errors thrown (IteratorClose); an
/// `asynchronous` one's `return()` result is the step's, to await, the
/// record marked closed ([`async_delegate_closed`]); so is an
/// `asynchronous` `return` with no method's `received`, the record marked
/// done.
/// (`record`'s `next`, read once; `throw` and `return` as they are then.)
#[inline(always)]
fn delegate_call(vm: &mut Vm, record: Value, received: Value, mode: i32, asynchronous: bool) -> Result<Fresh<'_>> {
    delegate_call_raw(vm, record, received, mode, asynchronous).map(Fresh::new)
}

fn delegate_call_raw(vm: &mut Vm, record: Value, received: Value, mode: i32, asynchronous: bool) -> Result<Value> {
    let (it, next) = crate::symbol::record_parts(record);
    let m = match mode {
        crate::generator::THROW | crate::generator::RETURN => {
            let atom = vm.intern_name(if mode == crate::generator::THROW { "throw" } else { "return" });
            vm.get_atom_b(it, atom)?.take()
        }
        _ => next,
    };
    if m.is_undefined() || m.is_null() {
        match mode {
            // (`Await(received)`, not of an iterator result: ECMA-262
            // 15.5.5 step 7.c.iii.)
            crate::generator::RETURN if asynchronous => {
                crate::symbol::set_sync_done(record, true);
                return Ok(received);
            }
            crate::generator::RETURN => return crate::symbol::iter_result(vm, received, true).map(Fresh::take),
            crate::generator::THROW if asynchronous => {
                let a_return = vm.intern_name("return");
                let sc_close = Scope::new(vm);
                let close = vm.get_atom_b(it, a_return)?.root(&sc_close);
                if !close.peek().is_undefined() && !close.peek().is_null() {
                    if !crate::props::is_callable(close.peek()) {
                        return Err(Error::type_error("iterator.return is not a function"));
                    }
                    let r = vm.call_b(close.peek(), it, &[])?;
                    crate::symbol::set_sync_done(record, true);
                    return Ok(r.peek());
                }
                return Err(Error::type_error("The iterator does not provide a 'throw' method"));
            }
            crate::generator::THROW => {
                crate::symbol::close(vm, it)?;
                return Err(Error::type_error("The iterator does not provide a 'throw' method"));
            }
            _ => {}
        }
    }
    vm.call_b(m, it, &[received]).map(Fresh::take)
}

/// Whether iterator result `[r]` is done (a TypeError if not an object,
/// checked here so an async delegate's result is awaited first).
fn delegate_done(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    if !crate::props::is_object(a[0]) {
        return Err(Error::type_error(format!("Iterator result {} is not an object", crate::vm::shown(a[0]))));
    }
    let a_done = vm.intern_name("done");
    let d = vm.get_atom_b(a[0], a_done)?;
    Ok(Value::from_bool(crate::interp::to_boolean(d.peek())))
}

/// Whether global `[name]` is resolvable: a binding of the global
/// scope's, or a property of the global object (HasBinding of the global
/// Environment Record, which a proxy on its chain sees).
fn global_resolvable(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let Key::Name(name) = to_property_key(vm, a[0])? else {
        return Ok(Value::FALSE);
    };
    Ok(Value::from_bool(vm.global_lexical_slot(name).is_some() || vm.has_global(name)?))
}

/// Strict code's failed `delete`.
/// `[name]`: a ReferenceError for a strict read of a `with` object's
/// binding gone since its lookup (GetBindingValue, ES2025 9.1.1.2.6).
fn throw_not_defined(_: &mut Vm, a: &[Value]) -> Result<Value> {
    Err(Error::reference_error(format!("{} is not defined", crate::vm::shown(a[0]))))
}

fn throw_delete(_: &mut Vm, _: &[Value]) -> Result<Value> {
    Err(Error::type_error("Cannot delete a non-configurable property"))
}

/// `delete super.x` (13.5.1.2: a super reference).
fn throw_super_delete(_: &mut Vm, _: &[Value]) -> Result<Value> {
    Err(Error::reference_error("Unsupported reference to 'super'"))
}

#[allow(dead_code)]
fn object(o: Obj) -> Value {
    object_value(o.ptr())
}

/// `a ** b` (Number::exponentiate, as `Math.pow`).
pub(crate) fn exp(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let x = crate::interp::to_numeric(arg(a, 0));
    if vm.conv_failed() {
        return Err(vm.take_conv_error());
    }
    let y = crate::interp::to_numeric(arg(a, 1));
    if vm.conv_failed() {
        return Err(vm.take_conv_error());
    }
    if crate::bigint::is_bigint(x) || crate::bigint::is_bigint(y) {
        let r = crate::bigint::binary(crate::bigint::BinOp::Exp, x, y);
        if vm.conv_failed() {
            return Err(vm.take_conv_error());
        }
        return Ok(r);
    }
    Ok(Value::number(crate::math::pow(x.to_number(), y.to_number())))
}

/// `{...source}` into object `[target, source]`: the source's own
/// enumerable properties, symbols' too (none for null or undefined).
fn copy_data_properties(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let (target, source) = (a[0], a[1]);
    if source == Value::UNDEFINED || source == Value::NULL {
        return Ok(target);
    }
    // (A wrapper `src` held across getters: rooted.)
    let sc = Scope::new(vm);
    let src = Obj::of(vm.to_obj_b(source)?.root(&sc).v());
    if crate::props::is_object(target) && vm.copy_plain_properties(Obj::of(target), src)? {
        return Ok(target);
    }
    let keys = crate::proxy::own_keys(vm, src)?;
    for key in keys {
        // (Enumerable when reached: a getter may change that.)
        if !crate::proxy::get_own_property(vm, src, key)?.is_some_and(|d| d.enumerable == Some(true)) {
            continue;
        }
        // take: given at once to the next call.
        let v = vm.get_key_b(object_value(src.ptr()), key)?.take();
        vm.create_data_property(target, key, v)?;
    }
    Ok(target)
}

/// A class's private name `[#x]`: a new private symbol.
fn private_name(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    Ok(crate::symbol::new_private_symbol(vm, a[0]))
}

/// The object whose own properties keyed by private symbols are object
/// `o`'s private elements: `o`, or a proxy's holder (made if `make`),
/// which no trap sees (see `proxy::private_holder`).
fn private_elements(vm: &mut Vm, o: Obj, make: bool) -> Option<Obj> {
    if crate::proxy::is_proxy(vm, o) { crate::proxy::private_holder(vm, o, make) } else { Some(o) }
}

/// The private element of `o` private symbol `s` keys, if `o` has one
/// (PrivateElementFind).
fn private_property(vm: &mut Vm, o: Value, s: Value) -> Option<Desc> {
    if !crate::props::is_object(o) {
        return None;
    }
    let key = Key::Name(crate::symbol::symbol_atom(vm, s));
    let e = private_elements(vm, Obj::of(o), false)?;
    vm.own_property(e, key)
}

/// `o.#x`: `[o, symbol]`.
pub(crate) fn private_get(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let (o, s) = (a[0], a[1]);
    match private_property(vm, o, s) {
        Some(Desc { get: Some(g), .. }) => {
            if g.is_undefined() {
                return Err(Error::type_error(format!(
                    "'{}' was defined without a getter",
                    crate::symbol::description_string(s)
                )));
            }
            vm.call_b(g, o, &[]).map(Fresh::take)
        }
        Some(Desc { get: None, set: Some(_), .. }) => {
            Err(Error::type_error(format!("'{}' was defined without a getter", crate::symbol::description_string(s))))
        }
        Some(d) => Ok(d.value.unwrap_or(Value::UNDEFINED)),
        None => Err(Error::type_error(format!(
            "Cannot read private member {} from an object whose class did not declare it",
            crate::symbol::description_string(s)
        ))),
    }
}

/// `o.#x = v`: `[o, symbol, v]`, `v`.
pub(crate) fn private_set(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let (o, s, v) = (a[0], a[1], a[2]);
    let key = Key::Name(crate::symbol::symbol_atom(vm, s));
    match private_property(vm, o, s) {
        Some(d) if d.get.is_some() || d.set.is_some() => {
            match d.set.filter(|f| !f.is_undefined()) {
                Some(f) => vm.call_b(f, o, &[v])?.take(),
                None => {
                    return Err(Error::type_error(format!(
                        "'{}' was defined without a setter",
                        crate::symbol::description_string(s)
                    )));
                }
            };
        }
        Some(d) if d.writable == Some(false) => {
            return Err(Error::type_error(format!(
                "Private method '{}' is not writable",
                crate::symbol::description_string(s)
            )));
        }
        Some(_) => {
            let d = Desc { value: Some(v), ..Desc::default() };
            let e = private_elements(vm, Obj::of(o), false).unwrap();
            vm.define_own_property(e, key, &d)?;
        }
        None => {
            return Err(Error::type_error(format!(
                "Cannot write private member {} to an object whose class did not declare it",
                crate::symbol::description_string(s)
            )));
        }
    }
    Ok(v)
}

/// Define private property `key` of `o` as `d`, unless `o` has it
/// (PrivateFieldAdd, PrivateMethodOrAccessorAdd: 7.3.27-28). On a proxy,
/// in its holder: no trap runs but `isExtensible` if `check`, the check
/// before (the stage 3 proposal nonextensible-applies-to-private's
/// IsExtensible, which an ordinary object's define does here).
fn private_add(vm: &mut Vm, o: Value, s: Value, d: &Desc, check: bool) -> Result<()> {
    let non_extensible = || {
        Error::type_error(format!(
            "Cannot define private member {} on a non-extensible object",
            crate::symbol::description_string(s)
        ))
    };
    let exotic = crate::host_exotic::is_exotic(vm, Obj::of(o));
    if exotic && check && !crate::proxy::is_extensible(vm, Obj::of(o))? {
        return Err(non_extensible());
    }
    if private_property(vm, o, s).is_some() {
        return Err(Error::type_error(format!(
            "Cannot initialize {} twice on the same object",
            crate::symbol::description_string(s)
        )));
    }
    let key = Key::Name(crate::symbol::symbol_atom(vm, s));
    let e = private_elements(vm, Obj::of(o), true).unwrap();
    if !vm.define_own_property_ordinary(e, key, d)? {
        return Err(non_extensible());
    }
    Ok(())
}

/// A private field `#x = v` of a new instance: `[o, symbol, v]`.
fn private_define(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    private_add(vm, a[0], a[1], &Desc::data(a[2], true, false, true), true)?;
    Ok(a[2])
}

/// A private method (`kind` 0), getter (1) or setter (2) of an instance
/// or (a static one's) a class: `[o, symbol, f, kind]`. A getter and a
/// setter of the name make one accessor.
pub(crate) fn private_method(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let (o, s, f) = (a[0], a[1], a[2]);
    let kind = a[3].to_number() as u8;
    if kind == 0 {
        private_add(vm, o, s, &Desc::data(f, false, false, true), true)?;
        return Ok(o);
    }
    let (mut get, mut set) = (Value::UNDEFINED, Value::UNDEFINED);
    // (An accessor's second half completes the element its first added:
    // on a proxy, `isExtensible` asked once for both. The proposal asks
    // it once for all of an instance's methods.)
    let existing = private_property(vm, o, s);
    let first = existing.is_none();
    if let Some(d) = existing {
        match (d.get, d.set) {
            (Some(g), Some(st)) if (kind == 1 && g.is_undefined()) || (kind == 2 && st.is_undefined()) => {
                (get, set) = (g, st);
                let key = Key::Name(crate::symbol::symbol_atom(vm, s));
                let e = private_elements(vm, Obj::of(o), false).unwrap();
                vm.delete_key(object_value(e.ptr()), key)?;
            }
            _ => {
                return Err(Error::type_error(format!(
                    "Cannot initialize {} twice on the same object",
                    crate::symbol::description_string(s)
                )));
            }
        }
    }
    if kind == 1 {
        get = f;
    } else {
        set = f;
    }
    private_add(vm, o, s, &Desc::accessor(get, set, false, true), first)?;
    Ok(o)
}

/// `#x in o`: `[o, symbol]`.
pub(crate) fn private_has(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let (o, s) = (a[0], a[1]);
    if !crate::props::is_object(o) {
        return Err(Error::type_error(format!(
            "Cannot use 'in' operator to search for '{}' in {}",
            crate::symbol::description_string(s),
            crate::vm::shown(o)
        )));
    }
    Ok(Value::from_bool(private_property(vm, o, s).is_some()))
}

/// An async generator's `yield`: `[generator]` marked as yielding the
/// value it suspends with.
fn async_gen_yield(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    crate::generator::async_gen_yield(vm, a[0]);
    Ok(Value::UNDEFINED)
}

/// `[v]`'s `Symbol.asyncIterator` method, if it has one.
#[inline(always)]
fn async_iterator_method(vm: &mut Vm, v: Value) -> Result<Fresh<'_, Option<Value>>> {
    async_iterator_method_raw(vm, v).map(Fresh::new)
}

fn async_iterator_method_raw(vm: &mut Vm, v: Value) -> Result<Option<Value>> {
    let a = vm.intern_name(&format!("{}Symbol.asyncIterator", crate::symbol::SYMBOL_MARK));
    // (A wrapper `o`, the receiver of its prototypes' traps: rooted.)
    let sc = Scope::new(vm);
    let o = vm.to_obj_b(v)?.root(&sc).v();
    let m = vm.get_atom_b(o, a)?;
    Ok((!m.peek().is_undefined() && !m.peek().is_null()).then_some(m.peek()))
}

/// GetIterator(`[v]`, async)'s first step, for `for await` and `yield*`
/// (ECMA-262 7.4.3): GetMethod(v, @@asyncIterator), read once, a function
/// (a TypeError if not callable) or, if there's none, `true`: its sync
/// iterator used instead ([`async_iterator_sync`], [`get_async_iterator`]).
fn async_iterator_method_or_sync(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let Some(m) = async_iterator_method(vm, a[0])?.peek() else {
        return Ok(Value::TRUE);
    };
    if !crate::props::is_callable(m) {
        return Err(Error::type_error("Symbol.asyncIterator is not a function"));
    }
    Ok(m)
}

/// `[m]`, what [`async_iterator_method_or_sync`] gave: whether the
/// iterator is a sync one, stepped as AsyncFromSyncIterator.
fn async_iterator_sync(_: &mut Vm, a: &[Value]) -> Result<Value> {
    Ok(Value::from_bool(a[0] == Value::TRUE))
}

/// `[v, m]`, `m` what [`async_iterator_method_or_sync`] gave: `v`'s async
/// iterator, `m()` (with `true`, its sync iterator's record).
fn get_async_iterator(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    if a[1] == Value::TRUE {
        let it = crate::symbol::get_iterator(vm, a[0])?;
        return crate::symbol::sync_record(vm, it).map(Fresh::take);
    }
    let m = a[1];
    let sc_it = Scope::new(vm);
    let it = vm.call_b(m, a[0], &[])?.root(&sc_it);
    if !crate::props::is_object(it.peek()) {
        return Err(Error::type_error("Result of the Symbol.asyncIterator method is not an object"));
    }
    crate::symbol::async_record(vm, it.peek()).map(Fresh::take)
}

/// `[record, sync]`: `iterator.next()`, by the `next` the record read (a
/// sync iterator's AsyncFromSyncIterator's, a promise).
fn async_iterator_next(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    if a[1] == Value::TRUE {
        return async_from_sync_call(vm, a[0], None, crate::generator::NEXT).map(Fresh::take);
    }
    let (it, next) = crate::symbol::record_parts(a[0]);
    if !crate::props::is_callable(next) {
        return Err(Error::type_error("iterator.next is not a function"));
    }
    vm.call_b(next, it, &[]).map(Fresh::take)
}

/// A `for await`'s step `[record, sync, r]`, `r` what it awaited: the
/// value, or `HOLE` if done (a sync iterator's `r` its value, unless an
/// iterator result: `symbol::sync_result`).
fn async_iterator_value(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let r = a[2];
    if a[1] == Value::TRUE && !crate::symbol::sync_result(a[0]) {
        return Ok(if crate::symbol::sync_done(a[0]) { Value::HOLE } else { r });
    }
    if !crate::props::is_object(r) {
        return Err(Error::type_error(format!("Iterator result {} is not an object", crate::vm::shown(r))));
    }
    let a_done = vm.intern_name("done");
    if crate::interp::to_boolean(vm.get_atom_b(r, a_done)?.take()) {
        return Ok(Value::HOLE);
    }
    let a_value = vm.a_value;
    vm.get_atom_b(r, a_value).map(Fresh::take)
}

/// A `for await` left early: `[record, sync]`'s iterator's `return()`
/// called, what it gives (awaited after), or `HOLE` without one (nothing
/// to await). (A sync iterator's AsyncFromSyncIterator's, a promise.)
fn async_iterator_close(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    if a[1] == Value::TRUE {
        return async_from_sync_call(vm, a[0], None, crate::generator::RETURN).map(Fresh::take);
    }
    let it = iterator_of(a[0]);
    let a_return = vm.intern_name("return");
    let sc_m = Scope::new(vm);
    let m = vm.get_atom_b(it, a_return)?.root(&sc_m);
    if m.peek().is_undefined() || m.peek().is_null() {
        return Ok(Value::HOLE);
    }
    vm.call_b(m.peek(), it, &[]).map(Fresh::take)
}

/// What `[r, sync, record]`, a `for await`'s iterator's `return()` gave,
/// settled to: an object. (A sync iterator's an iterator result's value:
/// its result was one, unless read as one: `symbol::sync_result`.)
fn async_iterator_closed(_: &mut Vm, a: &[Value]) -> Result<Value> {
    if (a[1] != Value::TRUE || crate::symbol::sync_result(a[2])) && !crate::props::is_object(a[0]) {
        return Err(Error::type_error(format!("Iterator result {} is not an object", crate::vm::shown(a[0]))));
    }
    Ok(Value::UNDEFINED)
}

/// A `for await` left by an exception: as [`async_iterator_close`], its
/// errors ignored (`HOLE` then: the exception goes on, nothing awaited).
fn async_iterator_close_quiet(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    Ok(async_iterator_close(vm, a).unwrap_or(Value::HOLE))
}

/// A direct `eval`'s scope object of the bindings it sees at a place
/// among the scopes around it (see `Gen::call`): `[place, bindings'
/// function, description, scope object, name, value, variable, binding,
/// …]`, a property for each. Those with an upvalue in the description
/// (see [`site_bindings`]), at the place, an accessor of the variable
/// itself, the bindings' function's upvalue (its variable a box's
/// property: see `codegen::boxed_lexicals`); the others' in the quadruples
/// after, where `binding` (`(tag << 4) | kind`, `kind` its `EVAL_CONST`…
/// flags) tells: `EVAL_IMPORT` an imported binding's accessor (`value` the
/// object holding it, `variable` its property, none for a namespace),
/// `EVAL_DATA` a data property of its value (but a binding not initialized
/// yet has none). Made by the first part (`scope object` undefined), with
/// the accessors; the later ones, for registers' sake (see `Gen::call`),
/// only add their quadruples' to it. It is returned.
/// Without a prototype: the eval'd code looks names up in the scopes
/// outside it after it (see `parse::parse_pass`), the function's scope
/// object among them, whose `var`s shadow the enclosing functions'
/// bindings as the scope object of those is outside it. (It had the
/// function's scope object as its prototype, one of each call's: a root
/// shape and a shape for each binding per call, and their cells.)
fn eval_scope(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let place = a[0].as_number().unwrap_or(0.0) as usize;
    let bindings = a[1];
    let o = if crate::props::is_object(a[3]) {
        a[3]
    } else {
        let sc_o = Scope::new(vm);
        let o = vm.mu().new_plain(Value::NULL).root(&sc_o);
        bound_accessors(vm, o.v(), bindings, &site_bindings(a[2]).2, place)?;
        o.v()
    };
    for t in a[4..].chunks(4) {
        let key = to_property_key(vm, t[0])?;
        let b = t[3].as_number().unwrap_or(0.0) as i32;
        if b >> 4 == EVAL_IMPORT {
            let data = [t[1], Value::from_i32(b), t[0], t[2]];
            let get = crate::promise::binding_accessor(vm, false, &data);
            let set = crate::promise::binding_accessor(vm, true, &data);
            vm.define_own_property(Obj::of(o), key, &Desc::accessor(get, set, true, false))?;
        } else if b & EVAL_NAME as i32 == EVAL_NAME as i32 {
            // (A function expression's own name: immutable.)
            vm.define_own_property(Obj::of(o), key, &Desc::data(t[1], false, true, false))?;
        } else if t[1] != Value::HOLE {
            vm.create_data_property(o, key, t[1])?;
        }
    }
    Ok(o)
}

/// On scope object `o`, an accessor for each of a site's `bindings` (see
/// [`site_bindings`]) with an upvalue of the bindings function `f`, at
/// `place`.
fn bound_accessors(vm: &mut Vm, o: Value, f: Value, bindings: &[SiteBinding], place: usize) -> Result<()> {
    if !crate::props::is_object(f) {
        return Ok(());
    }
    for (name, kind, up, var, at) in bindings {
        let Some(up) = up.filter(|_| *at == place) else { continue };
        let key = Key::Name(vm.intern_name(name));
        let n = crate::builtins::str_value(vm, name);
        let v = if var == name { n } else { crate::builtins::str_value(vm, var) };
        let data = [f, Value::from_i32(((up as i32) << 4) | kind), n, v];
        let get = crate::promise::binding_accessor(vm, false, &data);
        // (A function expression's own name: no setter, a store does
        // nothing, in strict code throws.)
        let set = if *kind & EVAL_NAME as i32 == EVAL_NAME as i32 {
            Value::UNDEFINED
        } else {
            crate::promise::binding_accessor(vm, true, &data)
        };
        vm.define_own_property(Obj::of(o), key, &Desc::accessor(get, set, true, false))?;
    }
    Ok(())
}

/// A direct `eval`'s binding accessor's binding (the callee's `[function,
/// binding, name, variable]`: see `eval_scope`): its variable's upvalue,
/// its kind, its name, and (in a box) the box and its property's key.
/// (An imported binding's: see [`import_of`].)
fn binding_of(vm: &mut Vm) -> Result<(*mut crate::vm::Upvalue, i32, Value, Option<(Value, Key)>)> {
    let me = vm.callee_obj();
    let slot = |i| crate::promise::slot(me, i);
    let (f, b, name, var) = (slot(0), slot(1), slot(2), slot(3));
    let b = b.as_number().unwrap_or(0.0) as i32;
    let u = unsafe { *Vm::upvalues(Obj::of(f)).add((b >> 4) as usize) };
    let boxed = if b & EVAL_BOXED as i32 != 0 { Some((unsafe { *(*u).at }, to_property_key(vm, var)?)) } else { None };
    Ok((u, b & 15, name, boxed))
}

/// A direct `eval`'s imported binding's accessor's binding (`[holder,
/// binding, name, property]`, see `eval_scope`): its name, the object
/// holding it, and its property there (none for a namespace, the holder
/// itself); none if not an imported binding's.
fn import_of(vm: &mut Vm) -> Result<Option<(Value, Value, Option<Key>)>> {
    let me = vm.callee_obj();
    let slot = |i| crate::promise::slot(me, i);
    if slot(1).as_number().unwrap_or(0.0) as i32 >> 4 != EVAL_IMPORT {
        return Ok(None);
    }
    let prop = slot(3);
    let key = if prop == Value::UNDEFINED { None } else { Some(to_property_key(vm, prop)?) };
    Ok(Some((slot(2), slot(0), key)))
}

/// An imported binding's value, live (a ReferenceError before its module
/// sets it).
#[inline(always)]
fn import_value(vm: &mut Vm, name: Value, holder: Value, key: Option<Key>) -> Result<Fresh<'_>> {
    import_value_raw(vm, name, holder, key).map(Fresh::new)
}

fn import_value_raw(vm: &mut Vm, name: Value, holder: Value, key: Option<Key>) -> Result<Value> {
    let Some(key) = key else { return Ok(holder) };
    let v = vm.get_key_b(holder, key)?;
    if v.peek() == Value::HOLE {
        return Err(uninitialized(name));
    }
    Ok(v.peek())
}

fn uninitialized(name: Value) -> Error {
    // (A derived class's constructor's `this` binding, before `super()`.)
    let name = crate::vm::shown(name);
    let name = if name == "%this" { "this".to_string() } else { name };
    Error::reference_error(format!("Cannot access '{name}' before initialization"))
}

/// A direct `eval`'s binding's getter: its variable's value (a
/// ReferenceError before it is initialized).
pub(crate) fn binding_get(vm: &mut Vm, _: Value, _: Args<'_>) -> Result<Value> {
    if let Some((name, holder, key)) = import_of(vm)? {
        return import_value(vm, name, holder, key).map(Fresh::take);
    }
    let (u, _, name, boxed) = binding_of(vm)?;
    let v = match boxed {
        Some((b, key)) => vm.get_key_b(b, key)?.take(),
        None => unsafe { *(*u).at },
    };
    if v == Value::HOLE {
        return Err(uninitialized(name));
    }
    Ok(v)
}

/// A direct `eval`'s binding's setter: its variable set (a TypeError for a
/// `const`'s; an imported one's always, its target initialized or not:
/// an immutable binding CreateImportBinding records as initialized, the
/// code strict, see ECMA-262 9.1.1.1.5 SetMutableBinding, step 5).
pub(crate) fn binding_set(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    if import_of(vm)?.is_some() {
        return Err(Error::type_error("Assignment to constant variable."));
    }
    let (u, kind, name, boxed) = binding_of(vm)?;
    let old = match boxed {
        Some((b, key)) => vm.get_key_b(b, key)?.take(),
        None => unsafe { *(*u).at },
    };
    // (A derived class's constructor's `this`, a constant the `eval`'s
    // code binds by `super()`: see `Gen::bind_eval_this`.)
    let this = kind & EVAL_CONST as i32 != 0 && crate::vm::string_units(name) == Some(&THIS_BINDING[..]);
    if old == Value::HOLE && !this {
        return Err(uninitialized(name));
    }
    if this {
        bind_this(vm, &[old, arg(&a, 0)])?;
    } else if kind & EVAL_CONST as i32 != 0 {
        return Err(Error::type_error("Assignment to constant variable."));
    }
    let v = arg(&a, 0);
    if let Some((b, key)) = boxed {
        vm.put_key(b, key, v)?;
        return Ok(Value::UNDEFINED);
    }
    unsafe {
        crate::layout::store_word((*u).at, v);
        // (A closed upvalue's variable is its own `closed`, in the heap.)
        if (*u).at == &raw mut (*u).closed {
            crate::heap::barrier(u.cast::<u8>().sub(8), (*u).at, v);
        }
    }
    Ok(Value::UNDEFINED)
}

/// The kind of `scope`'s own property `key` if it is a binding's accessor
/// (see `eval_scope`).
fn binding_kind(vm: &mut Vm, scope: Value, key: Key) -> Option<i32> {
    let d = vm.own_property(Obj::of(scope), key)?;
    let get = d.get.filter(|&g| crate::promise::is_binding_get(vm, g))?;
    crate::promise::slot(Obj::of(get), 1).as_number().map(|b| b as i32 & 15)
}

/// Whether Annex B's `var` of a function declared in a block of a direct
/// `eval`'s code (`key`) is not made: a binding between the `eval` and
/// its function's scope, in `scope`, has the name, but a catch
/// parameter's (EvalDeclarationInstantiation's `bindingExists`, ES2026
/// 19.2.1.3 step 11 with B.3.4). (Not a `with`'s object's either: such a
/// binding is no accessor.)
fn annex_b_blocked(vm: &mut Vm, scope: Value, key: Key) -> bool {
    let kind = if crate::props::is_object(scope) { binding_kind(vm, scope, key).unwrap_or(0) } else { 0 };
    kind & EVAL_BLOCK_SCOPED as i32 != 0 && kind & EVAL_CATCH as i32 == 0
}

/// A direct `eval`'s code's function `[function's scope, name, value,
/// kind, scope objects…]` declared in a block, as Annex B's `var` too
/// (see `Gen::stmt`): whether that is done, `true`, or left to the code.
/// The scope objects are those of the bindings between the `eval` and
/// its function's scope (no `with`'s object: an object environment,
/// which step 11 passes over), and `kind` that of the site's binding by
/// the name, of code compiled for them (see `direct_eval_bound`). Not
/// made where a block-scoped binding not a catch parameter has the name
/// (`annex_b_blocked`), nor in parameter expressions by a parameter's
/// (`Vm::eval_params_blocked`); else the function's `var` set, in its scope
/// object, not a catch parameter by the name nor a `with`'s object's
/// property (B.3.2.3: the VariableEnvironment's SetMutableBinding).
fn eval_annex_b(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let key = to_property_key(vm, a[1])?;
    if let Key::Name(n) = key
        && vm.eval_params_blocked.contains(&n)
    {
        return Ok(Value::TRUE);
    }
    let mut kinds = vec![a[3].as_number().unwrap_or(0.0) as i32];
    for &s in a[4..].iter().filter(|&&s| crate::props::is_object(s)) {
        kinds.push(binding_kind(vm, s, key).unwrap_or(0));
    }
    let scoped = |k: &i32| k & EVAL_BLOCK_SCOPED as i32 != 0;
    if kinds.iter().any(|k| scoped(k) && k & EVAL_CATCH as i32 == 0) {
        return Ok(Value::TRUE);
    }
    if !crate::props::is_object(a[0]) {
        return Ok(Value::FALSE);
    }
    vm.set_key(a[0], key, a[2])?;
    Ok(Value::TRUE)
}

/// Handle Annex B block-function global assignment `[slot, record, name, value]`
/// of a script or global `eval` (ECMA-262 B.3.2.2 / B.3.2.3):
/// - returns `true` if `slot` was skipped during declaration instantiation;
/// - on an exotic global (when not shadowed by a global lexical binding),
///   performs `GlobalEnvironmentRecord::SetMutableBinding(name, value, false)`
///   (`HasProperty` followed by `Set`) and returns `true`;
/// - otherwise returns `false` so the caller executes `Op::StaGlobal`.
fn annex_b_skipped(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let Some(idx) = a[0].as_number().map(|n| n as u32) else {
        return Ok(Value::FALSE);
    };
    if crate::props::is_object(a[1]) && vm.own_property(Obj::of(a[1]), Key::Index(idx)).is_some() {
        return Ok(Value::TRUE);
    }
    if crate::host_exotic::chain_has_exotic(vm, vm.global_obj()) {
        let Key::Name(atom) = to_property_key(vm, a[2])? else {
            return Ok(Value::FALSE);
        };
        if vm.global_lexical_slot(atom).is_some() {
            return Ok(Value::FALSE);
        }
        let sc = Scope::new(vm);
        let vh = sc.root(a[3]);
        // ECMA-262 §9.1.1.2.5 ObjectEnvironmentRecord::SetMutableBinding(N, V, false):
        // HasProperty(bindings, N) runs even in non-strict mode before Set(bindings, N, V, false).
        let gv = object_value(vm.global);
        let _ = crate::proxy::generic_has(vm, gv, Key::Name(atom))?;
        let gv = object_value(vm.global);
        let _ = crate::proxy::generic_set(vm, gv, Key::Name(atom), vh.v(), gv)?;
        return Ok(Value::TRUE);
    }
    Ok(Value::FALSE)
}

/// Build the per-declaration skip record for Annex B block-function
/// declarations `[decls]` (space-separated in source order): an object mapping
/// skipped slot indices to `true`, or `undefined` if none were skipped.
///
/// On an exotic global, Annex B validation and binding creation already ran
/// interleaved in `Vm::validate_exotic_global_declarations` (before lexical
/// bindings were installed), so this materializes its recorded slot list.
fn annex_b_start(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let sc = Scope::new(vm);
    let rec = sc.root(Value::UNDEFINED);
    if let Some(Some(skipped)) = vm.exotic_annex_b_skipped.last() {
        let slots = skipped.clone();
        if !slots.is_empty() {
            rec.set(vm.mu().new_plain(Value::NULL).v());
            for idx in slots {
                vm.create_data_property(rec.v(), Key::Index(idx), Value::TRUE)?;
            }
        }
        return Ok(rec.v());
    }
    let decls = vm.string_units(a[0]).map(|u| String::from_utf16_lossy(&u)).unwrap_or_default();
    for (idx, n) in decls.split(' ').filter(|n| !n.is_empty()).enumerate() {
        let name = vm.intern_name(n);
        if vm.global_lexical_slot(name).is_none() && !vm.annex_b_undefinable(name) {
            continue;
        }
        if rec.v().is_undefined() {
            rec.set(vm.mu().new_plain(Value::NULL).v());
        }
        vm.create_data_property(rec.v(), Key::Index(idx as u32), Value::TRUE)?;
    }
    Ok(rec.v())
}

/// Whether an enclosing function's binding by `key` is shadowed by a `var`
/// of the function's an `eval` declared, in its scope object `decl`.
fn shadowed(vm: &mut Vm, decl: Value, key: Key) -> bool {
    crate::props::is_object(decl) && vm.own_property(Obj::of(decl), key).is_some()
}

/// After a direct `eval`: binding `[scope, name, current, decl]`'s value,
/// its scope object's own property (`current` if it has none, or for an
/// enclosing function's binding, `decl` the function's scope object, if
/// a `var` there shadows it).
fn eval_scope_get(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let key = to_property_key(vm, a[1])?;
    if shadowed(vm, a[3], key) {
        return Ok(a[2]);
    }
    Ok(match vm.own_property(Obj::of(a[0]), key) {
        Some(d) if d.is_data() => d.value.unwrap_or(Value::UNDEFINED),
        _ => a[2],
    })
}

/// After a direct `eval`: `[scope, function's scope, description, place]`
/// (see [`site_bindings`]), the scope object's own properties but the
/// bindings' set on the function's scope object (the `var`s it assigned
/// or declared there, those by an enclosing function's binding's name
/// too).
fn eval_scope_flush(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    if !crate::props::is_object(a[1]) {
        return Ok(Value::UNDEFINED);
    }
    let bindings: Vec<Key> = site_bindings(a[2]).2.iter().map(|b| Key::Name(vm.intern_name(&b.0))).collect();
    flush_scope(vm, a[0], a[1], &bindings)?;
    Ok(Value::UNDEFINED)
}

/// [`eval_scope_flush`] of `scope` to `target`, the bindings' keys
/// `bindings`.
fn flush_scope(vm: &mut Vm, scope: Value, target: Value, bindings: &[Key]) -> Result<()> {
    if !crate::props::is_object(target) {
        return Ok(());
    }
    for (key, _) in vm.own_keys(Obj::of(scope)) {
        if bindings.contains(&key) {
            continue;
        }
        if let Some(d) = vm.own_property(Obj::of(scope), key)
            && let Some(v) = d.value
        {
            // (`v`, the scope object's only, which JS may change, held
            // across the store's traps: rooted.)
            {
                let held = Scope::new(vm);
                let _held = held.roots([v]);
                vm.put_key(target, key, v)
            }?;
        }
    }
    Ok(())
}
