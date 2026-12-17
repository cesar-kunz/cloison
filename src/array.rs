//! `Array.prototype`'s methods, generic as the spec has them (over any
//! object with a `length`, through the generic property operations of
//! `props`), with fast paths over a plain array's elements. Installed by
//! [`install`] (`push` is `vm::array_push`, which compiled code calls).

use crate::brand::{Args, Fresh, Handle, Scope};
use crate::interp::{strict_equals, to_boolean, to_number, to_string_units};
use crate::layout::swap_words;
use crate::object::{Class, EXTERNAL, Obj, PROTOTYPE, as_object, object_value};
use crate::props::{is_callable, is_object, same_value};
use crate::raw::{Live, ObjectPtr};
use crate::value::Value;
use crate::vm::{
    Error, Key, NativeFn, Result, Vm, array_push, check_string_len, is_string, push_string, string_len, string_units,
};

pub(crate) fn install(vm: &mut Vm) {
    let ap = vm.array_prototype_obj();
    vm.define_natives(
        ap,
        &[
            ("toString", array_to_string as NativeFn, 0),
            ("toLocaleString", array_to_locale_string, 0),
            ("join", array_join, 1),
            ("concat", array_concat, 1),
            ("reverse", array_reverse, 0),
            ("shift", array_shift, 0),
            ("unshift", array_unshift, 1),
            ("slice", array_slice, 2),
            ("splice", array_splice, 2),
            ("sort", array_sort, 1),
            ("lastIndexOf", array_last_index_of, 1),
            ("every", array_every, 1),
            ("some", array_some, 1),
            ("forEach", array_for_each, 1),
            ("map", array_map, 1),
            ("filter", array_filter, 1),
            ("reduce", array_reduce, 1),
            ("reduceRight", array_reduce_right, 1),
            ("fill", array_fill, 1),
            ("find", array_find, 1),
            ("findIndex", array_find_index, 1),
            ("includes", array_includes, 1),
            ("copyWithin", array_copy_within, 2),
            ("flat", array_flat, 0),
            ("flatMap", array_flat_map, 1),
            ("at", array_at, 1),
            ("findLast", array_find_last, 1),
            ("findLastIndex", array_find_last_index, 1),
            ("toReversed", array_to_reversed, 0),
            ("toSorted", array_to_sorted, 1),
            ("toSpliced", array_to_spliced, 2),
            ("with", array_with, 2),
        ],
    );
    let a_array = vm.intern_name("Array");
    let array = Obj::of(vm.get(object_value(vm.global), a_array).unwrap());
    vm.define_natives(
        array,
        &[
            ("isArray", array_is_array as NativeFn, 1),
            ("of", array_of, 0),
            ("from", array_from, 1),
            ("fromAsync", array_from_async, 1),
        ],
    );
}

fn arg(a: &[Value], i: usize) -> Value {
    a.get(i).copied().unwrap_or(Value::UNDEFINED)
}

/// ToIntegerOrInfinity (7.1.5) of an argument, what its conversion threw
/// thrown (`?`): the method reads and writes nothing after it.
#[inline]
fn to_integer(vm: &mut Vm, v: Value) -> Result<f64> {
    vm.integer_of(v)
}

/// A relative index argument (`slice`'s): `default` if undefined, else
/// counted from `len` if negative, clamped to `0..=len`.
#[inline]
fn relative(vm: &mut Vm, v: Value, len: f64, default: f64) -> Result<f64> {
    if v.is_undefined() {
        return Ok(default);
    }
    let n = to_integer(vm, v)?;
    Ok(if n < 0.0 { (len + n).max(0.0) } else { n.min(len) })
}

/// Whether `o` is a plain array whose elements the fast paths may read
/// directly: no attributes on them, and nothing indexed on its prototype
/// chain (holes are then absent), `Array.prototype` then
/// `Object.prototype`.
fn dense(vm: &Vm, o: Obj) -> bool {
    o.class() == Class::Array && o.flags() & !(EXTERNAL | PROTOTYPE) == 0 && plain_protos(vm, o)
}

/// Whether `o` is an `arguments` object as it was made, but for its
/// elements' and `length`'s values (`builtins::arguments_object_of`'s
/// common one, its elements not its function's parameters), with nothing
/// indexed on `Object.prototype`: its elements read directly, as `dense`'s
/// (`slice.call(arguments)`, `forEach.call(arguments, …)`).
fn plain_arguments(vm: &Vm, o: Obj) -> bool {
    o.shape() == vm.arguments_shape
        && o.flags() & !(EXTERNAL | PROTOTYPE) == 0
        && vm.object_prototype_obj().shape().live().proto.is_null()
        && vm.object_prototype_obj().elems_len() == 0
        && vm.object_prototype_obj().flags() & crate::object::SPARSE == 0
}

/// Whether `o`'s prototypes are `Array.prototype` then `Object.prototype`
/// with nothing indexed (`dense`'s condition on them).
fn plain_protos(vm: &Vm, o: Obj) -> bool {
    o.shape().live().proto == object_value(vm.array_prototype)
        && vm.array_prototype_obj().shape().live().proto == object_value(vm.object_prototype)
        && vm.object_prototype_obj().shape().live().proto.is_null()
        && vm.array_prototype_obj().elems_len() == 0
        && vm.object_prototype_obj().elems_len() == 0
        && vm.array_prototype_obj().flags() & (crate::object::SPARSE | crate::far::FAR) == 0
        && vm.object_prototype_obj().flags() & crate::object::SPARSE == 0
}

/// Whether `o` is a far array whose missing indices nothing sees: none of
/// its own a named property (`SPARSE`), and its prototypes `plain_protos`.
fn skips(vm: &Vm, o: Obj) -> bool {
    crate::far::is_far(o) && o.flags() & crate::object::SPARSE == 0 && plain_protos(vm, o)
}

/// Where a loop over `o`'s present elements, at `k` and below `len`, goes
/// on: past a far array's missing indices (where `skips`), to its next
/// far key or `len`; else `k`.
fn skip(vm: &mut Vm, o: Value, k: f64, len: f64) -> f64 {
    let obj = Obj::of(o);
    if k >= u32::MAX as f64 || !skips(vm, obj) || k < obj.elems_len() as f64 {
        return k;
    }
    crate::far::next_key(vm, obj, k as u32).map_or(len, |i| (i as f64).min(len))
}

/// `skip` for a loop going down from `k`: a far array's last far key at
/// `k` or before, else the end of its dense prefix (-1 for none).
fn skip_back(vm: &mut Vm, o: Value, k: f64) -> f64 {
    let obj = Obj::of(o);
    let n = obj.elems_len() as f64;
    if k >= u32::MAX as f64 || !skips(vm, obj) || k < n {
        return k;
    }
    crate::far::prev_key(vm, obj, k as u32).map_or(n - 1.0, |i| i as f64)
}

/// A key for index `i` (an `f64`, as lengths go to 2^53).
fn key(i: f64) -> Key {
    if i < u32::MAX as f64 {
        Key::Index(i as u32)
    } else {
        let vm = unsafe { &mut *crate::interp::current_vm() };
        Key::Name(vm.intern_name(&format!("{i}")))
    }
}

/// `o`'s element `i`, `has` saying whether it is there (`HasProperty`).
#[inline]
fn element(vm: &mut Vm, o: Value, i: f64) -> Result<Fresh<'_, (bool, Value)>> {
    element_raw(vm, o, i).map(Fresh::new)
}

#[inline]
fn element_raw(vm: &mut Vm, o: Value, i: f64) -> Result<(bool, Value)> {
    let obj = Obj::of(o);
    if (dense(vm, obj) || plain_arguments(vm, obj)) && i < u32::MAX as f64 {
        let i = i as u32;
        if i < obj.elems_len() {
            let v = obj.elem(i as usize);
            return Ok(if v == Value::EMPTY { (false, Value::UNDEFINED) } else { (true, v) });
        }
        return Ok((false, Value::UNDEFINED));
    }
    let k = key(i);
    if !vm.has_key(o, k)? {
        return Ok((false, Value::UNDEFINED));
    }
    Ok((true, vm.get_key(o, k)?))
}

#[inline(always)]
fn get(vm: &mut Vm, o: Value, i: f64) -> Result<Fresh<'_>> {
    vm.get_key(o, key(i)).map(Fresh::new)
}

/// `Set(o, i, v, true)`.
fn put(vm: &mut Vm, o: Value, i: f64, v: Value) -> Result<()> {
    vm.put_key(o, key(i), v)
}

fn delete(vm: &mut Vm, o: Value, i: f64) -> Result<()> {
    vm.delete_key(o, key(i))
}

/// `o.length = n` (`Set` with throw).
fn set_length(vm: &mut Vm, o: Value, n: f64) -> Result<()> {
    let a_length = vm.a_length;
    vm.put_key(o, Key::Name(a_length), Value::number(n))
}

/// `this` as an object, and its length. (A wrapper made here is held by
/// Rust alone: callers root it across what may collect.)
#[inline(always)]
fn this_object(vm: &mut Vm, this: Value) -> Result<Fresh<'_, (Value, f64)>> {
    this_object_raw(vm, this).map(Fresh::new)
}

fn this_object_raw(vm: &mut Vm, this: Value) -> Result<(Value, f64)> {
    // (An ordinary array's length is its elements' count.)
    if this.is_cell() {
        let o = Obj::of(this);
        if o.class() == Class::Array && o.flags() & !(EXTERNAL | PROTOTYPE) == 0 {
            return Ok((this, o.elems_len() as f64));
        }
    }
    let s = Scope::new(vm);
    let o = vm.to_object_b(this)?.root(&s);
    let len = vm.length_of_b(o.v())?;
    Ok((o.v(), len))
}

/// [`this_object`], the object rooted in `sc` (its value copied out: the
/// scope keeps it alive, the native stack word pins it where it is).
#[inline(always)]
fn this_rooted(vm: &mut Vm, sc: &Scope, this: Value) -> Result<(Value, f64)> {
    let (o, len) = this_object(vm, this)?.root(sc);
    Ok((o.v(), len))
}

/// The callback argument, checked callable.
fn callback(a: &[Value], what: &str) -> Result<Value> {
    let f = arg(a, 0);
    if !is_callable(f) {
        return Err(Error::type_error(format!("{} is not a function (Array.prototype.{what})", crate::vm::shown(f))));
    }
    Ok(f)
}

/// A new array of length `n` (ArraySpeciesCreate without species).
#[inline(always)]
fn new_array_len(vm: &mut Vm, n: f64) -> Result<Fresh<'_>> {
    new_array_len_raw(vm, n).map(Fresh::new)
}

fn new_array_len_raw(vm: &mut Vm, n: f64) -> Result<Value> {
    if n > u32::MAX as f64 {
        return Err(Error::range_error("Invalid array length"));
    }
    let sc_a = Scope::new(vm);
    let a = vm.mu().new_array().root(&sc_a);
    if n > 0.0 {
        vm.set_array_length(Obj::of(a.v()), Value::number(n))?;
    }
    Ok(a.v())
}

/// ArraySpeciesCreate(original, n): a new array, or (an array whose
/// `constructor[@@species]` says so) that constructor's object.
#[inline(always)]
fn species_create(vm: &mut Vm, original: Value, n: f64) -> Result<Fresh<'_>> {
    species_create_raw(vm, original, n).map(Fresh::new)
}

fn species_create_raw(vm: &mut Vm, original: Value, n: f64) -> Result<Value> {
    if species_pristine(vm, original) {
        return new_array_len(vm, n).map(Fresh::take);
    }
    if !crate::proxy::is_array(vm, original)? {
        return new_array_len(vm, n).map(Fresh::take);
    }
    let a_constructor = vm.a_constructor;
    // (The constructor, maybe a getter's only, held across its realm's and
    // its species' lookups.)
    let sc = Scope::new(vm);
    let c = sc.root(vm.get_atom_b(original, a_constructor)?.take());
    // (Another realm's `Array`: an array of this one's.)
    if !vm.realms.is_empty() && crate::intrinsics::is_constructor(c.v()) {
        let r = crate::realm::function_realm(vm, c.v())?;
        if r != vm.realm && crate::realm::intrinsic(vm, r, |vm| object_value(vm.array_fn)) == c.v() {
            c.set(Value::UNDEFINED);
        }
    }
    if crate::props::is_object(c.v()) {
        let a_species = vm.a_sym_species;
        let species = vm.get_atom_b(c.v(), a_species)?;
        c.set(if species.peek().is_null() { Value::UNDEFINED } else { species.peek() });
    }
    let c = c.v();
    if c.is_undefined() || (c.is_cell() && as_object(c) == vm.array_fn) {
        return new_array_len(vm, n).map(Fresh::take);
    }
    if !crate::intrinsics::is_constructor(c) {
        return Err(Error::type_error("object.constructor[Symbol.species] is not a constructor"));
    }
    vm.fresh(|vm| crate::intrinsics::construct(vm, c, &[Value::number(n)])).map(Fresh::take)
}

/// Whether ArraySpeciesCreate of `original` is ArrayCreate, found without
/// calling anything (V8's array species protector): an array of this
/// realm whose prototype is `Array.prototype`, no `constructor` of its
/// own, `Array.prototype.constructor` the data property holding `Array`,
/// and `Array[@@species]` the builtin getter (which returns `this`).
/// (The prototype compared is the current realm's, so the test needs no
/// realm of its own: another realm's array has that realm's
/// `Array.prototype` in its shape, and falls to the general path, which
/// gives an array of this realm as the spec asks. One whose prototype has
/// been pointed at this realm's does pass, and an array of this realm is
/// what the spec gives it too: step 4.c.i leaves `C` this realm's
/// `Array`.)
fn species_pristine(vm: &Vm, original: Value) -> bool {
    if !original.is_cell() {
        return false;
    }
    let o = Obj::of(original);
    let ap = vm.array_prototype_obj();
    let s = o.shape().live();
    if o.class() != Class::Array || s.proto != object_value(ap.ptr()) || s.lookup(vm.a_constructor).is_some() {
        return false;
    }
    let ps = ap.shape().live();
    let Some(k) = ps.lookup(vm.a_constructor) else { return false };
    if ps.attrs()[k as usize] & crate::object::ACCESSOR != 0
        || ap.slot_value(ps.location(k)) != object_value(vm.array_fn)
    {
        return false;
    }
    let a = vm.array_fn;
    let cs = unsafe { Obj::from_ptr(a) }.shape().live();
    let Some(k) = cs.lookup(vm.a_sym_species) else { return false };
    if cs.attrs()[k as usize] & crate::object::ACCESSOR == 0 {
        return false;
    }
    let pair = Obj::of(unsafe { Obj::from_ptr(a) }.slot_value(cs.location(k)));
    let g = pair.elem(0);
    g.is_cell() && {
        let g = Obj::of(g);
        g.class() == Class::Native
            && g.code().live().native.map(|f| f as usize) == Some(crate::symbol::return_this as *const () as usize)
    }
}

/// `Set(o, "length", n, true)`: a failure throws.
fn set_length_or_throw(vm: &mut Vm, o: Value, n: f64) -> Result<()> {
    let a_length = vm.a_length;
    vm.put_key(o, Key::Name(a_length), Value::number(n))
}

/// Whether `concat` spreads `v`: `v[@@isConcatSpreadable]`, else IsArray.
fn spreadable(vm: &mut Vm, v: Value) -> Result<bool> {
    if !crate::props::is_object(v) {
        return Ok(false);
    }
    let a = vm.a_sym_spreadable;
    let s = vm.get_atom_b(v, a)?;
    if !s.peek().is_undefined() {
        return Ok(to_boolean(s.peek()));
    }
    crate::proxy::is_array(vm, v)
}

/// FlattenIntoArray: `source`'s elements into `target` from `start`, to
/// `depth` (mapped first by `f` with `that`, if given): the next index.
fn flatten(
    vm: &mut Vm,
    target: Value,
    source: Value,
    len: f64,
    start: f64,
    depth: f64,
    f: Option<(Value, Value)>,
) -> Result<f64> {
    // (Nested deeply, or in a cycle, as deep as `depth`: a RangeError.)
    crate::interp::check_native_stack(vm)?;
    let mut at = start;
    let mut i = 0.0;
    while i < len {
        i = skip(vm, source, i, len);
        if i >= len {
            break;
        }
        // take: given at once to the callback, or rooted below.
        let (has, mut v) = element(vm, source, i)?.take();
        if has {
            if let Some((f, that)) = f {
                v = vm.call_b(f, that, &[v, Value::number(i), source])?.take();
            }
            // (`v` held across `is_array` — which may run a host trap — and
            // its reads / recursive flatten: rooted.)
            let step = Scope::new(vm);
            let v = step.root(v);
            if depth > 0.0 && crate::proxy::is_array(vm, v.v())? {
                let n = vm.length_of_b(v.v())?;
                at = flatten(vm, target, v.v(), n, at, depth - 1.0, None)?;
            } else {
                create(vm, target, at, v.v())?;
                at += 1.0;
            }
        }
        i += 1.0;
    }
    Ok(at)
}

fn array_flat(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let sc = Scope::new(vm);
    let (o, len) = this_rooted(vm, &sc, this)?;
    let depth = if arg(&a, 0).is_undefined() { 1.0 } else { to_integer(vm, arg(&a, 0))?.max(0.0) };
    let out = species_create(vm, o, 0.0)?.root(&sc).v();
    flatten(vm, out, o, len, 0.0, depth, None)?;
    Ok(out)
}

fn array_flat_map(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let sc = Scope::new(vm);
    let (o, len) = this_rooted(vm, &sc, this)?;
    let f = callback(&a, "flatMap")?;
    let out = species_create(vm, o, 0.0)?.root(&sc).v();
    flatten(vm, out, o, len, 0.0, 1.0, Some((f, arg(&a, 1))))?;
    Ok(out)
}

/// A new array of `values`.
#[inline(always)]
pub(crate) fn new_array_of<'v>(vm: &'v mut Vm, values: &[Value]) -> Result<Fresh<'v>> {
    new_array_of_raw(vm, values).map(Fresh::new)
}

fn new_array_of_raw(vm: &mut Vm, values: &[Value]) -> Result<Value> {
    // raw: only calls that don't collect follow (allocation, stores, filling it).
    let a = vm.mu().new_array().raw();
    array_push(vm, a.v(), values)?;
    Ok(a.v())
}

/// `CreateDataPropertyOrThrow(o, i, v)`.
fn create(vm: &mut Vm, o: Value, i: f64, v: Value) -> Result<()> {
    // An ordinary array's element within its length (a hole `map`'s
    // result has for each) or the next one: stored.
    let obj = Obj::of(o);
    {
        if obj.class() == Class::Array && obj.flags() & !(EXTERNAL | PROTOTYPE) == 0 {
            let len = obj.elems_len() as f64;
            if i <= len && i < (1 << 24) as f64 {
                let i = i as usize;
                if i as f64 == len {
                    vm.reserve_elems(obj, i + 1);
                    // SAFETY: within the capacity `reserve_elems` made above.
                    unsafe { obj.set_elems_len(i as u32 + 1) };
                }
                vm.store_element(obj, i, v);
                return Ok(());
            }
        }
    }
    vm.create_data_property(o, key(i), v)
}

pub(crate) fn array_is_array(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let v = arg(&a, 0);
    if v.is_cell() && (vm.proxies_exist || Obj::of(v).class() == Class::Host) {
        return crate::proxy::is_array(vm, v).map(Value::from_bool);
    }
    Ok(Value::from_bool(v.is_cell() && Obj::of(v).class() == Class::Array))
}

/// `Array.prototype.join(sep)`: elements' strings (holes, `undefined` and
/// `null` empty), separated by `sep` (a comma by default).
/// Whether `o` is being joined already (an array holding itself): the
/// joins in progress name their arrays, outermost first, so this is as
/// deep as they nest and no deeper. It used to be a scan of the
/// runtime's handles from a watermark, which cost nothing while a host
/// held values only between runs, and walked all of them once a host
/// callback's scope held them above that watermark (#371 again, in a
/// shape the watermark could not express).
fn joining(vm: &Vm, o: Value) -> bool {
    vm.joins.contains(&o)
}

pub(crate) fn array_join(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let sc = Scope::new(vm);
    // (A wrapper `o` held across the separator's conversion: rooted; from
    // the loop on, in the joins' marked handles.)
    let (o, len) = this_rooted(vm, &sc, this)?;
    let sep: Vec<u16> = match a.first() {
        Some(v) if !v.is_undefined() => vm.units_of(*v)?,
        _ => vec![b',' as u16],
    };
    drop(sc);
    // A cycle (an array holding itself) joins as empty, as the engines do.
    if joining(vm, o) {
        return Ok(vm.mu().new_string(&[]).v());
    }
    // (Its separators alone past the longest string: thrown before any
    // element is read, as a far array's length may be 2^32 - 1.)
    if (len - 1.0) * sep.len() as f64 > crate::vm::MAX_STRING_LEN as f64 {
        return Err(Error::range_error("Invalid string length"));
    }
    vm.check_string_room((len - 1.0) * sep.len() as f64)?;
    vm.joining_scope(o, |vm| {
        let mut out: Vec<u16> = Vec::new();
        let mut i = 0.0;
        while i < len {
            if i > 0.0 {
                out.extend_from_slice(&sep);
            }
            // (A plain array's element in place; a number's digits
            // without a string of its own.)
            // take: used at once; nothing collects.
            let v = if dense(vm, Obj::of(o)) { element(vm, o, i)?.take().1 } else { get(vm, o, i)?.take() };
            if string_len(v).is_some() {
                // (Past the longest string: thrown before its units are read.)
                push_string(&mut out, v)?;
            } else if v.is_number() {
                let d = v.to_number();
                if v.is_int32() {
                    let mut n = d as i64;
                    let mut digits = [0u16; 11];
                    let mut k = digits.len();
                    let neg = n < 0;
                    n = n.abs();
                    loop {
                        k -= 1;
                        digits[k] = b'0' as u16 + (n % 10) as u16;
                        n /= 10;
                        if n == 0 {
                            break;
                        }
                    }
                    if neg {
                        k -= 1;
                        digits[k] = b'-' as u16;
                    }
                    out.extend_from_slice(&digits[k..]);
                } else {
                    out.extend(crate::vm::number_ascii(d).as_str().bytes().map(u16::from));
                }
                check_string_len(out.len())?;
            } else if !v.is_undefined() && !v.is_null() {
                out.extend(to_string_units(v));
                // (Its exception stops the join: no next element read.)
                if vm.conv_failed() {
                    return Err(vm.take_conv_error());
                }
                check_string_len(out.len())?;
            }
            i += 1.0;
        }
        // (Past the longest string by the separators after the last
        // element: holes, `undefined`s.)
        vm.try_new_string(&out)
    })
}

/// `Array.prototype.toString()`: `join()`, or `Object.prototype.toString`
/// where there is no callable `join`.
pub(crate) fn array_to_string(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let a_join = vm.intern_name("join");
    // (A wrapper `o` held across the getter: rooted.)
    let sc = Scope::new(vm);
    let o = vm.to_object_b(this)?.root(&sc).v();
    let sc_f = Scope::new(vm);
    let f = vm.get_atom_b(o, a_join)?.root(&sc_f);
    if is_callable(f.peek()) {
        return vm.call_b(f.peek(), o, &[]).map(Fresh::take);
    }
    // (The intrinsic, not whatever `Object.prototype.toString` is now.)
    crate::builtins::object_to_string(vm, o, Args::NONE)
}

/// `Array.prototype.toLocaleString()`: each element's `toLocaleString()`,
/// comma-separated.
pub(crate) fn array_to_locale_string(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let sc = Scope::new(vm);
    let (o, len) = this_rooted(vm, &sc, this)?;
    if joining(vm, o) {
        return Ok(vm.mu().new_string(&[]).v());
    }
    vm.joining_scope(o, |vm| {
        // (Each element, held across its getter: in a slot of its own.)
        let each = Scope::new(vm);
        let cur = each.root(Value::UNDEFINED);
        let a_tls = vm.intern_name("toLocaleString");
        let mut out: Vec<u16> = Vec::new();
        let mut i = 0.0;
        while i < len {
            if i > 0.0 {
                out.push(b',' as u16);
            }
            let v = get(vm, o, i)?;
            if !v.peek().is_undefined() && !v.peek().is_null() {
                cur.set(v.peek());
                let sc_f = Scope::new(vm);
                let f = vm.get_atom_b(cur.v(), a_tls)?.root(&sc_f);
                if !is_callable(f.peek()) {
                    return Err(Error::type_error("toLocaleString is not a function"));
                }
                let s = vm.call_b(f.peek(), cur.v(), &[])?;
                check_string_len(out.len() + string_len(s.peek()).unwrap_or(0))?;
                out.extend(to_string_units(s.peek()));
                if vm.conv_failed() {
                    return Err(vm.take_conv_error());
                }
                check_string_len(out.len())?;
            }
            i += 1.0;
        }
        vm.try_new_string(&out)
    })
}

/// `Array.prototype.concat(…items)`: arrays spread, other values appended.
fn array_concat(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    // (A wrapper `o`, and `out`, held across getters: rooted.)
    let sc = Scope::new(vm);
    let o = vm.to_object_b(this)?.root(&sc).v();
    let out = species_create(vm, o, 0.0)?.root(&sc).v();
    concat_into(vm, o, out, &a)?;
    Ok(out)
}

/// [`array_concat`]'s items, `o` first, into `out`.
fn concat_into(vm: &mut Vm, o: Value, out: Value, a: &[Value]) -> Result<()> {
    let mut n = 0.0;
    for &item in std::iter::once(&o).chain(a) {
        let spread = spreadable(vm, item)?;
        if !spread {
            if n >= 9007199254740991.0 {
                return Err(Error::type_error("Array length exceeds the maximum"));
            }
            create(vm, out, n, item)?;
            n += 1.0;
            continue;
        }
        let len = vm.length_of(item)?;
        if n + len > 9007199254740991.0 {
            return Err(Error::type_error("Array length exceeds the maximum"));
        }
        let obj = Obj::of(item);
        // (Only where `out`'s elements end at `n`: an item before may have
        // been copied element by element, its holes only counted.)
        if obj.class() == Class::Array
            && dense(vm, obj)
            && dense(vm, Obj::of(out))
            && Obj::of(out).elems_len() as f64 == n
        {
            unsafe {
                let m = obj.elems_len() as usize;
                let oo = Obj::of(out);
                let at = oo.elems_len() as usize;
                vm.reserve_elems(oo, at + m);
                // (As `slice`: the result takes the item's elements' type
                // at once.)
                let want = oo.shape().live().elems.join(obj.shape().live().elems);
                if want != oo.shape().live().elems {
                    crate::object::set_shape(oo.ptr(), vm.elements_transition(oo.shape(), want));
                }
                if matches!(want, crate::object::FieldType::Int | crate::object::FieldType::Num) {
                    vm.heap.move_values(obj.elems(), oo.elems().add(at), m);
                } else {
                    vm.store_elements(oo, at, obj.elems(), m);
                }
                oo.set_elems_len((at + m) as u32);
            }
            n += len;
            continue;
        }
        let mut i = 0.0;
        while i < len {
            let j = skip(vm, item, i, len);
            n += j - i;
            i = j;
            if i >= len {
                break;
            }
            // take: given at once to the next call.
            let (has, v) = element(vm, item, i)?.take();
            if has {
                create(vm, out, n, v)?;
            }
            i += 1.0;
            n += 1.0;
        }
    }
    set_length(vm, out, n)
}

/// `Array.prototype.pop()`.
pub(crate) fn array_pop(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    if this.is_cell() && dense(vm, Obj::of(this)) {
        let o = Obj::of(this);
        let len = o.elems_len() as usize;
        if len == 0 {
            return Ok(Value::UNDEFINED);
        }
        let v = o.elem(len - 1);
        o.clear_elem(len - 1);
        // SAFETY: one less than the length.
        unsafe { o.set_elems_len((len - 1) as u32) };
        return Ok(if v == Value::EMPTY { Value::UNDEFINED } else { v });
    }
    let sc = Scope::new(vm);
    let (o, len) = this_rooted(vm, &sc, this)?;
    if len == 0.0 {
        set_length(vm, o, 0.0)?;
        return Ok(Value::UNDEFINED);
    }
    // (Held across the delete and the length's store.)
    let v = get(vm, o, len - 1.0)?.root(&sc).v();
    delete(vm, o, len - 1.0)?;
    set_length(vm, o, len - 1.0)?;
    Ok(v)
}

/// `Array.prototype.reverse()`, in place.
pub(crate) fn array_reverse(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let sc = Scope::new(vm);
    let (o, len) = this_rooted(vm, &sc, this)?;
    if dense(vm, Obj::of(o)) {
        let obj = Obj::of(o);
        unsafe {
            let n = obj.elems_len() as usize;
            // (Word by word while a marking runs, not a slice's `reverse`:
            // the marker may be reading the slots, see `Heap::move_values`.)
            let e = obj.elems();
            if vm.heap.gc.marking {
                for i in 0..n / 2 {
                    swap_words(e.add(i), e.add(n - 1 - i));
                }
            } else if n > 1 {
                // (`elems` is null where none were allocated: no slice.)
                #[expect(
                    clippy::disallowed_methods,
                    reason = "not marking: no other thread reads the slots (see `Heap::move_values`)"
                )]
                std::slice::from_raw_parts_mut(e, n).reverse();
            }
            // (Every slot may now hold what was elsewhere: barriered.)
            for i in 0..n {
                let v = obj.elem(i);
                crate::heap::barrier(obj.elems().cast::<u8>().sub(8), obj.elems().add(i), v);
            }
        }
        return Ok(o);
    }
    let mut lower = 0.0;
    while lower < (len / 2.0).floor() {
        let upper = len - lower - 1.0;
        // (Each value held across the other's read and the stores.)
        let step = Scope::new(vm);
        let (lower_has, lower_v) = element(vm, o, lower)?.root(&step);
        let (upper_has, upper_v) = element(vm, o, upper)?.root(&step);
        match (lower_has, upper_has) {
            (true, true) => {
                put(vm, o, lower, upper_v.v())?;
                put(vm, o, upper, lower_v.v())?;
            }
            (false, true) => {
                put(vm, o, lower, upper_v.v())?;
                delete(vm, o, upper)?;
            }
            (true, false) => {
                delete(vm, o, lower)?;
                put(vm, o, upper, lower_v.v())?;
            }
            (false, false) => {}
        }
        lower += 1.0;
    }
    Ok(o)
}

/// `Array.prototype.shift()`: the first element, the rest moved down.
fn array_shift(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let sc = Scope::new(vm);
    let (o, len) = this_rooted(vm, &sc, this)?;
    if len == 0.0 {
        set_length(vm, o, 0.0)?;
        return Ok(Value::UNDEFINED);
    }
    if dense(vm, Obj::of(o)) {
        let obj = Obj::of(o);
        unsafe {
            let n = obj.elems_len() as usize;
            let first = obj.elem(0);
            vm.heap.move_values(obj.elems().add(1), obj.elems(), n - 1);
            obj.clear_elem(n - 1);
            obj.set_elems_len((n - 1) as u32);
            for i in 0..n - 1 {
                let v = obj.elem(i);
                crate::heap::barrier(obj.elems().cast::<u8>().sub(8), obj.elems().add(i), v);
            }
            return Ok(if first == Value::EMPTY { Value::UNDEFINED } else { first });
        }
    }
    // (Held across the moves: rooted with `o`, until the scope ends.)
    let first = get(vm, o, 0.0)?.root(&sc).v();
    let mut k = 1.0;
    while k < len {
        // take: given at once to the next call.
        let (has, v) = element(vm, o, k)?.take();
        if has {
            put(vm, o, k - 1.0, v)?;
        } else {
            delete(vm, o, k - 1.0)?;
        }
        k += 1.0;
    }
    delete(vm, o, len - 1.0)?;
    set_length(vm, o, len - 1.0)?;
    Ok(first)
}

/// `Array.prototype.unshift(…items)`: the items prepended; the length.
fn array_unshift(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let sc = Scope::new(vm);
    let (o, len) = this_rooted(vm, &sc, this)?;
    let n = a.len() as f64;
    if n > 0.0 {
        if len + n > 9007199254740991.0 {
            return Err(Error::type_error("Array length exceeds the maximum"));
        }
        if dense(vm, Obj::of(o)) {
            let obj = Obj::of(o);
            unsafe {
                let (m, k) = (obj.elems_len() as usize, a.len());
                vm.reserve_elems(obj, m + k);
                vm.heap.move_values(obj.elems(), obj.elems().add(k), m);
                for (i, &v) in a.iter().enumerate() {
                    obj.clear_elem(i);
                    vm.store_element(obj, i, v);
                }
                obj.set_elems_len((m + k) as u32);
                // (Moved elements keep the shape's elements type. The
                // elements stay where they are meanwhile, no allocation, and
                // `i` is below `m + k`, the length just set.)
                let e = obj.elems();
                for i in k..m + k {
                    crate::heap::barrier(e.cast::<u8>().sub(8), e.add(i), *e.add(i));
                }
            }
            return Ok(Value::number(len + n));
        }
        let mut k = len;
        while k > 0.0 {
            // take: given at once to the next call.
            let (has, v) = element(vm, o, k - 1.0)?.take();
            if has {
                put(vm, o, k + n - 1.0, v)?;
            } else {
                delete(vm, o, k + n - 1.0)?;
            }
            k -= 1.0;
        }
        for (j, &v) in a.iter().enumerate() {
            put(vm, o, j as f64, v)?;
        }
    }
    set_length(vm, o, len + n)?;
    Ok(Value::number(len + n))
}

/// `Array.prototype.slice(start, end)`.
fn array_slice(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let sc = Scope::new(vm);
    let (o, len) = this_rooted(vm, &sc, this)?;
    let k = relative(vm, arg(&a, 0), len, 0.0)?;
    let end = relative(vm, arg(&a, 1), len, len)?;
    let count = (end - k).max(0.0);
    // (A plain array's result isn't given its length, of holes, to have
    // every one written over: the copy below sets it, or the loop's end.)
    let out = if species_pristine(vm, o) {
        vm.mu().new_array().root(&sc).v()
    } else {
        species_create(vm, o, count)?.root(&sc).v()
    };
    // (The arguments' conversions and the species lookup may have run
    // code that changed the length: the fast path only over the one
    // measured. A species may return `o` itself: the copy then overlaps.)
    if out != o
        && (dense(vm, Obj::of(o)) || plain_arguments(vm, Obj::of(o)))
        && dense(vm, Obj::of(out))
        && Obj::of(o).elems_len() as f64 == len
    {
        let obj = Obj::of(o);
        let oo = Obj::of(out);
        unsafe {
            let (k, count) = (k as usize, count as usize);
            vm.reserve_elems(oo, count);
            // The result takes the source's elements' type at once, which
            // all the values fit: copied, not checked and stored one by one
            // (PdfJS's `decrypt`, `decryptedString.slice(n)`, spent more there
            // than in its loop).
            let want = oo.shape().live().elems.join(obj.shape().live().elems);
            if want != oo.shape().live().elems {
                crate::object::set_shape(oo.ptr(), vm.elements_transition(oo.shape(), want));
            }
            // (Numbers alone, no cells: nothing for the barrier to note.)
            if matches!(want, crate::object::FieldType::Int | crate::object::FieldType::Num) {
                vm.heap.move_values(obj.elems().add(k), oo.elems(), count);
            } else {
                vm.store_elements(oo, 0, obj.elems().add(k), count);
            }
            oo.set_elems_len(count as u32);
        }
        return Ok(out);
    }
    let mut n = 0.0;
    let mut i = k;
    while i < end {
        let j = skip(vm, o, i, end);
        n += j - i;
        i = j;
        if i >= end {
            break;
        }
        // take: given at once to the next call.
        let (has, v) = element(vm, o, i)?.take();
        if has {
            create(vm, out, n, v)?;
        }
        i += 1.0;
        n += 1.0;
    }
    set_length(vm, out, n)?;
    Ok(out)
}

/// `Array.prototype.splice(start, deleteCount, …items)`: the removed
/// elements, as an array.
fn array_splice(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let sc = Scope::new(vm);
    let (o, len) = this_rooted(vm, &sc, this)?;
    let start = relative(vm, arg(&a, 0), len, 0.0)?;
    let (del, items): (f64, &[Value]) = match a.len() {
        0 => (0.0, &[]),
        1 => (len - start, &[]),
        _ => (to_integer(vm, a[1])?.clamp(0.0, len - start), &a[2..]),
    };
    let n = items.len() as f64;
    if len + n - del > 9007199254740991.0 {
        return Err(Error::type_error("Array length exceeds the maximum"));
    }
    // (ArraySpeciesCreate: a subclass's `splice` gives one of its own.)
    let removed = species_create(vm, o, del)?.root(&sc).v();
    // (As in `slice`: `start` and `deleteCount`'s conversions may have
    // changed the length. The fast path writes `removed`'s elements: an
    // array's of its own, not `o`, which a species may return and whose
    // `length` set would then truncate it before the shift.)
    if removed != o
        && dense(vm, Obj::of(o))
        && Obj::of(o).elems_len() as f64 == len
        && is_object(removed)
        && dense(vm, Obj::of(removed))
    {
        let obj = Obj::of(o);
        let ro = Obj::of(removed);
        // (Raw in the loops: a dense array, its length checked above.)
        unsafe {
            let (start, del) = (start as usize, del as usize);
            let m = obj.elems_len() as usize;
            vm.reserve_elems(ro, del);
            for i in 0..del {
                let v = *obj.elems().add(start + i);
                if v == Value::EMPTY {
                    crate::layout::store_word(ro.elems().add(i), Value::EMPTY);
                } else {
                    vm.store_element(ro, i, v);
                }
            }
            ro.set_elems_len(del as u32);
            let new_len = m - del + items.len();
            vm.reserve_elems(obj, new_len);
            vm.heap.move_values(obj.elems().add(start + del), obj.elems().add(start + items.len()), m - start - del);
            for (i, &v) in items.iter().enumerate() {
                crate::layout::store_word(obj.elems().add(start + i), Value::EMPTY);
                vm.store_element(obj, start + i, v);
            }
            vm.heap.fill_values(obj.elems().add(new_len), m.saturating_sub(new_len), Value::EMPTY);
            obj.set_elems_len(new_len as u32);
            for i in start + items.len()..new_len {
                let v = *obj.elems().add(i);
                crate::heap::barrier(obj.elems().cast::<u8>().sub(8), obj.elems().add(i), v);
            }
        }
        return Ok(removed);
    }
    let mut k = 0.0;
    while k < del {
        // take: given at once to the next call.
        let (has, v) = element(vm, o, start + k)?.take();
        if has {
            create(vm, removed, k, v)?;
        }
        k += 1.0;
    }
    set_length(vm, removed, del)?;
    if n < del {
        let mut k = start;
        while k < len - del {
            // take: given at once to the next call.
            let (has, v) = element(vm, o, k + del)?.take();
            if has {
                put(vm, o, k + n, v)?;
            } else {
                delete(vm, o, k + n)?;
            }
            k += 1.0;
        }
        let mut k = len;
        while k > len - del + n {
            delete(vm, o, k - 1.0)?;
            k -= 1.0;
        }
    } else if n > del {
        let mut k = len - del;
        while k > start {
            // take: given at once to the next call.
            let (has, v) = element(vm, o, k + del - 1.0)?.take();
            if has {
                put(vm, o, k + n - 1.0, v)?;
            } else {
                delete(vm, o, k + n - 1.0)?;
            }
            k -= 1.0;
        }
    }
    for (i, &v) in items.iter().enumerate() {
        put(vm, o, start + i as f64, v)?;
    }
    set_length(vm, o, len - del + n)?;
    Ok(removed)
}

/// `Array.prototype.sort(compare)`: stable; `undefined`s last, holes
/// after them.
fn array_sort(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let cmp = arg(&a, 0);
    if !cmp.is_undefined() && !is_callable(cmp) {
        return Err(Error::type_error("The comparison function must be either a function or undefined"));
    }
    let sc = Scope::new(vm);
    let (o, len) = this_rooted(vm, &sc, this)?;
    // (The values in `vm.handles`, and in a Rust `Vec` as they sort: a
    // handle scope, in which no cell moves, so that the `Vec`'s copies
    // stay their addresses.)
    vm.handle_scope(|vm| {
        let mut values = Vec::new();
        let mut present = 0.0;
        let mut i = 0.0;
        while i < len {
            i = skip(vm, o, i, len);
            if i >= len {
                break;
            }
            // take: pushed to vm.handles at once.
            let (has, v) = element(vm, o, i)?.take();
            if has {
                vm.handles.push(v);
                values.push(v);
                present += 1.0;
            }
            i += 1.0;
        }
        let (mut defined, undef): (Vec<Value>, Vec<Value>) = values.into_iter().partition(|x| !x.is_undefined());
        let mut err = None;
        let mut after = |vm: &mut Vm, x: Value, y: Value| -> bool {
            if err.is_some() {
                return false;
            }
            // (A conversion's exception ends the sort as a comparator's.)
            let r = if cmp.is_undefined() {
                to_string_units(x) > to_string_units(y)
            } else {
                match vm.call_b(cmp, Value::UNDEFINED, &[x, y]) {
                    Ok(r) => to_number(r.take()) > 0.0,
                    Err(e) => {
                        err = Some(e);
                        return false;
                    }
                }
            };
            if vm.conv_failed() {
                err = Some(vm.take_conv_error());
            }
            r
        };
        merge_sort(vm, &mut defined, &mut after);
        if let Some(e) = err {
            return Err(e);
        }
        defined.extend(undef);
        for (i, &v) in defined.iter().enumerate() {
            put(vm, o, i as f64, v)?;
        }
        let mut i = present;
        while i < len {
            i = skip(vm, o, i, len);
            if i >= len {
                break;
            }
            delete(vm, o, i)?;
            i += 1.0;
        }
        Ok(o)
    })
}

/// Sort `v` stably, `after(x, y)` meaning `x` goes after `y`.
fn merge_sort(vm: &mut Vm, v: &mut [Value], after: &mut dyn FnMut(&mut Vm, Value, Value) -> bool) {
    let n = v.len();
    if n <= 10 {
        for i in 1..n {
            let mut j = i;
            while j > 0 && after(vm, v[j - 1], v[j]) {
                v.swap(j - 1, j);
                j -= 1;
            }
        }
        return;
    }
    let mid = n / 2;
    merge_sort(vm, &mut v[..mid], after);
    merge_sort(vm, &mut v[mid..], after);
    let left = v[..mid].to_vec();
    let right = v[mid..].to_vec();
    let (mut i, mut j, mut k) = (0, 0, 0);
    while i < left.len() && j < right.len() {
        if after(vm, left[i], right[j]) {
            v[k] = right[j];
            j += 1;
        } else {
            v[k] = left[i];
            i += 1;
        }
        k += 1;
    }
    while i < left.len() {
        v[k] = left[i];
        i += 1;
        k += 1;
    }
    while j < right.len() {
        v[k] = right[j];
        j += 1;
        k += 1;
    }
}

/// `Array.prototype.indexOf(x, from)`.
pub(crate) fn array_index_of(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let sc = Scope::new(vm);
    let (o, len) = this_rooted(vm, &sc, this)?;
    let x = arg(&a, 0);
    if len == 0.0 {
        return Ok(Value::from_i32(-1));
    }
    let n = if a.len() > 1 { to_integer(vm, a[1])? } else { 0.0 };
    if n >= len {
        return Ok(Value::from_i32(-1));
    }
    let mut k = if n >= 0.0 { n } else { (len + n).max(0.0) };
    if dense(vm, Obj::of(o)) {
        let obj = Obj::of(o);
        // (Not past the length it had: `fromIndex`'s conversion may have
        // pushed more.)
        let m = (obj.elems_len() as usize).min(len as usize);
        for i in k as usize..m {
            let e = obj.elem(i);
            if e != Value::EMPTY && strict_equals(e, x) {
                return Ok(Value::from_i32(i as i32));
            }
        }
        return Ok(Value::from_i32(-1));
    }
    while k < len {
        k = skip(vm, o, k, len);
        if k >= len {
            break;
        }
        // take: compared at once.
        let (has, v) = element(vm, o, k)?.take();
        if has && strict_equals(v, x) {
            return Ok(Value::number(k));
        }
        k += 1.0;
    }
    Ok(Value::from_i32(-1))
}

/// `Array.prototype.lastIndexOf(x, from)`.
pub(crate) fn array_last_index_of(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let sc = Scope::new(vm);
    let (o, len) = this_rooted(vm, &sc, this)?;
    let x = arg(&a, 0);
    if len == 0.0 {
        return Ok(Value::from_i32(-1));
    }
    let n = if a.len() > 1 { to_integer(vm, a[1])? } else { len - 1.0 };
    let mut k = if n >= 0.0 { n.min(len - 1.0) } else { len + n };
    while k >= 0.0 {
        k = skip_back(vm, o, k);
        if k < 0.0 {
            break;
        }
        // take: compared at once.
        let (has, v) = element(vm, o, k)?.take();
        if has && strict_equals(v, x) {
            // (`-0` as `+0`.)
            return Ok(Value::number(k + 0.0));
        }
        k -= 1.0;
    }
    Ok(Value::from_i32(-1))
}

/// `Array.prototype.includes(x, from)`: SameValueZero, holes as
/// `undefined`.
pub(crate) fn array_includes(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let sc = Scope::new(vm);
    let (o, len) = this_rooted(vm, &sc, this)?;
    let x = arg(&a, 0);
    if len == 0.0 {
        return Ok(Value::FALSE);
    }
    let n = if a.len() > 1 { to_integer(vm, a[1])? } else { 0.0 };
    let mut k = if n >= 0.0 { n } else { (len + n).max(0.0) };
    while k < len {
        // (Past missing indices, each `undefined`.)
        let j = skip(vm, o, k, len);
        if j > k && x.is_undefined() {
            return Ok(Value::TRUE);
        }
        k = j;
        if k >= len {
            break;
        }
        let v = get(vm, o, k)?;
        let same =
            same_value(v.peek(), x) || v.peek().as_number().is_some_and(|d| d == 0.0 && x.as_number() == Some(0.0));
        if same {
            return Ok(Value::TRUE);
        }
        k += 1.0;
    }
    Ok(Value::FALSE)
}

/// The iteration `Array.prototype.every` and the like share: `on(i, v, r)`
/// with the callback's result `r` for each present element, until it
/// says to stop.
fn each(
    vm: &mut Vm,
    this: Value,
    a: &[Value],
    what: &str,
    mut on: impl FnMut(&mut Vm, f64, Value, Value) -> Result<bool>,
) -> Result<()> {
    let sc = Scope::new(vm);
    let (o, len) = this_rooted(vm, &sc, this)?;
    let f = callback(a, what)?;
    let that = arg(a, 1);
    // (The element `on` gets after the call, which the callback may have
    // removed: rooted, in a slot of its own.)
    let cur = sc.root(Value::UNDEFINED);
    each_rooted(vm, o, len, f, that, cur, &mut on)
}

#[inline(always)]
fn each_rooted(
    vm: &mut Vm,
    o: Value,
    len: f64,
    f: Value,
    that: Value,
    cur: Handle,
    on: &mut impl FnMut(&mut Vm, f64, Value, Value) -> Result<bool>,
) -> Result<()> {
    let mut i = 0.0;
    while i < len {
        i = skip(vm, o, i, len);
        if i >= len {
            break;
        }
        // take: rooted in cur on the next line.
        let (has, v) = element(vm, o, i)?.take();
        if has {
            cur.set(v);
            // take: given at once to the next call.
            let r = vm.call_b(f, that, &[v, Value::number(i), o])?.take();
            if !on(vm, i, v, r)? {
                break;
            }
        }
        i += 1.0;
    }
    Ok(())
}

pub(crate) fn array_every(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let mut all = true;
    each(vm, this, &a, "every", |_, _, _, r| {
        all = to_boolean(r);
        Ok(all)
    })?;
    Ok(Value::from_bool(all))
}

pub(crate) fn array_some(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let mut any = false;
    each(vm, this, &a, "some", |_, _, _, r| {
        any = to_boolean(r);
        Ok(!any)
    })?;
    Ok(Value::from_bool(any))
}

pub(crate) fn array_for_each(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    each(vm, this, &a, "forEach", |_, _, _, _| Ok(true))?;
    Ok(Value::UNDEFINED)
}

fn array_map(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let sc = Scope::new(vm);
    let (o, len) = this_rooted(vm, &sc, this)?;
    let f = callback(&a, "map")?;
    let out = species_create(vm, o, len)?.root(&sc).v();
    // (Iterating to the `len` read above: step 2 reads it once.)
    let cur = sc.root(Value::UNDEFINED);
    each_rooted(vm, o, len, f, arg(&a, 1), cur, &mut |vm, i, _, r| {
        create(vm, out, i, r)?;
        Ok(true)
    })?;
    Ok(out)
}

fn array_filter(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let sc = Scope::new(vm);
    let (o, len) = this_rooted(vm, &sc, this)?;
    let f = callback(&a, "filter")?;
    let out = species_create(vm, o, 0.0)?.root(&sc).v();
    let mut n = 0.0;
    let cur = sc.root(Value::UNDEFINED);
    each_rooted(vm, o, len, f, arg(&a, 1), cur, &mut |vm, _, v, r| {
        if to_boolean(r) {
            create(vm, out, n, v)?;
            n += 1.0;
        }
        Ok(true)
    })?;
    Ok(out)
}

pub(crate) fn array_find(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let sc = Scope::new(vm);
    let (o, len) = this_rooted(vm, &sc, this)?;
    let f = callback(&a, "find")?;
    let that = arg(&a, 1);
    // (Each element, the result if accepted, rooted across the callback:
    // its argument slot it may overwrite.)
    let v = sc.root(Value::UNDEFINED);
    let mut i = 0.0;
    while i < len {
        v.set(get(vm, o, i)?.take());
        let r = vm.call_b(f, that, &[v.v(), Value::number(i), o])?;
        if to_boolean(r.peek()) {
            return Ok(v.v());
        }
        i += 1.0;
    }
    Ok(Value::UNDEFINED)
}

pub(crate) fn array_find_index(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let sc = Scope::new(vm);
    let (o, len) = this_rooted(vm, &sc, this)?;
    let f = callback(&a, "findIndex")?;
    let that = arg(&a, 1);
    let mut i = 0.0;
    while i < len {
        // take: given at once to the call, which copies it to the VM stack.
        let v = get(vm, o, i)?.take();
        let r = vm.call_b(f, that, &[v, Value::number(i), o])?;
        if to_boolean(r.peek()) {
            return Ok(Value::number(i));
        }
        i += 1.0;
    }
    Ok(Value::from_i32(-1))
}

/// `reduce` (`right`: `reduceRight`).
fn reduce(vm: &mut Vm, this: Value, a: &[Value], right: bool) -> Result<Value> {
    let sc = Scope::new(vm);
    let (o, len) = this_rooted(vm, &sc, this)?;
    let f = callback(a, if right { "reduceRight" } else { "reduce" })?;
    let mut k = if right { len - 1.0 } else { 0.0 };
    let step = if right { -1.0 } else { 1.0 };
    let in_range = |k: f64| if right { k >= 0.0 } else { k < len };
    let skip_to = |vm: &mut Vm, k: f64| if right { skip_back(vm, o, k) } else { skip(vm, o, k, len) };
    let acc = if a.len() > 1 {
        a[1]
    } else {
        let mut found = None;
        while in_range(k) {
            k = skip_to(vm, k);
            if !in_range(k) {
                break;
            }
            // take: rooted as the accumulator below; nothing between collects.
            let (has, v) = element(vm, o, k)?.take();
            k += step;
            if has {
                found = Some(v);
                break;
            }
        }
        found.ok_or_else(|| Error::type_error("Reduce of empty array with no initial value"))?
    };
    // (The accumulator, held across the reads' getters: in a slot of
    // its own, rooted with `o` until the scope ends.)
    let acc = sc.root(acc);
    while in_range(k) {
        k = skip_to(vm, k);
        if !in_range(k) {
            break;
        }
        // take: given at once to the next call.
        let (has, v) = element(vm, o, k)?.take();
        if has {
            acc.set(vm.call_b(f, Value::UNDEFINED, &[acc.v(), v, Value::number(k), o])?.take());
        }
        k += step;
    }
    Ok(acc.v())
}

pub(crate) fn array_reduce(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    reduce(vm, this, &a, false)
}

pub(crate) fn array_reduce_right(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    reduce(vm, this, &a, true)
}

/// `Array.prototype.fill(v, start, end)`.
fn array_fill(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let sc = Scope::new(vm);
    let (o, len) = this_rooted(vm, &sc, this)?;
    let mut k = relative(vm, arg(&a, 1), len, 0.0)?;
    let end = relative(vm, arg(&a, 2), len, len)?;
    let v = arg(&a, 0);
    // A plain array's elements, holes too (nothing indexed above it to
    // see a store), written in place: the first takes the elements to a
    // type the value fits, the rest are it again.
    let obj = Obj::of(o);
    if dense(vm, obj) && k < end && end <= obj.elems_len() as f64 {
        let (from, to) = (k as usize, end as usize);
        vm.store_element(obj, from, v);
        unsafe {
            let e = obj.elems();
            if !v.is_cell() {
                // (No reference: nothing for the barrier.)
                (from + 1..to).for_each(|i| crate::layout::store_word(e.add(i), v));
            } else {
                (from + 1..to).for_each(|i| crate::heap::store(e.cast::<u8>().sub(8), e.add(i), v));
            }
        }
        return Ok(o);
    }
    while k < end {
        put(vm, o, k, v)?;
        k += 1.0;
    }
    Ok(o)
}

/// `Array.prototype.copyWithin(target, start, end)`.
pub(crate) fn array_copy_within(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let sc = Scope::new(vm);
    let (o, len) = this_rooted(vm, &sc, this)?;
    let mut to = relative(vm, arg(&a, 0), len, 0.0)?;
    let mut from = relative(vm, arg(&a, 1), len, 0.0)?;
    let end = relative(vm, arg(&a, 2), len, len)?;
    let mut count = (end - from).min(len - to);
    let dir = if from < to && to < from + count {
        from += count - 1.0;
        to += count - 1.0;
        -1.0
    } else {
        1.0
    };
    while count > 0.0 {
        // take: given at once to the next call.
        let (has, v) = element(vm, o, from)?.take();
        if has {
            put(vm, o, to, v)?;
        } else {
            delete(vm, o, to)?;
        }
        from += dir;
        to += dir;
        count -= 1.0;
    }
    Ok(o)
}

/// `Array.of(…items)`.
fn array_of(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let n = a.len() as f64;
    // (A constructor's object may be a proxy, its traps run: rooted.)
    let sc = Scope::new(vm);
    let out = if crate::intrinsics::is_constructor(this) && !(this.is_cell() && as_object(this) == vm.array_fn) {
        vm.fresh(|vm| crate::intrinsics::construct(vm, this, &[Value::number(n)]))?.root(&sc).v()
    } else {
        new_array_len(vm, n)?.root(&sc).v()
    };
    for (i, &v) in a.iter().enumerate() {
        create(vm, out, i as f64, v)?;
    }
    set_length_or_throw(vm, out, n)?;
    Ok(out)
}

/// `Array.from(items, mapfn, thisArg)` over an array-like (no iterators
/// without symbols; a string's characters are taken as its iteration
/// would).
/// `Array.fromAsync(items, mapfn, thisArg)`: a promise of the array
/// `Array.from` would make, each value (and each mapped one) awaited. An
/// async JS helper, made on first use, runs the algorithm; what it calls
/// it gets from here, not from globals or prototypes code may have
/// replaced.
fn array_from_async(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    if vm.from_async_helper.is_undefined() {
        // (The maker and its natives, held across the call: rooted.)
        let sc = Scope::new(vm);
        let make = crate::builtins::run_source(vm, FROM_ASYNC)?.root(&sc);
        let mut natives = Vec::new();
        {
            for (name, f, n) in [
                ("isConstructor", from_async_is_constructor as NativeFn, 1),
                ("call", from_async_call, 2),
                ("define", from_async_define, 3),
                ("typeError", from_async_type_error, 1),
                ("syncRecord", from_async_sync_record, 1),
                ("syncStep", from_async_sync_step, 2),
                ("syncDone", from_async_sync_done, 1),
            ] {
                let f =
                    vm.mu().make(|vm| object_value(vm.native_function(name, f, n, crate::jit::Ty::Any, false).ptr()));
                natives.push(f.root(&sc));
            }
        }
        let mut args: Vec<Value> = natives.iter().map(|h| h.v()).collect();
        let a_async = vm.intern_name(&format!("{}Symbol.asyncIterator", crate::symbol::SYMBOL_MARK));
        args.push(crate::symbol::atom_symbol(vm, a_async).expect("Symbol.asyncIterator"));
        args.push(crate::symbol::atom_symbol(vm, vm.a_sym_iterator).expect("Symbol.iterator"));
        vm.from_async_helper = vm.call_b(make.v(), Value::UNDEFINED, &args)?.take();
    }
    let helper = vm.from_async_helper;
    vm.call_b(helper, Value::UNDEFINED, &[this, arg(&a, 0), arg(&a, 1), arg(&a, 2)]).map(Fresh::take)
}

/// `Array.fromAsync`'s algorithm (ECMA-262 §23.1.2.2), its steps as the
/// spec orders them. A sync iterator is stepped as AsyncFromSyncIterator,
/// as `for await` steps it: `syncRecord(it)` its record, `syncStep(record,
/// close)` its `next()` (or `return()`), a promise of the value (see
/// `intrinsics::async_from_sync_call`), and `syncDone(record)` whether
/// that step was done.
const FROM_ASYNC: &str = r#"(function (isConstructor, call, define, typeError, syncRecord, syncStep, syncDone, asyncIterator, iterator) {
  "use strict";
  function isObject(x) { return (typeof x === "object" && x !== null) || typeof x === "function"; }
  function getMethod(o, key) {
    const m = o[key];
    if (m === void 0 || m === null) return void 0;
    if (typeof m !== "function") typeError("Array.fromAsync: an iterator method is not a function");
    return m;
  }
  // (AsyncIteratorClose on a throw completion: `return()`'s result, a
  // sync iterator's AsyncFromSyncIterator's, awaited however it settles;
  // `none` without one, nothing awaited.)
  const none = {};
  function close(it, record) {
    if (record !== void 0) return syncStep(record, true);
    const ret = getMethod(it, "return");
    return ret === void 0 ? none : call(ret, it);
  }
  return async function (C, items, mapfn, thisArg) {
    const mapping = mapfn !== void 0;
    if (mapping && typeof mapfn !== "function") typeError("Array.fromAsync: the mapper is not a function");
    const usingAsync = getMethod(items, asyncIterator);
    const usingSync = usingAsync === void 0 ? getMethod(items, iterator) : void 0;
    if (usingAsync !== void 0 || usingSync !== void 0) {
      const sync = usingAsync === void 0;
      const it = call(sync ? usingSync : usingAsync, items);
      if (!isObject(it)) typeError("Array.fromAsync: the iterator is not an object");
      const record = sync ? syncRecord(it) : void 0;
      const next = sync ? void 0 : it.next;
      const A = isConstructor(C) ? new C() : [];
      for (let k = 0; ; k++) {
        let done, v;
        if (sync) {
          // (AsyncFromSyncIterator: the value awaited even when done; a
          // rejection closes the iterator if it isn't; what the step
          // throws a rejection.)
          v = await syncStep(record, false);
          done = syncDone(record);
          // (Unless the step's promise gave an iterator result, from a
          // callable Object.prototype.then: read as an async one's.)
          if (done === void 0) {
            if (!isObject(v)) typeError("Array.fromAsync: an iterator result is not an object");
            done = !!v.done;
            if (!done) v = v.value;
          }
        } else {
          const r = await call(next, it);
          if (!isObject(r)) typeError("Array.fromAsync: an iterator result is not an object");
          done = !!r.done;
          if (!done) v = r.value;
        }
        if (done) {
          A.length = k;
          return A;
        }
        let failed = false, error;
        try {
          if (mapping) v = await call(mapfn, thisArg, v, k);
          define(A, k, v);
        } catch (e) {
          failed = true;
          error = e;
        }
        if (failed) {
          let p = none;
          try {
            p = close(it, record);
          } catch (_) {}
          if (p !== none) {
            try {
              await p;
            } catch (_) {}
          }
          throw error;
        }
      }
    }
    // An array-like: its length, then each element awaited.
    let len = +items.length;
    len = len !== len || len <= 0 ? 0 : len === Infinity ? 9007199254740991 : len - len % 1;
    if (len > 9007199254740991) len = 9007199254740991;
    let A;
    if (isConstructor(C)) {
      A = new C(len);
    } else {
      A = [];
      A.length = len;
    }
    for (let k = 0; k < len; k++) {
      let v = await items[k];
      if (mapping) v = await call(mapfn, thisArg, v, k);
      define(A, k, v);
    }
    A.length = len;
    return A;
  };
})"#;

fn from_async_is_constructor(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    Ok(Value::from_bool(crate::intrinsics::is_constructor(arg(&a, 0))))
}

/// `call(f, that, ...args)`: `f` called with `this` `that`.
fn from_async_call(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    vm.call_b(arg(&a, 0), arg(&a, 1), a.get(2..).unwrap_or(&[])).map(Fresh::take)
}

/// `define(o, k, v)`: CreateDataPropertyOrThrow.
fn from_async_define(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let key = crate::intrinsics::to_property_key(vm, arg(&a, 1))?;
    vm.create_data_property(arg(&a, 0), key, arg(&a, 2))?;
    Ok(Value::UNDEFINED)
}

fn from_async_type_error(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let m = to_string_units(arg(&a, 0));
    Err(Error::type_error(String::from_utf16_lossy(&m)))
}

fn from_async_sync_record(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    crate::symbol::sync_record(vm, arg(&a, 0)).map(Fresh::take)
}

/// `syncStep(record, close)`: `next()`, or `return()` if `close`.
fn from_async_sync_step(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let mode = if arg(&a, 1) == Value::TRUE { crate::generator::RETURN } else { crate::generator::NEXT };
    crate::intrinsics::async_from_sync_call(vm, arg(&a, 0), None, mode).map(Fresh::take)
}

/// `syncDone(record)`: whether its step was done, undefined if its
/// promise gave an iterator result to read instead.
fn from_async_sync_done(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    if crate::symbol::sync_result(arg(&a, 0)) {
        return Ok(Value::UNDEFINED);
    }
    Ok(Value::from_bool(crate::symbol::sync_done(arg(&a, 0))))
}

fn array_from(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let items = arg(&a, 0);
    let mapfn = arg(&a, 1);
    if !mapfn.is_undefined() && !is_callable(mapfn) {
        return Err(Error::type_error("Array.from: mapfn is not callable"));
    }
    let that = arg(&a, 2);
    let custom = crate::intrinsics::is_constructor(this) && !(this.is_cell() && as_object(this) == vm.array_fn);
    // An iterable: its values (into `this`'s new object, if a constructor).
    // (Steps 4-5: `@@iterator` read once, GetMethod, and that method
    // called, GetIteratorFromMethod.)
    if !items.is_undefined() && !items.is_null() {
        // An iterable the builtins iterate, into a new array: the read
        // runs no code and gives the builtin, skipped; a string's code
        // points split at once, a dense array copied at once (see
        // `symbol::append_dense`).
        if !custom && crate::symbol::iterates_by_builtins(vm, items) {
            let sc = Scope::new(vm);
            let out = vm.mu().new_array().root(&sc).v();
            if is_string(items) {
                return array_from_string(vm, items, out, mapfn, that).map(Fresh::take);
            }
            if mapfn.is_undefined() && crate::symbol::append_dense(vm, out, items) {
                return Ok(out);
            }
            return array_from_iterable(vm, items, None, out, mapfn, that).map(Fresh::take);
        }
        let a_iter = vm.a_sym_iterator;
        // take: rooted below before anything that may collect.
        let m = vm.get_atom_b(items, a_iter)?.take();
        if !m.is_undefined() && !m.is_null() {
            if !is_callable(m) {
                return Err(Error::type_error(format!("{} is not iterable", crate::vm::shown(items))));
            }
            // (Held across the constructor: rooted.)
            let sc = Scope::new(vm);
            let m = sc.root(m).v();
            let out = if custom {
                vm.fresh(|vm| crate::intrinsics::construct(vm, this, &[]))?.root(&sc).v()
            } else {
                vm.mu().new_array().root(&sc).v()
            };
            return array_from_iterable(vm, items, Some(m), out, mapfn, that).map(Fresh::take);
        }
    }
    if custom {
        let sc = Scope::new(vm);
        let (o, len) = this_rooted(vm, &sc, items)?;
        let out = vm.fresh(|vm| crate::intrinsics::construct(vm, this, &[Value::number(len)]))?.root(&sc).v();
        let mut i = 0.0;
        while i < len {
            // take: given at once to the map function, or to create.
            let v = get(vm, o, i)?.take();
            let v = if mapfn.is_undefined() { v } else { vm.call_b(mapfn, that, &[v, Value::number(i)])?.take() };
            create(vm, out, i, v)?;
            i += 1.0;
        }
        set_length_or_throw(vm, out, len)?;
        return Ok(out);
    }
    let sc = Scope::new(vm);
    let out = vm.mu().new_array().root(&sc);
    array_from_list(vm, items, out.v(), mapfn, that).map(Fresh::take)
}

/// [`array_from`] of an iterable `items`, into `out`: iterated with its
/// `@@iterator` method `m` read before, or read now if none (where that
/// read is the builtins' and unobservable).
#[inline(always)]
fn array_from_iterable(
    vm: &mut Vm,
    items: Value,
    m: Option<Value>,
    out: Value,
    mapfn: Value,
    that: Value,
) -> Result<Fresh<'_>> {
    array_from_iterable_raw(vm, items, m, out, mapfn, that).map(Fresh::new)
}

fn array_from_iterable_raw(
    vm: &mut Vm,
    items: Value,
    m: Option<Value>,
    out: Value,
    mapfn: Value,
    that: Value,
) -> Result<Value> {
    let mut n = 0.0;
    crate::symbol::iterate_with(vm, items, m, |vm, v| {
        let v = if mapfn.is_undefined() { v } else { vm.call_b(mapfn, that, &[v, Value::number(n)])?.take() };
        create(vm, out, n, v)?;
        n += 1.0;
        Ok(())
    })?;
    set_length_or_throw(vm, out, n)?;
    Ok(out)
}

/// [`array_from`] of an array-like `items`, into `out`.
#[inline(always)]
fn array_from_list(vm: &mut Vm, items: Value, out: Value, mapfn: Value, that: Value) -> Result<Fresh<'_>> {
    array_from_list_raw(vm, items, out, mapfn, that).map(Fresh::new)
}

/// [`array_from`] of a string `items` iterated by the builtins, into
/// `out`: its code points.
#[inline(always)]
fn array_from_string(vm: &mut Vm, items: Value, out: Value, mapfn: Value, that: Value) -> Result<Fresh<'_>> {
    array_from_string_raw(vm, items, out, mapfn, that).map(Fresh::new)
}

fn array_from_string_raw(vm: &mut Vm, items: Value, out: Value, mapfn: Value, that: Value) -> Result<Value> {
    let u = string_units(items).unwrap_or_default();
    let mut n = 0.0;
    let mut i = 0;
    while i < u.len() {
        let c = u[i];
        let pair = (0xD800..0xDC00).contains(&c) && i + 1 < u.len() && (0xDC00..0xE000).contains(&u[i + 1]);
        // take: given at once to the map function, or to create.
        let s = if pair { vm.mu().new_string(&u[i..i + 2]).v() } else { vm.single_char(c) };
        i += if pair { 2 } else { 1 };
        let v = if mapfn.is_undefined() {
            s
        } else {
            match vm.call_b(mapfn, that, &[s, Value::number(n)]) {
                Ok(v) => v.take(),
                // (IfAbruptCloseIterator, step 5.e.vi: the iterator closed,
                // made for it past this code point, its `return` looked up
                // now, which the map function may have added; what that
                // throws gives way to the map function's throw.)
                Err(e) => {
                    if e.is_terminated() {
                        return Err(e);
                    }
                    let sc = Scope::new(vm);
                    let _thrown = sc.root(e.1.unwrap_or(Value::UNDEFINED));
                    let _ = crate::symbol::open_state_close(vm, &[items, Value::from_i32(i as i32)]);
                    return Err(e);
                }
            }
        };
        create(vm, out, n, v)?;
        n += 1.0;
    }
    set_length(vm, out, n)?;
    Ok(out)
}

fn array_from_list_raw(vm: &mut Vm, items: Value, out: Value, mapfn: Value, that: Value) -> Result<Value> {
    let sc = Scope::new(vm);
    let (o, len) = this_rooted(vm, &sc, items)?;
    // (Step 13's Construct(Array, « len »): a RangeError past 2^32 - 1,
    // ArrayCreate's. One for a result the heap can't hold comes before
    // reading the elements only where nothing sees the reads and there is
    // no map function, see `room_for`.)
    if len > u32::MAX as f64 {
        return Err(Error::range_error("Invalid array length"));
    }
    let fits = room_for(vm, len, mapfn.is_undefined() && crate::builtins::reads_unseen(o))?;
    let mut i = 0.0;
    while i < len {
        // take: given at once to the map function, or to create.
        let v = get(vm, o, i)?.take();
        let v = if mapfn.is_undefined() { v } else { vm.call_b(mapfn, that, &[v, Value::number(i)])?.take() };
        if !fits {
            grow_room(vm, out, i)?;
        }
        create(vm, out, i, v)?;
        i += 1.0;
    }
    set_length(vm, out, len)?;
    Ok(out)
}

/// The most arguments `apply` passes.
pub(crate) const APPLY_MAX: usize = 1 << 24;

/// The arguments `f.apply(that, list)` passes: `list`'s elements (holes as
/// `undefined`; none for `undefined` or `null`): CreateListFromArrayLike.
pub(crate) fn apply_list(vm: &mut Vm, list: Value) -> Result<Vec<Value>> {
    if list.is_undefined() || list.is_null() {
        return Ok(Vec::new());
    }
    if !is_object(list) {
        return Err(Error::type_error("CreateListFromArrayLike called on non-object"));
    }
    let len = vm.length_of(list)?;
    if len > APPLY_MAX as f64 {
        return Err(Error::range_error("Too many arguments in function call"));
    }
    let mut out = Vec::with_capacity(len as usize);
    let mut i = 0.0;
    while i < len {
        // take: pushed to vm.handles on the next line.
        let v = get(vm, list, i)?.take();
        vm.handles.push(v);
        out.push(v);
        i += 1.0;
    }
    Ok(out)
}

/// `at(i)`: element `i`, counted from the end if negative.
pub(crate) fn array_at(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let sc = Scope::new(vm);
    let (o, len) = this_rooted(vm, &sc, this)?;
    let n = to_integer(vm, arg(&a, 0))?;
    let k = if n < 0.0 { len + n } else { n };
    if k < 0.0 || k >= len {
        return Ok(Value::UNDEFINED);
    }
    get(vm, o, k).map(Fresh::take)
}

/// `findLast` (`index`: `findLastIndex`): the last element the callback
/// accepts, or its index.
fn find_last(vm: &mut Vm, this: Value, a: &[Value], index: bool) -> Result<Value> {
    let sc = Scope::new(vm);
    let (o, len) = this_rooted(vm, &sc, this)?;
    let f = callback(a, if index { "findLastIndex" } else { "findLast" })?;
    let that = arg(a, 1);
    // (Each element, the result if accepted, rooted across the callback:
    // its argument slot it may overwrite.)
    let v = sc.root(Value::UNDEFINED);
    let mut i = len - 1.0;
    while i >= 0.0 {
        v.set(get(vm, o, i)?.take());
        let r = vm.call_b(f, that, &[v.v(), Value::number(i), o])?;
        if to_boolean(r.peek()) {
            return Ok(if index { Value::number(i) } else { v.v() });
        }
        i -= 1.0;
    }
    Ok(if index { Value::from_i32(-1) } else { Value::UNDEFINED })
}

pub(crate) fn array_find_last(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    find_last(vm, this, &a, false)
}

pub(crate) fn array_find_last_index(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    find_last(vm, this, &a, true)
}

/// Whether the heap has room for an array of `len` elements; if not, a
/// RangeError at once (an implementation's limit: so V8's "Invalid array
/// length" for `with`, `toSpliced`, `Array.from`; JSC's "Out of memory")
/// where `unseen`, nothing seeing the reads that fill it. Else the reads
/// come first (SpiderMonkey's order, the spec's: ArrayCreate(len) itself
/// allocates nothing), the error when the array must grow past the room
/// (`grow_room`).
fn room_for(vm: &Vm, len: f64, unseen: bool) -> Result<bool> {
    match vm.check_array_room(len) {
        Ok(()) => Ok(true),
        Err(e) if unseen => Err(e),
        Err(_) => Ok(false),
    }
}

/// A RangeError if storing element `i` into the new array `out` would take
/// more than the heap's room (see `room_for`): growing its elements, or,
/// whatever holds them, `i + 1` words.
#[cold]
fn grow_room(vm: &Vm, out: Value, i: f64) -> Result<()> {
    vm.check_array_room(i + 1.0)?;
    crate::builtins::check_push_room(vm, out)
}

/// A new array of `len` elements, element `i` from `f(i)`, which reads
/// `src`: a RangeError past 2^32 - 1 (ArrayCreate's), or if the heap can't
/// hold them, before any `f` if `src`'s reads are unseen (see `room_for`).
fn array_from_fn(vm: &mut Vm, len: f64, src: Value, mut f: impl FnMut(&mut Vm, f64) -> Result<Value>) -> Result<Value> {
    if len > u32::MAX as f64 {
        return Err(Error::range_error("Invalid array length"));
    }
    let fits = room_for(vm, len, crate::builtins::reads_unseen(src))?;
    // (Held across `f`'s getters: rooted.)
    let sc = Scope::new(vm);
    let out = vm.mu().new_array().root(&sc);
    let mut i = 0.0;
    while i < len {
        let v = f(vm, i)?;
        if !fits {
            grow_room(vm, out.v(), i)?;
        }
        create(vm, out.v(), i, v)?;
        i += 1.0;
    }
    Ok(out.v())
}

/// `toReversed()`: a reversed copy.
fn array_to_reversed(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let sc = Scope::new(vm);
    let (o, len) = this_rooted(vm, &sc, this)?;
    array_from_fn(vm, len, o, |vm, i| get(vm, o, len - 1.0 - i).map(Fresh::take))
}

/// `toSorted(compare)`: a sorted copy.
fn array_to_sorted(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let cmp = arg(&a, 0);
    if !cmp.is_undefined() && !is_callable(cmp) {
        return Err(Error::type_error("The comparison function must be either a function or undefined"));
    }
    let sc = Scope::new(vm);
    let (o, len) = this_rooted(vm, &sc, this)?;
    // (`this` to `array_sort`, held by Rust alone: rooted.)
    let out = vm.fresh(|vm| array_from_fn(vm, len, o, |vm, i| get(vm, o, i).map(Fresh::take)))?.root(&sc).v();
    vm.with_args(&[cmp], |vm, a| array_sort(vm, out, a))
}

/// `toSpliced(start, skipCount, ...items)`: a copy with the elements
/// `splice` would remove replaced by the items.
fn array_to_spliced(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let sc = Scope::new(vm);
    let (o, len) = this_rooted(vm, &sc, this)?;
    let start = relative(vm, arg(&a, 0), len, 0.0)?;
    let skip = match a.len() {
        0 => 0.0,
        1 => len - start,
        _ => to_integer(vm, a[1])?.clamp(0.0, len - start),
    };
    let items = a.get(2..).unwrap_or(&[]);
    let n = len + items.len() as f64 - skip;
    if n > 9007199254740991.0 {
        return Err(Error::type_error("Invalid array length"));
    }
    array_from_fn(vm, n, o, |vm, i| {
        if i < start {
            get(vm, o, i).map(Fresh::take)
        } else if i < start + items.len() as f64 {
            Ok(items[(i - start) as usize])
        } else {
            get(vm, o, i - items.len() as f64 + skip).map(Fresh::take)
        }
    })
}

/// `with(i, v)`: a copy with element `i` (counted from the end if
/// negative) `v`.
fn array_with(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let sc = Scope::new(vm);
    let (o, len) = this_rooted(vm, &sc, this)?;
    let n = to_integer(vm, arg(&a, 0))?;
    let k = if n < 0.0 { len + n } else { n };
    if k < 0.0 || k >= len {
        return Err(Error::range_error("Invalid index"));
    }
    let v = arg(&a, 1);
    array_from_fn(vm, len, o, |vm, i| if i == k { Ok(v) } else { get(vm, o, i).map(Fresh::take) })
}
