//! Builtins beyond Octane's harness (see `Vm::new` for those): `String`
//! and its prototype's methods, more of `Math`, `parseInt` and friends,
//! `Error` and its kinds, and the `toString`/`valueOf` methods ToPrimitive
//! calls (`interp::to_primitive`). Installed by [`install`].

use crate::raw::{Live, ObjectPtr};
use std::borrow::Cow;

use crate::brand::{Args, Fresh, Scope};
use crate::interp::{to_number, to_string_units};
use crate::jit::Ty;
use crate::object::{Class, DONT_DELETE, DONT_ENUM, Obj, Object, READ_ONLY, as_object, object_value};
use crate::value::Value;
use crate::vm::{
    Error, NativeFn, Result, Vm, check_string_len, is_string, number_to_string, push_string, string_len, string_units,
    wrapped,
};

/// The kinds of error objects, in `Vm::error_prototypes` order. The
/// runtime's own errors (`Error::type_error`, …) are caught as objects of
/// the kind their message starts with.
pub(crate) const ERROR_KINDS: [&str; 7] =
    ["Error", "TypeError", "RangeError", "ReferenceError", "SyntaxError", "EvalError", "URIError"];

pub(crate) fn install(vm: &mut Vm) {
    let g = vm.global_obj();
    let op = vm.object_prototype_obj();
    let sp = vm.string_prototype_obj();
    let any = Ty::Any;

    // `String`, a conversion (no wrapper objects: `new String` isn't one).
    let string = vm.define_native(g, "String", string_fn, 1, any, true);
    link_constructor(vm, string, sp);
    vm.from_char_code_fn = (vm.define_native(string, "fromCharCode", string_from_char_code, 1, any, false)).ptr();
    vm.char_code_at_fn = vm.define_native(sp, "charCodeAt", string_char_code_at, 1, any, false).ptr();
    vm.define_natives(
        sp,
        &[
            ("charAt", string_char_at as NativeFn, 1),
            ("indexOf", string_index_of, 1),
            ("lastIndexOf", string_last_index_of, 1),
            ("substring", string_substring, 2),
            ("substr", string_substr, 2),
            ("slice", string_slice, 2),
            ("toLowerCase", string_to_lower_case, 0),
            ("toUpperCase", string_to_upper_case, 0),
            ("toLocaleLowerCase", string_to_lower_case, 0),
            ("toLocaleUpperCase", string_to_upper_case, 0),
            ("trim", string_trim, 0),
            ("split", string_split, 2),
            ("match", string_match, 1),
            ("replace", string_replace, 2),
            ("replaceAll", string_replace_all, 2),
            ("matchAll", string_match_all, 1),
            ("search", string_search, 1),
            ("concat", string_concat, 1),
            ("toString", string_to_string, 0),
            ("valueOf", string_to_string, 0),
            ("localeCompare", string_locale_compare, 1),
            ("startsWith", string_starts_with, 1),
            ("endsWith", string_ends_with, 1),
            ("includes", string_includes, 1),
            ("repeat", string_repeat, 1),
            ("padStart", string_pad_start, 1),
            ("padEnd", string_pad_end, 1),
            ("trimStart", string_trim_start, 0),
            ("trimEnd", string_trim_end, 0),
            ("codePointAt", string_code_point_at, 1),
            ("at", string_at, 1),
            ("normalize", string_normalize, 0),
            ("isWellFormed", string_is_well_formed, 0),
            ("toWellFormed", string_to_well_formed, 0),
            ("anchor", string_html::<0>, 1),
            ("big", string_html::<1>, 0),
            ("blink", string_html::<2>, 0),
            ("bold", string_html::<3>, 0),
            ("fixed", string_html::<4>, 0),
            ("fontcolor", string_html::<5>, 1),
            ("fontsize", string_html::<6>, 1),
            ("italics", string_html::<7>, 0),
            ("link", string_html::<8>, 1),
            ("small", string_html::<9>, 0),
            ("strike", string_html::<10>, 0),
            ("sub", string_html::<11>, 0),
            ("sup", string_html::<12>, 0),
        ],
    );
    vm.define_native(string, "fromCodePoint", string_from_code_point, 1, any, false);
    vm.define_native(string, "raw", string_raw, 1, any, false);
    let a_global_this = vm.intern_name("globalThis");
    vm.add_property_with(g, a_global_this, object_value(g.ptr()), DONT_ENUM);
    let a_trim_left = vm.intern_name("trimLeft");
    let a_trim_right = vm.intern_name("trimRight");
    let a_trim_start = vm.intern_name("trimStart");
    let a_trim_end = vm.intern_name("trimEnd");
    let (ts, te) = (
        vm.get_atom_b(object_value(sp.ptr()), a_trim_start).unwrap().take(),
        vm.get_atom_b(object_value(sp.ptr()), a_trim_end).unwrap().take(),
    );
    vm.add_property_with(sp, a_trim_left, ts, DONT_ENUM);
    vm.add_property_with(sp, a_trim_right, te, DONT_ENUM);

    let fp = vm.function_prototype_obj();
    let function = vm.define_native(g, "Function", function_ctor, 1, any, true);
    vm.eval_function = vm.define_native(g, "eval", eval_fn, 1, any, false).ptr();
    // A shell's (as V8's `d8`, which Octane's emscripten code expects).
    vm.define_native(g, "print", print_fn, 1, any, false);
    vm.define_native(g, "read", read_fn, 1, any, false);
    link_constructor(vm, function, fp);
    let apply = vm.define_native(fp, "apply", function_apply, 2, any, false);
    vm.define_native(fp, "bind", function_bind, 1, any, false);
    vm.define_native(fp, "toString", function_to_string, 0, any, false);
    vm.function_apply_fn = apply.ptr();

    // `Number`, a conversion, and its constants.
    let number = vm.define_native(g, "Number", number_fn, 1, any, true);
    link_constructor(vm, number, np_of(vm));
    for (name, v) in [
        ("MAX_VALUE", f64::MAX),
        ("MIN_VALUE", 5e-324),
        ("POSITIVE_INFINITY", f64::INFINITY),
        ("NEGATIVE_INFINITY", f64::NEG_INFINITY),
        ("NaN", f64::NAN),
        ("EPSILON", f64::EPSILON),
    ] {
        let a = vm.intern_name(name);
        vm.add_property_with(number, a, Value::from_f64(v), READ_ONLY | DONT_ENUM | DONT_DELETE);
    }
    for (name, v) in [("MAX_SAFE_INTEGER", 9007199254740991.0), ("MIN_SAFE_INTEGER", -9007199254740991.0)] {
        let a = vm.intern_name(name);
        vm.add_property_with(number, a, Value::from_f64(v), READ_ONLY | DONT_ENUM | DONT_DELETE);
    }
    vm.define_natives(
        number,
        &[
            ("isInteger", number_is_integer as NativeFn, 1),
            ("isSafeInteger", number_is_safe_integer, 1),
            ("isFinite", number_is_finite, 1),
            ("isNaN", number_is_nan, 1),
        ],
    );

    // `Boolean`, a conversion; booleans' methods.
    // raw: only calls that don't collect follow (allocation, stores, the VM's fields).
    let bp = vm.mu().new_object_with(Class::Wrapper, object_value(op.ptr()), 4).raw_obj();
    unsafe { (*bp.v().ptr()).code.init(Value::FALSE.to_bits() as *const crate::vm::Code) };
    vm.boolean_prototype = bp.v().ptr();
    let boolean = vm.define_native(g, "Boolean", boolean_fn, 1, any, true);
    link_constructor(vm, boolean, bp.v());
    vm.define_native(bp.v(), "toString", boolean_to_string, 0, any, false);
    vm.define_native(bp.v(), "valueOf", boolean_value_of, 0, any, false);

    crate::props::install(vm);

    // The methods ToPrimitive calls.
    vm.define_native(op, "toString", object_to_string, 0, any, false);
    vm.define_native(op, "valueOf", object_value_of, 0, any, false);
    crate::array::install(vm);
    let np = vm.number_prototype_obj();
    vm.define_native(np, "toExponential", number_to_exponential, 1, any, false);
    vm.define_native(np, "toLocaleString", number_to_locale_string, 0, any, false);
    let np = vm.number_prototype_obj();
    vm.define_native(np, "valueOf", number_value_of, 0, any, false);

    // More of `Math`.
    let a_math = vm.intern_name("Math");
    let math = vm.get_atom_b(object_value(g.ptr()), a_math).unwrap().take();
    let math = Obj::of(math);
    vm.define_natives(
        math,
        &[
            ("tan", math_tan as NativeFn, 1),
            ("atan", math_atan, 1),
            ("atan2", math_atan2, 2),
            ("asin", math_asin, 1),
            ("acos", math_acos, 1),
            ("imul", math_imul, 2),
            ("cbrt", math_cbrt, 1),
            ("clz32", math_clz32, 1),
            ("cosh", math_cosh, 1),
            ("sinh", math_sinh, 1),
            ("tanh", math_tanh, 1),
            ("acosh", math_acosh, 1),
            ("asinh", math_asinh, 1),
            ("atanh", math_atanh, 1),
            ("expm1", math_expm1, 1),
            ("log1p", math_log1p, 1),
            ("log2", math_log2, 1),
            ("log10", math_log10, 1),
            ("sign", math_sign, 1),
            ("trunc", math_trunc, 1),
            ("fround", math_fround, 1),
            ("f16round", math_f16round, 1),
            ("hypot", math_hypot, 2),
            ("sumPrecise", math_sum_precise, 1),
        ],
    );
    let a = vm.intern_name("SQRT1_2");
    vm.add_property_with(
        math,
        a,
        Value::from_f64(std::f64::consts::FRAC_1_SQRT_2),
        READ_ONLY | DONT_ENUM | DONT_DELETE,
    );

    vm.define_natives(
        g,
        &[
            ("parseInt", parse_int as NativeFn, 2),
            ("parseFloat", parse_float, 1),
            ("isNaN", is_nan, 1),
            ("isFinite", is_finite, 1),
            ("escape", escape_fn, 1),
            ("unescape", unescape_fn, 1),
            ("encodeURIComponent", encode_uri_component, 1),
            ("encodeURI", encode_uri, 1),
            ("decodeURIComponent", decode_uri_component, 1),
            ("decodeURI", decode_uri, 1),
        ],
    );
    // `Number.parseInt` and `parseFloat` are the globals themselves.
    for name in ["parseInt", "parseFloat"] {
        let a = vm.intern_name(name);
        let f = vm.get_atom_b(object_value(g.ptr()), a).unwrap().take();
        vm.add_property_with(number, a, f, DONT_ENUM);
    }
    // A function's `caller` and `arguments`: accessors that throw, but
    // for a sloppy function's `caller` (see `legacy_caller_of`).
    let thrower = vm.native_function("", throw_type_error, 0, any, false);
    vm.thrower = thrower.ptr();
    // (%ThrowTypeError% is frozen.)
    vm.seal(thrower, true);
    for name in ["caller", "arguments"] {
        let a = vm.intern_name(name);
        vm.define_accessor(fp, a, Some(object_value(thrower.ptr())), Some(object_value(thrower.ptr())), DONT_ENUM);
    }

    crate::date::install(vm);
    // The test262 host hooks (`$262`), as a shell has them.
    // raw: only calls that don't collect follow (allocation, stores, filling it).
    let host = vm.mu().new_plain(object_value(op.ptr())).raw_obj();
    let a_host = vm.intern_name("$262");
    vm.add_property_with(g, a_host, object_value(host.v().ptr()), DONT_ENUM);
    let a_global = vm.intern_name("global");
    vm.add_property_with(host.v(), a_global, object_value(g.ptr()), DONT_ENUM);
    vm.define_natives(
        host.v(),
        &[
            ("evalScript", eval_script as NativeFn, 1),
            ("gc", host_gc, 0),
            ("detachArrayBuffer", host_detach_array_buffer, 1),
            ("createRealm", crate::realm::host_create_realm, 0),
        ],
    );
    if crate::js::html_dda() {
        let dda = vm.html_dda_function(host_html_dda);
        let a = vm.intern_name("IsHTMLDDA");
        vm.add_property_with(host.v(), a, object_value(dda.ptr()), DONT_ENUM);
    }
    crate::agent::install(vm, host.v());
    crate::module::install(vm, host.v());
    crate::typed::install(vm);
    crate::collections::install(vm);
    install_regexps(vm);

    crate::json::install(vm);

    // `Error` and its kinds, each prototype inheriting `Error.prototype`.
    const CTORS: [NativeFn; 7] = [
        error_ctor::<0>,
        error_ctor::<1>,
        error_ctor::<2>,
        error_ctor::<3>,
        error_ctor::<4>,
        error_ctor::<5>,
        error_ctor::<6>,
    ];
    let a_name = vm.intern_name("name");
    let a_message = vm.intern_name("message");
    let mut error_ctor = Value::UNDEFINED;
    for (k, kind) in ERROR_KINDS.iter().enumerate() {
        let parent = vm.error_prototypes.first().copied().unwrap_or(op);
        // raw: only calls that don't collect follow (allocation, stores, filling it).
        let proto = vm.mu().new_plain(object_value(parent.ptr())).raw_obj();
        let c = vm.define_native(g, kind, CTORS[k], 1, any, true);
        link_constructor(vm, c, proto.v());
        // (The kinds' constructors inherit `Error`.)
        if k == 0 {
            error_ctor = object_value(c.ptr());
            vm.define_native(c, "isError", error_is_error, 1, any, false);
        } else {
            vm.set_prototype_of(c, error_ctor);
        }
        // raw: only calls that don't collect follow (allocation, stores, the VM's fields).
        let name = vm.mu().new_string(&kind.encode_utf16().collect::<Vec<_>>()).raw();
        vm.add_property_with(proto.v(), a_name, name.v(), DONT_ENUM);
        // raw: only calls that don't collect follow (allocation, stores, the VM's fields).
        let empty = vm.mu().new_string(&[]).raw();
        vm.add_property_with(proto.v(), a_message, empty.v(), DONT_ENUM);
        if k == 0 {
            vm.define_native(proto.v(), "toString", error_to_string, 0, any, false);
            let get = vm.native_function("get stack", error_stack_get, 0, any, false);
            let set = vm.native_function("set stack", error_stack_set, 1, any, false);
            let a_stack = vm.intern_name("stack");
            vm.define_accessor(
                proto.v(),
                a_stack,
                Some(object_value(get.ptr())),
                Some(object_value(set.ptr())),
                DONT_ENUM,
            );
        }
        vm.error_prototypes.push(proto.v());
    }

    // (After the errors: `AggregateError` inherits `Error.prototype`.)
    crate::promise::install(vm);
    crate::reflect::install(vm);
    crate::proxy::install(vm);
    crate::symbol::install(vm);
    crate::iterator::install(vm);
    crate::bigint::install(vm);
    crate::generator::install(vm);
    // (After the generators: `%AsyncIteratorPrototype%`.)
    crate::dispose::install(vm).expect("installing the dispose builtins");
    crate::temporal::install(vm);
    #[cfg(feature = "intl")]
    crate::intl::install(vm);
    crate::shadow::install(vm);
    // (`Symbol.prototype`'s is called directly: a symbol is a primitive.)
    vm.to_primitive_defined = false;
    vm.has_instance_defined = false;
}

/// `c.prototype = proto` and `proto.constructor = c`, as the builtins'.
pub(crate) fn link_constructor(vm: &mut Vm, c: Obj, proto: Obj) {
    let (a_p, a_c) = (vm.intern_name("prototype"), vm.intern_name("constructor"));
    vm.add_property_with(c, a_p, object_value(proto.ptr()), READ_ONLY | DONT_ENUM | DONT_DELETE);
    vm.add_property_with(proto, a_c, object_value(c.ptr()), DONT_ENUM);
}

// ---- Helpers ----

fn arg(a: &[Value], i: usize) -> Value {
    a.get(i).copied().unwrap_or(Value::UNDEFINED)
}

/// ToString of `v`, borrowing a string's own units.
fn units<'a>(v: Value) -> Cow<'a, [u16]> {
    match string_units(v) {
        Some(u) => Cow::Borrowed(u),
        None => Cow::Owned(to_string_units(v)),
    }
}

/// `this` of a `String.prototype` method, as a string.
fn this_units<'a>(this: Value) -> Result<Cow<'a, [u16]>> {
    if this.is_undefined() || this.is_null() {
        return Err(Error::type_error("String.prototype method called on null or undefined"));
    }
    if let Some(u) = string_units(this) {
        return Ok(Cow::Borrowed(u));
    }
    // (A String object too is converted, through its `toString`, which
    // code may have replaced: ToString of `this`.)
    let u = units(this);
    let vm = unsafe { &mut *crate::interp::current_vm() };
    if vm.conv_failed() {
        return Err(vm.take_conv_error());
    }
    Ok(u)
}

/// ToIntegerOrInfinity of argument `i` (0 if missing or NaN).
fn int_arg(a: &[Value], i: usize) -> f64 {
    match a.get(i) {
        Some(&v) if v.is_int32() => v.as_i32_unchecked() as f64,
        Some(&v) => {
            let d = to_number(v);
            if d.is_nan() { 0.0 } else { d.trunc() }
        }
        None => 0.0,
    }
}

/// A relative index (`slice`'s): negative counts from `len`; clamped to
/// `0..=len`.
fn relative(d: f64, len: usize) -> usize {
    if d < 0.0 { (len as f64 + d).max(0.0) as usize } else { d.min(len as f64) as usize }
}

/// The string of units `s..e` of `this`'s, `u`: `this` itself if a
/// string and that is all of it (TypeScript's `getText(0, length)` copied
/// its 6 MB source 4 times over), an equal short one made recently (see
/// `Vm::short_string`), or a new one.
pub(crate) fn part(vm: &mut Vm, this: Value, u: &[u16], s: usize, e: usize) -> Value {
    if s == 0 && e == u.len() && string_len(this).is_some() {
        return this;
    }
    if let Some(v) = vm.slice_string(this, s, e) {
        return v;
    }
    match &u[s..e] {
        [c] => vm.single_char(*c),
        part => vm.short_string(part),
    }
}

fn string(vm: &mut Vm, u: &[u16]) -> Value {
    if let [c] = u {
        return vm.single_char(*c);
    }
    vm.mu().new_string(u).v()
}

pub(crate) fn str_value(vm: &mut Vm, s: &str) -> Value {
    let u: Vec<u16> = s.encode_utf16().collect();
    vm.mu().new_string(&u).v()
}

fn num(d: f64) -> Value {
    Value::number(d)
}

// ---- String ----

/// `String(v)`: ToString (`""` without an argument).
fn string_fn(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let construct = vm.is_construct();
    let s = match a.first() {
        None => vm.mu().new_string(&[]).v(),
        Some(&v) if is_string(v) => v,
        // (`String(symbol)` is its description; `new String(symbol)` throws.)
        Some(&v) if crate::symbol::is_symbol(v) && !construct => {
            return crate::symbol::symbol_string_value(vm, v).map(Fresh::take);
        }
        Some(&v) => {
            let u = to_string_units(v);
            if vm.conv_thrown {
                return Err(vm.take_conv_error());
            }
            vm.mu().new_string(&u).v()
        }
    };
    Ok(if construct { vm.mu().new_wrapper(s).v() } else { s })
}

/// `String.fromCharCode(…codes)`: each ToUint16.
fn string_from_char_code(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    if let [v] = &*a
        && v.is_int32()
    {
        return Ok(vm.single_char(v.as_i32_unchecked() as u16));
    }
    // Small integers, the usual codes, straight into the string.
    if a.iter().all(|v| v.is_int32()) {
        return vm.try_new_string_with(a.len(), |out| {
            for (o, v) in out.iter_mut().zip(a) {
                *o = v.as_i32_unchecked() as u16;
            }
        });
    }
    let u: Vec<u16> = a
        .iter()
        .map(|&v| if v.is_int32() { v.as_i32_unchecked() as u16 } else { crate::interp::to_int32(to_number(v)) as u16 })
        .collect();
    Ok(string(vm, &u))
}

fn string_char_code_at(_: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let u = this_units(this)?;
    let i = int_arg(&a, 0);
    Ok(if i >= 0.0 && (i as usize) < u.len() {
        Value::from_i32(u[i as usize] as i32)
    } else {
        Value::from_f64(f64::NAN)
    })
}

pub(crate) fn string_char_at(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let u = this_units(this)?;
    let i = int_arg(&a, 0);
    Ok(if i >= 0.0 && (i as usize) < u.len() { vm.single_char(u[i as usize]) } else { vm.mu().new_string(&[]).v() })
}

fn find(hay: &[u16], needle: &[u16], from: usize) -> Option<usize> {
    if needle.is_empty() {
        return Some(from.min(hay.len()));
    }
    crate::regexp::find(hay, needle, from)
}

pub(crate) fn string_index_of(_: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let u = this_units(this)?;
    let needle = units(arg(&a, 0));
    let from = int_arg(&a, 1).clamp(0.0, u.len() as f64) as usize;
    Ok(Value::from_i32(find(&u, &needle, from).map_or(-1, |i| i as i32)))
}

pub(crate) fn string_last_index_of(_: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let u = this_units(this)?;
    let needle = units(arg(&a, 0));
    let pos = match a.get(1).map(|&v| to_number(v)) {
        Some(d) if !d.is_nan() => d.trunc().clamp(0.0, u.len() as f64) as usize,
        _ => u.len(),
    };
    if needle.len() > u.len() {
        return Ok(Value::from_i32(-1));
    }
    let start = pos.min(u.len() - needle.len());
    let r = (0..=start).rev().find(|&i| u[i..i + needle.len()] == *needle);
    Ok(Value::from_i32(r.map_or(-1, |i| i as i32)))
}

pub(crate) fn string_substring(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let u = this_units(this)?;
    let len = u.len() as f64;
    let s = int_arg(&a, 0).clamp(0.0, len) as usize;
    let e = match a.get(1) {
        Some(v) if !v.is_undefined() => int_arg(&a, 1).clamp(0.0, len) as usize,
        _ => u.len(),
    };
    let (s, e) = (s.min(e), s.max(e));
    Ok(part(vm, this, &u, s, e))
}

fn string_substr(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let u = this_units(this)?;
    let s = relative(int_arg(&a, 0), u.len());
    let n = match a.get(1) {
        Some(v) if !v.is_undefined() => int_arg(&a, 1).clamp(0.0, (u.len() - s) as f64) as usize,
        _ => u.len() - s,
    };
    Ok(part(vm, this, &u, s, s + n))
}

pub(crate) fn string_slice(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let u = this_units(this)?;
    let s = relative(int_arg(&a, 0), u.len());
    let e = match a.get(1) {
        Some(v) if !v.is_undefined() => relative(int_arg(&a, 1), u.len()),
        _ => u.len(),
    };
    Ok(part(vm, this, &u, s, e.max(s)))
}

pub(crate) fn string_to_lower_case(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let u = this_units(this)?;
    if let Some(v) = ascii_case(vm, this, &u, b'A', b'a') {
        return Ok(v);
    }
    let u = map_case(&u, str::to_lowercase);
    vm.try_new_string(&u)
}

pub(crate) fn string_to_upper_case(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let u = this_units(this)?;
    if let Some(v) = ascii_case(vm, this, &u, b'a', b'A') {
        return Ok(v);
    }
    let u = map_case(&u, str::to_uppercase);
    vm.try_new_string(&u)
}

/// `u`, `this`'s units, all ASCII, with its letters from `from` on
/// (`b'A'` or `b'a'`) as those from `to`: `this` itself if a string
/// without any (a tag name, a keyword, lowercase already). `None` for
/// other text, which [`map_case`] takes. (Both loops without a branch
/// on the units, for the compiler to vectorize.)
fn ascii_case(vm: &mut Vm, this: Value, u: &[u16], from: u8, to: u8) -> Option<Value> {
    let (from, to) = (from as u16, to as u16);
    let (mut all, mut letters) = (0, false);
    for &c in u {
        all |= c;
        letters |= c.wrapping_sub(from) < 26;
    }
    if all >= 0x80 {
        return None;
    }
    if !letters {
        return Some(this_string(vm, this, u));
    }
    let shift = to.wrapping_sub(from);
    Some(
        vm.mu()
            .new_string_with(u.len(), |out| {
                for (o, &c) in out.iter_mut().zip(u) {
                    *o = c.wrapping_add(if c.wrapping_sub(from) < 26 { shift } else { 0 });
                }
            })
            .v(),
    )
}

/// `u` with `f` (`to_lowercase`, `to_uppercase`) applied to its runs of
/// code points: a lone surrogate stays as it is (not U+FFFD).
fn map_case(u: &[u16], f: fn(&str) -> String) -> Vec<u16> {
    let mut out = Vec::with_capacity(u.len());
    let mut run = String::new();
    for c in char::decode_utf16(u.iter().copied()) {
        match c {
            Ok(c) => run.push(c),
            Err(e) => {
                out.extend(f(&run).encode_utf16());
                run.clear();
                out.push(e.unpaired_surrogate());
            }
        }
    }
    out.extend(f(&run).encode_utf16());
    out
}

/// JavaScript's whitespace and line terminators.
/// ECMAScript's WhiteSpace or LineTerminator (StrWhiteSpaceChar): not
/// `char::is_whitespace`, which has U+0085 and lacks U+FEFF.
pub(crate) fn is_space(c: u16) -> bool {
    matches!(
        c,
        0x09..=0x0D | 0x20 | 0xA0 | 0x1680 | 0x2000..=0x200A | 0x2028 | 0x2029 | 0x202F | 0x205F
            | 0x3000 | 0xFEFF
    )
}

pub(crate) fn string_trim(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let u = this_units(this)?;
    let s = u.iter().position(|&c| !is_space(c)).unwrap_or(u.len());
    let e = u.iter().rposition(|&c| !is_space(c)).map_or(s, |e| e + 1);
    Ok(part(vm, this, &u, s, e))
}

pub(crate) fn string_trim_start(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let u = this_units(this)?;
    let s = u.iter().position(|&c| !is_space(c)).unwrap_or(u.len());
    Ok(string(vm, &u[s..]))
}

pub(crate) fn string_trim_end(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let u = this_units(this)?;
    let e = u.iter().rposition(|&c| !is_space(c)).map_or(0, |e| e + 1);
    Ok(string(vm, &u[..e]))
}

/// `localeCompare(that, locales, options)`: with the `intl` feature, as
/// `Intl.Collator(locales, options)` compares (ECMA-402); without it by
/// code units (no locales).
fn string_locale_compare(_vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let u = this_units(this)?;
    let v = units(arg(&a, 0));
    #[cfg(feature = "intl")]
    let ord = {
        // (`that` is converted before the locales and options are read.)
        if _vm.conv_failed() {
            return Err(_vm.take_conv_error());
        }
        crate::intl::locale_compare(_vm, &u, &v, arg(&a, 1), arg(&a, 2))?
    };
    #[cfg(not(feature = "intl"))]
    let ord = nfd_order(&u, &v);
    Ok(Value::from_i32(ord as i32))
}

/// `localeCompare`'s order without ECMA-402: the code units' of the two
/// strings in NFD, so that canonically equivalent ones compare equal
/// (ES2025 22.1.3.12). Where they first differ, an ASCII character on
/// each side (or the end) decides as their units do: a starter with no
/// decomposition, it ends the run of marks reordering can reach, and
/// what comes before is the same in both. Only otherwise are they
/// normalized.
#[cfg(not(feature = "intl"))]
fn nfd_order(u: &[u16], v: &[u16]) -> std::cmp::Ordering {
    use crate::normalize::{Form, normalize};
    let i = u.iter().zip(v).position(|(a, b)| a != b).unwrap_or(u.len().min(v.len()));
    match (u.get(i), v.get(i)) {
        (Some(&a), Some(&b)) if a < 0x80 && b < 0x80 => return a.cmp(&b),
        (None, None) => return std::cmp::Ordering::Equal,
        (None, Some(&c)) | (Some(&c), None) if c < 0x80 => return u.len().cmp(&v.len()),
        _ => {}
    }
    let (nu, nv) = (normalize(u, Form::Nfd), normalize(v, Form::Nfd));
    nu.as_deref().unwrap_or(u).cmp(nv.as_deref().unwrap_or(v))
}

/// The search string of `startsWith` and the like: a `TypeError` for a
/// regular expression (IsRegExp: an object's `Symbol.match` says, else
/// whether it is a RegExp).
fn search_string<'a>(vm: &mut Vm, v: Value, what: &str) -> Result<Cow<'a, [u16]>> {
    if is_regexp(vm, v)? {
        return Err(Error::type_error(format!(
            "First argument to String.prototype.{what} must not be a regular expression"
        )));
    }
    Ok(units(v))
}

pub(crate) fn string_starts_with(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let u = this_units(this)?;
    let s = search_string(vm, arg(&a, 0), "startsWith")?;
    let at = int_arg(&a, 1).clamp(0.0, u.len() as f64) as usize;
    Ok(Value::from_bool(u[at..].starts_with(&s)))
}

pub(crate) fn string_ends_with(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let u = this_units(this)?;
    let s = search_string(vm, arg(&a, 0), "endsWith")?;
    let end = match a.get(1) {
        Some(v) if !v.is_undefined() => int_arg(&a, 1).clamp(0.0, u.len() as f64) as usize,
        _ => u.len(),
    };
    Ok(Value::from_bool(u[..end].ends_with(&s)))
}

pub(crate) fn string_includes(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let u = this_units(this)?;
    let s = search_string(vm, arg(&a, 0), "includes")?;
    let at = int_arg(&a, 1).clamp(0.0, u.len() as f64) as usize;
    Ok(Value::from_bool(find(&u, &s, at).is_some()))
}

fn string_repeat(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let u = this_units(this)?;
    let n = int_arg(&a, 0);
    if n < 0.0 || n == f64::INFINITY {
        return Err(Error::range_error("Invalid count value"));
    }
    let len = n * u.len() as f64;
    if len > crate::vm::MAX_STRING_LEN as f64 {
        return Err(Error::range_error("Invalid string length"));
    }
    vm.check_string_room(len)?;
    // (Written in place: a copy made first and then copied into the heap
    // took twice the memory, 2 GB at its peak for 2^29 units.)
    let s = vm.mu().new_string_with(len as usize, |out| {
        if out.is_empty() {
            return;
        }
        // (The copy doubled, `[T]::repeat`'s way.)
        out[..u.len()].copy_from_slice(&u);
        let mut done = u.len();
        while done < out.len() {
            let k = done.min(out.len() - done);
            out.copy_within(..k, done);
            done += k;
        }
    });
    Ok(s.v())
}

/// `padStart` (`start`) and `padEnd`.
fn pad(vm: &mut Vm, this: Value, a: &[Value], start: bool) -> Result<Value> {
    let u = this_units(this)?;
    let max = int_arg(a, 0);
    if max <= u.len() as f64 {
        return Ok(this_string(vm, this, &u));
    }
    let filler = match a.get(1) {
        Some(v) if !v.is_undefined() => units(*v).into_owned(),
        _ => vec![b' ' as u16],
    };
    if filler.is_empty() {
        return Ok(this_string(vm, this, &u));
    }
    if max > (1u64 << 30) as f64 {
        return Err(Error::range_error("Invalid string length"));
    }
    vm.check_string_room(max)?;
    let fill_len = max as usize - u.len();
    let mut f: Vec<u16> = filler.iter().cycle().take(fill_len).copied().collect();
    let out = if start {
        f.extend_from_slice(&u);
        f
    } else {
        let mut o = u.into_owned();
        o.extend(f);
        o
    };
    Ok(vm.mu().new_string(&out).v())
}

fn string_pad_start(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    pad(vm, this, &a, true)
}

fn string_pad_end(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    pad(vm, this, &a, false)
}

pub(crate) fn string_code_point_at(_: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let u = this_units(this)?;
    let i = int_arg(&a, 0);
    if i < 0.0 || i >= u.len() as f64 {
        return Ok(Value::UNDEFINED);
    }
    let i = i as usize;
    let c = u[i];
    if (0xD800..0xDC00).contains(&c) && i + 1 < u.len() && (0xDC00..0xE000).contains(&u[i + 1]) {
        let cp = 0x10000 + ((c as i32 - 0xD800) << 10) + (u[i + 1] as i32 - 0xDC00);
        return Ok(Value::from_i32(cp));
    }
    Ok(Value::from_i32(c as i32))
}

fn string_at(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let u = this_units(this)?;
    let i = int_arg(&a, 0);
    let i = if i < 0.0 { u.len() as f64 + i } else { i };
    if i < 0.0 || i >= u.len() as f64 {
        return Ok(Value::UNDEFINED);
    }
    Ok(vm.single_char(u[i as usize]))
}

/// Whether `u` has no lone surrogates.
fn well_formed(u: &[u16]) -> bool {
    let mut i = 0;
    while i < u.len() {
        match u[i] {
            0xD800..0xDC00 if i + 1 < u.len() && (0xDC00..0xE000).contains(&u[i + 1]) => i += 2,
            0xD800..0xE000 => return false,
            _ => i += 1,
        }
    }
    true
}

fn string_is_well_formed(_: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let u = this_units(this)?;
    Ok(Value::from_bool(well_formed(&u)))
}

/// `toWellFormed()`: the string with each lone surrogate replaced by
/// U+FFFD.
fn string_to_well_formed(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let u = this_units(this)?;
    if well_formed(&u) {
        return Ok(this_string(vm, this, &u));
    }
    let mut out = u.into_owned();
    let mut i = 0;
    while i < out.len() {
        match out[i] {
            0xD800..0xDC00 if i + 1 < out.len() && (0xDC00..0xE000).contains(&out[i + 1]) => i += 2,
            0xD800..0xE000 => {
                out[i] = 0xFFFD;
                i += 1;
            }
            _ => i += 1,
        }
    }
    Ok(vm.mu().new_string(&out).v())
}

/// `normalize(form)`: the string in Unicode normalization form `form`
/// (NFC if undefined; see `normalize`).
fn string_normalize(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    use crate::normalize::Form;
    let u = this_units(this)?;
    let mut form = Form::Nfc;
    if let Some(f) = a.first().filter(|v| !v.is_undefined()) {
        form = match String::from_utf16_lossy(&units(*f)).as_str() {
            "NFC" => Form::Nfc,
            "NFD" => Form::Nfd,
            "NFKC" => Form::Nfkc,
            "NFKD" => Form::Nfkd,
            _ => return Err(Error::range_error("The normalization form should be one of NFC, NFD, NFKC, NFKD.")),
        };
    }
    match crate::normalize::normalize(&u, form) {
        Some(n) => vm.try_new_string(&n),
        None => Ok(this_string(vm, this, &u)),
    }
}

/// `String.fromCodePoint(…points)`.
pub(crate) fn string_from_code_point(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let mut out = Vec::with_capacity(a.len());
    for &v in a {
        let d = to_number(v);
        if d.fract() != 0.0 || !(0.0..=0x10FFFF as f64).contains(&d) {
            return Err(Error::range_error(format!("Invalid code point {}", crate::vm::shown(v))));
        }
        let cp = d as u32;
        if cp >= 0x10000 {
            let c = cp - 0x10000;
            out.push(0xD800 + (c >> 10) as u16);
            out.push(0xDC00 + (c & 0x3FF) as u16);
        } else {
            out.push(cp as u16);
        }
    }
    Ok(string(vm, &out))
}

/// Annex B's HTML methods: `"<tag attr=\"value\">this</tag>"`.
fn string_html<const K: usize>(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    const TAGS: [(&str, &str); 13] = [
        ("a", "name"),
        ("big", ""),
        ("blink", ""),
        ("b", ""),
        ("tt", ""),
        ("font", "color"),
        ("font", "size"),
        ("i", ""),
        ("a", "href"),
        ("small", ""),
        ("strike", ""),
        ("sub", ""),
        ("sup", ""),
    ];
    let u = this_units(this)?;
    let (tag, attr) = TAGS[K];
    let mut s = format!("<{tag}");
    if !attr.is_empty() {
        let v = String::from_utf16_lossy(&units(arg(&a, 0))).replace('"', "&quot;");
        s.push_str(&format!(" {attr}=\"{v}\""));
    }
    s.push('>');
    s.push_str(&String::from_utf16_lossy(&u));
    s.push_str(&format!("</{tag}>"));
    Ok(str_value(vm, &s))
}

/// `split(sep, limit)` with a string separator (or none: the whole
/// string; `""`: each code unit), or a regular expression (its captures
/// spliced in).
fn string_split(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    if let Some(r) = delegate(vm, "split", this, &a, string_split)? {
        return Ok(r);
    }
    split_fast(vm, this, &a)
}

/// [`string_split`] without a pattern's own `Symbol.split`.
#[inline(always)]
fn split_fast(vm: &mut Vm, this: Value, a: &[Value]) -> Result<Value> {
    // The same string by the same separator again (a constant's list of
    // names, a cell's attributes in a loop, a path split at each use):
    // the pieces made last time, in an array of its own. V8 has such a
    // cache, for its internalized strings.
    let key = split_key(this, &a);
    let mut seen = false;
    if let Some((subject, sep, slot)) = key {
        let (s, p, kept) = vm.split_cache[slot];
        seen = s == subject && p == sep;
        // (Another realm's arrays are of its own prototype.)
        if seen && kept != Value::EMPTY && unsafe { (*Obj::of(kept).shape()).proto == vm.array_shape.live().proto } {
            return Ok(array_copy(vm, kept));
        }
    }
    let arr = split_uncached(vm, this, a)?;
    if let Some((subject, sep, slot)) = key {
        // The pieces are kept at the second split only: most strings
        // (one built for the occasion) are split once.
        let keep = seen && (Obj::of(arr).elems_len() as usize) <= crate::vm::SPLIT_CACHE_PIECES;
        // (A copy: the caller may change its array.)
        let kept = if keep { array_copy(vm, arr) } else { Value::EMPTY };
        vm.split_cache[slot] = (subject, sep, kept);
    }
    Ok(arr)
}

/// [`Vm::split_cache`]'s key for `this.split(…a)` and its entry: of a
/// string by a string or by a regular expression (its program: a
/// literal's objects share it), without a limit. Addresses, good until
/// the next collection, which empties the cache.
fn split_key(this: Value, a: &[Value]) -> Option<(u64, u64, usize)> {
    if !is_string(this) || a.get(1).is_some_and(|l| !l.is_undefined()) {
        return None;
    }
    let sep = *a.first()?;
    let sep = match regexp_of(sep) {
        Some(re) => re as *const crate::regexp::Regex as u64,
        None if is_string(sep) => sep.to_bits(),
        None => return None,
    };
    let subject = this.to_bits();
    let h = (subject ^ sep.rotate_left(21)).wrapping_mul(0x517c_c1b7_2722_0a95);
    Some((subject, sep, (h >> 40) as usize % crate::vm::SPLIT_CACHE))
}

/// A new array of the elements of `from`, an array `split` made (plain,
/// of the array shape with its elements' type).
fn array_copy(vm: &mut Vm, from: Value) -> Value {
    // raw: only calls that don't collect follow (allocation, stores, filling it).
    let arr = vm.mu().new_array().raw();
    let (o, from) = (Obj::of(arr.v()), Obj::of(from));
    let n = from.elems_len() as usize;
    if n > 0 {
        vm.reserve_elems(o, n);
        crate::object::set_shape(o.ptr(), from.shape());
        vm.store_elements(o, 0, from.elems(), n);
        // SAFETY: within the capacity `reserve_elems` made above.
        unsafe { o.set_elems_len(n as u32) };
    }
    arr.v()
}

fn split_uncached(vm: &mut Vm, this: Value, a: &[Value]) -> Result<Value> {
    let u = this_units(this)?;
    if let Some(re) = regexp_of(arg(&a, 0)) {
        let limit = a.get(1).copied();
        if !(crate::props::is_object(this) || limit.is_some_and(crate::props::is_object)) {
            return regexp_split(vm, re, &u, limit).map(Fresh::take);
        }
        // (The receiver's or the limit's conversion may run user code.
        // The receiver's comes first (RegExp.prototype[@@split] step 3),
        // after which a RegExp no more pristine takes the generic
        // algorithm; the limit's after the species' read and the
        // splitter's making (steps 4-8, 11), so an object limit takes it
        // too, which converts it there: what it changes can't change
        // the splitter.)
        let rv = arg(&a, 0);
        if limit.is_some_and(crate::props::is_object) || !fast_after_conversions(vm, rv, 4, false)? {
            let sc = Scope::new(vm);
            let input = sc.root(this_string(vm, this, &u)).v();
            // (Read again from the arguments, which root it.)
            return generic_after_conversions(vm, rv, 4, false, input, arg(&a, 1));
        }
        return regexp_split(vm, re, &u, a.get(1).copied()).map(Fresh::take);
    }
    let limit = match a.get(1) {
        Some(v) if !v.is_undefined() => crate::interp::to_int32(to_number(*v)) as u32 as usize,
        _ => usize::MAX,
    };
    // (The pieces go to the array as they are made, nothing here calling
    // into JS past the separator; the array rooted, as the next piece's
    // making may collect.)
    match a.first() {
        Some(v) if !v.is_undefined() => {
            let sep = units(*v);
            // take: rooted below; nothing between collects.
            let arr = vm.mu().new_array().v();
            let mut n = 0;
            vm.rooted(&[arr], |vm| {
                if sep.is_empty() {
                    for &c in u.iter().take(limit) {
                        let v = vm.single_char(c);
                        append(vm, arr, v);
                    }
                } else {
                    let mut start = 0;
                    while n < limit {
                        let end = find(&u, &sep, start);
                        let v = string(vm, &u[start..end.unwrap_or(u.len())]);
                        append(vm, arr, v);
                        n += 1;
                        match end {
                            Some(i) => start = i + sep.len(),
                            None => break,
                        }
                    }
                }
            });
            Ok(arr)
        }
        _ => {
            // take: rooted below; nothing between collects.
            let arr = vm.mu().new_array().v();
            if limit > 0 {
                let v = {
                    let sc = Scope::new(vm);
                    let _held = sc.roots([arr]);
                    this_string(vm, this, &u)
                };
                append(vm, arr, v);
            }
            Ok(arr)
        }
    }
}

/// `v` appended to `arr`, a new array of a builtin's own (plain, its
/// length within its elements).
#[inline]
fn append(vm: &mut Vm, arr: Value, v: Value) {
    let o = Obj::of(arr);
    let len = o.elems_len() as usize;
    if len + 1 > unsafe { Object::elems_cap(o.ptr().cast_const()) } as usize {
        // (`v`, a new string maybe, rooted across the growth.)
        {
            let sc = Scope::new(vm);
            let _held = sc.roots([v]);
            vm.reserve_elems(o, len + 1)
        };
    }
    vm.store_element(o, len, v);
    // SAFETY: within the capacity `reserve_elems` made above.
    unsafe { o.set_elems_len(len as u32 + 1) };
}

/// `this` as a string value (itself if one).
fn this_string(vm: &mut Vm, this: Value, u: &[u16]) -> Value {
    if is_string(this) { this } else { vm.mu().new_string(u).v() }
}

fn string_concat(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let mut u = this_units(this)?.into_owned();
    for &v in a {
        check_string_len(u.len() + string_len(v).unwrap_or(0))?;
        u.extend_from_slice(&units(v));
        check_string_len(u.len())?;
    }
    Ok(vm.mu().new_string(&u).v())
}

pub(crate) fn string_to_string(_: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    if is_string(this) {
        return Ok(this);
    }
    match wrapped(this) {
        Some(s) if is_string(s) => Ok(s),
        _ => Err(Error::type_error("String.prototype.toString called on a non-string")),
    }
}

// ---- Function.prototype.apply ----

/// The arguments `f.apply(that, list)` passes when `list` is a plain
/// array without holes (none for `undefined` or `null`), read without
/// running code: `None` for any other list, which
/// `Function.prototype.apply` itself takes (`array::apply_list`: a hole's
/// element is a prototype's, if one has it).
pub(crate) fn apply_list_fast(list: Value) -> Option<Vec<Value>> {
    plain_list(list, false)
}

/// [`apply_list_fast`]'s list again for the frame a call through it made
/// (`interp::frame_args`): a hole since (the callee's doing) `undefined`.
pub(crate) fn applied_list(list: Value) -> Vec<Value> {
    plain_list(list, true).unwrap_or_default()
}

fn plain_list(list: Value, holes: bool) -> Option<Vec<Value>> {
    if list.is_undefined() || list.is_null() {
        return Some(Vec::new());
    }
    if !list.is_cell() || Obj::of(list).class() != Class::Array {
        return None;
    }
    let o = Obj::of(list);
    if o.flags() & !(crate::object::EXTERNAL | crate::object::PROTOTYPE) != 0 {
        return None;
    }
    let elems = unsafe { Object::elems(o.ptr().cast_const()) };
    if !elems.contains(&Value::EMPTY) {
        return Some(elems.to_vec());
    }
    holes.then(|| elems.iter().map(|&e| if e == Value::EMPTY { Value::UNDEFINED } else { e }).collect())
}

/// `Function.prototype.apply(that, list)`. (A call through it to a
/// bytecode function with a plain array is unwrapped where it is made:
/// `interp::unwrap_apply`.)
fn function_apply(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    if !crate::props::is_callable(this) {
        return Err(Error::type_error("Function.prototype.apply called on a non-function"));
    }
    // A plain array's elements as they are (`String.fromCharCode.apply`
    // of a chunk's 60,000 codes read each through the generic lookup).
    if let Some(list) = apply_list_fast(arg(&a, 1)).filter(|l| l.len() <= crate::array::APPLY_MAX) {
        return vm.call_b(this, arg(&a, 0), &list).map(Fresh::take);
    }
    // (The list rooted while it is made, a getter maybe running; the call
    // takes it onto the VM stack first: see `interp::with_args_on_stack`.)
    // take: given at once to the call, which copies it to the VM stack.
    let list = vm.list_b(arg(&a, 1))?.take();
    vm.call_b(this, arg(&a, 0), &list).map(Fresh::take)
}

/// `Function(p1, …, body)` / `new Function(…)`: the function
/// `(function anonymous(p1, …) { body })` evaluates to, in the global scope.
fn function_ctor(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    dynamic_function(vm, &a, "function")
}

/// `GeneratorFunction(p1, …, body)`: as `Function`'s, a generator.
pub(crate) fn generator_function_ctor(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    dynamic_function(vm, &a, "function*")
}

/// `AsyncGeneratorFunction(p1, …, body)`: an async generator function.
pub(crate) fn async_generator_function_ctor(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    dynamic_function(vm, &a, "async function*")
}

/// `AsyncFunction(p1, …, body)`: as `Function`'s, an async function.
pub(crate) fn async_function_ctor(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    dynamic_function(vm, &a, "async function")
}

/// The function `(<kind> anonymous(p1, …) { body })` evaluates to.
fn dynamic_function(vm: &mut Vm, a: &[Value], kind: &str) -> Result<Value> {
    // (Code units: the source code of a string's, see `lex::Source`.)
    let mut params: Vec<u16> = Vec::new();
    for (k, &p) in a.iter().take(a.len().saturating_sub(1)).enumerate() {
        if k > 0 {
            params.push(b',' as u16);
        }
        params.extend_from_slice(&units(p));
    }
    let body = a.last().map_or(Vec::new(), |&b| units(b).into_owned());
    // The parameters and the body each as such (CreateDynamicFunction
    // parses them apart), not ending the function early.
    let whole = |p: &[u16], b: &[u16]| {
        let mut u: Vec<u16> = format!("({kind} anonymous(").encode_utf16().collect();
        u.extend_from_slice(p);
        u.extend("\n) {\n".encode_utf16());
        u.extend_from_slice(b);
        u.extend("\n})".encode_utf16());
        crate::js::lex::Source::from_units(&u)
    };
    for (p, b) in [(&*params, &[][..]), (&[][..], &*body)] {
        if !crate::js::is_one_function_source(&whole(p, b)) {
            let what = if b.is_empty() { "parameter list" } else { "function body" };
            let e =
                crate::js::compile_script_lazy_source(&whole(p, b)).err().unwrap_or_else(|| format!("invalid {what}"));
            return Err(Error(format!("SyntaxError: {e}"), None, 0));
        }
    }
    run_source_code(vm, &whole(&params, &body)).map(Fresh::take)
}

/// `eval(x)`: `x` itself unless a string, else the value of the script it
/// is, run in the global scope (also when called directly: its `var`s and
/// functions become globals, and it can't see the caller's variables).
fn eval_fn(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let x = arg(&a, 0);
    let Some(u) = string_units(x) else {
        return Ok(x);
    };
    global_eval(vm, u, false).map(Fresh::take)
}

/// Run `source` as an `eval`'s code in the global scope (`strict`: a
/// strict script's own direct `eval`'s), its `var`s and functions made
/// globals first. The code is kept to run again for the same source (see
/// `Vm::eval_cache`).
#[inline(always)]
pub(crate) fn global_eval<'v>(vm: &'v mut Vm, source: &[u16], strict: bool) -> Result<Fresh<'v>> {
    global_eval_raw(vm, source, strict).map(Fresh::new)
}

fn global_eval_raw(vm: &mut Vm, source: &[u16], strict: bool) -> Result<Value> {
    let place = crate::vm::EvalPlace::Global { strict };
    let hash = Vm::eval_hash(source, place);
    match vm.cached_eval(source, place, hash) {
        Some(e) => {
            let (code, globals) = (e.code, e.globals.clone().expect("a global eval's"));
            let annex_b_skipped = vm.global_declarations(&globals, true)?;
            vm.with_exotic_annex_b_skipped(annex_b_skipped, |vm| {
                let g = vm.global_this();
                crate::interp::run_script_with(vm, code, g, true, std::ptr::null_mut())
            })
        }
        None => {
            let units: Box<[u16]> = source.into();
            let src = crate::js::lex::Source::from_units(&units);
            let compile =
                if strict { crate::js::compile_strict_eval_source } else { crate::js::compile_indirect_eval_source };
            let module = compile(&src).map_err(crate::intrinsics::eval_error)?;
            let annex_b_skipped = vm.global_declarations(&module, true)?;
            let globals = crate::asm::Module {
                functions: Vec::new(),
                script: 0,
                declared: module.declared.clone(),
                plain_declared: module.plain_declared.clone(),
                function_names: module.function_names.clone(),
                lexical: Vec::new(),
                constants: Vec::new(),
                annex_b: module.annex_b.clone(),
                annex_b_decls: module.annex_b_decls.clone(),
                // Only the declarations are read from this one.
                eval_upvalues: 0,
            };
            let code = vm.load(module);
            let e = crate::vm::EvalCode {
                source: units,
                place,
                code,
                own_strict: strict,
                declared: std::rc::Rc::new([]),
                plain_declared: std::rc::Rc::new([]),
                function_names: std::rc::Rc::new([]),
                annex_b: std::rc::Rc::new([]),
                annex_b_decls: std::rc::Rc::new([]),
                globals: Some(std::rc::Rc::new(globals)),
                used: 0,
                recent: true,
            };
            let kept = vm.keep_eval(hash, e);
            vm.with_exotic_annex_b_skipped(annex_b_skipped, |vm| {
                let g = vm.global_this();
                crate::interp::run_script_with(vm, code, g, kept, std::ptr::null_mut())
            })
        }
    }
}

/// `$262.evalScript(src)`: `src` run as a script of its own.
fn eval_script(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let x = arg(&a, 0);
    let src = crate::js::lex::Source::from_units(string_units(x).unwrap_or(&[]));
    let module =
        crate::js::compile_script_lazy_source(&src).map_err(|e| Error(format!("SyntaxError: {e}"), None, 0))?;
    let annex_b_skipped = vm.declare_script(&module)?;
    let code = vm.load(module);
    vm.with_exotic_annex_b_skipped(annex_b_skipped, |vm| crate::interp::run_script_at(vm, code))
}

/// `$262.gc()`: a full collection now (`Vm::collect_full_now`).
/// A call of `$262.IsHTMLDDA`, an object with the [[IsHTMLDDA]] internal
/// slot (test262's INTERPRETING.md): `null` with no argument or `""`,
/// as `document.all` gives (and `null` for any other, which nothing
/// tests).
fn host_html_dda(_: &mut Vm, _: Value, _: Args<'_>) -> Result<Value> {
    Ok(Value::NULL)
}

fn host_gc(vm: &mut Vm, _: Value, _: Args<'_>) -> Result<Value> {
    vm.collect_full_now();
    Ok(Value::UNDEFINED)
}

/// `$262.detachArrayBuffer(buffer)`: the buffer loses its bytes (its
/// views see a detached buffer: `collections::view_bytes`).
fn host_detach_array_buffer(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let b = arg(&a, 0);
    if !is_class(b, Class::ArrayBuffer) {
        return Err(Error::type_error("not an ArrayBuffer"));
    }
    crate::typed::detach(vm, Obj::of(b))?;
    Ok(Value::NULL)
}

/// `print(…)`: the arguments' strings, separated by spaces, on a line of
/// standard output. If that fails (full, closed), the line is dropped, as
/// V8's and JavaScriptCore's: `println!` panicked, aborting the process.
fn print_fn(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    use std::io::Write;
    let parts: Vec<String> = a.iter().map(|&v| String::from_utf16_lossy(&units(v))).collect();
    let _ = writeln!(std::io::stdout(), "{}", parts.join(" "));
    Ok(Value::UNDEFINED)
}

/// `String.raw(strings, …subs)`: `strings.raw`'s pieces, the substitutions
/// between them.
fn string_raw(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    // (What the calls below return, held across the next: rooted in `s`,
    // or the code doesn't compile; see `brand`.)
    let s = crate::brand::Scope::new(vm);
    let cooked = vm.to_object_b(arg(&a, 0))?.root(&s);
    // take: given at once to the next call.
    let raw = vm.get_b(cooked.v(), "raw")?.take();
    let raw = vm.to_object_b(raw)?.root(&s);
    let n = vm.length_of_b(raw.v())?;
    let mut out: Vec<u16> = Vec::new();
    let mut i = 0.0;
    while i < n {
        // take: given at once to the next call.
        let piece = vm.get_keyed_b(raw.v(), Value::number(i))?.take();
        push_string(&mut out, vm.to_string_b(piece)?.gc().v())?;
        i += 1.0;
        if i < n && (i as usize) < a.len() {
            push_string(&mut out, vm.to_string_b(a[i as usize])?.gc().v())?;
        }
    }
    Ok(vm.mu().new_string(&out).v())
}

/// `read(file)`: reading files isn't supported.
fn read_fn(_: &mut Vm, _: Value, _: Args<'_>) -> Result<Value> {
    Err(Error::unsupported("read()"))
}

/// Compile script text `text` (the runtime's own) and run it (see
/// `interp::run_script_at`): its completion value.
#[inline(always)]
pub(crate) fn run_source<'v>(vm: &'v mut Vm, text: &str) -> Result<Fresh<'v>> {
    run_source_code(vm, &crate::js::lex::Source::from_text(text))
}

/// [`run_source`] of source code `src`. A syntax error is a `SyntaxError`.
#[inline(always)]
fn run_source_code<'v>(vm: &'v mut Vm, src: &crate::js::lex::Source) -> Result<Fresh<'v>> {
    run_source_code_raw(vm, src).map(Fresh::new)
}

fn run_source_code_raw(vm: &mut Vm, src: &crate::js::lex::Source) -> Result<Value> {
    let module = crate::js::compile_script_lazy_source(src).map_err(crate::intrinsics::eval_error)?;
    let code = vm.load(module);
    crate::interp::run_script_at(vm, code)
}

/// The in-object slots of a bound function's own `length` and `name`,
/// before its hidden ones: the target, `this`, and the bound arguments.
const BOUND_OWN: usize = 2;

/// The most bound arguments a bound function holds in its slots: more are
/// in an array, in the first argument's slot, the second's `EMPTY`.
const BOUND_INLINE: usize = 1024;

/// `f.bind(that, …args)`: a function calling `f` with `this` `that` and
/// `args` before its own (BoundFunctionCreate). A native closure (see
/// `promise::native_closure`) of [`bound_call`], with `f`, `that` and
/// `args` in hidden slots after those of its `length` and `name`, which
/// are properties from the start.
fn function_bind(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    if !crate::props::is_callable(this) {
        return Err(Error::type_error("Bind must be called on a function"));
    }
    let target = Obj::of(this);
    let args = a.get(1..).unwrap_or(&[]);
    // (Held across the `length` and `name` reads, which may run JS: a
    // proxy's `getPrototypeOf` may give one nothing else holds.)
    let sc = Scope::new(vm);
    let proto = sc.root(if crate::host_exotic::is_exotic(vm, target) {
        crate::proxy::get_prototype_of(vm, target)?
    } else {
        target.shape().live().proto
    });
    // Its `length` (what the target's leaves) and `name` ("bound …"): the
    // target's code's, where it has neither as a property of its own
    // making (nor deleted them); as read otherwise.
    let (a_length, a_name) = (vm.a_length, vm.a_name);
    let plain = {
        let s = target.shape().live();
        target.flags() & (crate::object::FN_LENGTH_DELETED | crate::object::FN_NAME_DELETED) == 0
            && s.lookup(a_length).is_none()
            && s.lookup(a_name).is_none()
            && target.class() != Class::Host
            && !crate::host_exotic::is_exotic(vm, target)
    };
    let mut units: Vec<u16> = Vec::with_capacity(32);
    units.extend(b"bound ".iter().map(|&c| c as u16));
    let len = if plain {
        let code = target.code().live();
        if code.name.is_ascii() {
            if !code.name.starts_with('<') {
                units.extend(code.name.bytes().map(u16::from));
            }
        } else {
            units.extend(crate::js::lex::to_units(&code.name));
        }
        (code.length as f64 - args.len() as f64).max(0.0)
    } else {
        // (HasOwnProperty: a proxy's `getOwnPropertyDescriptor` asked.)
        let has_length = crate::proxy::get_own_property(vm, target, crate::vm::Key::Name(a_length))?.is_some();
        let len = if has_length {
            let l = vm.get_atom_b(this, a_length)?;
            match l.peek().as_number() {
                Some(n) if n == f64::INFINITY => n,
                Some(n) if n.is_finite() => (n.trunc() - args.len() as f64).max(0.0),
                _ => 0.0,
            }
        } else {
            0.0
        };
        let name = vm.get_atom_b(this, a_name)?;
        // (Past the longest string: thrown before a long name is read.)
        push_string(&mut units, name.peek())?;
        len
    };
    // (A constructor only if `this` is one.)
    let ctor = crate::intrinsics::is_constructor(this);
    if vm.bound_fns[ctor as usize].is_null() {
        vm.bound_fns[ctor as usize] = vm.native_function("", bound_call, 0, crate::jit::Ty::Any, ctor).ptr();
    }
    let many = args.len() > BOUND_INLINE;
    let nslots = if many { 2 } else { args.len() };
    vm.handle_scope(|vm| {
        // take: rooted in `vm.handles` at once.
        let list = if many { crate::array::new_array_of(vm, a.get(1..).unwrap_or(&[]))?.take() } else { Value::EMPTY };
        vm.handles.push(list);
        // raw: only calls that don't collect follow (allocation, stores, the VM's fields).
        let name = vm.mu().new_string(&units).raw();
        vm.handles.push(name.v());
        let proto = proto.v();
        let full = vm.root_shape(Class::Native, proto, (BOUND_OWN + 2 + nslots) as u32);
        let own = vm.root_shape(Class::Native, proto, BOUND_OWN as u32);
        let o = unsafe { Obj::from_ptr(vm.heap.alloc_object(full.live())) };
        unsafe {
            crate::object::set_shape(o.ptr(), own);
            let template = Obj::from_ptr(vm.bound_fns[ctor as usize]);
            crate::realm::init_native(o.ptr(), template.code(), crate::realm::of_function(template));
            // (`this` and `a` are where a collection updates them: read
            // after the allocations.)
            crate::promise::set_slot(o, BOUND_OWN, this);
            crate::promise::set_slot(o, BOUND_OWN + 1, arg(&a, 0));
            if many {
                crate::promise::set_slot(o, BOUND_OWN + 2, vm.handles[vm.handles.len() - 2]);
                crate::promise::set_slot(o, BOUND_OWN + 3, Value::EMPTY);
            } else {
                for (i, &v) in a.get(1..).unwrap_or(&[]).iter().enumerate() {
                    crate::promise::set_slot(o, BOUND_OWN + 2 + i, v);
                }
            }
        }
        vm.handles.push(object_value(o.ptr()));
        let name = vm.handles[vm.handles.len() - 2];
        vm.add_property_with(o, a_length, Value::number(len), DONT_ENUM | READ_ONLY);
        let o = Obj::of(vm.handles[vm.handles.len() - 1]);
        vm.add_property_with(o, a_name, name, DONT_ENUM | READ_ONLY);
        Ok(vm.handles[vm.handles.len() - 1])
    })
}

/// Whether `o` is a bound function (of any realm).
pub(crate) fn is_bound(o: Obj) -> bool {
    o.class() == Class::Native
        && o.code().live().native.is_some_and(|f| std::ptr::fn_addr_eq(f, bound_call as NativeFn))
}

/// For a call of `f`: if `f` is a bound function with no arguments bound
/// and its target a bytecode function (in the one realm), the target and
/// the bound `this`, which are what the call calls.
pub(crate) unsafe fn unwrap_bound(vm: *const Vm, f: Value) -> Option<(Obj, Value)> {
    unsafe {
        if !f.is_cell() || !is_bound(Obj::of(f)) || Object::inline_cap(as_object(f)) != BOUND_OWN + 2 {
            return None;
        }
        let o = Obj::of(f);
        let target = crate::promise::slot(o, BOUND_OWN);
        (Obj::of(target).class() == Class::Function && (*vm).realms.is_empty())
            .then(|| (Obj::of(target), crate::promise::slot(o, BOUND_OWN + 1)))
    }
}

/// Bound function `o`'s target.
pub(crate) fn bound_target(o: Obj) -> Value {
    crate::promise::slot(o, BOUND_OWN)
}

/// A bound function's call or construction ([[Call]] and [[Construct]] of
/// a bound function exotic object): its target's, with the bound
/// arguments before `args`, and `new.target` the target where it is the
/// bound function.
fn bound_call(vm: &mut Vm, _: Value, args: Args<'_>) -> Result<Value> {
    let o = vm.callee_obj();
    let constructing = vm.constructing;
    let (target, this) = (crate::promise::slot(o, BOUND_OWN), crate::promise::slot(o, BOUND_OWN + 1));
    let bound = Object::inline_cap(o.ptr().cast_const()) - BOUND_OWN - 2;
    let nt = if !constructing {
        Value::EMPTY
    } else if vm.native_new_target.0 == object_value(o.ptr()) {
        std::mem::replace(&mut vm.native_new_target, (Value::EMPTY, Value::EMPTY)).1
    } else {
        target
    };
    let run = |vm: &mut Vm, all: &[Value]| {
        if constructing {
            crate::intrinsics::construct_with(vm, target, all, nt)
        } else {
            vm.call_b(target, this, all).map(Fresh::take)
        }
    };
    if bound == 0 {
        return run(vm, &args);
    }
    // (Copied to the VM stack before any safepoint: see
    // `interp::with_args_on_stack`.)
    if bound == 2 && crate::promise::slot(o, BOUND_OWN + 3) == Value::EMPTY {
        // (Its own array, plain and without holes.)
        let mut all = apply_list_fast(crate::promise::slot(o, BOUND_OWN + 2)).unwrap_or_default();
        all.extend_from_slice(&args);
        return run(vm, &all);
    }
    let slots = (0..bound).map(|i| crate::promise::slot(o, BOUND_OWN + 2 + i));
    let n = bound + args.len();
    let mut few = [Value::UNDEFINED; 8];
    if n <= few.len() {
        few.iter_mut().zip(slots.chain(args.iter().copied())).for_each(|(at, v)| *at = v);
        return run(vm, &few[..n]);
    }
    let all: Vec<Value> = slots.chain(args.iter().copied()).collect();
    run(vm, &all)
}

/// `Function.prototype.toString`: a function's source text, or (a native,
/// a bound function) `function name() { [native code] }`.
pub(crate) fn function_to_string(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    if !crate::props::is_callable(this) {
        return Err(Error::type_error("Function.prototype.toString requires that 'this' be a Function"));
    }
    let o = Obj::of(this);
    if o.class() == Class::Host {
        return Ok(str_value(vm, "function () { [native code] }"));
    }
    let code = o.code().live();
    let bound = is_bound(o);
    if o.class() == Class::Function
        && !bound
        && let Some(u) = code.text_units()
    {
        return Ok(vm.mu().new_string(&u).v());
    }
    let name = if bound { String::new() } else { code.name.clone() };
    Ok(str_value(vm, &format!("function {name}() {{ [native code] }}")))
}

/// A new array of `values`: an `arguments` object.
pub(crate) fn arguments_object(vm: &mut Vm, values: &[Value]) -> Value {
    arguments_object_of(vm, values, std::ptr::null_mut())
}

/// A sloppy function's `arguments` object, its elements mapped to its
/// parameters (see `Vm::mapped_args`): as [`arguments_object_of`]'s, but
/// every element store takes the runtime path. With a shape all of them
/// share (`Vm::mapped_arguments_shape`): a unique one each, and the
/// compiled code relying on the shape it left dropped, took 13% of a
/// function's calls with a direct `eval` (eval.js).
pub(crate) fn mapped_arguments_object(vm: &mut Vm, values: &[Value], callee: Obj) -> Value {
    let o = arguments_object_of(vm, values, callee.ptr());
    let s = Obj::of(o).shape();
    if s == vm.arguments_shape {
        if vm.mapped_arguments_shape.is_null() {
            vm.mapped_arguments_shape = vm.no_elements_copy(s);
        }
        crate::object::set_shape(as_object(o), vm.mapped_arguments_shape);
    } else {
        vm.slow_elements(Obj::of(o));
    }
    o
}

/// An `arguments` object of function `callee` (null: unknown, as strict
/// code's): an ordinary object with the values as elements, `length`,
/// `callee` (the function, or for one strict or with non-simple
/// parameters the %ThrowTypeError% accessor: FunctionDeclarationInstantiation
/// makes it with CreateUnmappedArgumentsObject), `@@iterator`, and the
/// hidden mark `Object.prototype.toString` knows it by.
pub(crate) fn arguments_object_of(vm: &mut Vm, values: &[Value], callee: *mut Object) -> Value {
    let unmapped = callee.is_null() || {
        let code = unsafe { Obj::from_ptr(callee) }.code().live();
        code.strict || !code.simple_parameters
    };
    if !unmapped {
        // The common case: one shape (its elements of any type from the
        // start, so `arguments.length` stays monomorphic), its slots and
        // elements stored.
        if vm.arguments_shape.is_null() {
            let op = object_value(vm.object_prototype);
            let mut s = vm.root_shape(Class::Plain, op, 4);
            let a_iter = vm.a_sym_iterator;
            let mark = vm.intern_name(ARGUMENTS_MARK);
            let a_callee = vm.intern_name("callee");
            for a in [vm.a_length, a_iter, mark, a_callee] {
                s = vm.transition_with(s, a, DONT_ENUM);
            }
            vm.arguments_shape = vm.elements_transition(s, crate::object::FieldType::Any);
        }
        let o = unsafe { Obj::from_ptr(vm.heap.alloc_object(vm.arguments_shape.live())) };
        let values_fn = vm.symbol_roots.get(crate::symbol::Root::ArrayValues as usize).copied();
        vm.store_field(o, 0, Value::from_i32(values.len() as i32));
        vm.store_field(o, 1, values_fn.map_or(Value::UNDEFINED, |f| object_value(f.ptr())));
        vm.store_field(o, 2, Value::TRUE);
        vm.store_field(o, 3, object_value(callee));
        // Its elements, of any type, copied in at once (the object is
        // young: no barrier for them).
        if !values.is_empty() {
            unsafe {
                let e = vm.heap.alloc_values_from(values.len(), values.len());
                #[expect(clippy::disallowed_methods, reason = "into a new cell: young, which the marker skips")]
                std::ptr::copy_nonoverlapping(values.as_ptr(), e, values.len());
                crate::heap::store_young(o.ptr().cast(), &(*o.ptr()).elems, e);
                o.set_elems_len(values.len() as u32);
            }
        }
        return object_value(o.ptr());
    }
    // A strict function's: the shape and immutable `callee` accessor of
    // the first one. Its other slots are stored anew: the first object
    // is visible to user code, which may change its `length` or
    // iterator, or delete them (its slots then moved).
    if vm.strict_arguments_callee.is_cell() {
        unsafe {
            let s = vm.strict_arguments_shape;
            crate::object::mark_shape(s);
            let o = Obj::from_ptr(vm.heap.alloc_object(s.live()));
            vm.store_field(o, 0, Value::from_i32(values.len() as i32));
            let values_fn = vm.symbol_roots.get(crate::symbol::Root::ArrayValues as usize).copied();
            vm.store_field(o, 1, values_fn.map_or(Value::UNDEFINED, |f| object_value(f.ptr())));
            vm.store_field(o, 2, Value::TRUE);
            vm.store_field(o, 3, vm.strict_arguments_callee);
            if !values.is_empty() {
                let e = vm.heap.alloc_values_from(values.len(), values.len());
                #[expect(clippy::disallowed_methods, reason = "into a new cell: young, which the marker skips")]
                std::ptr::copy_nonoverlapping(values.as_ptr(), e, values.len());
                crate::heap::store_young(o.ptr().cast(), &(*o.ptr()).elems, e);
                o.set_elems_len(values.len() as u32);
            }
            return object_value(o.ptr());
        }
    }
    let op = object_value(vm.object_prototype);
    // raw: only allocation and stores into it follow: nothing collects.
    let o = vm.mu().new_plain(op).raw_obj();
    let a_length = vm.a_length;
    vm.add_property_with(o.v(), a_length, Value::from_i32(values.len() as i32), DONT_ENUM);
    let a_iter = vm.a_sym_iterator;
    let values_fn = vm.symbol_roots.get(crate::symbol::Root::ArrayValues as usize).copied();
    if let Some(f) = values_fn {
        vm.add_property_with(o.v(), a_iter, object_value(f.ptr()), DONT_ENUM);
    }
    let mark = vm.intern_name(ARGUMENTS_MARK);
    vm.add_property_with(o.v(), mark, Value::TRUE, DONT_ENUM);
    let a_callee = vm.intern_name("callee");
    let thrower = vm.throw_type_error_fn();
    let d = crate::props::Desc {
        get: Some(thrower),
        set: Some(thrower),
        enumerable: Some(false),
        configurable: Some(false),
        ..Default::default()
    };
    let _ = vm.define_own_property(o.v(), crate::vm::Key::Name(a_callee), &d);
    let ov = object_value(o.v().ptr());
    // Defined, not set: a prototype's setter for an index isn't called.
    for (i, &v) in values.iter().enumerate() {
        let _ = vm.create_data_property(ov, crate::vm::Key::Index(i as u32), v);
    }
    // The first strict one gives the next ones its `callee` accessor pair
    // (kept, not the object: user code may delete its other properties,
    // which moves its slots). Its own shape is unique, `callee` defined
    // on it: the next ones get one of transitions, with the same keys and
    // attributes, shared.
    let t = o.v().shape().live();
    if !t.dictionary && t.keys() == [a_length, a_iter, mark, a_callee] {
        let mut s = vm.root_shape(Class::Plain, op, 4);
        for k in 0..4 {
            s = vm.transition_with(s, t.keys()[k], t.attrs()[k]);
        }
        let e = vm.elements_transition(s, crate::object::FieldType::Any);
        // (Both realm fields: the pair a root, the shape kept by
        // `Vm::fixed_shapes`.)
        if (0..4).all(|k| e.live().location(k) == t.location(k)) {
            vm.strict_arguments_shape = e;
            vm.strict_arguments_callee = o.v().slot_value(t.location(3));
        }
    }
    ov
}

/// The hidden property marking `arguments` objects (a symbol atom no
/// symbol has: no enumeration lists it).
pub(crate) const ARGUMENTS_MARK: &str = "\u{FDD0}arguments";

// ---- Number and Object ----

fn np_of(vm: &Vm) -> Obj {
    vm.number_prototype_obj()
}

/// `Number(v)`: ToNumber (0 without an argument).
fn number_fn(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let construct = vm.is_construct();
    let n = match a.first() {
        None => Value::from_i32(0),
        Some(&v) if v.is_number() => v,
        // (ToNumeric: a BigInt's value.)
        Some(&v) => {
            let p = crate::interp::to_numeric(v);
            if crate::bigint::is_bigint(p) { num(crate::bigint::big_of(p).to_f64()) } else { p }
        }
    };
    Ok(if construct { vm.mu().new_wrapper(n).v() } else { n })
}

fn boolean_fn(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let construct = vm.is_construct();
    let b = Value::from_bool(crate::interp::to_boolean(arg(&a, 0)));
    Ok(if construct { vm.mu().new_wrapper(b).v() } else { b })
}

fn this_boolean(this: Value) -> Result<bool> {
    let b = wrapped(this).filter(|v| v.is_bool()).unwrap_or(this);
    if b.is_bool() {
        Ok(b == Value::TRUE)
    } else {
        Err(Error::type_error("Boolean.prototype method called on a non-boolean"))
    }
}

pub(crate) fn boolean_to_string(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let b = this_boolean(this)?;
    Ok(str_value(vm, if b { "true" } else { "false" }))
}

pub(crate) fn boolean_value_of(_: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    Ok(Value::from_bool(this_boolean(this)?))
}

/// `Object.create(proto)`: a plain object with prototype `proto` (an
/// object or `null`). (No property descriptors yet.)
fn number_to_exponential(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let n = wrapped(this).filter(|v| v.is_number()).unwrap_or(this);
    let Some(x) = n.as_number() else {
        return Err(Error::type_error("Number.prototype.toExponential called on a non-number"));
    };
    // (The digits converted first, then the value's finiteness.)
    let digits = match a.first() {
        Some(d) if !d.is_undefined() => {
            let f = to_number(*d);
            if vm.conv_thrown {
                return Err(vm.take_conv_error());
            }
            Some(if f.is_nan() { 0.0 } else { f.trunc() })
        }
        _ => None,
    };
    if !x.is_finite() {
        return Ok(str_value(vm, &number_to_string(x)));
    }
    let sign = if x < 0.0 { "-" } else { "" };
    let s = match digits {
        Some(f) => {
            if !(0.0..=100.0).contains(&f) {
                return Err(Error::range_error("toExponential() argument must be between 0 and 100"));
            }
            let f = f as usize;
            if x == 0.0 {
                if f == 0 { "0e0".to_string() } else { format!("0.{}e0", "0".repeat(f)) }
            } else {
                // `f + 1` digits, rounded half up.
                let (n, e) = crate::vm::significant(x.abs(), f + 1);
                let m = if f == 0 { n.clone() } else { format!("{}.{}", &n[..1], &n[1..]) };
                format!("{sign}{m}e{e}")
            }
        }
        None if x == 0.0 => "0e0".to_string(),
        None => format!("{x:e}"),
    };
    // Rust's `1.5e3` / `1.5e-3`: JavaScript's `1.5e+3` / `1.5e-3`.
    let s = match s.split_once('e') {
        Some((m, e)) if !e.starts_with('-') => format!("{m}e+{e}"),
        _ => s,
    };
    Ok(str_value(vm, &s))
}

/// `Number.prototype.toLocaleString()`: as `toString()`.
fn number_to_locale_string(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let n = wrapped(this).filter(|v| v.is_number()).unwrap_or(this);
    let Some(x) = n.as_number() else {
        return Err(Error::type_error("Number.prototype.toLocaleString called on a non-number"));
    };
    Ok(str_value(vm, &number_to_string(x)))
}

// ---- What ToPrimitive calls ----

/// `Object.prototype.toString` (§20.1.3.6): `[object Array]`, `[object
/// Object]`, …. The builtinTag comes from internal slots only, then
/// `@@toStringTag` replaces it if a string.
pub(crate) fn object_to_string(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let primitive_tag = |v: Value| {
        if v.is_bool() {
            "Boolean"
        } else if v.is_number() {
            "Number"
        } else if crate::vm::string_len(v).is_some() {
            "String"
        } else {
            // (A bigint's or a symbol's wrapper.)
            "Object"
        }
    };
    let tag =
        if this.is_undefined() {
            "Undefined"
        } else if this.is_null() {
            "Null"
        } else if this.is_cell() {
            let o = Obj::of(this);
            match o.class() {
                Class::Array => "Array",
                Class::Native if vm.proxies_exist && crate::proxy::is_proxy(vm, o) => {
                    if crate::proxy::is_array(vm, this)? { "Array" } else { "Function" }
                }
                Class::Function | Class::Native => "Function",
                Class::String => "String",
                Class::Date => "Date",
                Class::RegExp => "RegExp",
                Class::Wrapper => primitive_tag(wrapped(this).unwrap()),
                Class::Plain if o.flags() & crate::object::ERROR != 0 => "Error",
                Class::Plain
                    if {
                        let mark = vm.intern_name(ARGUMENTS_MARK);
                        vm.own_property(o, crate::vm::Key::Name(mark)).is_some()
                    } =>
                {
                    "Arguments"
                }
                // (Map, Set, Promise, a symbol… have no builtinTag of their
                // own, §20.1.3.6 steps 5-14: their prototype's
                // @@toStringTag names them, and with it deleted they are
                // `[object Object]`.)
                // (A proxy of an array, or a host exotic object answering is_array.)
                Class::Proxy | Class::Host if crate::proxy::is_array(vm, this)? => "Array",
                Class::Host if crate::host_exotic::is_callable_host(o) => "Function",
                _ => "Object",
            }
        } else {
            primitive_tag(this)
        };
    // `@@toStringTag`, if a string: read off ToObject(this), so a
    // primitive's comes from its prototype with the wrapper as receiver.
    if !this.is_undefined()
        && !this.is_null()
        && let o = object_value(vm.to_obj_b(this)?.take().ptr())
        // (A primitive's new wrapper, the receiver of a proxy's trap on
        // its prototype chain: rooted.)
        && let Some(t) = {
        let sc = Scope::new(vm);
        let _held = sc.roots([o]);
        crate::symbol::tag_of(vm, o)
    }? {
        let mut u: Vec<u16> = "[object ".encode_utf16().collect();
        u.extend_from_slice(&t);
        u.push(b']' as u16);
        return Ok(vm.mu().new_string(&u).v());
    }
    Ok(str_value(vm, &format!("[object {tag}]")))
}

pub(crate) fn object_value_of(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    Ok(object_value(vm.to_obj_b(this)?.take().ptr()))
}

pub(crate) fn number_value_of(_: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let n = wrapped(this).filter(|v| v.is_number()).unwrap_or(this);
    if n.is_number() { Ok(n) } else { Err(Error::type_error("Number.prototype.valueOf called on a non-number")) }
}

// ---- Math ----

fn math_arg(a: &[Value], i: usize) -> f64 {
    a.get(i).map_or(f64::NAN, |&v| to_number(v))
}
pub(crate) fn math_tan(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    Ok(num(crate::math::tan(math_arg(&a, 0))))
}
pub(crate) fn math_atan(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    Ok(num(crate::math::atan(math_arg(&a, 0))))
}
pub(crate) fn math_atan2(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    Ok(num(crate::math::atan2(math_arg(&a, 0), math_arg(&a, 1))))
}
pub(crate) fn math_asin(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    Ok(num(crate::math::asin(math_arg(&a, 0))))
}
pub(crate) fn math_acos(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    Ok(num(crate::math::acos(math_arg(&a, 0))))
}
pub(crate) fn math_cbrt(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    Ok(num(crate::math::cbrt(math_arg(&a, 0))))
}
pub(crate) fn math_clz32(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    Ok(Value::from_i32((crate::interp::to_int32(math_arg(&a, 0)) as u32).leading_zeros() as i32))
}
pub(crate) fn math_cosh(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    Ok(num(crate::math::cosh(math_arg(&a, 0))))
}
pub(crate) fn math_sinh(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    Ok(num(crate::math::sinh(math_arg(&a, 0))))
}
pub(crate) fn math_tanh(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    Ok(num(crate::math::tanh(math_arg(&a, 0))))
}
pub(crate) fn math_acosh(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    Ok(num(crate::math::acosh(math_arg(&a, 0))))
}
pub(crate) fn math_asinh(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    Ok(num(crate::math::asinh(math_arg(&a, 0))))
}
pub(crate) fn math_atanh(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    Ok(num(crate::math::atanh(math_arg(&a, 0))))
}
pub(crate) fn math_expm1(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    Ok(num(crate::math::expm1(math_arg(&a, 0))))
}
pub(crate) fn math_log1p(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    Ok(num(crate::math::log1p(math_arg(&a, 0))))
}
pub(crate) fn math_log2(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    Ok(num(crate::math::log2(math_arg(&a, 0))))
}
pub(crate) fn math_log10(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    Ok(num(crate::math::log10(math_arg(&a, 0))))
}
pub(crate) fn math_sign(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let x = math_arg(&a, 0);
    Ok(num(if x.is_nan() || x == 0.0 { x } else { x.signum() }))
}
pub(crate) fn math_trunc(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    Ok(num(math_arg(&a, 0).trunc()))
}
pub(crate) fn math_fround(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    Ok(num(math_arg(&a, 0) as f32 as f64))
}
fn math_f16round(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    Ok(num(crate::math::f16_value(crate::math::f16_bits(math_arg(&a, 0)))))
}
/// `Math.hypot(…values)`: every argument coerced first; infinity wins
/// over NaN. V8's way, so its results bit for bit: the absolute values
/// scaled by the largest, their squares summed with Kahan's compensation.
pub(crate) fn math_hypot(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    // (A few values on the stack.)
    let mut small = [0.0f64; 8];
    let mut big = Vec::new();
    let abs: &mut [f64] = if a.len() <= small.len() {
        &mut small[..a.len()]
    } else {
        big.resize(a.len(), 0.0);
        &mut big
    };
    let (mut max, mut nan) = (0.0f64, false);
    for (i, slot) in abs.iter_mut().enumerate() {
        let x = math_arg(&a, i);
        // (No more conversions after one throws.)
        if vm.conv_failed() {
            return Err(vm.take_conv_error());
        }
        nan |= x.is_nan();
        *slot = x.abs();
        max = max.max(*slot);
    }
    if max == f64::INFINITY {
        return Ok(num(f64::INFINITY));
    }
    if nan {
        return Ok(num(f64::NAN));
    }
    if max == 0.0 {
        return Ok(num(0.0));
    }
    let (mut sum, mut compensation) = (0.0f64, 0.0f64);
    for &x in abs.iter() {
        let n = x / max;
        let summand = n * n - compensation;
        let preliminary = sum + summand;
        compensation = (preliminary - sum) - summand;
        sum = preliminary;
    }
    Ok(num(sum.sqrt() * max))
}
/// `Math.sumPrecise(items)`: the exact sum of the numbers `items` yields,
/// rounded once. Anything else than a number is a TypeError (the iterator
/// closed); no number at all, or only -0s, is -0.
fn math_sum_precise(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let (mut sum, mut any_finite) = (ExactSum::default(), false);
    let (mut nan, mut plus_inf, mut minus_inf) = (false, false, false);
    crate::symbol::iterate(vm, arg(&a, 0), |_, v| {
        let Some(x) = v.as_number() else {
            return Err(Error::type_error("Math.sumPrecise: an item is not a number"));
        };
        if x.is_nan() {
            nan = true;
        } else if x == f64::INFINITY {
            plus_inf = true;
        } else if x == f64::NEG_INFINITY {
            minus_inf = true;
        } else if !(x == 0.0 && x.is_sign_negative()) {
            any_finite = true;
            sum.add(x);
        }
        Ok(())
    })?;
    Ok(num(if nan || (plus_inf && minus_inf) {
        f64::NAN
    } else if plus_inf {
        f64::INFINITY
    } else if minus_inf {
        f64::NEG_INFINITY
    } else if !any_finite {
        -0.0
    } else {
        sum.round()
    }))
}

/// An exact sum of finite doubles: a two's complement integer counting
/// 2^-1074, the least subnormal. A double is at most 2^1024 = 2^2098 of
/// those, so 34 limbs (2176 bits) hold any sum of up to 2^53 of them.
struct ExactSum([u64; 34]);

impl Default for ExactSum {
    fn default() -> Self {
        ExactSum([0; 34])
    }
}

impl ExactSum {
    fn add(&mut self, x: f64) {
        let bits = x.to_bits();
        let exp = ((bits >> 52) & 0x7FF) as usize;
        let frac = bits & ((1 << 52) - 1);
        // `x` = `m` * 2^(`shift` - 1074).
        let (m, shift) = if exp == 0 { (frac, 0) } else { (frac | 1 << 52, exp - 1) };
        let (limb, at) = (shift / 64, shift % 64);
        let wide = (m as u128) << at;
        // The addend, in two's complement when negative.
        let mut addend = [0u64; 34];
        addend[limb] = wide as u64;
        if limb + 1 < addend.len() {
            addend[limb + 1] = (wide >> 64) as u64;
        }
        if x < 0.0 {
            let mut carry = 1u64;
            for l in addend.iter_mut() {
                let (r, c) = (!*l).overflowing_add(carry);
                *l = r;
                carry = c as u64;
            }
        }
        // (A carry out of the top limb wraps, as two's complement does.)
        let mut carry = false;
        for (l, a) in self.0.iter_mut().zip(addend) {
            let (r, c1) = l.overflowing_add(a);
            let (r, c2) = r.overflowing_add(carry as u64);
            *l = r;
            carry = c1 || c2;
        }
    }

    /// The sum as the nearest double (ties to even; +0 if exactly zero).
    fn round(&self) -> f64 {
        let negative = self.0[self.0.len() - 1] >> 63 != 0;
        let mut mag = self.0;
        if negative {
            let mut carry = 1u64;
            for limb in mag.iter_mut() {
                let (r, c) = (!*limb).overflowing_add(carry);
                *limb = r;
                carry = c as u64;
            }
        }
        let Some(top) = mag.iter().rposition(|&l| l != 0) else {
            return 0.0;
        };
        let p = top * 64 + 63 - mag[top].leading_zeros() as usize;
        let bit = |i: usize| mag[i / 64] >> (i % 64) & 1 != 0;
        let d = if p < 53 {
            // Exact: fewer bits than a double's significand.
            mag[0] as f64 * 5e-324
        } else {
            let shift = p - 52;
            let mut m = 0u64;
            for i in 0..53 {
                m |= (bit(shift + i) as u64) << i;
            }
            let half = bit(shift - 1);
            let sticky = (0..shift - 1).any(&bit);
            let mut e = shift;
            if half && (sticky || m & 1 != 0) {
                m += 1;
                if m == 1 << 53 {
                    m >>= 1;
                    e += 1;
                }
            }
            // The leading bit's exponent: (`e` + 52) - 1074.
            let exp = e as i64 + 52 - 1074;
            if exp > 1023 { f64::INFINITY } else { f64::from_bits(((exp + 1023) as u64) << 52 | (m & ((1 << 52) - 1))) }
        };
        if negative { -d } else { d }
    }
}

pub(crate) fn math_imul(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let x = crate::interp::to_int32(math_arg(&a, 0));
    let y = crate::interp::to_int32(math_arg(&a, 1));
    Ok(Value::from_i32(x.wrapping_mul(y)))
}

// ---- Numbers from strings ----

/// `parseInt(s, radix)`: the longest prefix of digits in `radix` (2 to 36;
/// 0 or missing: 10, or 16 after `0x`), after whitespace and a sign.
fn parse_int(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let v = arg(&a, 0);
    // ToString of the input, then ToInt32 of the radix (§19.2.5 steps 1
    // and 6), each one's exception thrown before the next runs.
    let radix_of = |vm: &mut Vm| -> Result<i32> {
        let r = a.get(1).map_or(0, |&r| crate::interp::to_int32(to_number(r)));
        if vm.conv_failed() { Err(vm.take_conv_error()) } else { Ok(r) }
    };
    // An int32 in radix 10 is itself (box2d's `parseInt(count)`): its
    // string, which runs no code, can wait for the radix.
    let (u, radix) = if v.is_int32() {
        let radix = radix_of(vm)?;
        if matches!(radix, 0 | 10) {
            return Ok(v);
        }
        (units(v), radix)
    } else {
        let u = units(v);
        if vm.conv_failed() {
            return Err(vm.take_conv_error());
        }
        (u, radix_of(vm)?)
    };
    let mut i = u.iter().position(|&c| !is_space(c)).unwrap_or(u.len());
    let mut neg = false;
    if i < u.len() && (u[i] == b'-' as u16 || u[i] == b'+' as u16) {
        neg = u[i] == b'-' as u16;
        i += 1;
    }
    let mut radix = radix as u32;
    let hex_prefix = i + 1 < u.len() && u[i] == b'0' as u16 && (u[i + 1] | 0x20) == b'x' as u16;
    if radix == 0 {
        radix = 10;
        if hex_prefix {
            radix = 16;
            i += 2;
        }
    } else if radix == 16 {
        if hex_prefix {
            i += 2;
        }
    } else if !(2..=36).contains(&radix) {
        return Ok(Value::from_f64(f64::NAN));
    }
    let digit = |c: u16| char::from_u32(c as u32).and_then(|c| c.to_digit(radix));
    let start = i;
    while i < u.len() && digit(u[i]).is_some() {
        i += 1;
    }
    if i == start {
        return Ok(Value::from_f64(f64::NAN));
    }
    // (Rounded once for a power-of-two radix: see `integer_of_digits`.)
    let mut x = crate::math::integer_of_digits(u[start..i].iter().filter_map(|&c| digit(c)), radix);
    // Decimal digits past 2^53: the nearest double, as the string says.
    if radix == 10 && x >= 9007199254740992.0 {
        let s = String::from_utf16_lossy(&u[start..i]);
        x = s.parse().unwrap_or(x);
    }
    Ok(num(if neg { -x } else { x }))
}

/// `parseFloat(s)`: the longest prefix that is a decimal literal (or
/// `Infinity`), after whitespace.
fn parse_float(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let v = arg(&a, 0);
    // (Its string: -0's is "0".)
    if v.is_number() {
        return Ok(if v.as_number() == Some(0.0) { Value::from_i32(0) } else { v });
    }
    let u = units(v);
    let s = String::from_utf16_lossy(&u);
    let t = s.trim_start_matches(|c: char| c.len_utf16() == 1 && is_space(c as u16));
    let b = t.as_bytes();
    let mut i = 0;
    if i < b.len() && matches!(b[i], b'+' | b'-') {
        i += 1;
    }
    if t[i..].starts_with("Infinity") {
        return Ok(Value::from_f64(if b.first() == Some(&b'-') { f64::NEG_INFINITY } else { f64::INFINITY }));
    }
    let digits = |i: &mut usize| {
        let s = *i;
        while *i < b.len() && b[*i].is_ascii_digit() {
            *i += 1;
        }
        *i - s
    };
    let mut n = digits(&mut i);
    if i < b.len() && b[i] == b'.' {
        let dot = i;
        i += 1;
        let f = digits(&mut i);
        if n == 0 && f == 0 {
            i = dot;
        }
        n += f;
    }
    if n == 0 {
        return Ok(Value::from_f64(f64::NAN));
    }
    if i < b.len() && (b[i] | 0x20) == b'e' {
        let mut j = i + 1;
        if j < b.len() && matches!(b[j], b'+' | b'-') {
            j += 1;
        }
        if digits(&mut j) > 0 {
            i = j;
        }
    }
    Ok(num(t[..i].parse::<f64>().unwrap_or(f64::NAN)))
}

// ---- escape, unescape, URIs ----

const HEX: &[u8; 16] = b"0123456789ABCDEF";

fn escape_fn(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let u = units(arg(&a, 0)).into_owned();
    let mut out = Vec::new();
    for c in u {
        let keep = c < 128 && (c as u8).is_ascii_alphanumeric() || b"@*_+-./".contains(&(c as u8)) && c < 128;
        if keep {
            out.push(c);
        } else if c < 256 {
            out.extend([b'%' as u16, HEX[(c >> 4) as usize] as u16, HEX[(c & 15) as usize] as u16]);
        } else {
            out.extend(['%', 'u'].iter().map(|&c| c as u16));
            for k in (0..4).rev() {
                out.push(HEX[((c >> (4 * k)) & 15) as usize] as u16);
            }
            // (An escape is up to 6 units of one: checked as it grows.)
            check_string_len(out.len())?;
        }
    }
    vm.try_new_string(&out)
}

fn hex_digits(u: &[u16]) -> Option<u16> {
    let s = String::from_utf16(u).ok()?;
    u16::from_str_radix(&s, 16).ok().filter(|_| s.chars().all(|c| c.is_ascii_hexdigit()))
}

fn unescape_fn(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let u = units(arg(&a, 0)).into_owned();
    let mut out = Vec::new();
    let mut i = 0;
    while i < u.len() {
        if u[i] == b'%' as u16 {
            if u.get(i + 1) == Some(&(b'u' as u16))
                && let Some(c) = u.get(i + 2..i + 6).and_then(hex_digits)
            {
                out.push(c);
                i += 6;
                continue;
            }
            if let Some(c) = u.get(i + 1..i + 3).and_then(hex_digits) {
                out.push(c);
                i += 3;
                continue;
            }
        }
        out.push(u[i]);
        i += 1;
    }
    Ok(vm.mu().new_string(&out).v())
}

/// `encodeURI…`: UTF-8 bytes as `%XX`, but for `keep`'s characters.
fn encode(vm: &mut Vm, a: &[Value], keep: &[u8]) -> Result<Value> {
    let v = arg(a, 0);
    let u = units(v);
    // The ASCII units that stay as they are.
    let mut plain = [false; 128];
    for c in 0..128u8 {
        plain[c as usize] = c.is_ascii_alphanumeric() || keep.contains(&c);
    }
    let escaped = |c: u16| c >= 128 || !plain[c as usize];
    // Nothing to escape (a key, a file's name): the string itself.
    let Some(first) = u.iter().position(|&c| escaped(c)) else {
        return Ok(if is_string(v) { v } else { vm.mu().new_string(&u).v() });
    };
    let mut out = Vec::with_capacity(u.len() + 16);
    out.extend_from_slice(&u[..first]);
    let mut i = first;
    while i < u.len() {
        // (The runs between escapes copied whole.)
        let run = u[i..].iter().position(|&c| escaped(c)).unwrap_or(u.len() - i);
        out.extend_from_slice(&u[i..i + run]);
        i += run;
        if i == u.len() {
            break;
        }
        let c = match char::decode_utf16(u[i..].iter().copied()).next() {
            Some(Ok(c)) => c,
            _ => return Err(Error(String::from("URIError: URI malformed"), None, 0)),
        };
        i += c.len_utf16();
        let mut b = [0u8; 4];
        for &byte in c.encode_utf8(&mut b).as_bytes() {
            out.extend([b'%' as u16, HEX[(byte >> 4) as usize] as u16, HEX[(byte & 15) as usize] as u16]);
        }
        // (Up to 12 units of one: checked as it grows.)
        check_string_len(out.len())?;
    }
    vm.try_new_string(&out)
}

fn encode_uri_component(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    encode(vm, &a, b"-_.!~*'()")
}

fn encode_uri(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    encode(vm, &a, b"-_.!~*'();/?:@&=+$,#")
}

/// `decodeURI…`: `%XX` UTF-8 sequences decoded, but those of `reserved`'s
/// characters.
fn decode(vm: &mut Vm, a: &[Value], reserved: &[u8]) -> Result<Value> {
    let malformed = || Error(String::from("URIError: URI malformed"), None, 0);
    let u = units(arg(a, 0)).into_owned();
    let mut out = Vec::new();
    let mut i = 0;
    while i < u.len() {
        if u[i] != b'%' as u16 {
            out.push(u[i]);
            i += 1;
            continue;
        }
        let byte = |i: usize| u.get(i + 1..i + 3).and_then(hex_digits).map(|b| b as u8);
        let b0 = byte(i).ok_or_else(malformed)?;
        if b0 < 0x80 {
            if reserved.contains(&b0) {
                out.extend_from_slice(&u[i..i + 3]);
            } else {
                out.push(b0 as u16);
            }
            i += 3;
            continue;
        }
        let n = match b0 {
            0xC0..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF7 => 4,
            _ => return Err(malformed()),
        };
        let mut bytes = vec![b0];
        for k in 1..n {
            if u.get(i + 3 * k) != Some(&(b'%' as u16)) {
                return Err(malformed());
            }
            bytes.push(byte(i + 3 * k).ok_or_else(malformed)?);
        }
        let s = std::str::from_utf8(&bytes).map_err(|_| malformed())?;
        out.extend(s.encode_utf16());
        i += 3 * n;
    }
    Ok(vm.mu().new_string(&out).v())
}

fn decode_uri_component(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    decode(vm, &a, b"")
}

fn decode_uri(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    decode(vm, &a, b";/?:@&=+$,#")
}

/// `%ThrowTypeError%`.
fn throw_type_error(_: &mut Vm, _: Value, _: Args<'_>) -> Result<Value> {
    Err(Error::type_error(
        "'caller', 'callee', and 'arguments' properties may not be accessed on strict mode functions or the arguments objects for calls to them",
    ))
}

/// Whether `pair` is `Function.prototype`'s `caller` accessor and `this`
/// a sloppy ordinary function: the legacy `f.caller` of the functions
/// that may have one.
///
/// ECMA-262's 17.1 (Forbidden Extensions) lets an implementation give a
/// non-strict function a `caller` that is never a strict function, and
/// test262 requires `Function.prototype`'s `caller` and `arguments`
/// accessors, its 10.2.4 AddRestrictedFunctionProperties, to be
/// %ThrowTypeError%. The engines follow the proposal "Legacy reflection
/// features for functions" (claudepache/es-legacy-function-reflection on
/// GitHub): a `caller` getter on `Function.prototype` for the functions it
/// allows (non-strict, with a [[Construct]], of the realm: here an
/// ordinary function whose `Function.prototype` is this realm's), which
/// throws for the others, and a setter that does nothing. So `f.caller`
/// gets and sets as theirs do, while the accessors stay %ThrowTypeError%
/// for every other receiver, and when called themselves. (Not
/// `f.arguments`, which still throws: the arguments a frame was called
/// with stay in its caller's registers only until compiled code that
/// inlined it exits, see `jit::materialize`, and a frame doesn't say
/// whether it was.)
///
/// (By its pair, for the paths that found the accessor in a slot:
/// `Vm::call_getter` and `Vm::call_setter`. The others found it as an own
/// property: [`legacy_caller_at`].)
#[cold]
#[inline(never)]
pub(crate) fn legacy_caller_of(vm: &mut Vm, pair: Value, this: Value) -> bool {
    if !legacy_caller_allowed(vm, this) {
        return false;
    }
    let fp = vm.function_prototype_obj();
    let a = vm.intern_name("caller");
    fp.shape().live().lookup(a).is_some_and(|slot| vm.is_accessor(fp, slot) && fp.field(slot) == pair)
}

/// [`legacy_caller_of`] for an accessor found as `holder`'s own property
/// `key`: through `Vm::call_getter_at` and `Vm::call_setter_at`, the
/// [[Get]] and [[Set]] that read descriptors (`Reflect.get`,
/// `Reflect.set`, `super.caller`, a proxy's target's).
#[cold]
#[inline(never)]
pub(crate) fn legacy_caller_at(vm: &mut Vm, holder: Obj, key: crate::vm::Key, this: Value) -> bool {
    legacy_caller_allowed(vm, this)
        && holder == vm.function_prototype_obj()
        && key == crate::vm::Key::Name(vm.intern_name("caller"))
}

/// Whether `this` is a function that may have a legacy `caller`: an
/// ordinary sloppy function of the current realm, the accessor's (see
/// [`legacy_caller_of`]; the proposal's
/// IsAllowedReceiverFunctionForCallerAndArguments, step 3).
fn legacy_caller_allowed(vm: &Vm, this: Value) -> bool {
    if !crate::props::is_object(this) {
        return false;
    }
    let f = Obj::of(this);
    if f.class() != Class::Function {
        return false;
    }
    // (Kind 0: an ordinary function, not an arrow, a method, a class, a
    // generator nor an async function.)
    let code = f.code().live();
    !code.strict && code.kind == 0 && in_current_realm(vm, code)
}

/// Whether code `code` is the current realm's.
fn in_current_realm(vm: &Vm, code: &crate::vm::Code) -> bool {
    vm.realms_empty() || code.realm == vm.realm
}

/// `f.caller` of a function [`legacy_caller_of`] allows: the function that
/// called its innermost frame running (through a native's call too, as
/// the engines do), if non-strict and neither a generator nor an async
/// function, and of the current realm (the proposal's get
/// Function.prototype.caller, steps 12 and 13); else null. Null too where
/// the frames can't tell, which 17.1
/// allows: a frame compiled code called, or a read of `f.caller` from
/// compiled code (see `interp::active_frame_of`).
#[cold]
#[inline(never)]
pub(crate) fn legacy_caller(vm: &Vm, f: Obj) -> Value {
    let Some(g) = crate::interp::active_frame_of(vm, f).and_then(crate::interp::calling_function) else {
        return Value::NULL;
    };
    let code = g.code().live();
    if code.strict || matches!(code.kind, 4..=6) || !in_current_realm(vm, code) {
        return Value::NULL;
    }
    object_value(g.ptr())
}

fn number_is_integer(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let v = arg(&a, 0);
    Ok(Value::from_bool(v.as_number().is_some_and(|d| d.is_finite() && d.trunc() == d)))
}

fn number_is_safe_integer(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let v = arg(&a, 0);
    Ok(Value::from_bool(
        v.as_number().is_some_and(|d| d.is_finite() && d.trunc() == d && d.abs() <= 9007199254740991.0),
    ))
}

pub(crate) fn number_is_finite(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    Ok(Value::from_bool(arg(&a, 0).as_number().is_some_and(f64::is_finite)))
}

pub(crate) fn number_is_nan(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    Ok(Value::from_bool(arg(&a, 0).as_number().is_some_and(f64::is_nan)))
}

pub(crate) fn is_nan(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    Ok(Value::from_bool(math_arg(&a, 0).is_nan()))
}

pub(crate) fn is_finite(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    Ok(Value::from_bool(math_arg(&a, 0).is_finite()))
}

// ---- Typed arrays ----

/// An accessor `name` on `o` whose getter is the native `f` (named `get
/// name`, as the spec has it).
pub(crate) fn getter(vm: &mut Vm, o: Obj, name: &str, f: NativeFn) -> Obj {
    let fo = vm.native_function(&format!("get {name}"), f, 0, Ty::Any, false);
    let a = vm.intern_name(name);
    vm.define_accessor(o, a, Some(object_value(fo.ptr())), None, DONT_ENUM);
    fo
}

pub(crate) fn is_class(v: Value, c: Class) -> bool {
    v.is_cell() && Obj::of(v).class() == c
}

// ---- JSON ----

// ---- Regular expressions ----

/// `RegExp.escape(s)`: `s` as a pattern matching it literally, in any
/// context (after `\`, `\c` or a digit, in a class, with `u` or `v`).
fn regexp_escape(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let Some(u) = string_units(arg(&a, 0)) else {
        return Err(Error::type_error("RegExp.escape requires a string"));
    };
    let mut out: Vec<u16> = Vec::with_capacity(u.len() * 2);
    let push = |out: &mut Vec<u16>, s: &str| out.extend(s.encode_utf16());
    let mut i = 0;
    while i < u.len() {
        // The code point at `i`: a pair, or a unit (a lone surrogate too).
        let (c, n) = match u[i] {
            hi @ 0xD800..0xDC00 if i + 1 < u.len() && (0xDC00..0xE000).contains(&u[i + 1]) => {
                (0x10000 + ((hi as u32 - 0xD800) << 10) + (u[i + 1] as u32 - 0xDC00), 2)
            }
            c => (c as u32, 1),
        };
        let ch = char::from_u32(c);
        if i == 0 && ch.is_some_and(|ch| ch.is_ascii_alphanumeric()) {
            // (A leading digit or letter: not one continuing `\1` or `\c`.)
            push(&mut out, &format!("\\x{c:02x}"));
        } else if "^$\\.*+?()[]{}|/".contains(ch.unwrap_or('\0')) && c < 0x80 {
            out.push(b'\\' as u16);
            out.push(c as u16);
        } else if let Some(k) = [0x09, 0x0A, 0x0B, 0x0C, 0x0D].iter().position(|&x| x == c) {
            out.push(b'\\' as u16);
            out.push(b"tnvfr"[k] as u16);
        } else if (c < 0x80 && ",-=<>#&!%:;@~'`\"".contains(ch.unwrap()))
            || matches!(c, 0x20 | 0xA0 | 0x1680 | 0x2000..=0x200A | 0x2028 | 0x2029 | 0x202F | 0x205F | 0x3000 | 0xFEFF)
            || (0xD800..0xE000).contains(&c)
        {
            if c <= 0xFF {
                push(&mut out, &format!("\\x{c:02x}"));
            } else {
                push(&mut out, &format!("\\u{c:04x}"));
            }
        } else {
            out.extend_from_slice(&u[i..i + n]);
        }
        i += n;
    }
    Ok(vm.mu().new_string(&out).v())
}

fn install_regexps(vm: &mut Vm) {
    let g = vm.global_obj();
    let op = object_value(vm.object_prototype);
    let any = Ty::Any;
    // raw: only calls that don't collect follow (allocation, stores, the VM's fields).
    let rp = vm.mu().new_plain(op).raw_obj();
    vm.regexp_prototype = rp.v().ptr();
    let c = vm.define_native(g, "RegExp", regexp_ctor, 2, any, true);
    link_constructor(vm, c, rp.v());
    vm.define_native(c, "escape", regexp_escape, 1, any, false);
    vm.regexp_constructor = c.ptr();
    install_legacy(vm, c);
    vm.define_natives(
        rp.v(),
        &[("exec", regexp_exec as NativeFn, 1), ("test", regexp_test, 1), ("toString", regexp_to_string, 0)],
    );
    vm.regexp_atoms[0] = vm.intern_name("exec");
    vm.regexp_fns[0] = as_object(vm.get_atom_b(object_value(rp.v().ptr()), vm.regexp_atoms[0]).unwrap().take());
    // `[Symbol.match]` and the others: the String methods', the RegExp
    // the pattern.
    let symbols: [(&str, NativeFn, u32); 5] = [
        ("match", regexp_symbol::<0>, 1),
        ("matchAll", regexp_symbol::<1>, 1),
        ("replace", regexp_symbol::<2>, 2),
        ("search", regexp_symbol::<3>, 1),
        ("split", regexp_symbol::<4>, 2),
    ];
    for (k, (name, f, n)) in symbols.into_iter().enumerate() {
        let fo = vm.native_function(&format!("[Symbol.{name}]"), f, n, Ty::Any, false);
        let a = vm.intern_name(&format!("{}Symbol.{name}", crate::symbol::SYMBOL_MARK));
        vm.add_property_with(rp.v(), a, object_value(fo.ptr()), DONT_ENUM);
        vm.regexp_fns[1 + k] = fo.ptr();
        vm.regexp_atoms[1 + k] = a;
    }
    // The flags and the source are accessors of the prototype (an
    // instance has only `lastIndex`: `regexp_object`); `flags`' getter and
    // those it calls noted after the methods, for `pristine`.
    vm.define_native(rp.v(), "compile", regexp_compile, 2, Ty::Any, false);
    getter(vm, rp.v(), "source", regexp_get::<0>);
    let flag_getters: [(&str, NativeFn); 9] = [
        ("flags", regexp_get::<1>),
        ("global", regexp_get::<2>),
        ("ignoreCase", regexp_get::<3>),
        ("multiline", regexp_get::<4>),
        ("sticky", regexp_get::<5>),
        ("unicode", regexp_get::<6>),
        ("dotAll", regexp_get::<7>),
        ("hasIndices", regexp_get::<8>),
        ("unicodeSets", regexp_get::<9>),
    ];
    for (k, (name, f)) in flag_getters.into_iter().enumerate() {
        vm.regexp_fns[6 + k] = (getter(vm, rp.v(), name, f)).ptr();
        vm.regexp_atoms[6 + k] = vm.intern_name(name);
    }
}

/// `RegExp.prototype`'s getters: `source` (0), `flags` (1) and the flags
/// (2…); `undefined` (`source`: `(?:)`, `flags`: `""`) on the prototype
/// itself, a `TypeError` on anything but a `RegExp`.
pub(crate) fn regexp_get<const K: usize>(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    // (`flags`: generic, any object's.)
    if K == 1 {
        return regexp_flags_getter(vm, this).map(Fresh::take);
    }
    if this.is_cell() && as_object(this) == vm.regexp_prototype {
        return Ok(match K {
            0 => str_value(vm, "(?:)"),
            1 => vm.mu().new_string(&[]).v(),
            _ => Value::UNDEFINED,
        });
    }
    let re = this_regexp(this)?;
    Ok(match K {
        0 => {
            let a = vm.a_regexp_source;
            vm.get_atom_b(this, a)?.take()
        }
        1 => str_value(vm, &regexp_flags(re)),
        2 => Value::from_bool(re.global),
        3 => Value::from_bool(re.ignore_case),
        4 => Value::from_bool(re.multiline),
        5 => Value::from_bool(re.sticky),
        6 => Value::from_bool(re.unicode && !re.unicode_sets),
        7 => Value::from_bool(re.dot_all),
        8 => Value::from_bool(re.has_indices),
        9 => Value::from_bool(re.unicode_sets),
        _ => Value::FALSE,
    })
}

/// A new `RegExp` of `pattern` and `flags` (compiled once per pair): its
/// own `lastIndex`, and its source.
#[inline(always)]
pub(crate) fn new_regexp<'v>(vm: &'v mut Vm, pattern: &[u16], flags: &str) -> Result<Fresh<'v>> {
    new_regexp_raw(vm, pattern, flags).map(Fresh::new)
}

fn new_regexp_raw(vm: &mut Vm, pattern: &[u16], flags: &str) -> Result<Value> {
    let key = (pattern.to_vec(), flags.to_string());
    let re: *const crate::regexp::Regex = match vm.regexps.get(&key) {
        Some(r) => &**r,
        None => {
            let r = crate::regexp::Regex::of_units(pattern, flags).map_err(Error::new_syntax)?;
            let b = Box::new(r);
            let p: *const crate::regexp::Regex = &*b;
            vm.regexps.insert(key, b);
            p
        }
    };
    // (Live in the marking under way: the object made next may be found
    // only by the next marking, the pattern dropped before.)
    crate::gc::mark_regexp(re);
    let source = if pattern.is_empty() { str_value(vm, "(?:)") } else { vm.try_new_string(&escape_pattern(pattern))? };
    Ok(regexp_object(vm, re, source))
}

/// The `source` of an empty pattern's `RegExp`, `(?:)`.
const EMPTY_SOURCE: [u16; 4] = [b'(' as u16, b'?' as u16, b':' as u16, b')' as u16];

/// EscapeRegExpPattern: `pattern` as a literal's (`/…/`) would be: a `/`
/// outside a class escaped, line terminators as escapes (a lone surrogate
/// as it is).
fn escape_pattern(pattern: &[u16]) -> Vec<u16> {
    let special = |u: u16| matches!(u, 0x2F | 0x0A | 0x0D | 0x2028 | 0x2029);
    if !pattern.iter().any(|&u| special(u)) {
        return pattern.to_vec();
    }
    let mut out = Vec::with_capacity(pattern.len() + 2);
    let (mut class, mut escaped) = (false, false);
    // (By unit: all it looks for are in the BMP.)
    for &u in pattern {
        let terminator = match u {
            0x0A => Some("\\n"),
            0x0D => Some("\\r"),
            0x2028 => Some("\\u2028"),
            0x2029 => Some("\\u2029"),
            _ => None,
        };
        if let Some(t) = terminator {
            // (An escaped one, `\` and the character: the escape alone.)
            if escaped {
                out.pop();
            }
            out.extend(t.encode_utf16());
            escaped = false;
            continue;
        }
        if u == b'/' as u16 && !escaped && !class {
            out.push(b'\\' as u16);
        }
        out.push(u);
        if !escaped {
            match u {
                0x5B => class = true,
                0x5D => class = false,
                _ => {}
            }
        }
        escaped = !escaped && u == b'\\' as u16;
    }
    out
}

/// A regular expression literal's object, its pattern and flags string
/// constants compiled once.
#[inline(always)]
pub(crate) fn regexp_literal(vm: &mut Vm, pattern: Value, flags: Value) -> Result<Fresh<'_>> {
    regexp_literal_raw(vm, pattern, flags).map(Fresh::new)
}

fn regexp_literal_raw(vm: &mut Vm, pattern: Value, flags: Value) -> Result<Value> {
    let key = (pattern.to_bits(), flags.to_bits());
    let re = match vm.regexp_literals.get(&key) {
        Some(&re) => {
            crate::gc::mark_regexp(re);
            re
        }
        None => {
            let (p, f) = (units(pattern).into_owned(), String::from_utf16_lossy(&units(flags)));
            // raw: nothing collects before its last use.
            let made = new_regexp(vm, &p, &f)?.raw();
            vm.regexp_literals.insert(key, regexp_of(made.v()).unwrap());
            return Ok(made.v());
        }
    };
    Ok(regexp_object(vm, re, pattern))
}

/// A `RegExp` object for `re`, with `source` (under a hidden key, which
/// `RegExp.prototype.source` reads).
fn regexp_object(vm: &mut Vm, re: *const crate::regexp::Regex, source: Value) -> Value {
    let proto = object_value(vm.regexp_prototype);
    // raw: only calls that don't collect follow (allocation, stores, filling it).
    let o = vm.mu().new_object_with(Class::RegExp, proto, 3).raw_obj();
    unsafe { (*o.v().ptr()).code.init(re.cast()) };
    let props = [(vm.a_last_index, Value::from_i32(0)), (vm.a_regexp_source, source)];
    // The shape with both found once: then only their stores.
    let root = o.v().shape();
    if vm.regexp_shapes.0 == root {
        // SAFETY: the cached shape is a RegExp's with these two slots, and
        // `o` was made with room for three in the object. (Not
        // `set_shape`: its checks cost 0.5% instructions on Octane's
        // RegExp, which makes one of these per literal evaluated.)
        unsafe { crate::object::set_shape_unchecked(o.v().ptr(), vm.regexp_shapes.1) };
        for (slot, (_, v)) in props.into_iter().enumerate() {
            vm.store_field(o.v(), slot as u32, v);
        }
        note_realm(vm, o.v());
        return object_value(o.v().ptr());
    }
    for (a, v) in props {
        let attrs = if a == vm.a_last_index { DONT_ENUM | DONT_DELETE } else { DONT_ENUM | READ_ONLY | DONT_DELETE };
        vm.add_property_with(o.v(), a, v, attrs);
    }
    if !root.live().unique && !o.v().shape().live().unique {
        vm.regexp_shapes = (root, o.v().shape());
    }
    note_realm(vm, o.v());
    object_value(o.v().ptr())
}

/// A `RegExp`'s realm, if not the first (see `realm`): a hidden key's
/// value (for `compile`, which takes only its own realm's).
fn note_realm(vm: &mut Vm, o: Obj) {
    if vm.realm != 0 {
        let a = vm.intern_name("\u{FDD0}Realm");
        vm.add_property_with(o, a, Value::from_i32(vm.realm as i32), DONT_ENUM | READ_ONLY | DONT_DELETE);
    }
}

/// The realm `RegExp` `o` was made in.
fn realm_of(vm: &mut Vm, o: Obj) -> u32 {
    let a = vm.intern_name("\u{FDD0}Realm");
    match vm.own_property(o, crate::vm::Key::Name(a)).and_then(|d| d.value) {
        Some(v) => v.as_number().unwrap_or(0.0) as u32,
        None => 0,
    }
}

/// `v`'s compiled regular expression, if it is a `RegExp`.
fn regexp_of<'a>(v: Value) -> Option<&'a crate::regexp::Regex> {
    is_class(v, Class::RegExp).then(|| unsafe { &*(Obj::of(v).code() as *const crate::regexp::Regex) })
}

/// `RegExp.prototype.compile(pattern, flags)` (Annex B): `this` made
/// anew, of `pattern` (a string, or another `RegExp`'s source and flags).
fn regexp_compile(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    if !is_class(this, Class::RegExp) {
        return Err(Error::type_error("RegExp.prototype.compile called on an incompatible receiver"));
    }
    if Obj::of(this).flags() & crate::object::LEGACY_DISABLED != 0 {
        return Err(Error::type_error("RegExp.prototype.compile called on a subclass's RegExp"));
    }
    if !vm.realms.is_empty() && realm_of(vm, Obj::of(this)) != vm.realm {
        return Err(Error::type_error("RegExp.prototype.compile called on another realm's RegExp"));
    }
    let (pattern, flags) = (arg(&a, 0), arg(&a, 1));
    let (p, f) = if let Some(re) = regexp_of(pattern) {
        if !flags.is_undefined() {
            return Err(Error::type_error("Cannot supply flags when constructing one RegExp from another"));
        }
        // (Its [[OriginalSource]], not the observable `source`.)
        let a_source = vm.a_regexp_source;
        let src = vm.get_atom_b(pattern, a_source)?;
        let src = string_units(src.peek()).unwrap_or(&[]).to_vec();
        (if src == EMPTY_SOURCE { Vec::new() } else { src }, regexp_flags(re))
    } else {
        let p = if pattern.is_undefined() {
            Vec::new()
        } else {
            string_units(vm.to_string_b(pattern)?.take()).unwrap_or(&[]).to_vec()
        };
        let f = if flags.is_undefined() {
            String::new()
        } else {
            String::from_utf16_lossy(string_units(vm.to_string_b(flags)?.take()).unwrap_or(&[]))
        };
        (p, f)
    };
    let sc_made = Scope::new(vm);
    let made = new_regexp(vm, &p, &f)?.root(&sc_made);
    let re = regexp_of(made.peek()).unwrap() as *const crate::regexp::Regex;
    let o = Obj::of(this);
    // (The program it had may go at the end of a collection under way,
    // and its address to another: `split`'s cache has such addresses.)
    vm.split_cache.fill((0, 0, Value::EMPTY));
    // (`this` may be old, its `code` read by the marker thread, which
    // follows it into the `Regex` (`gc::mark_function_code`): published
    // with Release, after the `Regex`'s initialization.)
    unsafe { (*o.ptr()).code.publish(re.cast()) };
    // (Its hidden source, the new one's (escaped), read-only to
    // `defineProperty` and `freeze`.)
    let a = vm.a_regexp_source;
    let sc_source = Scope::new(vm);
    let source = vm.get_atom_b(made.peek(), a)?.root(&sc_source);
    if let Some(k) = o.shape().live().lookup(a) {
        vm.store_field(o, k, source.peek());
    }
    let a_last = vm.a_last_index;
    vm.put_key(this, crate::vm::Key::Name(a_last), Value::from_i32(0))?;
    Ok(this)
}

/// `RegExp(pattern, flags)`: from a string, or from another `RegExp`
/// (its source; its flags unless given).
fn regexp_ctor(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let p = arg(&a, 0);
    let construct = vm.is_construct();
    // (IsRegExp: a RegExp, or an object whose `Symbol.match` says so.)
    let is_re = is_regexp(vm, p)?;
    // `RegExp(re)`, called: `re` itself if a regexp of `RegExp`'s.
    if !construct && arg(&a, 1).is_undefined() && is_re {
        let a_ctor = vm.a_constructor;
        let sc = Scope::new(vm);
        let c = vm.get_atom_b(p, a_ctor)?.root(&sc);
        let a_regexp = vm.intern_name("RegExp");
        let g = object_value(vm.global);
        // (Maybe a getter's new object, compared after the global's
        // getter: rooted, its address not another's meanwhile.)
        if c.peek() == vm.get_atom_b(g, a_regexp)?.take() {
            return Ok(p);
        }
    }
    let (mut pattern, mut flags) = (Vec::new(), String::new());
    if let Some(re) = regexp_of(p) {
        // (Its [[OriginalSource]] and [[OriginalFlags]], not the
        // observable `source` and `flags`.)
        let a_source = vm.a_regexp_source;
        pattern = units(vm.get_atom_b(p, a_source)?.take()).into_owned();
        flags = regexp_flags(re);
    } else if is_re {
        // (A RegExp-like object: its `source`, and its `flags` unless
        // given, both read before either is converted (22.2.4.1 step 5,
        // then RegExpInitialize's steps 1-4); undefined, empty.)
        let a_source = vm.a_source;
        let sc = Scope::new(vm);
        let source = vm.get_atom_b(p, a_source)?.root(&sc);
        let read = if arg(&a, 1).is_undefined() {
            let a_flags = vm.intern_name("flags");
            Some(vm.get_atom_b(p, a_flags)?.root(&sc))
        } else {
            None
        };
        if !source.peek().is_undefined() {
            pattern = vm.units_of(source.peek())?;
        }
        // (Read from its handle after the source's conversion ran code.)
        let given = read.map_or_else(|| arg(&a, 1), |h| h.peek());
        if !given.is_undefined() {
            flags = String::from_utf16_lossy(&vm.units_of(given)?);
        }
    } else if !p.is_undefined() {
        pattern = vm.units_of(p)?;
    }
    if pattern == EMPTY_SOURCE {
        pattern.clear();
    }
    // (A RegExp-like object's given flags converted with its source.)
    if !(is_re && regexp_of(p).is_none()) && !arg(&a, 1).is_undefined() {
        flags = String::from_utf16_lossy(&vm.units_of(arg(&a, 1))?);
    }
    new_regexp(vm, &pattern, &flags).map(Fresh::take)
}

fn regexp_flags(re: &crate::regexp::Regex) -> String {
    let mut f = String::new();
    for (on, c) in [
        (re.has_indices, 'd'),
        (re.global, 'g'),
        (re.ignore_case, 'i'),
        (re.multiline, 'm'),
        (re.dot_all, 's'),
        (re.unicode && !re.unicode_sets, 'u'),
        (re.unicode_sets, 'v'),
        (re.sticky, 'y'),
    ] {
        if on {
            f.push(c);
        }
    }
    f
}

fn this_regexp<'a>(this: Value) -> Result<&'a crate::regexp::Regex> {
    regexp_of(this).ok_or_else(|| Error::type_error("RegExp method called on an incompatible receiver"))
}

/// The match of `re` (the object `this`) in `s` where `exec` looks: from
/// `lastIndex` if global (then set past the match, or to 0 on none).
fn regexp_match(
    vm: &mut Vm,
    this: Value,
    re: &crate::regexp::Regex,
    s: &[u16],
) -> Result<Option<crate::regexp::Captures>> {
    let mut caps = Vec::new();
    Ok(regexp_match_into(vm, this, re, s, &mut caps)?.map(|_| caps))
}

/// [`regexp_match`] into `caps`: the pattern that matched, if one did:
/// `re`, `this`'s pattern, or the one it has after `lastIndex` is read if
/// that ran user code, which may `compile` it another (RegExpBuiltinExec
/// reads the flags and the matcher after `lastIndex`: #37).
fn regexp_match_into<'a>(
    vm: &mut Vm,
    this: Value,
    re: &'a crate::regexp::Regex,
    s: &[u16],
    caps: &mut crate::regexp::Captures,
) -> Result<Option<&'a crate::regexp::Regex>> {
    let a_last = vm.a_last_index;
    let plain = plain_last_index(vm, this);
    // (`lastIndex` read and converted even when not used.)
    let li = match plain {
        Some(o) => o.field(0),
        None => vm.get_atom_b(this, a_last)?.take(),
    };
    // (Read and converted with no user code run: a data property holding
    // a number.)
    let quiet = plain.is_some() && li.is_number();
    let li = if li.is_int32() { li.as_i32_unchecked() as f64 } else { to_number(li) };
    if vm.conv_failed() {
        return Err(vm.take_conv_error());
    }
    let re = if quiet { re } else { this_regexp(this)? };
    let start = if re.global || re.sticky { if li.is_nan() || li < 0.0 { 0 } else { li as usize } } else { 0 };
    // (Stores that throw where `lastIndex` is read-only.)
    if start > s.len() {
        vm.put_key(this, crate::vm::Key::Name(a_last), Value::from_i32(0))?;
        return Ok(None);
    }
    let found = re.exec_into(s, start, caps);
    if re.global || re.sticky {
        let next = Value::from_i32(if found { caps[0].unwrap().1 } else { 0 } as i32);
        match plain {
            Some(o) => vm.store_field(o, 0, next),
            None => vm.put_key(this, crate::vm::Key::Name(a_last), next)?,
        }
    }
    Ok(found.then_some(re))
}

/// `this`, a `RegExp`, if its `lastIndex` is still the writable data
/// property in slot 0 it was made with: read and stored there directly.
fn plain_last_index(vm: &Vm, this: Value) -> Option<Obj> {
    let o = Obj::of(this);
    let sh = o.shape().live();
    (sh.keys().first() == Some(&vm.a_last_index) && sh.attrs()[0] == DONT_ENUM | DONT_DELETE).then_some(o)
}

// ---- Legacy static properties (Annex B) ----

/// A match of regular expression `rx` in `input` (a string), its groups
/// `caps`: UpdateLegacyRegExpStaticProperties, or, of a subclass's,
/// InvalidateLegacyRegExpStaticProperties.
fn note_legacy(vm: &mut Vm, rx: Value, input: Value, caps: &[Option<(usize, usize)>]) {
    if rx.is_cell() && Obj::of(rx).flags() & crate::object::LEGACY_DISABLED != 0 {
        vm.legacy_valid = false;
        return;
    }
    vm.legacy_valid = true;
    vm.legacy_input = input;
    vm.legacy_match.0 = input;
    vm.legacy_match.1.clear();
    vm.legacy_match.1.extend_from_slice(caps);
}

/// GetLegacyRegExpStaticProperty's checks: `this` is `RegExp` itself,
/// and the properties valid.
fn legacy_this(vm: &mut Vm, this: Value) -> Result<()> {
    if this != object_value(vm.regexp_constructor) {
        return Err(Error::type_error("RegExp legacy static property read on another receiver"));
    }
    if !vm.legacy_valid {
        return Err(Error::type_error("RegExp legacy static properties are invalid after a subclass's match"));
    }
    Ok(())
}

/// Part `range` of the last match's input (the empty string before any).
fn legacy_part(vm: &mut Vm, range: impl FnOnce(&[Option<(usize, usize)>], usize) -> Option<(usize, usize)>) -> Value {
    let (input, caps) = (vm.legacy_match.0, std::mem::take(&mut vm.legacy_match.1));
    let s = if input.is_cell() { units(input).into_owned() } else { Vec::new() };
    let r = if caps.is_empty() { None } else { range(&caps, s.len()) };
    vm.legacy_match.1 = caps;
    match r {
        Some((a, b)) => string(vm, &s[a..b]),
        None => vm.mu().new_string(&[]).v(),
    }
}

fn legacy_input_get(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    legacy_this(vm, this)?;
    Ok(if vm.legacy_input.is_cell() { vm.legacy_input } else { vm.mu().new_string(&[]).v() })
}

/// SetLegacyRegExpStaticProperty of `input`.
fn legacy_input_set(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    if this != object_value(vm.regexp_constructor) {
        return Err(Error::type_error("RegExp legacy static property set on another receiver"));
    }
    vm.legacy_input = vm.to_string_b(arg(&a, 0))?.take();
    Ok(Value::UNDEFINED)
}

fn legacy_last_match(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    legacy_this(vm, this)?;
    Ok(legacy_part(vm, |c, _| c[0]))
}

fn legacy_last_paren(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    legacy_this(vm, this)?;
    Ok(legacy_part(vm, |c, _| if c.len() > 1 { c[c.len() - 1] } else { None }))
}

fn legacy_left_context(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    legacy_this(vm, this)?;
    Ok(legacy_part(vm, |c, _| c[0].map(|(a, _)| (0, a))))
}

fn legacy_right_context(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    legacy_this(vm, this)?;
    Ok(legacy_part(vm, |c, n| c[0].map(|(_, b)| (b, n))))
}

/// `RegExp.$1` … `RegExp.$9`.
fn legacy_paren<const N: usize>(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    legacy_this(vm, this)?;
    Ok(legacy_part(vm, |c, _| c.get(N).copied().flatten()))
}

/// The legacy static accessors on `RegExp` (`c`).
fn install_legacy(vm: &mut Vm, c: Obj) {
    let sc_holder = Scope::new(vm);
    let holder = vm.mu().new_plain(Value::NULL).root(&sc_holder);
    let native = |vm: &mut Vm, name: &str, f: NativeFn, n: u32| {
        object_value((vm.define_native(holder.obj(), name, f, n, Ty::Any, false)).ptr())
    };
    let input_get = native(vm, "get input", legacy_input_get, 0);
    let input_set = native(vm, "set input", legacy_input_set, 1);
    for name in ["input", "$_"] {
        let a = vm.intern_name(name);
        vm.define_accessor(c, a, Some(input_get), Some(input_set), DONT_ENUM);
    }
    let getters: [(&str, &str, NativeFn); 4] = [
        ("lastMatch", "$&", legacy_last_match),
        ("lastParen", "$+", legacy_last_paren),
        ("leftContext", "$`", legacy_left_context),
        ("rightContext", "$'", legacy_right_context),
    ];
    for (name, alias, f) in getters {
        let g = native(vm, &format!("get {name}"), f, 0);
        for n in [name, alias] {
            let a = vm.intern_name(n);
            vm.define_accessor(c, a, Some(g), None, DONT_ENUM);
        }
    }
    const PARENS: [NativeFn; 9] = [
        legacy_paren::<1>,
        legacy_paren::<2>,
        legacy_paren::<3>,
        legacy_paren::<4>,
        legacy_paren::<5>,
        legacy_paren::<6>,
        legacy_paren::<7>,
        legacy_paren::<8>,
        legacy_paren::<9>,
    ];
    for (i, f) in PARENS.into_iter().enumerate() {
        let g = native(vm, &format!("get ${}", i + 1), f, 0);
        let a = vm.intern_name(&format!("${}", i + 1));
        vm.define_accessor(c, a, Some(g), None, DONT_ENUM);
    }
}

/// `f` with the VM's captures buffer (see `Vm::caps_buf`).
fn with_caps<R>(vm: &mut Vm, f: impl FnOnce(&mut Vm, &mut crate::regexp::Captures) -> R) -> R {
    let mut caps = std::mem::take(&mut vm.caps_buf);
    let r = f(vm, &mut caps);
    vm.caps_buf = caps;
    r
}

/// The array `exec` returns for `caps` over `s`: the match and each group
/// (`undefined` if it didn't match), with `index` and `input`.
#[inline(always)]
fn match_array<'v>(
    vm: &'v mut Vm,
    re: &crate::regexp::Regex,
    caps: &crate::regexp::Captures,
    s: &[u16],
    input: Value,
) -> Result<Fresh<'v>> {
    match_array_raw(vm, re, caps, s, input).map(Fresh::new)
}

fn match_array_raw(
    vm: &mut Vm,
    re: &crate::regexp::Regex,
    caps: &crate::regexp::Captures,
    s: &[u16],
    input: Value,
) -> Result<Value> {
    // raw: only allocation and stores into it follow: nothing collects.
    let arr = vm.mu().new_array().raw();
    let o = Obj::of(arr.v());
    vm.reserve_elems(o, caps.len());
    // The groups straight into its elements, the length counting each
    // (a collection while a string is made sees them), then the shape
    // for their type.
    let mut ty = crate::object::FieldType::None;
    for (i, c) in caps.iter().enumerate() {
        let v = match c {
            Some((a, b)) => string(vm, &s[*a..*b]),
            None => Value::UNDEFINED,
        };
        ty = ty.join(crate::object::FieldType::of(v));
        unsafe {
            crate::heap::store(o.elems().cast::<u8>().sub(8), o.elems().add(i), v);
            o.set_elems_len(i as u32 + 1);
        }
    }
    // Defined, as ECMAScript's CreateDataProperty does (no setters), along
    // transitions found once per type of elements.
    let (elems, with_index, with_input, with_groups) = match vm.match_shapes.iter().find(|m| m.0 == ty) {
        Some(&(_, e, a, b, c)) => (e, a, b, c),
        None => {
            let e = vm.elements_transition(vm.array_shape, ty);
            let a = vm.transition_with(e, vm.a_index, 0);
            let b = vm.transition_with(a, vm.a_input, 0);
            let a_groups = vm.intern_name("groups");
            let c = vm.transition_with(b, a_groups, 0);
            if vm.match_shapes.len() == 4 {
                vm.match_shapes.remove(0);
            }
            vm.match_shapes.push((ty, e, a, b, c));
            (e, a, b, c)
        }
    };
    crate::object::set_shape(o.ptr(), elems);
    vm.add_property_shaped(o, with_index, Value::from_i32(caps[0].unwrap().0 as i32));
    vm.add_property_shaped(o, with_input, input);
    // `groups`: with named groups, each one's match.
    let groups = if re.names.is_empty() { Value::UNDEFINED } else { named_groups(vm, re, caps, s)?.take() };
    vm.add_property_shaped(o, with_groups, groups);
    if re.has_indices {
        let sc_indices = Scope::new(vm);
        let indices = match_indices(vm, re, caps)?.root(&sc_indices);
        let a_indices = vm.intern_name("indices");
        vm.create_data_property(arr.v(), crate::vm::Key::Name(a_indices), indices.peek())?;
    }
    Ok(arr.v())
}

/// A `d` match's `indices`: each group's `[start, end]` (`undefined` if it
/// didn't match), and their `groups` by name as `groups` has their matches.
#[inline(always)]
fn match_indices<'v>(vm: &'v mut Vm, re: &crate::regexp::Regex, caps: &[Option<(usize, usize)>]) -> Result<Fresh<'v>> {
    match_indices_raw(vm, re, caps).map(Fresh::new)
}

fn match_indices_raw(vm: &mut Vm, re: &crate::regexp::Regex, caps: &[Option<(usize, usize)>]) -> Result<Value> {
    let pair = |vm: &mut Vm, c: Option<(usize, usize)>| -> Result<Value> {
        let Some((a, b)) = c else { return Ok(Value::UNDEFINED) };
        // raw: only calls that don't collect follow (allocation, stores, filling it).
        let p = vm.mu().new_array().raw();
        crate::vm::array_push(vm, p.v(), &[Value::from_i32(a as i32), Value::from_i32(b as i32)])?;
        Ok(p.v())
    };
    // raw: only allocation and stores into it follow: nothing collects.
    let indices = vm.mu().new_array().raw();
    for &c in caps {
        let p = pair(vm, c)?;
        crate::vm::array_push(vm, indices.v(), &[p])?;
    }
    let groups = if re.names.is_empty() {
        Value::UNDEFINED
    } else {
        // raw: only allocation and stores into it follow: nothing collects.
        let groups = vm.mu().new_plain(Value::NULL).raw();
        for (k, (name, _)) in re.names.iter().enumerate() {
            if re.names[..k].iter().any(|(n, _)| n == name) {
                continue;
            }
            let p = pair(vm, group_match(&re.names, name, caps))?;
            let key = vm.intern_name(name);
            vm.create_data_property(groups.v(), crate::vm::Key::Name(key), p)?;
        }
        groups.v()
    };
    let a_groups = vm.intern_name("groups");
    vm.create_data_property(indices.v(), crate::vm::Key::Name(a_groups), groups)?;
    Ok(indices.v())
}

/// The match of the group named `name` (of those of that name, in
/// different alternatives, the one that matched).
fn group_match(names: &[(String, usize)], name: &str, caps: &[Option<(usize, usize)>]) -> Option<(usize, usize)> {
    names.iter().filter(|(n, _)| n == name).find_map(|&(_, g)| caps.get(g).copied().flatten())
}

/// A match's named groups: a null-prototype object of their matches
/// (`undefined` where a group didn't match), in their names' first order.
#[inline(always)]
fn named_groups<'v>(
    vm: &'v mut Vm,
    re: &crate::regexp::Regex,
    caps: &[Option<(usize, usize)>],
    s: &[u16],
) -> Result<Fresh<'v>> {
    named_groups_raw(vm, re, caps, s).map(Fresh::new)
}

fn named_groups_raw(
    vm: &mut Vm,
    re: &crate::regexp::Regex,
    caps: &[Option<(usize, usize)>],
    s: &[u16],
) -> Result<Value> {
    // raw: only calls that don't collect follow (allocation, stores, filling it).
    let groups = vm.mu().new_plain(Value::NULL).raw();
    for (k, (name, _)) in re.names.iter().enumerate() {
        if re.names[..k].iter().any(|(n, _)| n == name) {
            continue;
        }
        let v = match group_match(&re.names, name, caps) {
            Some((a, b)) => string(vm, &s[a..b]),
            None => Value::UNDEFINED,
        };
        let key = vm.intern_name(name);
        vm.create_data_property(groups.v(), crate::vm::Key::Name(key), v)?;
    }
    Ok(groups.v())
}

fn regexp_exec(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    // (A `RegExp` before the input is converted; its pattern once it is,
    // if that ran user code.)
    let re = this_regexp(this)?;
    let x = arg(&a, 0);
    let quiet = is_string(x);
    // (ToString: no argument is "undefined", a symbol throws.)
    // take: rooted below; this_regexp doesn't collect.
    let input = if quiet { x } else { vm.to_string_b(x)?.take() };
    let re = if quiet { re } else { this_regexp(this)? };
    // Borrowed: strings don't change, and `input`, maybe a new string, is
    // rooted (across `lastIndex`'s conversion and the array's making).
    let held = Scope::new(vm);
    let _rooted = held.roots([input]);
    let s = units(input);
    with_caps(vm, |vm, caps| {
        if let Some(re) = regexp_match_into(vm, this, re, &s, caps)? {
            note_legacy(vm, this, input, caps);
            match_array(vm, re, caps, &s, input).map(Fresh::take)
        } else {
            Ok(Value::NULL)
        }
    })
}

fn regexp_test(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    // (Through a user's `exec`, as the spec has it.)
    if crate::props::is_object(this) && !pristine(vm, this)? {
        // (ToString, §22.2.6.16 step 3: a symbol refused.)
        let s = crate::intrinsics::to_string(vm, arg(&a, 0))?;
        // (`s`, maybe a new string, rooted across `exec`'s getter.)
        return Ok(Value::from_bool(
            !{
                let sc = Scope::new(vm);
                let _held = sc.roots([s]);
                rx_exec(vm, this, s)
            }?
            .peek()
            .is_null(),
        ));
    }
    let re = this_regexp(this)?;
    let x = arg(&a, 0);
    let quiet = is_string(x);
    // (Its pattern once the input is converted, if that ran user code;
    // ToString: a symbol throws, Codex on #38.)
    // take: rooted below; this_regexp doesn't collect.
    let input = if quiet { x } else { vm.to_string_b(x)?.take() };
    let re = if quiet { re } else { this_regexp(this)? };
    // (`input`, maybe a new string, rooted across `lastIndex`'s
    // conversion: `s` is its units.)
    let held = Scope::new(vm);
    let _rooted = held.roots([input]);
    let s = units(input);
    with_caps(vm, |vm, caps| {
        let found = regexp_match_into(vm, this, re, &s, caps)?.is_some();
        if found {
            let input = if is_string(input) { input } else { string(vm, &s) };
            note_legacy(vm, this, input, caps);
        }
        Ok(Value::from_bool(found))
    })
}

pub(crate) fn regexp_to_string(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    // (Generic: any object's `source` and `flags`.)
    if !crate::props::is_object(this) {
        return Err(Error::type_error("RegExp.prototype.toString called on non-object"));
    }
    let mut u = vec![b'/' as u16];
    for (i, name) in ["source", "flags"].into_iter().enumerate() {
        let a = vm.intern_name(name);
        let sc_v = Scope::new(vm);
        let v = vm.get_atom_b(this, a)?.root(&sc_v);
        if vm.conv_failed() {
            return Err(vm.take_conv_error());
        }
        let sc_v = Scope::new(vm);
        let v = vm.to_string_b(v.peek())?.root(&sc_v);
        if vm.conv_failed() {
            return Err(vm.take_conv_error());
        }
        u.extend_from_slice(string_units(v.peek()).unwrap_or(&[]));
        if i == 0 {
            u.push(b'/' as u16);
        }
    }
    vm.try_new_string(&u)
}

/// The `RegExp` a String method's argument stands for (a string is a
/// pattern).
#[inline(always)]
fn as_regexp(vm: &mut Vm, v: Value) -> Result<Fresh<'_>> {
    as_regexp_raw(vm, v).map(Fresh::new)
}

fn as_regexp_raw(vm: &mut Vm, v: Value) -> Result<Value> {
    if regexp_of(v).is_some() {
        return Ok(v);
    }
    let p = if v.is_undefined() { Vec::new() } else { units(v).into_owned() };
    new_regexp(vm, &p, "").map(Fresh::take)
}

/// `s.matchAll(re)`: an iterator over `exec`'s arrays for each match (a
/// `RegExp` must be global; anything else is a pattern made one). The
/// matches are found at once, from the `RegExp`'s `lastIndex`.
/// `RegExp.prototype[Symbol.match]` (`K` 0), `[Symbol.matchAll]` (1),
/// `[Symbol.replace]` (2), `[Symbol.search]` (3), `[Symbol.split]` (4):
/// the String method, of the string argument, with this RegExp.
#[cold]
#[inline(never)]
fn regexp_symbol<const K: usize>(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    if !crate::props::is_object(this) {
        return Err(Error::type_error("RegExp method called on an incompatible receiver"));
    }
    // (ToString, §22.2.6.12 step 3: a symbol refused.)
    let s = crate::intrinsics::to_string(vm, arg(&a, 0))?;
    // (`s`, maybe a new string, rooted: read after `this`'s getters run.)
    {
        let sc = Scope::new(vm);
        let _held = sc.roots([s]);
        regexp_symbol_of::<K>(vm, this, s, &a)
    }
}

/// [`regexp_symbol`] of the string `s`.
fn regexp_symbol_of<const K: usize>(vm: &mut Vm, this: Value, s: Value, a: &[Value]) -> Result<Value> {
    // (One whose `exec` isn't the builtin one, or no RegExp: as the spec
    // has it, through `exec`.)
    // (`matchAll` and `split` make a copy by SpeciesConstructor, whose
    // IsRegExp reads `Symbol.match`: `Some(0)`'s method. This method
    // itself isn't read: this is it, whatever `this` has now.)
    let fast =
        if copies(K) { pristine_for(vm, this, Some(0))? && species_pristine(vm, this) } else { pristine(vm, this)? };
    if !fast {
        return match K {
            0 => rx_match(vm, this, s).map(Fresh::take),
            1 => rx_match_all(vm, this, s).map(Fresh::take),
            2 => rx_replace(vm, this, s, arg(a, 1)).map(Fresh::take),
            3 => rx_search(vm, this, s).map(Fresh::take),
            _ => rx_split(vm, this, s, arg(a, 1)).map(Fresh::take),
        };
    }
    // (The String methods' fast paths, not the methods: they would find
    // `this`'s `Symbol.<K>`, which may not be this one.)
    if K == 1 {
        let u = this_units(s)?;
        return match_all(vm, s, &u, this).map(Fresh::take);
    }
    let mut args = vec![this];
    args.extend_from_slice(a.get(1..).unwrap_or(&[]));
    // (On the VM stack: the String methods read them after user code, a
    // replacer's or a limit's conversion, and a `Vec` is no root.)
    crate::interp::with_args_on_stack(vm, &args, |vm, args| match K {
        0 => match_fast(vm, s, args),
        2 => replace(vm, s, args, false),
        3 => search_fast(vm, s, args),
        _ => split_fast(vm, s, args),
    })
}

/// A String method's pattern `a[0]`, if an object (not a RegExp) with a
/// `Symbol.<name>` method: that method's result, of `this` and the rest.
/// A RegExp without one is a string, as any object: the method `f` again
/// with it as one (else its fast path would take it for a RegExp).
fn delegate(vm: &mut Vm, name: &str, this: Value, a: &[Value], f: NativeFn) -> Result<Option<Value>> {
    let k = ["match", "matchAll", "replace", "search", "split"].iter().position(|&n| n == name).unwrap_or(0);
    let pattern = arg(a, 0);
    if !crate::props::is_object(pattern) {
        return Ok(None);
    }
    if this.is_undefined() || this.is_null() {
        return Err(Error::type_error("String.prototype method called on null or undefined"));
    }
    // (A RegExp's builtin method with the builtin `exec`: the fast path,
    // which for `matchAll` and `split` makes no copy by SpeciesConstructor.)
    if pristine_for(vm, pattern, Some(k))? && (!copies(k) || species_pristine(vm, pattern)) {
        return Ok(None);
    }
    let atom = vm.regexp_atoms[1 + k];
    let sc_m = Scope::new(vm);
    let m = vm.get_atom_b(pattern, atom)?.root(&sc_m);
    if m.peek().is_undefined() || m.peek().is_null() {
        if regexp_of(pattern).is_none() {
            return Ok(None);
        }
        let u = crate::interp::to_string_units(pattern);
        if vm.conv_thrown {
            return Err(vm.take_conv_error());
        }
        // take: copied to the VM stack by with_args below; nothing between collects.
        let mut args = vec![vm.mu().new_string(&u).v()];
        args.extend_from_slice(a.get(1..).unwrap_or(&[]));
        // (On the VM stack: `f` runs `this`'s `toString` before it reads
        // them, and a `Vec` is no root.)
        return vm.with_args(&args, |vm, a| f(vm, this, a)).map(Some);
    }
    let mut args = vec![this];
    args.extend_from_slice(a.get(1..).unwrap_or(&[]));
    vm.call_b(m.peek(), pattern, &args).map(|v| Some(v.take()))
}

fn string_match_all(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    if this.is_undefined() || this.is_null() {
        return Err(Error::type_error("String.prototype.matchAll called on null or undefined"));
    }
    require_global(vm, arg(&a, 0), "matchAll")?;
    if let Some(r) = delegate(vm, "matchAll", this, &a, string_match_all)? {
        return Ok(r);
    }
    // (The receiver's ToString before the pattern's.)
    let s = this_units(this)?;
    let pattern = arg(&a, 0);
    let made = regexp_of(pattern).is_none();
    let sc = Scope::new(vm);
    let rv = if !made {
        pattern
    } else {
        let p = if pattern.is_undefined() { Vec::new() } else { units(pattern).into_owned() };
        if vm.conv_failed() {
            return Err(vm.take_conv_error());
        }
        new_regexp(vm, &p, "g")?.root(&sc).v()
    };
    // (After the receiver's conversion, see `fast_after_conversions`.)
    if rechecks(this, made) && !fast_after_conversions(vm, rv, 1, made)? {
        let input = sc.root(this_string(vm, this, &s)).v();
        return generic_after_conversions(vm, rv, 1, made, input, Value::UNDEFINED);
    }
    match_all(vm, this, &s, rv).map(Fresh::take)
}

/// `RegExp.prototype[Symbol.matchAll]` of `this` (as string `s`) with
/// pristine RegExp `rv` (no IsRegExp or "g" check: those are
/// `matchAll`'s).
#[inline(always)]
fn match_all<'v>(vm: &'v mut Vm, this: Value, s: &[u16], rv: Value) -> Result<Fresh<'v>> {
    match_all_raw(vm, this, s, rv).map(Fresh::new)
}

fn match_all_raw(vm: &mut Vm, this: Value, s: &[u16], rv: Value) -> Result<Value> {
    let input = this_string(vm, this, s);
    // (Its species the RegExp constructor and its getters the builtin
    // ones: the copy, Construct(%RegExp%, « rv, flags »), made directly,
    // of its pattern and flags, and of the usual shape, which keeps the
    // pristine check of each `next()` quick.)
    let re = regexp_of(rv).unwrap();
    let (global, unicode) = (re.global, re.unicode || re.unicode_sets);
    let re: *const crate::regexp::Regex = re;
    let a_source = vm.a_regexp_source;
    // (`input`, maybe a new string, and then `source` and the matcher
    // rooted: `lastIndex`'s conversion may run user code.)
    let sc = Scope::new(vm);
    let input = sc.root(input).v();
    let source = vm.get_atom_b(rv, a_source)?.root(&sc);
    crate::gc::mark_regexp(re);
    let matcher = vm.mu().make(|vm| regexp_object(vm, re, source.peek())).root(&sc);
    let li = get_length(vm, rv, "lastIndex")?;
    set_last_index(vm, matcher.v(), li)?;
    regexp_string_iterator(vm, matcher.v(), input, global, unicode).map(Fresh::take)
}

/// `s.match(re)`: `exec`'s array, or with `g` every match (`null` if
/// none).
fn string_match(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    if let Some(r) = delegate(vm, "match", this, &a, string_match)? {
        return Ok(r);
    }
    match_fast(vm, this, &a)
}

/// [`string_match`] without a pattern's own `Symbol.match`.
#[inline(always)]
fn match_fast(vm: &mut Vm, this: Value, a: &[Value]) -> Result<Value> {
    let s = this_units(this)?;
    let made = regexp_of(arg(a, 0)).is_none();
    let sc_rv = Scope::new(vm);
    let rv = as_regexp(vm, arg(&a, 0))?.root(&sc_rv);
    // (The RegExp, maybe made here, then the input, rooted; and each match
    // in the handles as it is made.)
    let input = {
        let sc = Scope::new(vm);
        let _held = sc.roots([rv.peek()]);
        this_string(vm, this, &s)
    };
    {
        let sc = Scope::new(vm);
        let _held = sc.roots([rv.peek(), input]);
        if rechecks(this, made) && !fast_after_conversions(vm, rv.peek(), 0, made)? {
            return generic_after_conversions(vm, rv.peek(), 0, made, input, Value::UNDEFINED);
        }
        match_with(vm, &s, rv.peek(), input).map(Fresh::take)
    }
}

/// Whether `match`, `matchAll` or `search` must check its RegExp with
/// [`fast_after_conversions`]: the conversion of an object `this` may
/// have run user code, which may have changed what it checks; and a
/// RegExp `made` of a string pattern (of an object one too, converted)
/// isn't checked before: those methods create it and
/// Invoke(rx, @@match / @@matchAll / @@search, « S ») (22.1.3.13 step 5,
/// 22.1.3.14 step 5, 22.1.3.21 step 5), which must observe a
/// `RegExp.prototype` changed (its `Symbol.<k>` method, `exec`, the
/// flags' getters). (The check is a few loads while `RegExp.prototype`
/// keeps its shape, see [`pristine_for`].)
#[inline(always)]
fn rechecks(this: Value, made: bool) -> bool {
    made || crate::props::is_object(this)
}

/// Whether RegExp `rv`, which a String method's `Symbol.<k>` (`k` as
/// [`delegate`]'s) found pristine before converting its arguments, still
/// is after the conversions, which may have run user code: the
/// algorithm's reads of `exec` and of the flags (and for `matchAll` and
/// `split` of the species, see [`copies`]) come after them. `made`: the
/// method's own RegExp, of a string pattern, which Invoke's lookup of
/// `Symbol.<k>` must find the builtin method too.
#[inline(always)]
fn fast_after_conversions(vm: &mut Vm, rv: Value, k: usize, made: bool) -> Result<bool> {
    let fast = if made {
        pristine_for(vm, rv, Some(k))?
    } else if copies(k) {
        pristine_for(vm, rv, Some(0))?
    } else {
        pristine(vm, rv)?
    };
    Ok(fast && (!copies(k) || species_pristine(vm, rv)))
}

/// What a String method's `Symbol.<k>` does where
/// [`fast_after_conversions`] says no: of the string `input` (and the
/// replacement or the limit `extra`, converted), the generic algorithm
/// through `exec`, or for a RegExp `made` of a string pattern
/// Invoke(rv, @@k, « input »). `rv` and `input` are rooted.
#[cold]
#[inline(never)]
fn generic_after_conversions(
    vm: &mut Vm,
    rv: Value,
    k: usize,
    made: bool,
    input: Value,
    extra: Value,
) -> Result<Value> {
    if made {
        let atom = vm.regexp_atoms[1 + k];
        let sc = Scope::new(vm);
        let m = vm.get_atom_b(rv, atom)?.root(&sc);
        return vm.call_b(m.peek(), rv, &[input]).map(Fresh::take);
    }
    match k {
        0 => rx_match(vm, rv, input),
        1 => rx_match_all(vm, rv, input),
        2 => rx_replace(vm, rv, input, extra),
        3 => rx_search(vm, rv, input),
        _ => rx_split(vm, rv, input, extra),
    }
    .map(Fresh::take)
}

/// [`match_fast`] of `s` (as the string `input`) by RegExp `rv`, both
/// rooted.
#[inline(always)]
fn match_with<'v>(vm: &'v mut Vm, s: &[u16], rv: Value, input: Value) -> Result<Fresh<'v>> {
    match_with_raw(vm, s, rv, input).map(Fresh::new)
}

fn match_with_raw(vm: &mut Vm, s: &[u16], rv: Value, input: Value) -> Result<Value> {
    let re = regexp_of(rv).unwrap();
    if !re.global {
        return with_caps(vm, |vm, caps| {
            if let Some(re) = regexp_match_into(vm, rv, re, s, caps)? {
                note_legacy(vm, rv, input, caps);
                match_array(vm, re, caps, s, input).map(Fresh::take)
            } else {
                Ok(Value::NULL)
            }
        });
    }
    let mut found = Vec::new();
    let mut at = 0;
    let sc_found = Scope::new(vm);
    while let Some(caps) = re.exec(s, at) {
        let (x, y) = caps[0].unwrap();
        note_legacy(vm, rv, input, &caps);
        let m = string(vm, &s[x..y]);
        sc_found.root(m);
        found.push(m);
        at = if y == x { advance(s, y as f64, re.unicode) as usize } else { y };
        if at > s.len() {
            break;
        }
    }
    // (Set with throw: a read-only `lastIndex` is a TypeError.)
    let a_last = vm.intern_name("lastIndex");
    vm.put_key(rv, crate::vm::Key::Name(a_last), Value::from_i32(0))?;
    if found.is_empty() {
        return Ok(Value::NULL);
    }
    // raw: only calls that don't collect follow (allocation, stores, filling it).
    let arr = vm.mu().new_array().raw();
    crate::vm::array_push(vm, arr.v(), &found)?;
    Ok(arr.v())
}

fn string_search(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    if let Some(r) = delegate(vm, "search", this, &a, string_search)? {
        return Ok(r);
    }
    search_fast(vm, this, &a)
}

/// [`string_search`] without a pattern's own `Symbol.search`.
#[inline(always)]
fn search_fast(vm: &mut Vm, this: Value, a: &[Value]) -> Result<Value> {
    let s = this_units(this)?;
    let made = regexp_of(arg(a, 0)).is_none();
    let sc_rv = Scope::new(vm);
    let rv = as_regexp(vm, arg(&a, 0))?.root(&sc_rv);
    if rechecks(this, made) && !fast_after_conversions(vm, rv.peek(), 3, made)? {
        let input = sc_rv.root(this_string(vm, this, &s)).v();
        return generic_after_conversions(vm, rv.peek(), 3, made, input, Value::UNDEFINED);
    }
    let re = regexp_of(rv.peek()).unwrap();
    let Some(caps) = re.exec(&s, 0) else { return Ok(Value::from_i32(-1)) };
    // (The RegExp, maybe made here, rooted while the input's string is.)
    let input = {
        let sc = Scope::new(vm);
        let _held = sc.roots([rv.peek()]);
        this_string(vm, this, &s)
    };
    note_legacy(vm, rv.peek(), input, &caps);
    Ok(Value::from_i32(caps[0].unwrap().0 as i32))
}

/// `s.replace(pattern, replacement)`: the first match of a string
/// pattern, or of a regular expression (every one with `g`), replaced by
/// a string (with `$&`, `$1`…, `$$`, `` $` ``, `$'`) or a function's
/// result (called with the match, the groups, the index and `s`).
fn string_replace(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    if let Some(r) = delegate(vm, "replace", this, &a, string_replace)? {
        return Ok(r);
    }
    replace(vm, this, &a, false)
}

/// `s.replaceAll(pattern, replacement)`: every match replaced (a
/// `RegExp` pattern must be global).
fn string_replace_all(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    if this.is_undefined() || this.is_null() {
        return Err(Error::type_error("String.prototype.replaceAll called on null or undefined"));
    }
    require_global(vm, arg(&a, 0), "replaceAll")?;
    if let Some(r) = delegate(vm, "replace", this, &a, string_replace_all)? {
        return Ok(r);
    }
    replace(vm, this, &a, true)
}

/// `replaceAll`'s and `matchAll`'s first step: a TypeError for a RegExp
/// (IsRegExp) whose `flags` have no "g".
fn require_global(vm: &mut Vm, pattern: Value, method: &str) -> Result<()> {
    // (Its own flags, unless a getter or `Symbol.match` may say otherwise.)
    let fast = pristine_for(vm, pattern, Some(0))?;
    if fast && !regexp_of(pattern).unwrap().global {
        return Err(Error::type_error(format!("{method} must be called with a global RegExp")));
    }
    if !fast && is_regexp(vm, pattern)? {
        let a_flags = vm.intern_name("flags");
        let flags = vm.get_atom_b(pattern, a_flags)?;
        if flags.peek().is_undefined() || flags.peek().is_null() {
            return Err(Error::type_error(format!(
                "String.prototype.{method} called with a RegExp whose flags are undefined"
            )));
        }
        let f = crate::interp::to_string_units(flags.peek());
        if vm.conv_thrown {
            return Err(vm.take_conv_error());
        }
        // (Not `[u16]::contains`: another caller of it slows RegExp's
        // searches, which then call it out of line.)
        if !f.contains(&(b'g' as u16)) {
            return Err(Error::type_error(format!("{method} must be called with a global RegExp")));
        }
    }
    Ok(())
}

/// IsRegExp(v): an object whose `Symbol.match` says so, else a RegExp.
fn is_regexp(vm: &mut Vm, v: Value) -> Result<bool> {
    if !crate::props::is_object(v) {
        return Ok(false);
    }
    let m = vm.get_atom_b(v, vm.regexp_atoms[1])?;
    if !m.peek().is_undefined() {
        return Ok(crate::interp::to_boolean(m.peek()));
    }
    Ok(is_class(v, Class::RegExp))
}

/// `replace` (`all`: `replaceAll`).
fn replace(vm: &mut Vm, this: Value, a: &[Value], all: bool) -> Result<Value> {
    let s = this_units(this)?;
    let pattern = arg(a, 0);
    let replacement = arg(a, 1);
    // (The pattern's string before the replacement's.)
    let pattern_units = if regexp_of(pattern).is_none() { Some(units(pattern)) } else { None };
    if vm.conv_failed() {
        return Err(vm.take_conv_error());
    }
    let func = crate::props::is_callable(replacement);
    let template = if func { std::borrow::Cow::Borrowed(&[][..]) } else { units(replacement) };
    if !func && vm.conv_failed() {
        return Err(vm.take_conv_error());
    }
    // (A RegExp pristine before the receiver's or the replacement's
    // conversion and no more after: the generic algorithm, with them.)
    if regexp_of(pattern).is_some()
        && (crate::props::is_object(this) || crate::props::is_object(replacement) && !func)
        && !fast_after_conversions(vm, pattern, 2, false)?
    {
        let sc = Scope::new(vm);
        let input = sc.root(this_string(vm, this, &s)).v();
        let extra = if func { replacement } else { sc.root(vm.mu().new_string(&template).v()).v() };
        return generic_after_conversions(vm, pattern, 2, false, input, extra);
    }
    // The matches: each one's groups.
    let mut flat: crate::regexp::Captures = Vec::new();
    let mut stride = 1;
    let mut caps = std::mem::take(&mut vm.caps_buf);
    match regexp_of(pattern) {
        Some(re) => {
            if re.global {
                let mut at = 0;
                stride = re.groups;
                while at <= s.len() && re.exec_into(&s, at, &mut caps) {
                    let (x, y) = caps[0].unwrap();
                    at = if y == x { advance(&s, y as f64, re.unicode) as usize } else { y };
                    flat.extend_from_slice(&caps);
                }
                // (Set with throw: a read-only `lastIndex` is a TypeError.)
                let a_last = vm.a_last_index;
                vm.put_key(pattern, crate::vm::Key::Name(a_last), Value::from_i32(0))?;
            } else if let Some(c) = regexp_match(vm, pattern, re, &s)? {
                stride = c.len();
                flat.extend_from_slice(&c);
            }
        }
        None => {
            let p = pattern_units.unwrap_or_default();
            let mut at = 0;
            while let Some(i) = find(&s, &p, at) {
                flat.push(Some((i, i + p.len())));
                // (An empty pattern matches between each unit.)
                at = i + p.len().max(1);
                if !all || at > s.len() {
                    break;
                }
            }
        }
    }
    vm.caps_buf = caps;
    if flat.is_empty() {
        return Ok(this_string(vm, this, &s));
    }
    let input = this_string(vm, this, &s);
    if regexp_of(pattern).is_some() {
        note_legacy(vm, pattern, input, &flat[flat.len() - stride..]);
    }
    // (`input`, maybe a new string, rooted across the replacer's calls.)
    let held = Scope::new(vm);
    let _rooted = held.roots([input]);
    let mut out = Vec::with_capacity(s.len());
    let mut last = 0;
    for caps in flat.chunks(stride) {
        let (x, y) = caps[0].unwrap();
        out.extend_from_slice(&s[last..x]);
        if func {
            // (The captures are only in `args`: each in the handles as it is
            // made, roots while the next is and for the call.)
            let r = vm.handle_scope(|vm| {
                let mut args: Vec<Value> = Vec::with_capacity(caps.len() + 3);
                for c in caps {
                    let v = match c {
                        Some((p, q)) => string(vm, &s[*p..*q]),
                        None => Value::UNDEFINED,
                    };
                    vm.handles.push(v);
                    args.push(v);
                }
                args.push(Value::from_i32(x as i32));
                args.push(input);
                // (With named groups, their object last.)
                if let Some(re) = regexp_of(pattern).filter(|re| !re.names.is_empty()) {
                    let g = named_groups(vm, re, caps, &s)?;
                    args.push(g.peek());
                }
                vm.call_b(replacement, Value::UNDEFINED, &args).map(Fresh::take)
            })?;
            // (A string's length checked before its units are read.)
            check_string_len(out.len() + string_len(r).unwrap_or(0))?;
            out.extend_from_slice(&units(r));
            if vm.conv_failed() {
                return Err(vm.take_conv_error());
            }
        } else {
            let names = regexp_of(pattern).map_or(&[][..], |re| &re.names[..]);
            expand(&template, &s, caps, names, &mut out)?;
        }
        last = y;
        check_string_len(out.len())?;
    }
    out.extend_from_slice(&s[last..]);
    vm.try_new_string(&out)
}

/// A replacement template's `$` patterns expanded for one match.
///
/// Past the longest string, a RangeError: checked at each `$` pattern, as
/// one copies up to the whole string.
fn expand(
    t: &[u16],
    s: &[u16],
    caps: &[Option<(usize, usize)>],
    names: &[(String, usize)],
    out: &mut Vec<u16>,
) -> Result<()> {
    let (x, y) = caps[0].unwrap();
    let mut i = 0;
    while i < t.len() {
        let c = t[i];
        if c != b'$' as u16 || i + 1 == t.len() {
            out.push(c);
            i += 1;
            continue;
        }
        check_string_len(out.len())?;
        let n = t[i + 1];
        match n as u8 {
            b'$' => {
                out.push(b'$' as u16);
                i += 2;
            }
            b'&' => {
                out.extend_from_slice(&s[x..y]);
                i += 2;
            }
            b'`' => {
                out.extend_from_slice(&s[..x]);
                i += 2;
            }
            b'\'' => {
                out.extend_from_slice(&s[y..]);
                i += 2;
            }
            // `$<name>`, with named groups: that group's match.
            b'<' if !names.is_empty() => match t[i + 2..].iter().position(|&c| c == b'>' as u16) {
                Some(k) => {
                    let name = String::from_utf16_lossy(&t[i + 2..i + 2 + k]);
                    if let Some((p, q)) = group_match(names, &name, caps) {
                        out.extend_from_slice(&s[p..q]);
                    }
                    i += k + 3;
                }
                None => {
                    out.push(c);
                    i += 1;
                }
            },
            b'0'..=b'9' if n < 128 => {
                // `$nn` if that group exists, else `$n`.
                let d1 = (n - b'0' as u16) as usize;
                let two = t.get(i + 2).filter(|&&c| (b'0' as u16..=b'9' as u16).contains(&c));
                let (g, len) = match two {
                    Some(&d2)
                        if d1 * 10 + ((d2 - b'0' as u16) as usize) < caps.len()
                            && d1 * 10 + ((d2 - b'0' as u16) as usize) > 0 =>
                    {
                        (d1 * 10 + (d2 - b'0' as u16) as usize, 3)
                    }
                    _ => (d1, 2),
                };
                if g == 0 || g >= caps.len() {
                    out.push(c);
                    i += 1;
                    continue;
                }
                if let Some((p, q)) = caps[g] {
                    out.extend_from_slice(&s[p..q]);
                }
                i += len;
            }
            _ => {
                out.push(c);
                i += 1;
            }
        }
    }
    Ok(())
}

/// `split` by a regular expression: the pieces between matches (not
/// empty ones at the very start or end), each match's groups after its
/// piece.
#[inline(always)]
fn regexp_split<'v>(vm: &'v mut Vm, re: &crate::regexp::Regex, s: &[u16], limit: Option<Value>) -> Result<Fresh<'v>> {
    regexp_split_raw(vm, re, s, limit).map(Fresh::new)
}

fn regexp_split_raw(vm: &mut Vm, re: &crate::regexp::Regex, s: &[u16], limit: Option<Value>) -> Result<Value> {
    let limit = match limit {
        Some(v) if !v.is_undefined() => crate::interp::to_int32(to_number(v)) as u32 as usize,
        _ => usize::MAX,
    };
    // raw: only allocation and stores into it follow: nothing collects.
    let arr = vm.mu().new_array().raw();
    if limit == 0 {
        return Ok(arr.v());
    }
    // The pieces so far, appended as they are made (see `split_fast`).
    let mut n = 0;
    let mut push = |vm: &mut Vm, v: Value| {
        append(vm, arr.v(), v);
        n += 1;
        n == limit
    };
    let mut caps = crate::regexp::Captures::new();
    if s.is_empty() {
        if !re.exec_into(s, 0, &mut caps) {
            let sc_v = Scope::new(vm);
            let v = vm.mu().new_string(&[]).root(&sc_v);
            push(vm, v.v());
        }
    } else {
        let (mut p, mut q) = (0, 0);
        let mut full = false;
        while q < s.len() {
            match re.exec_into(s, q, &mut caps) {
                // (A sticky one's match only at `q`: the splitter's, which
                // always is, tries the next position.)
                false if re.sticky => q = advance(s, q as f64, re.unicode) as usize,
                false => break,
                true => {
                    let (x, e) = caps[0].unwrap();
                    if x >= s.len() {
                        break;
                    }
                    if e == p || (e == x && x == q && e == p) {
                        q = advance(s, x as f64, re.unicode) as usize;
                        continue;
                    }
                    if e == x && x == p {
                        q = advance(s, x as f64, re.unicode) as usize;
                        continue;
                    }
                    let v = string(vm, &s[p..x]);
                    full = push(vm, v);
                    for c in &caps[1..] {
                        if full {
                            break;
                        }
                        let v = match c {
                            Some((a, b)) => string(vm, &s[*a..*b]),
                            None => Value::UNDEFINED,
                        };
                        full = push(vm, v);
                    }
                    if full {
                        break;
                    }
                    p = e;
                    q = if e == x { advance(s, e as f64, re.unicode) as usize } else { e };
                }
            }
        }
        if !full {
            let v = string(vm, &s[p..]);
            push(vm, v);
        }
    }
    Ok(arr.v())
}

// ---- Errors ----

/// `new Error(message)` (or a call) for kind `K` of [`ERROR_KINDS`].
fn error_ctor<const K: usize>(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    // (20.5.1.1 step 3.a: `? ToString(message)`, before the options are
    // read.)
    let message = match a.first() {
        Some(v) if !v.is_undefined() => Some(vm.units_of(*v)?),
        _ => None,
    };
    let e = make_error(vm, K, message.as_deref());
    // (New, held across the options' `has` and `get`, a proxy's traps
    // maybe: rooted.)
    let held = Scope::new(vm);
    let _rooted = held.roots([e]);
    // `{ cause }` in the options: its own `cause`.
    let options = arg(&a, 1);
    if crate::props::is_object(options) {
        let a_cause = vm.intern_name("cause");
        if vm.has_key(options, crate::vm::Key::Name(a_cause))? {
            // raw: stored at once; nothing between collects.
            let cause = vm.get_atom_b(options, a_cause)?.raw();
            vm.add_property_with(Obj::of(e), a_cause, cause.v(), DONT_ENUM);
        }
    }
    Ok(e)
}

/// `Error.isError(v)`: whether `v` is an error object (has
/// [[ErrorData]]), not one that only inherits from `Error.prototype`.
fn error_is_error(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let v = arg(&a, 0);
    Ok(Value::from_bool(crate::props::is_object(v) && crate::object::is_error(as_object(v))))
}

/// `get Error.prototype.stack`: for an error object, a string of its kind
/// and its own `message` (cloison records no stack trace); `undefined`
/// for any other object.
fn error_stack_get(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    if !crate::props::is_object(this) {
        return Err(Error::type_error("Error.prototype.stack getter called on a non-object"));
    }
    let o = Obj::of(this);
    if !crate::object::is_error(o.ptr()) {
        return Ok(Value::UNDEFINED);
    }
    // (Without running code: the kind by the prototype the error was made
    // with, if it still has it, and `message` if an own data property.)
    let proto = o.shape().live().proto;
    let k = vm.error_prototypes.iter().position(|&p| object_value(p.ptr()) == proto).unwrap_or(0);
    let mut s: Vec<u16> = ERROR_KINDS[k].encode_utf16().collect();
    let a_message = vm.intern_name("message");
    if let Some(crate::props::Desc { value: Some(m), .. }) = vm.own_property(o, crate::vm::Key::Name(a_message))
        && let Some(u) = string_units(m)
        && !u.is_empty()
    {
        s.extend(": ".encode_utf16());
        s.extend_from_slice(u);
    }
    Ok(vm.mu().new_string(&s).v())
}

/// `set Error.prototype.stack`: a string `v` as the receiver's own `stack`
/// (SetterThatIgnoresPrototypeProperties: never on `Error.prototype`).
fn error_stack_set(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    if !crate::props::is_object(this) {
        return Err(Error::type_error("Error.prototype.stack setter called on a non-object"));
    }
    let v = arg(&a, 0);
    if !is_string(v) {
        return Err(Error::type_error("Error.prototype.stack must be set to a string"));
    }
    let o = Obj::of(this);
    if o == (vm.error_prototypes[0]) {
        return Err(Error::type_error("Cannot set Error.prototype.stack"));
    }
    let key = crate::vm::Key::Name(vm.intern_name("stack"));
    if crate::proxy::get_own_property(vm, o, key)?.is_none() {
        let d = crate::props::Desc::data(v, true, true, true);
        if !crate::proxy::define_property(vm, o, key, &d)? {
            return Err(Error::type_error("Cannot define property 'stack'"));
        }
    } else if !crate::proxy::generic_set(vm, this, key, v, this)? {
        return Err(Error::type_error("Cannot assign to read only property 'stack'"));
    }
    Ok(Value::UNDEFINED)
}

/// A new error object of kind `k`, with its own `message` if given (cut
/// to the longest string: making the error throws nothing, and leaves
/// nothing pending, see `Vm::new_string_with`).
pub(crate) fn make_error(vm: &mut Vm, k: usize, message: Option<&[u16]>) -> Value {
    let proto = vm.error_prototypes[k];
    let mu = vm.mu();
    let o = mu.new_plain(object_value(proto.ptr()));
    unsafe { (*o.obj().ptr()).flags |= crate::object::ERROR };
    if let Some(m) = message {
        let a = mu.intern_name("message");
        let m = mu.new_string(&m[..m.len().min(crate::vm::MAX_STRING_LEN)]);
        mu.add_property_with(o, a, m.v(), DONT_ENUM);
    }
    o.v()
}

/// The value a `catch` gets for a runtime error `e`: an error object of
/// the kind its message starts with (`TypeError: …`), or the message.
pub(crate) fn caught(vm: &mut Vm, e: &Error) -> Value {
    if let Some((kind, message)) = e.0.split_once(": ")
        && let Some(k) = ERROR_KINDS.iter().position(|&n| n == kind)
        && !vm.error_prototypes.is_empty()
    {
        let m: Vec<u16> = message.encode_utf16().collect();
        return make_error(vm, k, Some(&m));
    }
    let mut u: Vec<u16> = e.0.encode_utf16().collect();
    u.truncate(crate::vm::MAX_STRING_LEN);
    vm.mu().new_string(&u).v()
}

/// `Error.prototype.toString`: `name: message`, or either alone if the
/// other is empty.
pub(crate) fn error_to_string(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    if !crate::props::is_object(this) {
        return Err(Error::type_error("Error.prototype.toString called on a non-object"));
    }
    let (a_name, a_message) = (vm.intern_name("name"), vm.intern_name("message"));
    let name = vm.get_atom_b(this, a_name)?;
    let name =
        if name.peek().is_undefined() { "Error".encode_utf16().collect() } else { units(name.peek()).into_owned() };
    if vm.conv_failed() {
        return Err(vm.take_conv_error());
    }
    // (`name` converted before `message` is read.)
    let message = vm.get_atom_b(this, a_message)?;
    // (Its length checked before a long message is read.)
    let n = if message.peek().is_undefined() { 0 } else { string_len(message.peek()).unwrap_or(0) };
    check_string_len(name.len() + n + if name.is_empty() || n == 0 { 0 } else { 2 })?;
    let message = if message.peek().is_undefined() { Vec::new() } else { units(message.peek()).into_owned() };
    if vm.conv_failed() {
        return Err(vm.take_conv_error());
    }
    let mut out = name;
    if !out.is_empty() && !message.is_empty() {
        out.extend(": ".encode_utf16());
    }
    out.extend_from_slice(&message);
    vm.try_new_string(&out)
}

// ---- Number.prototype.toString(radix) ----

/// `d` in `radix` (2 to 36), as V8's `DoubleToRadixCString`: the integer
/// part exactly, the fraction to as many digits as tell `d` apart from
/// its neighbors.
pub(crate) fn radix_string(d: f64, radix: u32) -> String {
    if d.is_nan() {
        return "NaN".into();
    }
    if d.is_infinite() {
        return if d < 0.0 { "-Infinity" } else { "Infinity" }.into();
    }
    if radix == 10 {
        return number_to_string(d);
    }
    let chars = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let neg = d < 0.0;
    let value = d.abs();
    let mut integer = value.floor();
    let mut fraction = value - integer;
    // Half the distance to the next double, at least the smallest one.
    let next = f64::from_bits(value.to_bits() + 1);
    let mut delta = (0.5 * (next - value)).max(f64::from_bits(1));
    let mut frac_digits: Vec<u8> = Vec::new();
    if fraction >= delta {
        loop {
            fraction *= radix as f64;
            delta *= radix as f64;
            let digit = fraction as u32;
            frac_digits.push(digit as u8);
            fraction -= digit as f64;
            if (fraction > 0.5 || (fraction == 0.5 && digit & 1 == 1)) && fraction + delta > 1.0 {
                // Round up, carrying into the integer part if need be.
                loop {
                    match frac_digits.pop() {
                        None => {
                            integer += 1.0;
                            break;
                        }
                        Some(d) if (d as u32) + 1 < radix => {
                            frac_digits.push(d + 1);
                            break;
                        }
                        Some(_) => {}
                    }
                }
                break;
            }
            if fraction < delta {
                break;
            }
        }
    }
    let mut int_digits: Vec<u8> = Vec::new();
    // Past 2^53 the low digits are zeros.
    while integer / radix as f64 >= 9007199254740992.0 {
        integer /= radix as f64;
        int_digits.push(b'0');
    }
    loop {
        let r = integer % radix as f64;
        int_digits.push(chars[r as usize]);
        integer = (integer - r) / radix as f64;
        if integer <= 0.0 {
            break;
        }
    }
    let mut s = String::new();
    if neg {
        s.push('-');
    }
    s.extend(int_digits.iter().rev().map(|&c| c as char));
    if !frac_digits.is_empty() {
        s.push('.');
        s.extend(frac_digits.iter().map(|&d| chars[d as usize] as char));
    }
    s
}

// ---- RegExp's generic algorithms (through `exec`) ----

/// Whether `rx` is a RegExp whose `exec` is the builtin one, as are the
/// getters of `flags` and of the flags it reads: its methods' fast paths
/// (which take the flags it was made with) then do what the generic
/// algorithms would.
pub(crate) fn pristine(vm: &mut Vm, rx: Value) -> Result<bool> {
    pristine_for(vm, rx, None)
}

/// [`pristine`], and its `Symbol.<k>` method (`regexp_fns[1 + k]`) the
/// builtin one too. Quick for a RegExp of the usual shape while
/// `RegExp.prototype` keeps the shape it had when its methods and
/// getters were last all found the builtin ones, and the slots they were
/// in stay relied on (`Vm::relied_slots`) since: a protector of that one
/// prototype, as `symbol::protector` of all. `RegExp.prototype` is then
/// a prototype, so that every store to one of its slots asks whether it
/// is relied on, and storing another value in one (redefining an
/// accessor stores a new getter-setter pair) moves `jit_proto_epoch`
/// (which clears them). A change to another prototype costs nothing
/// here.
#[inline(always)]
fn pristine_for(vm: &mut Vm, rx: Value, k: Option<usize>) -> Result<bool> {
    if !is_class(rx, Class::RegExp) {
        return Ok(false);
    }
    if Obj::of(rx).shape() == vm.regexp_shapes.1 {
        // SAFETY: the current realm's `RegExp.prototype`, a live object.
        let rp = unsafe { Obj::from_ptr(vm.regexp_prototype) };
        if rp.shape() == vm.regexp_proto_shape
            && (vm.regexp_relied.0 == vm.jit_proto_epoch() || pristine_again(vm, rp, k))
        {
            return Ok(true);
        }
    }
    pristine_slow(vm, rx, k)
}

/// After `jit_proto_epoch` moved, which cleared the relied slots (any
/// relied prototype's change, or code dropped), whether
/// `RegExp.prototype`, of the shape [`pristine_slow`] last noted, still
/// has the builtins `pristine_for(k)` needs in the slots it noted: the
/// answer, without a lookup. Those slots are relied on again (all the
/// builtins found in them) only after a number of such checks: a loop
/// that changes a prototype each time around, as a delete from one,
/// clears them each time.
#[cold]
#[inline(never)]
fn pristine_again(vm: &mut Vm, rp: Obj, k: Option<usize>) -> bool {
    // SAFETY: the slots `regexp_slots` locates are `rp`'s (of its shape
    // then, which it still has), and an accessor's slot holds its
    // getter-setter pair (from 6 on).
    let at = |i: usize| unsafe { Object::slot(rp.ptr(), vm.regexp_slots[i]) };
    let read = |i: usize| unsafe { if i >= 6 { *Obj::of(*at(i)).elems() } else { *at(i) } };
    let ok = |i: usize| read(i) == object_value(vm.regexp_fns[i]);
    if !(ok(0) && k.is_none_or(|k| ok(1 + k) && (!copies(k) || ok(1))) && (6..crate::vm::REGEXP_FNS).all(ok)) {
        return false;
    }
    vm.regexp_relied.1 += 1;
    if vm.regexp_relied.1 >= 64 && (1..6).all(ok) {
        let slots: [usize; crate::vm::REGEXP_FNS] = std::array::from_fn(|i| at(i) as usize);
        vm.relied_slots.extend(slots);
        vm.regexp_relied = (vm.jit_proto_epoch(), 0);
    }
    true
}

/// Whether `Symbol.<k>` (`matchAll`, `split`) makes a copy of the
/// RegExp: `Construct(C, « R, flags »)`, whose IsRegExp reads its
/// `Symbol.match` (ES2025 22.2.4.1 step 1, 7.2.8 step 2), so that one
/// must be the builtin too for the fast path.
#[inline(always)]
const fn copies(k: usize) -> bool {
    matches!(k, 1 | 4)
}

/// [`pristine_for`] by lookups (the prototype's slots noted, for its
/// quick check).
#[cold]
#[inline(never)]
fn pristine_slow(vm: &mut Vm, rx: Value, k: Option<usize>) -> Result<bool> {
    // (Without calling a getter: the generic algorithms will. Not through
    // a proxy, whose traps they call.)
    let o = Obj::of(rx);
    if crate::host_exotic::chain_has_exotic(vm, o) {
        return Ok(false);
    }
    // Whether slot `slot` of `h` holds `regexp_fns[i]` (a getter's from 6
    // on).
    let builtin = |vm: &Vm, h: Obj, slot: u32, i: usize| unsafe {
        let v = h.field(slot);
        let v = match (vm.is_accessor(h, slot), i >= 6) {
            (true, true) => *Obj::of(v).elems(),
            (false, false) => v,
            _ => return false,
        };
        v == object_value(vm.regexp_fns[i])
    };
    let found = |vm: &Vm, i: usize| vm.lookup(o, vm.regexp_atoms[i]).is_some_and(|(h, slot)| builtin(vm, h, slot, i));
    let method = |vm: &Vm, k: usize| found(vm, 1 + k) && (!copies(k) || found(vm, 1));
    if !(found(vm, 0) && k.is_none_or(|k| method(vm, k)) && (6..crate::vm::REGEXP_FNS).all(|i| found(vm, i))) {
        return Ok(false);
    }
    // (The prototype's all the builtins: relied on, for the next time.)
    let rp = unsafe { Obj::from_ptr(vm.regexp_prototype) };
    if crate::host_exotic::is_exotic(vm, rp) {
        return Ok(true);
    }
    vm.make_prototype(rp);
    let s = rp.shape().live();
    let mut slots = [0; crate::vm::REGEXP_FNS];
    for (i, slot) in slots.iter_mut().enumerate() {
        match s.lookup(vm.regexp_atoms[i]) {
            Some(j) if builtin(vm, rp, j, i) => *slot = s.location(j),
            _ => return Ok(true),
        }
    }
    vm.relied_slots.extend(slots.iter().map(|&j| unsafe { Object::slot(rp.ptr(), j) } as usize));
    vm.regexp_slots = slots;
    vm.regexp_proto_shape = rp.shape();
    vm.regexp_relied = (vm.jit_proto_epoch(), 0);
    Ok(true)
}

/// RegExpExec(r, s): `r.exec(s)` (an object or null), or the builtin's.
#[inline(always)]
fn rx_exec(vm: &mut Vm, r: Value, s: Value) -> Result<Fresh<'_>> {
    rx_exec_raw(vm, r, s).map(Fresh::new)
}

#[cold]
#[inline(never)]
fn rx_exec_raw(vm: &mut Vm, r: Value, s: Value) -> Result<Value> {
    let a = vm.intern_name("exec");
    let sc_exec = Scope::new(vm);
    let exec = vm.get_atom_b(r, a)?.root(&sc_exec);
    if crate::props::is_callable(exec.peek()) {
        let res = vm.call_b(exec.peek(), r, &[s])?;
        if !crate::props::is_object(res.peek()) && !res.peek().is_null() {
            return Err(Error::type_error("exec result must be an object or null"));
        }
        return Ok(res.peek());
    }
    if regexp_of(r).is_none() {
        return Err(Error::type_error("RegExp method called on an incompatible receiver"));
    }
    vm.with_args(&[s], |vm, a| regexp_exec(vm, r, a))
}

/// ToString(Get(o, name)), as units.
#[cold]
#[inline(never)]
fn get_units(vm: &mut Vm, o: Value, name: &str) -> Result<Vec<u16>> {
    let sc_v = Scope::new(vm);
    let v = get_named(vm, o, name)?.root(&sc_v);
    let s = vm.to_string_b(v.peek())?;
    Ok(string_units(s.peek()).unwrap_or(&[]).to_vec())
}

/// Get(o, name), `name` an index (`"0"`) or a name.
#[inline(always)]
fn get_named<'v>(vm: &'v mut Vm, o: Value, name: &str) -> Result<Fresh<'v>> {
    get_named_raw(vm, o, name).map(Fresh::new)
}

#[cold]
#[inline(never)]
fn get_named_raw(vm: &mut Vm, o: Value, name: &str) -> Result<Value> {
    match name.parse::<i32>() {
        Ok(i) => vm.get_keyed_b(o, Value::from_i32(i)).map(Fresh::take),
        Err(_) => {
            let a = vm.intern_name(name);
            vm.get_atom_b(o, a).map(Fresh::take)
        }
    }
}

/// ToLength(Get(o, name)).
#[cold]
#[inline(never)]
fn get_length(vm: &mut Vm, o: Value, name: &str) -> Result<f64> {
    let v = get_named(vm, o, name)?;
    let d = to_number(v.peek());
    if vm.conv_failed() {
        return Err(vm.take_conv_error());
    }
    Ok(if d.is_nan() || d <= 0.0 { 0.0 } else { d.trunc().min(9007199254740991.0) })
}

#[cold]
#[inline(never)]
fn set_last_index(vm: &mut Vm, r: Value, v: f64) -> Result<()> {
    let a = vm.a_last_index;
    vm.put_key(r, crate::vm::Key::Name(a), Value::number(v))
}

/// AdvanceStringIndex(s, i, unicode).
#[cold]
#[inline(never)]
fn advance(s: &[u16], i: f64, unicode: bool) -> f64 {
    let k = i as usize;
    if unicode && k + 1 < s.len() && (0xD800..0xDC00).contains(&s[k]) && (0xDC00..0xE000).contains(&s[k + 1]) {
        i + 2.0
    } else {
        i + 1.0
    }
}

/// Whether a `flags` string has `c` (and `u` or `v`, unicode).
#[cold]
#[inline(never)]
fn flags_have(f: &[u16], c: u8) -> bool {
    // (Not `contains`: a second caller of `[u16]`'s took it out of line,
    // and the regex search's with it: RegExp 8% slower.)
    f.contains(&(c as u16))
}

/// `RegExp.prototype[Symbol.match]` generically.
#[inline(always)]
fn rx_match(vm: &mut Vm, r: Value, s: Value) -> Result<Fresh<'_>> {
    rx_match_raw(vm, r, s).map(Fresh::new)
}

#[cold]
#[inline(never)]
fn rx_match_raw(vm: &mut Vm, r: Value, s: Value) -> Result<Value> {
    let flags = get_units(vm, r, "flags")?;
    if !flags_have(&flags, b'g') {
        return rx_exec(vm, r, s).map(Fresh::take);
    }
    let unicode = flags_have(&flags, b'u') || flags_have(&flags, b'v');
    set_last_index(vm, r, 0.0)?;
    let su = string_units(s).unwrap_or(&[]).to_vec();
    // take: rooted below; nothing between collects.
    let out = vm.mu().new_array().v();
    let mut n = 0;
    // (`out` rooted across `exec`'s calls.)
    let held = Scope::new(vm);
    let _rooted = held.roots([out]);
    loop {
        let sc_res = Scope::new(vm);
        let res = rx_exec(vm, r, s)?.root(&sc_res);
        if res.peek().is_null() {
            return Ok(if n == 0 { Value::NULL } else { out });
        }
        // (Maybe `exec`'s new object, the receiver of a proxy's trap on
        // its prototype chain: rooted across the trap's lookup.)
        let m = {
            let sc = Scope::new(vm);
            let _held = sc.roots([res.peek()]);
            get_units(vm, res.peek(), "0")
        }?;
        let sc_mv = Scope::new(vm);
        let mv = vm.mu().new_string(&m).root(&sc_mv);
        crate::vm::array_push(vm, out, &[mv.v()])?;
        n += 1;
        if m.is_empty() {
            let i = get_length(vm, r, "lastIndex")?;
            set_last_index(vm, r, advance(&su, i, unicode))?;
        }
    }
}

/// `RegExp.prototype[Symbol.search]` generically.
#[inline(always)]
fn rx_search(vm: &mut Vm, r: Value, s: Value) -> Result<Fresh<'_>> {
    rx_search_raw(vm, r, s).map(Fresh::new)
}

#[cold]
#[inline(never)]
fn rx_search_raw(vm: &mut Vm, r: Value, s: Value) -> Result<Value> {
    let a = vm.a_last_index;
    // (`prev`, maybe a getter's only, then `exec`'s result rooted across
    // the calls after.)
    let sc = Scope::new(vm);
    let prev = vm.get_atom_b(r, a)?.root(&sc);
    // (SameValue by bits: a number that is 0 is the int32 0 or ±0.0;
    // keeping `same_value` to its callers keeps it inlined there.)
    let same = |x: Value, y: Value| {
        x.to_bits() == y.to_bits()
            || x.is_number()
                && y.is_number()
                && x.to_number() == y.to_number()
                && x.to_number().is_sign_negative() == y.to_number().is_sign_negative()
    };
    if !same(prev.peek(), Value::from_i32(0)) {
        set_last_index(vm, r, 0.0)?;
    }
    let res = rx_exec(vm, r, s)?.root(&sc);
    let cur = vm.get_atom_b(r, a)?;
    if !same(cur.peek(), prev.peek()) {
        vm.put_key(r, crate::vm::Key::Name(a), prev.peek())?;
    }
    if res.peek().is_null() {
        return Ok(Value::from_i32(-1));
    }
    let ai = vm.intern_name("index");
    vm.get_atom_b(res.peek(), ai).map(Fresh::take)
}

/// GetSubstitution of `template` for match `matched` at `position` in
/// `s`, its captures `caps` (`None`: undefined) and named groups `named`
/// (an object, or undefined).
#[cold]
#[inline(never)]
fn substitution(
    vm: &mut Vm,
    matched: &[u16],
    s: &[u16],
    position: usize,
    caps: &[Option<Vec<u16>>],
    named: Value,
    t: &[u16],
) -> Result<Vec<u16>> {
    let mut out = Vec::new();
    let mut i = 0;
    let tail = (position + matched.len()).min(s.len());
    while i < t.len() {
        let c = t[i];
        if c != b'$' as u16 || i + 1 == t.len() {
            out.push(c);
            i += 1;
            continue;
        }
        // (Past the longest string: checked at each `$` pattern, as one
        // copies up to the whole string.)
        check_string_len(out.len())?;
        let n = t[i + 1];
        match n {
            0x24 => {
                out.push(0x24);
                i += 2;
            }
            0x26 => {
                out.extend_from_slice(matched);
                i += 2;
            }
            0x60 => {
                out.extend_from_slice(&s[..position.min(s.len())]);
                i += 2;
            }
            0x27 => {
                out.extend_from_slice(&s[tail..]);
                i += 2;
            }
            0x30..=0x39 => {
                let d1 = (n - 0x30) as usize;
                let two = t.get(i + 2).filter(|&&d| (0x30..=0x39).contains(&d)).map(|&d| d1 * 10 + (d - 0x30) as usize);
                let (g, len) = match two {
                    Some(g) if g >= 1 && g <= caps.len() => (g, 3),
                    _ => (d1, 2),
                };
                if g == 0 || g > caps.len() {
                    out.push(c);
                    i += 1;
                    continue;
                }
                if let Some(cap) = &caps[g - 1] {
                    out.extend_from_slice(cap);
                }
                i += len;
            }
            0x3C if !named.is_undefined() => match t[i + 2..].iter().position(|&c| c == b'>' as u16) {
                Some(k) => {
                    let sc_name = Scope::new(vm);
                    let name = vm.mu().new_string(&t[i + 2..i + 2 + k]).root(&sc_name);
                    let key = crate::intrinsics::to_property_key(vm, name.v())?;
                    let sc_v = Scope::new(vm);
                    let v = vm.get_key_b(named, key)?.root(&sc_v);
                    if !v.peek().is_undefined() {
                        let sv = vm.to_string_b(v.peek())?;
                        push_string(&mut out, sv.peek())?;
                    }
                    i += k + 3;
                }
                None => {
                    out.push(c);
                    i += 1;
                }
            },
            _ => {
                out.push(c);
                i += 1;
            }
        }
    }
    Ok(out)
}

/// `RegExp.prototype[Symbol.replace]` generically.
#[inline(always)]
fn rx_replace(vm: &mut Vm, r: Value, s: Value, replace: Value) -> Result<Fresh<'_>> {
    rx_replace_raw(vm, r, s, replace).map(Fresh::new)
}

#[cold]
#[inline(never)]
fn rx_replace_raw(vm: &mut Vm, r: Value, s: Value, replace: Value) -> Result<Value> {
    let su = string_units(s).unwrap_or(&[]).to_vec();
    let functional = crate::props::is_callable(replace);
    let template = if functional {
        Vec::new()
    } else {
        let t = vm.to_string_b(replace)?;
        string_units(t.peek()).unwrap_or(&[]).to_vec()
    };
    let flags = get_units(vm, r, "flags")?;
    let global = flags_have(&flags, b'g');
    let unicode = flags_have(&flags, b'u') || flags_have(&flags, b'v');
    if global {
        set_last_index(vm, r, 0.0)?;
    }
    // (The results, `exec`'s own objects maybe, kept in the handles for
    // both loops: the second runs user code. Each is read from there, where
    // a collection updates it, so cells may move in the getters and
    // conversions (not in a handle scope, which would pin everything to
    // the end; only the replacer's call has one). The handles are dropped
    // here, on errors too.)
    let base = vm.handles.len();
    let result = (|| -> Result<Value> {
        loop {
            // take: pushed to vm.handles after the test.
            let res = rx_exec(vm, r, s)?.take();
            if res.is_null() {
                break;
            }
            vm.handles.push(res);
            if !global {
                break;
            }
            let m = get_units(vm, res, "0")?;
            if m.is_empty() {
                let i = get_length(vm, r, "lastIndex")?;
                set_last_index(vm, r, advance(&su, i, unicode))?;
            }
        }
        let mut out = Vec::new();
        let mut next = 0;
        for i in base..vm.handles.len() {
            let res = vm.handles[i];
            let n = get_length(vm, res, "length")?;
            let ncaps = (n - 1.0).max(0.0) as usize;
            let matched = get_units(vm, res, "0")?;
            let ai = vm.intern_name("index");
            // take: converted at once.
            let pv = vm.get_atom_b(res, ai)?.take();
            // (22.2.6.11 step 14.i: `? ToIntegerOrInfinity`, before the
            // captures are read.)
            let p = vm.integer_of(pv)?;
            let position = if p.is_nan() { 0 } else { p.max(0.0).min(su.len() as f64) as usize };
            // (`length` is the result's, which user code sets: the
            // captures are read one by one, not room made for them all,
            // and an abrupt one throws. A template refers to the first 99
            // alone, `$1` to `$99`: the others are read and converted,
            // not kept. A replacer is given them all, as arguments: past
            // the most a call takes, a RangeError.)
            let mut caps = Vec::new();
            for k in 1..=ncaps {
                if functional && k + 3 > crate::array::APPLY_MAX {
                    return Err(Error::range_error("Too many arguments in function call"));
                }
                // take: checked, then given at once to to_string.
                let v = vm.get_keyed_b(res, Value::number(k as f64))?.take();
                if !functional && k > 99 {
                    if !v.is_undefined() {
                        let _ = vm.to_string_b(v)?;
                    }
                    continue;
                }
                caps.push(if v.is_undefined() {
                    None
                } else {
                    let sv = vm.to_string_b(v)?;
                    Some(string_units(sv.peek()).unwrap_or(&[]).to_vec())
                });
            }
            let ag = vm.intern_name("groups");
            // (`named`, maybe a getter's only, rooted across the
            // substitution's getters and the replacer's call, in a slot of
            // its own: its object, once made, stored over it.)
            // take: pushed to its own slot of `vm.handles` on the next line.
            let named = vm.get_atom_b(res, ag)?.take();
            let depth = vm.handles.len();
            vm.handles.push(named);
            let replacement = (|| -> Result<Vec<u16>> {
                Ok(if functional {
                    // (Each string in the handles as it is made: a `Vec` is no
                    // root.)
                    let v = vm.handle_scope(|vm| {
                        // take: pushed to vm.handles on the next line.
                        let mut args = vec![vm.mu().new_string(&matched).v()];
                        vm.handles.push(args[0]);
                        for c in &caps {
                            let v = match c {
                                Some(u) => vm.mu().new_string(u).v(),
                                None => Value::UNDEFINED,
                            };
                            vm.handles.push(v);
                            args.push(v);
                        }
                        args.push(Value::from_i32(position as i32));
                        args.push(s);
                        if !named.is_undefined() {
                            args.push(named);
                        }
                        vm.call_b(replace, Value::UNDEFINED, &args).map(Fresh::take)
                    })?;
                    let sv = vm.to_string_b(v)?;
                    // (Past the longest string, if it is used: thrown before a long
                    // string's units are read.)
                    if position >= next {
                        check_string_len(out.len() + (position - next) + string_len(sv.peek()).unwrap_or(0))?;
                    }
                    string_units(sv.peek()).unwrap_or(&[]).to_vec()
                } else {
                    let named =
                        if named.is_undefined() { named } else { object_value(vm.to_obj_b(named)?.take().ptr()) };
                    vm.handles[depth] = named;
                    substitution(vm, &matched, &su, position, &caps, named, &template)?
                })
            })();
            vm.handles.truncate(depth);
            let replacement = replacement?;
            if position >= next {
                out.extend_from_slice(&su[next..position]);
                out.extend_from_slice(&replacement);
                next = (position + matched.len()).min(su.len());
                check_string_len(out.len())?;
            }
        }
        out.extend_from_slice(&su[next.min(su.len())..]);
        vm.try_new_string(&out)
    })();
    vm.handles.truncate(base);
    result
}

/// SpeciesConstructor(r, %RegExp%).
#[inline(always)]
fn rx_species(vm: &mut Vm, r: Value) -> Result<Fresh<'_>> {
    rx_species_raw(vm, r).map(Fresh::new)
}

#[cold]
#[inline(never)]
fn rx_species_raw(vm: &mut Vm, r: Value) -> Result<Value> {
    let a_c = vm.a_constructor;
    // (`regexp`, maybe a getter's only, rooted across the getters after.)
    let sc = Scope::new(vm);
    let regexp = vm.get_atom_b(object_value(vm.regexp_prototype), a_c)?.root(&sc);
    rx_species_of(vm, r, regexp.peek()).map(Fresh::take)
}

/// [`rx_species`], `%RegExp%` being `regexp`.
#[inline(always)]
fn rx_species_of(vm: &mut Vm, r: Value, regexp: Value) -> Result<Fresh<'_>> {
    rx_species_of_raw(vm, r, regexp).map(Fresh::new)
}

fn rx_species_of_raw(vm: &mut Vm, r: Value, regexp: Value) -> Result<Value> {
    let a_c = vm.a_constructor;
    let sc = Scope::new(vm);
    let c = vm.get_atom_b(r, a_c)?.root(&sc);
    if c.peek().is_undefined() {
        return Ok(regexp);
    }
    if !crate::props::is_object(c.peek()) {
        return Err(Error::type_error("object.constructor is not an object"));
    }
    let a_s = vm.intern_name(&format!("{}Symbol.species", crate::symbol::SYMBOL_MARK));
    // (Maybe a getter's new object, a proxy maybe, held across its
    // trap's lookup: rooted.)
    let sp = vm.get_atom_b(c.peek(), a_s)?;
    if sp.peek().is_undefined() || sp.peek().is_null() {
        return Ok(regexp);
    }
    // (A constructor's check through `construct`, which the caller does:
    // its own callers keep `is_constructor` inlined.)
    if !crate::props::is_callable(sp.peek()) {
        return Err(Error::type_error("object.constructor[Symbol.species] is not a constructor"));
    }
    Ok(sp.peek())
}

/// Whether `r`'s SpeciesConstructor is `%RegExp%`, found without
/// calling anything: its `constructor` a data property, `RegExp`'s
/// `@@species` the builtin getter. Quick for a RegExp of the usual shape
/// while `RegExp.prototype` and `RegExp` keep the shapes they had when
/// last found so (the slots then read where they were).
#[inline(always)]
fn species_pristine(vm: &mut Vm, r: Value) -> bool {
    unsafe {
        let (rp, rc) = (vm.regexp_prototype, vm.regexp_constructor);
        let (ps, cs) = vm.regexp_species_shapes;
        if Obj::of(r).shape() == vm.regexp_shapes.1
            && Obj::from_ptr(rp).shape() == ps
            && Obj::from_ptr(rc).shape() == cs
        {
            let [pl, cl] = vm.regexp_species_slots;
            // (An accessor's slot holds its getter-setter pair.)
            return *Object::slot(rp, pl) == object_value(rc)
                && *(*as_object(*Object::slot(rc, cl))).elems.get() == vm.regexp_species_getter;
        }
    }
    species_pristine_slow(vm, r)
}

/// Whether `g` is `RegExp`'s builtin `@@species` getter.
fn builtin_species(g: Value) -> bool {
    g.is_cell() && {
        let g = Obj::of(g);
        g.class() == Class::Native && g.code().live().name == "get [Symbol.species]"
    }
}

/// [`species_pristine`] by lookups (the slots noted, for its quick
/// check).
#[cold]
#[inline(never)]
fn species_pristine_slow(vm: &mut Vm, r: Value) -> bool {
    let o = Obj::of(r);
    if crate::host_exotic::chain_has_exotic(vm, o) {
        return false;
    }
    let a_c = vm.a_constructor;
    let mut p = o;
    let d = loop {
        if let Some(d) = vm.own_property(p, crate::vm::Key::Name(a_c)) {
            break d;
        }
        let proto = p.shape().live().proto;
        if !proto.is_cell() {
            return false;
        }
        p = Obj::of(proto);
    };
    if d.is_accessor() || d.value != Some(object_value(vm.regexp_constructor)) {
        return false;
    }
    let a_s = vm.a_sym_species;
    let rc = vm.regexp_constructor_obj();
    let Some(g) = vm.own_property(rc, crate::vm::Key::Name(a_s)).and_then(|d| d.get).filter(|&g| builtin_species(g))
    else {
        return false;
    };
    // (Where they are, for the next time: `constructor` a data property
    // of the prototype, `@@species` an accessor of `RegExp`.)
    let rp = vm.regexp_prototype;
    let (ps, cs) = (unsafe { Obj::from_ptr(rp) }.shape().live(), rc.shape().live());
    if let (Some(i), Some(j)) = (ps.lookup(a_c), cs.lookup(a_s))
        && !vm.is_accessor(unsafe { Obj::from_ptr(rp) }, i)
        && vm.is_accessor(rc, j)
    {
        vm.regexp_species_shapes = (unsafe { Obj::from_ptr(rp) }.shape(), rc.shape());
        vm.regexp_species_slots = [ps.location(i), cs.location(j)];
        vm.regexp_species_getter = g;
    }
    true
}

/// `RegExp.prototype[Symbol.split]` generically: a sticky copy (of the
/// species constructor) tried at each position.
#[inline(always)]
fn rx_split(vm: &mut Vm, r: Value, s: Value, limit: Value) -> Result<Fresh<'_>> {
    rx_split_raw(vm, r, s, limit).map(Fresh::new)
}

#[cold]
#[inline(never)]
fn rx_split_raw(vm: &mut Vm, r: Value, s: Value, limit: Value) -> Result<Value> {
    let sc_c = Scope::new(vm);
    let c = rx_species(vm, r)?.root(&sc_c);
    // (The constructor, maybe a getter's only, rooted across `flags`'
    // getter and its string's making; the splitter and the result across
    // everything after, `exec`'s calls.)
    let (splitter, unicode) = vm.rooted(&[c.peek()], |vm| {
        let mut flags = get_units(vm, r, "flags")?;
        let unicode = flags_have(&flags, b'u') || flags_have(&flags, b'v');
        if !flags_have(&flags, b'y') {
            flags.push(b'y' as u16);
        }
        let sc_fv = Scope::new(vm);
        let fv = vm.mu().new_string(&flags).root(&sc_fv);
        Ok::<_, Error>((crate::intrinsics::construct(vm, c.peek(), &[r, fv.v()])?, unicode))
    })?;
    let out = {
        let sc = Scope::new(vm);
        let _held = sc.roots([splitter]);
        vm.mu().new_array().v()
    };
    {
        let sc = Scope::new(vm);
        let _held = sc.roots([splitter, out, Value::UNDEFINED]);
        rx_split_with(vm, s, limit, splitter, out, unicode).map(Fresh::take)
    }
}

/// [`rx_split`] by `splitter` into `out` (both rooted, and a handle after
/// them free for each match).
#[inline(always)]
fn rx_split_with(vm: &mut Vm, s: Value, limit: Value, splitter: Value, out: Value, unicode: bool) -> Result<Fresh<'_>> {
    rx_split_with_raw(vm, s, limit, splitter, out, unicode).map(Fresh::new)
}

fn rx_split_with_raw(vm: &mut Vm, s: Value, limit: Value, splitter: Value, out: Value, unicode: bool) -> Result<Value> {
    let slot = vm.handles.len() - 1;
    let lim = if limit.is_undefined() {
        u32::MAX as f64
    } else {
        let d = to_number(limit);
        if vm.conv_failed() {
            return Err(vm.take_conv_error());
        }
        crate::interp::to_int32(d) as u32 as f64
    };
    if lim == 0.0 {
        return Ok(out);
    }
    let su = string_units(s).unwrap_or(&[]).to_vec();
    let size = su.len();
    let mut n = 0.0;
    if size == 0 {
        if rx_exec(vm, splitter, s)?.peek().is_null() {
            crate::vm::array_push(vm, out, &[s])?;
        }
        return Ok(out);
    }
    let (mut p, mut q) = (0usize, 0usize);
    while q < size {
        set_last_index(vm, splitter, q as f64)?;
        let sc_z = Scope::new(vm);
        let z = rx_exec(vm, splitter, s)?.root(&sc_z);
        if z.peek().is_null() {
            q = advance(&su, q as f64, unicode) as usize;
            continue;
        }
        // (Read after the getters below.)
        vm.handles[slot] = z.peek();
        let e = (get_length(vm, splitter, "lastIndex")? as usize).min(size);
        if e == p {
            q = advance(&su, q as f64, unicode) as usize;
            continue;
        }
        let sc_part = Scope::new(vm);
        let part = vm.mu().new_string(&su[p..q]).root(&sc_part);
        crate::vm::array_push(vm, out, &[part.v()])?;
        n += 1.0;
        if n == lim {
            return Ok(out);
        }
        p = e;
        let ncaps = (get_length(vm, z.peek(), "length")? - 1.0).max(0.0) as usize;
        // (A result whose `length` is user code's: up to `lim` of its
        // captures go into the array, a RangeError if the heap can't hold
        // them. Each is read before it is stored (steps 21.k–m), so the
        // error comes first only where no read is seen (`reads_unseen`),
        // else when the array must grow past the heap's room.)
        let fits = vm.check_array_room(n + (ncaps as f64).min(lim - n));
        if fits.is_err() && reads_unseen(z.peek()) {
            return fits.map(|()| out);
        }
        for k in 1..=ncaps {
            let sc_v = Scope::new(vm);
            let v = vm.get_keyed_b(z.peek(), Value::number(k as f64))?.root(&sc_v);
            if fits.is_err() {
                check_push_room(vm, out)?;
            }
            crate::vm::array_push(vm, out, &[v.peek()])?;
            n += 1.0;
            if n == lim {
                return Ok(out);
            }
        }
        q = p;
    }
    let sc_part = Scope::new(vm);
    let part = vm.mu().new_string(&su[p.min(size)..]).root(&sc_part);
    crate::vm::array_push(vm, out, &[part.v()])?;
    Ok(out)
}

/// Whether reading `o`'s indexed properties runs nothing and throws
/// nothing: an ordinary object or array whose elements are data (no
/// index among its names, no attribute; an array's far ones are data
/// too, see `far`), on a chain of such objects without elements.
pub(crate) fn reads_unseen(o: Value) -> bool {
    use crate::object::{EXTERNAL, PROTOTYPE};
    if !o.is_cell() {
        return false;
    }
    let mut obj = Obj::of(o);
    let far = if obj.class() == Class::Array { crate::far::FAR } else { 0 };
    if !matches!(obj.class(), Class::Plain | Class::Array) || obj.flags() & !(EXTERNAL | PROTOTYPE | far) != 0 {
        return false;
    }
    loop {
        let p = obj.shape().live().proto;
        if !p.is_cell() {
            return true;
        }
        obj = Obj::of(p);
        if !matches!(obj.class(), Class::Plain | Class::Array)
            || obj.flags() & !(EXTERNAL | PROTOTYPE) != 0
            || obj.elems_len() != 0
        {
            return false;
        }
    }
}

/// A RangeError if pushing onto the array `out` must grow its elements
/// past the heap's room (as `Vm::reserve_elems` grows them): the new
/// elements while the old are still there, and the earlier ones, not
/// yet collected, as many words as the new together.
pub(crate) fn check_push_room(vm: &Vm, out: Value) -> Result<()> {
    let o = Obj::of(out);
    let len = o.elems_len() as usize;
    let cap = crate::raw::values_cap(o.elems()).unwrap_or(0);
    if len < cap {
        return Ok(());
    }
    vm.check_array_room((cap + 2 * (len + 1).max(cap * 2).max(4)) as f64)
}

/// `RegExp.prototype[Symbol.matchAll]` (22.2.6.9): a copy (of the
/// species constructor) from `lastIndex`, and a RegExp String Iterator
/// over its matches, which finds them one per `next()`.
#[inline(always)]
fn rx_match_all(vm: &mut Vm, r: Value, s: Value) -> Result<Fresh<'_>> {
    rx_match_all_raw(vm, r, s).map(Fresh::new)
}

#[cold]
#[inline(never)]
fn rx_match_all_raw(vm: &mut Vm, r: Value, s: Value) -> Result<Value> {
    let sc_c = Scope::new(vm);
    let c = rx_species(vm, r)?.root(&sc_c);
    // (The constructor, maybe a getter's only, then the matcher, rooted
    // across the getters and conversion after.)
    let (matcher, flags) = vm.rooted(&[c.peek()], |vm| {
        let flags = get_units(vm, r, "flags")?;
        let sc_fv = Scope::new(vm);
        let fv = vm.mu().new_string(&flags).root(&sc_fv);
        Ok::<_, Error>((crate::intrinsics::construct(vm, c.peek(), &[r, fv.v()])?, flags))
    })?;
    let held = Scope::new(vm);
    let _rooted = held.roots([matcher]);
    let li = get_length(vm, r, "lastIndex")?;
    set_last_index(vm, matcher, li)?;
    let global = flags_have(&flags, b'g');
    let unicode = flags_have(&flags, b'u') || flags_have(&flags, b'v');
    regexp_string_iterator(vm, matcher, s, global, unicode).map(Fresh::take)
}

// A RegExp String Iterator's state's cells: the matcher (`undefined` once
// done: its [[Done]]), the string, [[Global]] and [[Unicode]].
const RSI_MATCHER: usize = 0;
const RSI_STRING: usize = 1;
const RSI_GLOBAL: usize = 2;
const RSI_UNICODE: usize = 3;

/// CreateRegExpStringIterator(R, S, global, fullUnicode) (22.2.9.1).
#[inline(always)]
fn regexp_string_iterator(vm: &mut Vm, matcher: Value, s: Value, global: bool, unicode: bool) -> Result<Fresh<'_>> {
    regexp_string_iterator_raw(vm, matcher, s, global, unicode).map(Fresh::new)
}

fn regexp_string_iterator_raw(vm: &mut Vm, matcher: Value, s: Value, global: bool, unicode: bool) -> Result<Value> {
    // (Each rooted while the next cell is made.)
    let held = Scope::new(vm);
    let _rooted = held.roots([matcher, s]);
    let sc_state = Scope::new(vm);
    let state = crate::array::new_array_of(vm, &[matcher, s, Value::from_bool(global), Value::from_bool(unicode)])?
        .root(&sc_state);
    let proto = crate::symbol::Root::RegExpStringIteratorPrototype;
    Ok({
        let sc = Scope::new(vm);
        let _held = sc.roots([state.peek()]);
        crate::symbol::iterator_with_state(vm, Class::RegExpStringIterator, proto, state.peek())
    })
}

/// `%RegExpStringIteratorPrototype%.next()` (22.2.9.2.1): one RegExpExec
/// of the matcher; past an empty match of a global one, `lastIndex`
/// advanced.
pub(crate) fn regexp_string_iterator_next(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    if !is_class(this, Class::RegExpStringIterator) {
        return Err(Error::type_error("%RegExpStringIteratorPrototype%.next called on an incompatible receiver"));
    }
    let sc = Scope::new(vm);
    match regexp_string_iterator_step(vm, this)?.root(&sc) {
        Some(m) => crate::symbol::iter_result(vm, m.v(), false).map(Fresh::take),
        None => crate::symbol::iter_result(vm, Value::UNDEFINED, true).map(Fresh::take),
    }
}

/// [`regexp_string_iterator_next`] of RegExp String Iterator `this`,
/// without its result object (for-of's, whose result is unobservable):
/// the match, `None` when done.
#[inline(always)]
pub(crate) fn regexp_string_iterator_step(vm: &mut Vm, this: Value) -> Result<Fresh<'_, Option<Value>>> {
    regexp_string_iterator_step_raw(vm, this).map(Fresh::new)
}

fn regexp_string_iterator_step_raw(vm: &mut Vm, this: Value) -> Result<Option<Value>> {
    // (Its state: a hidden array of its own, dense, read and written in
    // place.)
    let state = Obj::of(Value::from_bits(Obj::of(this).code() as u64));
    let matcher = state.elem(RSI_MATCHER);
    if matcher.is_undefined() {
        return Ok(None);
    }
    let s = state.elem(RSI_STRING);
    let global = state.elem(RSI_GLOBAL) == Value::TRUE;
    let unicode = state.elem(RSI_UNICODE) == Value::TRUE;
    // (A throw below leaves it as it was: the next `next()` execs again,
    // as the spec's has it since ES2026, the iterator not a generator any
    // more, tc39/ecma262#3559; a `next()` from the `exec` runs too.)
    let (res, empty) = match rsi_exec_pristine(vm, matcher, s)? {
        Some(r) => r,
        None => {
            let sc_res = Scope::new(vm);
            let res = rx_exec(vm, matcher, s)?.root(&sc_res);
            // (`res`, maybe `exec`'s only, rooted across its getter.)
            let empty = !res.peek().is_null() && global && {
                let sc = Scope::new(vm);
                let _held = sc.roots([res.peek()]);
                get_units(vm, res.peek(), "0")
            }?
            .is_empty();
            (res.peek(), empty)
        }
    };
    if res.is_null() || !global {
        vm.store_element(state, RSI_MATCHER, Value::UNDEFINED);
        return Ok((!res.is_null()).then_some(res));
    }
    if empty {
        // (`res` rooted across `lastIndex`'s conversion and store.)
        vm.rooted(&[res], |vm| {
            let i = get_length(vm, matcher, "lastIndex")?;
            let su = string_units(s).unwrap_or(&[]);
            let next = advance(su, i, unicode);
            set_last_index(vm, matcher, next)
        })?;
    }
    Ok(Some(res))
}

/// RegExpExec(`matcher`, `s`) for a RegExp String Iterator's next(), if
/// `matcher` is a pristine RegExp (its `exec` the builtin, its flags'
/// getters too): the builtin exec's result and whether its match is
/// empty, with no Get of `exec` or of the match's "0" (unobservable for
/// it). `None` for any other matcher.
#[inline(always)]
fn rsi_exec_pristine(vm: &mut Vm, matcher: Value, s: Value) -> Result<Option<(Value, bool)>> {
    if !pristine(vm, matcher)? {
        return Ok(None);
    }
    let re = this_regexp(matcher)?;
    let su = units(s);
    with_caps(vm, |vm, caps| {
        let Some(re) = regexp_match_into(vm, matcher, re, &su, caps)? else {
            return Ok(Some((Value::NULL, false)));
        };
        note_legacy(vm, matcher, s, caps);
        let (x, y) = caps[0].unwrap();
        let m = match_array(vm, re, caps, &su, s)?;
        Ok(Some((m.peek(), x == y)))
    })
}

/// `get RegExp.prototype.flags`: each flag's getter asked.
#[inline(always)]
fn regexp_flags_getter(vm: &mut Vm, this: Value) -> Result<Fresh<'_>> {
    regexp_flags_getter_raw(vm, this).map(Fresh::new)
}

#[cold]
#[inline(never)]
fn regexp_flags_getter_raw(vm: &mut Vm, this: Value) -> Result<Value> {
    if !crate::props::is_object(this) {
        return Err(Error::type_error("RegExp.prototype.flags getter called on non-object"));
    }
    let mut out = String::new();
    for (name, c) in [
        ("hasIndices", 'd'),
        ("global", 'g'),
        ("ignoreCase", 'i'),
        ("multiline", 'm'),
        ("dotAll", 's'),
        ("unicode", 'u'),
        ("unicodeSets", 'v'),
        ("sticky", 'y'),
    ] {
        let a = vm.intern_name(name);
        if crate::interp::to_boolean(vm.get_atom_b(this, a)?.take()) {
            out.push(c);
        }
    }
    Ok(str_value(vm, &out))
}
