//! Symbols, and the iteration protocol built on `Symbol.iterator`.
//!
//! A symbol is a cell of class `Symbol` (a primitive to JS: `typeof` is
//! "symbol", `is_object` false), whose prototype is `Symbol.prototype`.
//! As a property key it is an atom of its own, named `\u{FDD0}` and a
//! number (or the well-known symbol's name), which string keys don't
//! reach in practice; `own_keys` leaves those out (see
//! [`is_symbol_atom`]). The cell keeps its atom in `elems_len` (made
//! once it is a key: see [`symbol_atom`]) and its description in `code`'s
//! bits (traced: see `gc`).

use crate::brand::{Args, Fresh, Scope};
use crate::interp::to_boolean;
use crate::object::{Atom, Class, DONT_ENUM, Obj, Object, as_object, object_value};
use crate::props::{Desc, is_callable, is_object};
use crate::raw::{Live, ObjectPtr};
use crate::value::Value;
use crate::vm::{Error, Key, NativeFn, Result, Vm, string_units};

/// The first character of a symbol atom's name.
pub(crate) const SYMBOL_MARK: char = '\u{FDD0}';

/// The well-known symbols, as `Symbol`'s properties.
const WELL_KNOWN: &[&str] = &[
    "iterator",
    "asyncIterator",
    "hasInstance",
    "isConcatSpreadable",
    "match",
    "matchAll",
    "replace",
    "search",
    "species",
    "split",
    "toPrimitive",
    "toStringTag",
    "unscopables",
    "dispose",
    "asyncDispose",
    // (proposal-decorators' decorator metadata.)
    "metadata",
];

/// Indices into `Vm::symbol_roots`.
#[derive(Clone, Copy)]
#[repr(usize)]
#[allow(dead_code)]
pub(crate) enum Root {
    SymbolPrototype,
    IteratorPrototype,
    ArrayIteratorPrototype,
    StringIteratorPrototype,
    /// `%RegExpStringIteratorPrototype%`.
    RegExpStringIteratorPrototype,
    ArrayValues,
    GeneratorPrototype,
    AsyncGeneratorPrototype,
}

fn root(vm: &Vm, r: Root) -> Obj {
    vm.symbol_roots[r as usize]
}

fn arg(a: &[Value], i: usize) -> Value {
    a.get(i).copied().unwrap_or(Value::UNDEFINED)
}

/// Whether `v` is a symbol.
pub(crate) fn is_symbol(v: Value) -> bool {
    v.is_cell() && Obj::of(v).class() == Class::Symbol
}

/// A symbol's `elems_len` until it is a property key: no atom yet.
pub(crate) const NO_ATOM: u32 = u32::MAX;

/// Symbol `v`'s property key, made the first time it is one: then its
/// atom's symbol (`Vm::symbols`, which keeps it), as `own_keys` gives it.
/// (Most symbols never are: made for each, at a million `Symbol()`s
/// atoms and symbols kept for good took 215 MB.)
pub(crate) fn symbol_atom(vm: &mut Vm, v: Value) -> Atom {
    let o = Obj::of(v);
    let a = o.elems_len();
    if a != NO_ATOM {
        return Atom(a);
    }
    vm.symbol_count += 1;
    let atom = vm.intern_name(&format!("{SYMBOL_MARK}{}", vm.symbol_count));
    unsafe { (*o.ptr()).elems_len = atom.0 };
    vm.symbols.insert(atom, o.ptr());
    atom
}

/// Whether atom `a` is a symbol's.
pub(crate) fn is_symbol_atom(vm: &Vm, a: Atom) -> bool {
    // (The mark's three bytes compared here: `starts_with` of a `char`
    // calls `memcmp`, for each key of each object whose keys are listed.)
    const MARK: [u8; 3] = [0xEF, 0xB7, 0x90];
    const { assert!(SYMBOL_MARK as u32 == 0xFDD0) };
    matches!(vm.atom_name(a).as_bytes(), [a, b, c, ..] if [*a, *b, *c] == MARK)
}

/// Whether atom `a` is a private name's (see [`new_private_symbol`]).
pub(crate) fn is_private_atom(vm: &Vm, a: Atom) -> bool {
    let n = vm.atom_name(a);
    n.starts_with(SYMBOL_MARK) && n[SYMBOL_MARK.len_utf8()..].starts_with('#')
}

/// A new private name's symbol, described `desc` (`#x`): its key no
/// reflection lists.
pub(crate) fn new_private_symbol(vm: &mut Vm, desc: Value) -> Value {
    vm.symbol_count += 1;
    let name = format!("{SYMBOL_MARK}#{}", vm.symbol_count);
    make_symbol(vm, desc, Some(name))
}

/// Symbol `v`'s description as a string (a private name's `#x`).
pub(crate) fn description_string(v: Value) -> String {
    String::from_utf16_lossy(crate::vm::string_units(description(v)).unwrap_or(&[]))
}

/// The symbol whose key atom `a` is.
pub(crate) fn atom_symbol(vm: &Vm, a: Atom) -> Option<Value> {
    vm.symbols.get(&a).map(|&o| object_value(o))
}

/// Whether symbol `v` is in `Symbol.for`'s registry.
pub(crate) fn is_registered(v: Value) -> bool {
    Obj::of(v).flags() & crate::object::REGISTERED_SYMBOL != 0
}

/// A symbol's description (`undefined` or a string).
pub(crate) fn description(v: Value) -> Value {
    Value::from_bits(Obj::of(v).code() as u64)
}

/// A new symbol, its key atom named `name` (a new one if `None`).
fn make_symbol(vm: &mut Vm, desc: Value, name: Option<String>) -> Value {
    // (A well-known symbol is every realm's.)
    if let Some(n) = &name
        && let a = vm.intern_name(n)
        && let Some(&o) = vm.symbols.get(&a)
    {
        return object_value(o);
    }
    let atom = name.map(|n| vm.intern_name(&n));
    let proto = object_value(root(vm, Root::SymbolPrototype).ptr());
    // raw: only calls that don't collect follow (allocation, stores, filling it).
    let o = vm.mu().new_object_with(Class::Symbol, proto, 0).raw_obj();
    unsafe {
        (*o.v().ptr()).code.init(desc.to_bits() as *const crate::vm::Code);
        o.v().set_elems_len(atom.map_or(NO_ATOM, |a| a.0));
        // (Its class's root shape takes no element store: see
        // `Vm::root_shape`. Not a unique shape of its own, which would
        // never be freed.)
        o.v().set_flags(o.v().flags() | crate::object::NOT_EXTENSIBLE);
    }
    if let Some(a) = atom {
        vm.symbols.insert(a, o.v().ptr());
    }
    object_value(o.v().ptr())
}

/// `Symbol.prototype.toString` of symbol `v`: `Symbol(description)`.
pub(crate) fn symbol_string(v: Value) -> Vec<u16> {
    let mut u: Vec<u16> = "Symbol(".encode_utf16().collect();
    if let Some(d) = string_units(description(v)) {
        u.extend_from_slice(d);
    }
    u.push(b')' as u16);
    u
}

/// [`symbol_string`] as a string value: a RangeError past the longest
/// string, thrown before a long description is read.
#[inline(always)]
pub(crate) fn symbol_string_value(vm: &mut Vm, v: Value) -> Result<Fresh<'_>> {
    symbol_string_value_raw(vm, v).map(Fresh::new)
}

fn symbol_string_value_raw(vm: &mut Vm, v: Value) -> Result<Value> {
    crate::vm::check_string_len(crate::vm::string_len(description(v)).unwrap_or(0) + 8)?;
    let u = symbol_string(v);
    Ok(vm.mu().new_string(&u).v())
}

/// The symbol `this` is (a symbol, or a `Symbol` wrapper).
fn this_symbol(this: Value, what: &str) -> Result<Value> {
    if is_symbol(this) {
        return Ok(this);
    }
    if let Some(v) = crate::vm::wrapped(this)
        && is_symbol(v)
    {
        return Ok(v);
    }
    Err(Error::type_error(format!("{what} requires that 'this' be a Symbol")))
}

fn symbol_ctor(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    if vm.is_construct() {
        return Err(Error::type_error("Symbol is not a constructor"));
    }
    let d = arg(&a, 0);
    let desc = if d.is_undefined() { d } else { vm.to_string_b(d)?.take() };
    Ok(make_symbol(vm, desc, None))
}

fn symbol_for(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let sc_key = Scope::new(vm);
    let key = vm.to_string_b(arg(&a, 0))?.root(&sc_key);
    let units = string_units(key.peek()).unwrap_or(&[]).to_vec();
    if let Some(&s) = vm.symbol_registry.get(&units) {
        return Ok(object_value(s));
    }
    let s = make_symbol(vm, key.peek(), None);
    // (A root of every collection from now on: the registry's symbols live
    // as long as the agent, GlobalSymbolRegistry. Full collections
    // enumerate it, `Vm::registered_symbols`; the log has it for the next
    // minor one.)
    unsafe { (*as_object(s)).flags |= crate::object::REGISTERED_SYMBOL };
    vm.heap.note(s);
    vm.symbol_registry.insert(units, as_object(s));
    Ok(s)
}

fn symbol_key_for(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let s = arg(&a, 0);
    if !is_symbol(s) {
        return Err(Error::type_error(format!("{} is not a symbol", crate::vm::shown(s))));
    }
    Ok(if is_registered(s) { description(s) } else { Value::UNDEFINED })
}

pub(crate) fn symbol_to_string(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let s = this_symbol(this, "Symbol.prototype.toString")?;
    symbol_string_value(vm, s).map(Fresh::take)
}

pub(crate) fn symbol_value_of(_: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    this_symbol(this, "Symbol.prototype.valueOf")
}

fn symbol_description(_: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    Ok(description(this_symbol(this, "Symbol.prototype.description")?))
}

/// `Object.getOwnPropertySymbols(o)`.
fn get_own_property_symbols(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    // (A primitive's new wrapper, held across a proxy's traps: rooted.)
    let s = Scope::new(vm);
    let o = Obj::of(vm.to_object_b(arg(&a, 0))?.root(&s).v());
    let keys: Vec<Value> = if crate::host_exotic::is_exotic(vm, o) {
        let ks = crate::proxy::own_keys(vm, o)?;
        ks.into_iter()
            .filter_map(|k| match k {
                Key::Name(a) => atom_symbol(vm, a),
                Key::Index(_) => None,
            })
            .collect()
    } else {
        own_symbol_keys(vm, o)
    };
    // raw: only calls that don't collect follow (allocation, stores, filling it).
    let out = vm.mu().new_array().raw();
    for s in keys {
        crate::vm::array_push(vm, out.v(), &[s])?;
    }
    Ok(out.v())
}

/// `o`'s own symbol-keyed properties' symbols, in order.
pub(crate) fn own_symbol_keys(vm: &mut Vm, o: Obj) -> Vec<Value> {
    let keys: Vec<Atom> = o.shape().live().keys().to_vec();
    keys.into_iter()
        .filter(|&a| is_symbol_atom(vm, a) && !is_private_atom(vm, a))
        .filter_map(|a| atom_symbol(vm, a))
        .collect()
}

/// Define native `f` on `o` under symbol key `a`, named `name`.
fn define_symbol_native(vm: &mut Vm, o: Obj, a: Atom, name: &str, f: NativeFn, n: u32) -> Obj {
    let fo = vm.native_function(name, f, n, crate::jit::Ty::Any, false);
    vm.add_property_with(o, a, object_value(fo.ptr()), DONT_ENUM);
    fo
}

/// `Function.prototype[Symbol.hasInstance](v)`: OrdinaryHasInstance.
fn function_has_instance(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let v = a.first().copied().unwrap_or(Value::UNDEFINED);
    vm.ordinary_has_instance(v, this).map(Value::from_bool)
}

/// A getter `name` on `o`.
fn define_getter(vm: &mut Vm, o: Obj, key: Key, name: &str, f: NativeFn) {
    let g = vm.native_function(&format!("get {name}"), f, 0, crate::jit::Ty::Any, false);
    let d = Desc {
        get: Some(object_value(g.ptr())),
        set: Some(Value::UNDEFINED),
        enumerable: Some(false),
        configurable: Some(true),
        ..Default::default()
    };
    let _ = vm.define_own_property(o, key, &d);
}

/// `o[@@toStringTag] = tag`, read-only.
pub(crate) fn to_string_tag(vm: &mut Vm, o: Obj, tag: &str) {
    let u: Vec<u16> = tag.encode_utf16().collect();
    let s = vm.string_constant(&u);
    let a = vm.a_sym_to_string_tag;
    let d = Desc::data(s, false, false, true);
    let _ = vm.define_own_property(o, Key::Name(a), &d);
}

pub(crate) fn install(vm: &mut Vm) {
    let g = vm.global_obj();
    let op = object_value(vm.object_prototype);
    // raw: only calls that don't collect follow (allocation, stores, the VM's fields).
    let sp = vm.mu().new_plain(op).raw_obj();
    vm.symbol_roots = vec![sp.v()];
    let ctor = vm.define_native(g, "Symbol", symbol_ctor, 0, crate::jit::Ty::Any, true);
    let (a_p, a_c) = (vm.a_prototype, vm.a_constructor);
    let d = Desc::data(object_value(sp.v().ptr()), false, false, false);
    let _ = vm.define_own_property(ctor, Key::Name(a_p), &d);
    vm.add_property_with(sp.v(), a_c, object_value(ctor.ptr()), DONT_ENUM);
    for &w in WELL_KNOWN {
        let desc_units: Vec<u16> = format!("Symbol.{w}").encode_utf16().collect();
        let desc = vm.string_constant(&desc_units);
        let s = make_symbol(vm, desc, Some(format!("{SYMBOL_MARK}Symbol.{w}")));
        let a = vm.intern_name(w);
        let d = Desc::data(s, false, false, false);
        let _ = vm.define_own_property(ctor, Key::Name(a), &d);
    }
    vm.a_sym_iterator = vm.intern_name(&format!("{SYMBOL_MARK}Symbol.iterator"));
    // (A private name's, as `is_private_atom` tells them; theirs are numbered.)
    vm.a_hole = vm.intern_name(&format!("{SYMBOL_MARK}#hole"));
    vm.a_sym_species = vm.intern_name(&format!("{SYMBOL_MARK}Symbol.species"));
    vm.a_sym_spreadable = vm.intern_name(&format!("{SYMBOL_MARK}Symbol.isConcatSpreadable"));
    vm.a_sym_to_string_tag = vm.intern_name(&format!("{SYMBOL_MARK}Symbol.toStringTag"));
    vm.a_sym_to_primitive = vm.intern_name(&format!("{SYMBOL_MARK}Symbol.toPrimitive"));
    vm.a_sym_has_instance = vm.intern_name(&format!("{SYMBOL_MARK}Symbol.hasInstance"));
    // `Function.prototype[Symbol.hasInstance]`: fixed.
    let hi = vm.native_function("[Symbol.hasInstance]", function_has_instance, 1, crate::jit::Ty::Any, false);
    vm.has_instance_fn = hi.ptr();
    let d = Desc::data(object_value(hi.ptr()), false, false, false);
    let (fp, a_hi) = (vm.function_prototype, vm.a_sym_has_instance);
    let _ = vm.define_own_property(unsafe { Obj::from_ptr(fp) }, Key::Name(a_hi), &d);
    // `Date.prototype[Symbol.toPrimitive]`.
    let dtp = vm.native_function("[Symbol.toPrimitive]", crate::date::date_to_primitive, 1, crate::jit::Ty::Any, false);
    let d = Desc::data(object_value(dtp.ptr()), false, false, true);
    let (dp, a_tp) = (vm.date_prototype, vm.intern_name(&format!("{SYMBOL_MARK}Symbol.toPrimitive")));
    let _ = vm.define_own_property(unsafe { Obj::from_ptr(dp) }, Key::Name(a_tp), &d);
    // `Array.prototype[Symbol.unscopables]`: what `with` over an array
    // doesn't find (ES2015 on).
    // raw: only calls that don't collect follow (allocation, stores, the VM's fields).
    let u = vm.mu().new_plain(Value::NULL).raw_obj();
    for name in [
        "at",
        "copyWithin",
        "entries",
        "fill",
        "find",
        "findIndex",
        "findLast",
        "findLastIndex",
        "flat",
        "flatMap",
        "includes",
        "keys",
        "toReversed",
        "toSorted",
        "toSpliced",
        "values",
    ] {
        let a = vm.intern_name(name);
        vm.add_property_with(u.v(), a, Value::TRUE, 0);
    }
    let a_unscopables = vm.intern_name(&format!("{SYMBOL_MARK}Symbol.unscopables"));
    let d = Desc::data(object_value(u.v().ptr()), false, false, true);
    let ap = vm.array_prototype_obj();
    let _ = vm.define_own_property(ap, Key::Name(a_unscopables), &d);
    vm.define_natives(ctor, &[("for", symbol_for as NativeFn, 1), ("keyFor", symbol_key_for, 1)]);
    vm.define_natives(sp.v(), &[("toString", symbol_to_string as NativeFn, 0), ("valueOf", symbol_value_of, 0)]);
    let a_description = vm.intern_name("description");
    define_getter(vm, sp.v(), Key::Name(a_description), "description", symbol_description);
    let tp = vm.a_sym_to_primitive;
    let f = vm.native_function("[Symbol.toPrimitive]", symbol_value_of, 1, crate::jit::Ty::Any, false);
    let d = Desc::data(object_value(f.ptr()), false, false, true);
    let _ = vm.define_own_property(sp.v(), Key::Name(tp), &d);
    to_string_tag(vm, sp.v(), "Symbol");
    let object_ctor = {
        let a = vm.intern_name("Object");
        vm.get_atom_b(object_value(g.ptr()), a).map(Fresh::take)
    }
    .unwrap_or(Value::UNDEFINED);
    if object_ctor.is_cell() {
        vm.define_natives(Obj::of(object_ctor), &[("getOwnPropertySymbols", get_own_property_symbols as NativeFn, 1)]);
    }

    // `@@species` getters: the constructor itself.
    let a_species = vm.intern_name(&format!("{SYMBOL_MARK}Symbol.species"));
    for name in ["Array", "Map", "Set", "Promise", "RegExp", "ArrayBuffer", "SharedArrayBuffer"] {
        let a = vm.intern_name(name);
        // take: realm setup runs no JS.
        let c = vm.get_atom_b(object_value(g.ptr()), a).map(Fresh::take).unwrap_or(Value::UNDEFINED);
        if is_object(c) {
            define_getter(vm, Obj::of(c), Key::Name(a_species), "[Symbol.species]", return_this);
        }
    }

    // Iterators.
    let sc_ip = Scope::new(vm);
    let ip = vm.mu().new_plain(op).root(&sc_ip);
    vm.symbol_roots.push(ip.obj());
    let a_iter = vm.a_sym_iterator;
    define_symbol_native(vm, ip.obj(), a_iter, "[Symbol.iterator]", return_this, 0);
    // raw: only calls that don't collect follow (allocation, stores, filling it).
    let aip = vm.mu().new_plain(object_value(ip.obj().ptr())).raw_obj();
    vm.symbol_roots.push(aip.v());
    vm.define_natives(aip.v(), &[("next", array_iterator_next as NativeFn, 0)]);
    to_string_tag(vm, aip.v(), "Array Iterator");
    // raw: only calls that don't collect follow (allocation, stores, filling it).
    let sip = vm.mu().new_plain(object_value(ip.obj().ptr())).raw_obj();
    vm.symbol_roots.push(sip.v());
    vm.define_natives(sip.v(), &[("next", string_iterator_next as NativeFn, 0)]);
    to_string_tag(vm, sip.v(), "String Iterator");
    // raw: only calls that don't collect follow (allocation, stores, filling it).
    let rsip = vm.mu().new_plain(object_value(ip.obj().ptr())).raw_obj();
    vm.symbol_roots.push(rsip.v());
    vm.define_natives(rsip.v(), &[("next", crate::builtins::regexp_string_iterator_next as NativeFn, 0)]);
    to_string_tag(vm, rsip.v(), "RegExp String Iterator");

    let ap = vm.array_prototype_obj();
    vm.define_natives(ap, &[("keys", array_keys as NativeFn, 0), ("entries", array_entries, 0)]);
    let values = vm.define_native(ap, "values", array_values, 0, crate::jit::Ty::Any, false);
    vm.symbol_roots.push(values);
    vm.add_property_with(ap, a_iter, object_value(values.ptr()), DONT_ENUM);
    // (`%TypedArray%`'s `@@species`: the kinds' constructors' prototype.)
    if let Some(&c) = vm.typed_constructors.first() {
        let ta = Obj::of(c.shape().live().proto);
        define_getter(vm, ta, Key::Name(a_species), "[Symbol.species]", return_this);
        crate::typed::install_symbols(vm);
    }
    let strp = vm.string_prototype_obj();
    define_symbol_native(vm, strp, a_iter, "[Symbol.iterator]", string_iterator, 0);

    // Maps' and sets' iterators: `@@iterator`, and `%IteratorPrototype%`.
    use crate::collections::Proto;
    let cp = vm.collection_prototypes.clone();
    for (p, method, tag) in [(Proto::Map, "entries", "Map"), (Proto::Set, "values", "Set")] {
        let o = cp[p as usize];
        let a = vm.intern_name(method);
        // take: realm setup runs no JS.
        let f = vm.get_atom_b(object_value(o.ptr()), a).map(Fresh::take).unwrap_or(Value::UNDEFINED);
        vm.add_property_with(o, a_iter, f, DONT_ENUM);
        to_string_tag(vm, o, tag);
    }
    for (p, tag) in [(Proto::MapIterator, "Map Iterator"), (Proto::SetIterator, "Set Iterator")] {
        let o = cp[p as usize];
        vm.set_prototype_of(o, object_value(ip.obj().ptr()));
        to_string_tag(vm, o, tag);
    }
    crate::promise::install_symbols(vm);
    crate::module::install_symbols(vm);
    to_string_tag(vm, cp[Proto::WeakMap as usize], "WeakMap");
    to_string_tag(vm, cp[Proto::WeakSet as usize], "WeakSet");
    to_string_tag(vm, cp[Proto::WeakRef as usize], "WeakRef");
    to_string_tag(vm, cp[Proto::FinalizationRegistry as usize], "FinalizationRegistry");
    to_string_tag(vm, cp[Proto::DataView as usize], "DataView");
    let math = {
        let a = vm.intern_name("Math");
        vm.get_atom_b(object_value(g.ptr()), a).map(Fresh::take)
    }
    .unwrap_or(Value::UNDEFINED);
    if is_object(math) {
        to_string_tag(vm, Obj::of(math), "Math");
    }
    for name in ["JSON", "Reflect"] {
        let o = {
            let a = vm.intern_name(name);
            vm.get_atom_b(object_value(g.ptr()), a).map(Fresh::take)
        }
        .unwrap_or(Value::UNDEFINED);
        if is_object(o) {
            to_string_tag(vm, Obj::of(o), name);
        }
    }
}

pub(crate) fn return_this(_: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    Ok(this)
}

// ---- Array and string iterators ----

/// An iterator over `target` of kind `kind` (0 keys, 1 values, 2
/// entries; 3 a string's code points): a `CollectionIterator`-like
/// object of class `ArrayIterator`, its state a hidden array `[target,
/// index, kind]` in `code`.
#[inline(always)]
fn new_iterator(vm: &mut Vm, target: Value, kind: i32, proto: Root) -> Result<Fresh<'_>> {
    new_iterator_raw(vm, target, kind, proto).map(Fresh::new)
}

fn new_iterator_raw(vm: &mut Vm, target: Value, kind: i32, proto: Root) -> Result<Value> {
    // raw: nothing collects before its last use.
    let state = crate::array::new_array_of(vm, &[target, Value::from_i32(0), Value::from_i32(kind)])?.raw();
    Ok(iterator_with_state(vm, Class::ArrayIterator, proto, state.v()))
}

/// An object of `class` (one whose `code` bits the collector traces as a
/// value) inheriting from `proto`, its state the hidden array `state`.
pub(crate) fn iterator_with_state(vm: &mut Vm, class: Class, proto: Root, state: Value) -> Value {
    let p = object_value(root(vm, proto).ptr());
    let it = vm.mu().new_object_with(class, p, 0);
    unsafe { (*it.obj().ptr()).code.init(state.to_bits() as *const crate::vm::Code) };
    object_value(it.obj().ptr())
}

#[inline(always)]
fn this_target(vm: &mut Vm, this: Value) -> Result<Fresh<'_>> {
    this_target_raw(vm, this).map(Fresh::new)
}

fn this_target_raw(vm: &mut Vm, this: Value) -> Result<Value> {
    if this.is_undefined() || this.is_null() {
        return Err(Error::type_error("Array.prototype iterator called on null or undefined"));
    }
    Ok(vm.to_object_b(this)?.take())
}

pub(crate) fn array_values(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let sc_t = Scope::new(vm);
    let t = this_target(vm, this)?.root(&sc_t);
    new_iterator(vm, t.peek(), 1, Root::ArrayIteratorPrototype).map(Fresh::take)
}

/// An array iterator over `target` of kind `kind` (see `new_iterator`).
#[inline(always)]
pub(crate) fn array_iterator(vm: &mut Vm, target: Value, kind: i32) -> Result<Fresh<'_>> {
    new_iterator(vm, target, kind, Root::ArrayIteratorPrototype)
}

fn array_keys(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let sc_t = Scope::new(vm);
    let t = this_target(vm, this)?.root(&sc_t);
    new_iterator(vm, t.peek(), 0, Root::ArrayIteratorPrototype).map(Fresh::take)
}

fn array_entries(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let sc_t = Scope::new(vm);
    let t = this_target(vm, this)?.root(&sc_t);
    new_iterator(vm, t.peek(), 2, Root::ArrayIteratorPrototype).map(Fresh::take)
}

fn string_iterator(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    if this.is_undefined() || this.is_null() {
        return Err(Error::type_error("String.prototype[Symbol.iterator] called on null or undefined"));
    }
    let sc_s = Scope::new(vm);
    let s = vm.to_string_b(this)?.root(&sc_s);
    new_iterator(vm, s.peek(), 3, Root::StringIteratorPrototype).map(Fresh::take)
}

/// An iterator result object `{value, done}`.
#[inline(always)]
pub(crate) fn iter_result(vm: &mut Vm, value: Value, done: bool) -> Result<Fresh<'_>> {
    iter_result_raw(vm, value, done).map(Fresh::new)
}

fn iter_result_raw(vm: &mut Vm, value: Value, done: bool) -> Result<Value> {
    // The shape the realm's first one got: given at once, the two slots
    // stored (V8's iterator result map, JSC's iteratorResultObjectStructure).
    let s = vm.iter_result_shape;
    if !s.is_null() {
        crate::object::mark_shape(s);
        let o = unsafe { Obj::from_ptr(vm.heap.alloc_object(s.live())) };
        vm.store_field(o, 0, value);
        vm.store_field(o, 1, Value::from_bool(done));
        return Ok(object_value(o.ptr()));
    }
    let o = {
        let arg = object_value(vm.object_prototype);
        vm.mu().new_plain(arg).v()
    };
    let (a_value, a_done) = (vm.a_value, vm.a_done);
    vm.create_data_property(o, Key::Name(a_value), value)?;
    vm.create_data_property(o, Key::Name(a_done), Value::from_bool(done))?;
    let s = Obj::of(o).shape();
    if !s.live().dictionary && s.live().keys() == [a_value, a_done] && s.live().attrs().iter().all(|&a| a == 0) {
        // (A realm's field: `Vm::fixed_shapes` keeps it, and the
        // collector its ancestors.)
        vm.iter_result_shape = s;
    }
    Ok(o)
}

fn iterator_state(this: Value, what: &str) -> Result<Value> {
    if this.is_cell() && Obj::of(this).class() == Class::ArrayIterator {
        return Ok(Value::from_bits(Obj::of(this).code() as u64));
    }
    Err(Error::type_error(format!("{what} called on an incompatible receiver")))
}

fn array_iterator_next(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    // take: given at once to iter_result, which only allocates.
    match array_step(vm, this)?.take() {
        Some(v) => iter_result(vm, v, false).map(Fresh::take),
        None => iter_result(vm, Value::UNDEFINED, true).map(Fresh::take),
    }
}

/// `%ArrayIteratorPrototype%.next` on `this`, without its result object:
/// the value, or `None` when done.
#[inline(always)]
fn array_step(vm: &mut Vm, this: Value) -> Result<Fresh<'_, Option<Value>>> {
    array_step_raw(vm, this).map(Fresh::new)
}

fn array_step_raw(vm: &mut Vm, this: Value) -> Result<Option<Value>> {
    let state = iterator_state(this, "%ArrayIteratorPrototype%.next")?;
    // Values of a dense array (`[target, index, kind]` itself one, plain):
    // its element read directly, unless a hole (a prototype's then).
    unsafe {
        let st = Obj::of(state);
        if st.class() == Class::Array && st.flags() & crate::far::FAR == 0 && st.elems_len() == 3 {
            let e = st.elems();
            let (target, i, kind) = (*e, *e.add(1), *e.add(2));
            if target.is_cell() && i.is_int32() && kind == Value::from_i32(1) {
                let t = Obj::of(target);
                let n = i.as_i32_unchecked();
                if t.class() == Class::Array && t.flags() & crate::far::FAR == 0 && (0..i32::MAX).contains(&n) {
                    if n as u32 >= t.elems_len() {
                        vm.store_element(st, 0, Value::UNDEFINED);
                        return Ok(None);
                    }
                    let v = t.elem(n as usize);
                    if v != Value::EMPTY && v != Value::HOLE {
                        vm.store_element(st, 1, Value::from_i32(n + 1));
                        return Ok(Some(v));
                    }
                }
            }
        }
    }
    // (`target`, which a `next()` its `length`'s getter calls may drop
    // from the state, held across its reads: rooted.)
    let s = Scope::new(vm);
    let target = vm.get_keyed_b(state, Value::from_i32(0))?.root(&s);
    if target.v().is_undefined() {
        return Ok(None);
    }
    let i = vm.get_keyed_b(state, Value::from_i32(1))?.take().as_number().unwrap_or(0.0);
    let kind = vm.get_keyed_b(state, Value::from_i32(2))?.take().as_number().unwrap_or(1.0) as i32;
    let o = Obj::of(target.v());
    let len = if o.class() == Class::TypedArray {
        // (Its record made seq-cst: 23.1.5.1.)
        match crate::typed::ta_length_seq_cst(vm, o) {
            Some(n) => n as f64,
            None => {
                return Err(Error::type_error(
                    "Cannot perform %ArrayIteratorPrototype%.next on a detached or out of bounds typed array",
                ));
            }
        }
    } else {
        vm.length_of_b(target.v())?
    };
    if i >= len {
        vm.set_keyed(state, Value::from_i32(0), Value::UNDEFINED)?;
        return Ok(None);
    }
    vm.set_keyed(state, Value::from_i32(1), Value::number(i + 1.0))?;
    let k = Value::number(i);
    let v = match kind {
        0 => k,
        1 => vm.get_keyed_b(target.v(), k)?.take(),
        _ => {
            let sc_e = Scope::new(vm);
            let e = vm.get_keyed_b(target.v(), k)?.root(&sc_e);
            crate::array::new_array_of(vm, &[k, e.peek()])?.take()
        }
    };
    Ok(Some(v))
}

fn string_iterator_next(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let state = iterator_state(this, "%StringIteratorPrototype%.next")?;
    // (The state is an array JS doesn't see, its elements its own: reading
    // and writing them run no JS. `target`'s units are read before the
    // index is written.)
    let i = vm.get_keyed_b(state, Value::from_i32(1))?.take().as_number().unwrap_or(0.0) as usize;
    let target = vm.get_keyed_b(state, Value::from_i32(0))?;
    let Some(u) = string_units(target.peek()) else {
        return iter_result(vm, Value::UNDEFINED, true).map(Fresh::take);
    };
    if i >= u.len() {
        vm.set_keyed(state, Value::from_i32(0), Value::UNDEFINED)?;
        return iter_result(vm, Value::UNDEFINED, true).map(Fresh::take);
    }
    let c = u[i];
    let n =
        if (0xD800..0xDC00).contains(&c) && u.get(i + 1).is_some_and(|d| (0xDC00..0xE000).contains(d)) { 2 } else { 1 };
    let piece: Vec<u16> = u[i..i + n].to_vec();
    vm.set_keyed(state, Value::from_i32(1), Value::from_i32((i + n) as i32))?;
    // raw: only calls that don't collect follow (allocation, stores, filling it).
    let s = vm.mu().new_string(&piece).raw();
    iter_result(vm, s.v(), false).map(Fresh::take)
}

// ---- The protocol ----

/// GetIterator(v): `v[Symbol.iterator]()`, an object.
pub(crate) fn get_iterator(vm: &mut Vm, v: Value) -> Result<Value> {
    if v.is_undefined() || v.is_null() {
        return Err(Error::type_error(format!("{} is not iterable", crate::vm::shown(v))));
    }
    let a = vm.a_sym_iterator;
    // (`v` rooted across a getter: the method's receiver after.)
    let s = Scope::new(vm);
    let v = s.root(v);
    let sc_m = Scope::new(vm);
    let m = vm.get_atom_b(v.v(), a)?.root(&sc_m);
    if !is_callable(m.peek()) {
        return Err(Error::type_error(format!("{} is not iterable", crate::vm::shown(v.v()))));
    }
    let it = vm.call_b(m.peek(), v.v(), &[])?;
    if !is_object(it.peek()) {
        return Err(Error::type_error("Result of the Symbol.iterator method is not an object"));
    }
    Ok(it.peek())
}

/// An iterator record for bytecode, which keeps it in a register: the
/// iterator and its `next`, read once as GetIterator does, in the two
/// in-object slots of an object no JS code ever sees (no properties, the
/// collector tracing the slots by its capacity).
#[inline(always)]
pub(crate) fn record(vm: &mut Vm, it: Value) -> Result<Fresh<'_>> {
    record_with(vm, it, None)
}

/// A [`record`] of sync iterator `it` stepped as AsyncFromSyncIterator
/// (`for await`, `yield*`): a third slot, whether its last step was done
/// ([`set_sync_done`]).
#[inline(always)]
pub(crate) fn sync_record(vm: &mut Vm, it: Value) -> Result<Fresh<'_>> {
    record_with(vm, it, Some(Value::FALSE))
}

/// A [`record`] of async iterator `it`: a third slot, whether `yield*`'s
/// last step had no method for its `throw` (the iterator closed instead)
/// or `return` (kept as a [`sync_record`]'s `done`: [`set_sync_done`]).
#[inline(always)]
pub(crate) fn async_record(vm: &mut Vm, it: Value) -> Result<Fresh<'_>> {
    record_with(vm, it, Some(Value::FALSE))
}

#[inline(always)]
fn record_with(vm: &mut Vm, it: Value, done: Option<Value>) -> Result<Fresh<'_>> {
    record_with_raw(vm, it, done).map(Fresh::new)
}

fn record_with_raw(vm: &mut Vm, it: Value, done: Option<Value>) -> Result<Value> {
    let a_next = vm.a_next;
    let s = Scope::new(vm);
    let it = s.root(it);
    let next = vm.get_atom_b(it.v(), a_next)?.root(&s);
    let o = vm.mu().new_object_with(crate::object::Class::Plain, Value::NULL, 2 + done.is_some() as u32);
    let o = crate::object::as_object(o.v());
    for (i, v) in [it.v(), next.v()].into_iter().chain(done).enumerate() {
        unsafe {
            let at = crate::object::Object::inline(o, i);
            crate::heap::store(o.cast(), at, v);
        }
    }
    Ok(object_value(o))
}

/// Whether a [`sync_record`]'s last step was done (false once
/// [`set_sync_result`]).
pub(crate) fn sync_done(r: Value) -> bool {
    unsafe { *crate::object::Object::inline(crate::object::as_object(r), 2) == Value::TRUE }
}

pub(crate) fn set_sync_done(r: Value, done: bool) {
    // (Not a cell: no barrier.)
    unsafe {
        crate::layout::store_word(crate::object::Object::inline(crate::object::as_object(r), 2), Value::from_bool(done))
    }
}

/// Mark a [`sync_record`]'s last step's promise one of an iterator
/// result, not of its value: what a callable `Object.prototype.then`
/// gave for the one AsyncFromSyncIterator resolved it with
/// (`promise::resolve_iter_result`), for its consumer to read as the
/// spec's do. (Null in the `done` slot, till the next step's.)
pub(crate) fn set_sync_result(r: Value) {
    unsafe { crate::layout::store_word(crate::object::Object::inline(crate::object::as_object(r), 2), Value::NULL) }
}

/// Whether a [`sync_record`]'s last step was [`set_sync_result`].
pub(crate) fn sync_result(r: Value) -> bool {
    unsafe { *crate::object::Object::inline(crate::object::as_object(r), 2) == Value::NULL }
}

/// A [`record`]'s iterator and `next`.
pub(crate) fn record_parts(r: Value) -> (Value, Value) {
    let o = crate::object::as_object(r);
    unsafe { (*crate::object::Object::inline(o, 0), *crate::object::Object::inline(o, 1)) }
}

/// IteratorStep of `it` with its `next`: the next value, or `None` when
/// done.
pub(crate) fn step_with(vm: &mut Vm, it: Value, next: Value) -> Result<Option<Value>> {
    step::<true>(vm, it, next)
}

/// [`step_with`] not reading the step's `value` (IteratorStep, not
/// IteratorStepValue: an array pattern's elision): `undefined` for it.
pub(crate) fn step_done(vm: &mut Vm, it: Value, next: Value) -> Result<Option<Value>> {
    step::<false>(vm, it, next)
}

#[inline(always)]
fn step<const VALUE: bool>(vm: &mut Vm, it: Value, next: Value) -> Result<Option<Value>> {
    if !is_callable(next) {
        return Err(Error::type_error("iterator.next is not a function"));
    }
    // (Without the value, a step that isn't done gives `undefined`.)
    let only_done = |v: Option<Value>| if VALUE { v } else { v.map(|_| Value::UNDEFINED) };
    // (The builtin array iterator's step, its result object unobservable:
    // fresh, its own data properties read back at once.)
    if is_native(vm, next, array_iterator_next) && it.is_cell() && Obj::of(it).class() == Class::ArrayIterator {
        return array_step(vm, it).map(|r| only_done(Fresh::take(r)));
    }
    // (`matchAll`'s, the same way.)
    if it.is_cell()
        && Obj::of(it).class() == Class::RegExpStringIterator
        && is_native(vm, next, crate::builtins::regexp_string_iterator_next)
    {
        return crate::builtins::regexp_string_iterator_step(vm, it).map(|r| only_done(Fresh::take(r)));
    }
    // (The result rooted across `done`'s getter.)
    let s = Scope::new(vm);
    // (A generator's builtin `next`: resumed at once, the result object
    // it would make unobservable as an array iterator's; the inner result
    // a `yield*` yields as it is read as any.)
    let r = if it.is_cell()
        && Obj::of(it).class() == Class::Generator
        && is_native(vm, next, crate::generator::generator_next)
    {
        match crate::generator::step(vm, it)? {
            Ok(v) => return Ok(only_done(v)),
            Err(r) => s.root(r),
        }
    } else {
        vm.call_b(next, it, &[])?.root(&s)
    };
    if !is_object(r.v()) {
        return Err(Error::type_error(format!("Iterator result {} is not an object", crate::vm::shown(r.v()))));
    }
    let (a_done, a_value) = (vm.a_done, vm.a_value);
    if to_boolean(vm.get_atom_b(r.v(), a_done)?.take()) {
        return Ok(None);
    }
    if !VALUE {
        return Ok(Some(Value::UNDEFINED));
    }
    vm.get_atom_b(r.v(), a_value).map(|v| Some(v.take()))
}

/// IteratorClose after an early exit: `it.return()`, if it has one.
pub(crate) fn close(vm: &mut Vm, it: Value) -> Result<()> {
    if !is_object(it) {
        return Ok(());
    }
    let a_return = vm.a_return;
    let s = Scope::new(vm);
    let it = s.root(it);
    let sc_m = Scope::new(vm);
    let m = vm.get_atom_b(it.v(), a_return)?.root(&sc_m);
    if m.peek().is_undefined() || m.peek().is_null() {
        return Ok(());
    }
    if !is_callable(m.peek()) {
        return Err(Error::type_error("iterator.return is not a function"));
    }
    let r = vm.call_b(m.peek(), it.v(), &[])?;
    if !is_object(r.peek()) {
        return Err(Error::type_error("Iterator result is not an object"));
    }
    Ok(())
}

/// Each value `v` iterates over, to `f` (the iterator closed if `f`
/// fails).
pub(crate) fn iterate(vm: &mut Vm, v: Value, f: impl FnMut(&mut Vm, Value) -> Result<()>) -> Result<()> {
    iterate_with(vm, v, None, f)
}

/// Whether `m` is the `@@iterator` builtin [`fast_open`] stands for with
/// iterable `v` (what it checks of `v` then says it is `v`'s own). (The
/// method read before, by code that may have run since, or a getter
/// which put the builtin back.)
fn fast_method(vm: &Vm, v: Value, m: Value) -> bool {
    if !v.is_cell() {
        return false;
    }
    let n: NativeFn = match Obj::of(v).class() {
        Class::Array => array_values,
        Class::String => string_iterator,
        Class::Map => crate::collections::map_entries,
        Class::Set => crate::collections::set_values,
        _ => return false,
    };
    is_native(vm, m, n)
}

/// Whether iterating `v` is by the builtins: reading its `@@iterator`
/// would run no code and give the builtin, whose iterator's steps are
/// the builtins' too, as [`fast_open`] or [`append_dense`] find (a typed
/// array included). Nothing of GetIterator(v) is observable then, nor
/// of its steps, until code runs.
pub(crate) fn iterates_by_builtins(vm: &mut Vm, v: Value) -> bool {
    if iterates_as_array(vm, v) {
        return true;
    }
    if !v.is_cell() {
        return false;
    }
    match Obj::of(v).class() {
        Class::String => protector(vm) & ITER_STRING != 0,
        Class::Map => collection_iterates_by_builtins(vm, Obj::of(v), ITER_MAP, crate::collections::Proto::Map),
        Class::Set => collection_iterates_by_builtins(vm, Obj::of(v), ITER_SET, crate::collections::Proto::Set),
        Class::TypedArray => iterates_as_typed(vm, v),
        _ => false,
    }
}

/// Whether map or set `o` iterates by the builtins: of its kind's
/// prototype, no own `@@iterator`, while the [`protector`] has `bit`.
fn collection_iterates_by_builtins(vm: &mut Vm, o: Obj, bit: u8, proto: crate::collections::Proto) -> bool {
    o.shape().live().proto == object_value((vm.collection_prototypes[proto as usize]).ptr())
        && o.shape().live().lookup(vm.a_sym_iterator).is_none()
        && protector(vm) & bit != 0
}

/// [`iterate`], with `v`'s `@@iterator` method `m` if already read
/// (GetIteratorFromMethod(v, m), which doesn't read it again).
pub(crate) fn iterate_with(
    vm: &mut Vm,
    v: Value,
    m: Option<Value>,
    mut f: impl FnMut(&mut Vm, Value) -> Result<()>,
) -> Result<()> {
    // An iteration by the builtins: its values as `next()` gives them,
    // with no result objects (see `IteratorOpen`). (The state on the
    // native stack, which pins what it holds; rooted, with each value
    // while `f` runs, in slots of their own.)
    let mut st = [v, Value::UNDEFINED];
    let s = Scope::new(vm);
    // (The current value, rooted while `f` runs.)
    let x_root = s.root(Value::UNDEFINED);
    // (A method read before: the fast state only if it is the builtin
    // the iterable's checks find.)
    if m.is_none_or(|m| fast_method(vm, v, m)) && unsafe { fast_open(vm, st.as_mut_ptr()) } {
        let _iterable = s.root(st[0]);
        loop {
            let x = unsafe { iterator_next(vm, st.as_mut_ptr())? };
            if x == Value::HOLE {
                return Ok(());
            }
            x_root.set(x);
            if let Err(e) = f(vm, x) {
                if e.is_terminated() {
                    return Err(e);
                }
                // (What `f` threw rooted across `return`.)
                let _thrown = s.root(e.1.unwrap_or(Value::UNDEFINED));
                let _ = open_state_close(vm, &st);
                return Err(e);
            }
        }
    }
    let it = match m {
        None => vm.get_iterator_b(v)?.root(&s),
        Some(m) => {
            let it = vm.call_b(m, v, &[])?.root(&s);
            if !is_object(it.v()) {
                return Err(Error::type_error("Result of the Symbol.iterator method is not an object"));
            }
            it
        }
    };
    let a_next = vm.a_next;
    let next = vm.get_atom_b(it.v(), a_next)?.root(&s);
    while let Some(x) = vm.step_b(it.v(), next.v())?.take() {
        x_root.set(x);
        if let Err(e) = f(vm, x) {
            if e.is_terminated() {
                return Err(e);
            }
            let _thrown = s.root(e.1.unwrap_or(Value::UNDEFINED));
            let _ = close(vm, it.v());
            return Err(e);
        }
    }
    Ok(())
}

/// `Object.prototype.toString`'s tag for `o` from `@@toStringTag`, if a
/// string (what its getter throws thrown).
pub(crate) fn tag_of(vm: &mut Vm, o: Value) -> Result<Option<Vec<u16>>> {
    let a = vm.a_sym_to_string_tag;
    let t = vm.get_atom_b(o, a)?;
    Ok(string_units(t.peek()).map(|u| u.to_vec()))
}

/// Whether `f` is the current realm's native `n` (by its code's
/// function pointer, and its code's realm). What a fast path stands in
/// for must be: a builtin runs in its own realm (§10.3.1), and what it
/// makes (an iterator, an entry's array) has that realm's prototypes.
fn is_native(vm: &Vm, f: Value, n: NativeFn) -> bool {
    f.is_cell() && Obj::of(f).class() == Class::Native && {
        let c = Obj::of(f).code();
        !c.is_null()
            && c.live().native.is_some_and(|g| g as usize == n as usize)
            && crate::realm::of_function(Obj::of(f)) == vm.realm
    }
}

/// The iteration protector's bits: arrays iterate by the builtins
/// (`Array.prototype[@@iterator]` the builtin `values`,
/// `%ArrayIteratorPrototype%.next` the builtin `next`, data properties
/// both)...
pub(crate) const ITER_ARRAY: u8 = 1;
/// ...and no iterator prototype [`fast_open`] uses has `return`, nor
/// what they inherit from...
pub(crate) const ITER_NO_RETURN: u8 = 2;
/// ...maps iterate by the builtins (`Map.prototype[@@iterator]` the
/// builtin `entries`, `%MapIteratorPrototype%.next` the builtin)...
pub(crate) const ITER_MAP: u8 = 4;
/// ...sets (`values` and `%SetIteratorPrototype%.next`)...
pub(crate) const ITER_SET: u8 = 8;
/// ...and strings (`String.prototype[@@iterator]` and
/// `%StringIteratorPrototype%.next`).
pub(crate) const ITER_STRING: u8 = 16;
/// ...and typed arrays (`%TypedArray%.prototype[@@iterator]` its builtin
/// `values`, and the array iterator's `next`).
pub(crate) const ITER_TYPED: u8 = 32;

/// The iteration protector, V8's `ArrayIteratorLookupChain` (or
/// JavaScriptCore's array iterator protocol watchpoint): bits that hold
/// while the prototype epoch does. What they rest on is on prototypes,
/// which `make_prototype` gives unique shapes, so adding or deleting a
/// property of one bumps the epoch; the slots they read are in
/// `relied_slots`, so storing another value in one bumps it too.
#[inline]
pub(crate) fn protector(vm: &mut Vm) -> u8 {
    if vm.iter_epoch == Some(vm.proto_epoch) {
        if vm.iter_guard.fast == 0 && vm.iter_bits & ITER_FAST == ITER_FAST {
            set_iter_guard(vm);
        }
        return vm.iter_bits;
    }
    protector_again(vm)
}

/// What compiled code checks of the protector (`layout::IterGuard`).
const ITER_FAST: u8 = ITER_ARRAY | ITER_NO_RETURN;

/// The VM's `IterGuard` set, the protector having [`ITER_FAST`] at this
/// prototype epoch.
#[cold]
fn set_iter_guard(vm: &mut Vm) {
    // (No family before the realm made its arrays' shape.)
    let family = if vm.array_shape.is_null() { 0 } else { vm.array_shape.live().family as u64 };
    *vm.iter_guard = crate::layout::IterGuard { fast: (family != 0) as u64, family };
}

/// [`protector`]'s bits computed again, the epoch having moved.
#[cold]
#[inline(never)]
fn protector_again(vm: &mut Vm) -> u8 {
    use crate::collections::Proto;
    let aip = root(vm, Root::ArrayIteratorPrototype);
    let sip = root(vm, Root::StringIteratorPrototype);
    let cp = |p: Proto| vm.collection_prototypes[p as usize];
    let (mp, sp, mip, setip) = (cp(Proto::Map), cp(Proto::Set), cp(Proto::MapIterator), cp(Proto::SetIterator));
    let iterators = [aip.ptr(), sip.ptr(), mip.ptr(), setip.ptr()];
    // (Each of the chains, prototypes: a change to any bumps the epoch.
    // A proxy on one may run code for any lookup, which `Vm::lookup`
    // doesn't: then no bits.)
    let mut proxied = false;
    let tap = vm.typed_array_prototype;
    for start in [vm.array_prototype, vm.string_prototype, mp.ptr(), sp.ptr(), tap].into_iter().chain(iterators) {
        let mut o = start;
        while !o.is_null() {
            proxied |= crate::host_exotic::is_exotic(vm, unsafe { Obj::from_ptr(o) });
            vm.make_prototype(unsafe { Obj::from_ptr(o) });
            let p = unsafe { Obj::from_ptr(o) }.shape().live().proto;
            o = if p.is_cell() { as_object(p) } else { std::ptr::null_mut() };
        }
    }
    let rely = |vm: &mut Vm, o: Obj, name: Atom| -> Option<Value> {
        let (h, slot) = vm.lookup(o, name)?;
        if vm.is_accessor(h, slot) {
            return None;
        }
        let at = unsafe { Object::slot(h.ptr(), h.shape().live().location(slot)) };
        vm.relied_slots.insert(at as usize);
        Some(unsafe { *at })
    };
    let values = object_value(root(vm, Root::ArrayValues).ptr());
    let mut bits = 0;
    // (`is_native`: the current realm's own builtins, factories and
    // `next`s alike.)
    let builtins =
        |vm: &mut Vm, proto: *mut Object, method: Option<NativeFn>, it_proto: *mut Object, next: NativeFn| {
            let m = rely(vm, unsafe { Obj::from_ptr(proto) }, vm.a_sym_iterator);
            let ok = match method {
                Some(f) => m.is_some_and(|m| is_native(vm, m, f)),
                None => m == Some(values),
            };
            ok && rely(vm, unsafe { Obj::from_ptr(it_proto) }, vm.a_next).is_some_and(|n| is_native(vm, n, next))
        };
    if builtins(vm, vm.array_prototype, None, aip.ptr(), array_iterator_next) {
        bits |= ITER_ARRAY;
    }
    if builtins(vm, mp.ptr(), Some(crate::collections::map_entries), mip.ptr(), crate::collections::iterator_next) {
        bits |= ITER_MAP;
    }
    if builtins(vm, sp.ptr(), Some(crate::collections::set_values), setip.ptr(), crate::collections::iterator_next) {
        bits |= ITER_SET;
    }
    if builtins(vm, vm.string_prototype, Some(string_iterator), sip.ptr(), string_iterator_next) {
        bits |= ITER_STRING;
    }
    if builtins(vm, tap, Some(crate::typed::typed_values), aip.ptr(), array_iterator_next) {
        bits |= ITER_TYPED;
    }
    if iterators.iter().all(|&p| vm.lookup(unsafe { Obj::from_ptr(p) }, vm.a_return).is_none()) {
        bits |= ITER_NO_RETURN;
    }
    if proxied {
        bits = 0;
    }
    vm.iter_bits = bits;
    vm.iter_epoch = Some(vm.proto_epoch);
    vm.iter_guard.fast = 0;
    if bits & ITER_FAST == ITER_FAST {
        set_iter_guard(vm);
    }
    bits
}

/// Whether `v` iterates as an array by the builtins: an array (not a
/// proxy) with `Array.prototype` for its prototype and no own
/// `@@iterator`, while the [`protector`] has [`ITER_ARRAY`]. Nothing of its iteration is observable then but the
/// reads of its length and its elements, which `IteratorNext` does as
/// `next()` would.
#[inline]
fn iterates_as_array(vm: &mut Vm, v: Value) -> bool {
    if !v.is_cell() || Obj::of(v).class() != Class::Array {
        return false;
    }
    let o = Obj::of(v);
    if o.shape().live().proto != object_value(vm.array_prototype) {
        return false;
    }
    if o.shape().live().lookup(vm.a_sym_iterator).is_some() {
        return false;
    }
    protector(vm) & ITER_ARRAY != 0
}

/// Whether `v` iterates as a typed array by the builtins: one of its
/// kind's own prototype, which has %TypedArray%.prototype's
/// `@@iterator` as it has none nor `v`, while the [`protector`] has
/// [`ITER_TYPED`]. (A kind's prototype may not be flagged one, so its own
/// shape is looked at here.)
fn iterates_as_typed(vm: &mut Vm, v: Value) -> bool {
    if !v.is_cell() || Obj::of(v).class() != Class::TypedArray {
        return false;
    }
    let o = Obj::of(v);
    let kp = vm.typed_prototypes[o.kind() as usize];
    let (s, ks) = (o.shape().live(), kp.shape().live());
    if s.proto != object_value(kp.ptr())
        || s.dictionary
        || ks.dictionary
        || s.lookup(vm.a_sym_iterator).is_some()
        || ks.lookup(vm.a_sym_iterator).is_some()
        || ks.proto != object_value(vm.typed_array_prototype)
    {
        return false;
    }
    protector(vm) & ITER_TYPED != 0
}

/// The values iterating `v` with its `@@iterator` method `m` gives, when
/// it is an array with no holes or a typed array in bounds that the
/// builtins iterate, `m` theirs: nothing of the iteration is observable
/// then. (`m` read before: a getter of it may have changed `v`.)
pub(crate) fn dense_values(vm: &mut Vm, v: Value, m: Value) -> Option<Vec<Value>> {
    if is_native(vm, m, crate::typed::typed_values) && iterates_as_typed(vm, v) {
        return crate::typed::elements(vm, Obj::of(v));
    }
    if !is_native(vm, m, array_values) || !iterates_as_array(vm, v) {
        return None;
    }
    let s = Obj::of(v);
    unsafe {
        let n = s.elems_len() as usize;
        if crate::far::is_far(s) || vm.length_field(s) as usize != n {
            return None;
        }
        // (No elements may be a null pointer, which no slice may have.)
        if n == 0 {
            return Some(Vec::new());
        }
        let values = std::slice::from_raw_parts(s.elems(), n);
        (!values.contains(&Value::EMPTY)).then(|| values.to_vec())
    }
}

/// `IteratorOpen`'s states with no iterator record, tried in
/// `slots[0..2]` (the iterable in `slots[0]`): an array iterated by the
/// builtins ([`iterates_as_array`]) and its next index; a string and its
/// next index; a map's or a set's iterator, made as its builtin
/// `@@iterator` makes it (stepped without result objects); whether one
/// was. Nothing observable is skipped: the protector stands for the
/// lookups, and the iterator objects made are never seen.
#[inline]
pub(crate) unsafe fn fast_open(vm: &mut Vm, slots: *mut Value) -> bool {
    unsafe {
        if iterates_as_array(vm, *slots) {
            *slots.add(1) = Value::from_i32(0);
            return true;
        }
        fast_open_other(vm, slots)
    }
}

/// [`fast_open`]'s strings, maps and sets.
#[inline(never)]
unsafe fn fast_open_other(vm: &mut Vm, slots: *mut Value) -> bool {
    unsafe {
        let v = *slots;
        if !v.is_cell() {
            return false;
        }
        let o = Obj::of(v);
        let (bit, proto) = match o.class() {
            Class::String => {
                if protector(vm) & ITER_STRING == 0 {
                    return false;
                }
                *slots.add(1) = Value::from_i32(0);
                return true;
            }
            Class::Map => (ITER_MAP, crate::collections::Proto::Map),
            Class::Set => (ITER_SET, crate::collections::Proto::Set),
            _ => return false,
        };
        if !collection_iterates_by_builtins(vm, o, bit, proto) {
            return false;
        }
        *slots = crate::collections::default_iterator(vm, o);
        true
    }
}

/// `IteratorOpen`: the iterable in `slots[0]`, then the iteration's
/// state in `slots[0..2]`: one of [`fast_open`]'s, else a [`record`] of
/// its iterator. (The slots are the frame's registers, read after any
/// safepoint: a collection moving cells updates them.)
pub(crate) unsafe fn iterator_open(vm: &mut Vm, slots: *mut Value) -> Result<()> {
    unsafe {
        if fast_open(vm, slots) {
            return Ok(());
        }
        let sc_it = Scope::new(vm);
        let it = vm.get_iterator_b(*slots)?.root(&sc_it);
        let r = record(vm, it.peek())?;
        *slots = r.peek();
        *slots.add(1) = Value::UNDEFINED;
        Ok(())
    }
}

/// Whether `IteratorOpen`'s state starting at `v` is one of
/// [`fast_open`]'s (a record is a plain object).
pub(crate) fn is_open_state(v: Value) -> bool {
    v.is_cell() && matches!(Obj::of(v).class(), Class::Array | Class::String | Class::CollectionIterator)
}

/// `src`'s elements appended to array `dst`, as iterating `src` would
/// give them, copied at once when `src` is an array iterated by the
/// builtins with no holes and `dst` a plain array (V8's
/// `CloneFastJSArray`): whether it was. Nothing collects meanwhile
/// (allocation never does), so the elements are read in place.
pub(crate) fn append_dense(vm: &mut Vm, dst: Value, src: Value) -> bool {
    if !is_open_array(dst) {
        return false;
    }
    let d = Obj::of(dst);
    if d.flags() & !(crate::object::EXTERNAL | crate::object::PROTOTYPE) != 0 || crate::far::is_far(d) {
        return false;
    }
    // (A typed array's, loaded.)
    if iterates_as_typed(vm, src) {
        let Some(values) = crate::typed::elements(vm, Obj::of(src)) else { return false };
        let (len, n) = (d.elems_len() as usize, values.len());
        if len + n >= 1 << 28 {
            return false;
        }
        vm.reserve_elems(d, len + n);
        vm.store_elements(d, len, values.as_ptr(), n);
        // SAFETY: within the capacity `reserve_elems` made above.
        unsafe { d.set_elems_len((len + n) as u32) };
        return true;
    }
    if !iterates_as_array(vm, src) {
        return false;
    }
    let s = Obj::of(src);
    if crate::far::is_far(s) {
        return false;
    }
    let n = s.elems_len() as usize;
    if vm.length_field(s) as usize != n || (0..n).any(|i| s.elem(i) == Value::EMPTY) {
        return false;
    }
    let len = d.elems_len() as usize;
    vm.reserve_elems(d, len + n);
    vm.store_elements(d, len, s.elems(), n);
    // SAFETY: within the capacity `reserve_elems` made above.
    unsafe { d.set_elems_len((len + n) as u32) };
    true
}

/// Whether `v`, the first register of an `IteratorOpen` state, makes it
/// an array's (`[array, index]`).
pub(crate) fn is_open_array(v: Value) -> bool {
    v.is_cell() && Obj::of(v).class() == Class::Array
}

/// Element `i` of array `a` as `%ArrayIteratorPrototype%.next` gives it,
/// `None` past its length.
#[inline(always)]
pub(crate) fn open_array_element(vm: &mut Vm, a: Value, i: u32) -> Result<Fresh<'_, Option<Value>>> {
    open_array_element_raw(vm, a, i).map(Fresh::new)
}

fn open_array_element_raw(vm: &mut Vm, a: Value, i: u32) -> Result<Option<Value>> {
    let o = Obj::of(a);
    if i >= vm.length_field(o) {
        return Ok(None);
    }
    // (The class test is always true for the one caller, which gates on
    // `is_open_array`; it stays so the SAFETY note below rests on this
    // function alone.)
    if i < o.elems_len() && o.class() == Class::Array {
        // (Release builds trust `elems_len` to be within the capacity, as
        // `set_elems_len` asks; debug builds check it.)
        debug_assert!((i as usize) < crate::raw::values_cap(o.elems()).unwrap_or(0), "element {i} past the elements");
        // SAFETY: an array's elements are values, `i` below their length.
        // (Not `elem`, whose checks cost 0.7% instructions on excalidraw,
        // which steps through arrays with `for … of`.)
        let v = unsafe { *o.elems().add(i as usize) };
        if v != Value::EMPTY {
            return Ok(Some(v));
        }
    }
    vm.get_keyed_b(a, Value::number(i as f64)).map(|v| Some(v.take()))
}

/// The next index in an array's `IteratorOpen` state (under 2^32: an
/// array's indices are).
pub(crate) fn open_index(v: Value) -> u32 {
    v.as_number().expect("an index") as u32
}

/// `IteratorNext`: the next value of the iteration in `slots[0..2]`, or
/// `HOLE` when done (an array's state then `undefined`, as its
/// iterator's target is once done).
#[inline]
pub(crate) unsafe fn iterator_next(vm: &mut Vm, slots: *mut Value) -> Result<Value> {
    unsafe {
        let s = *slots;
        if s.is_undefined() {
            return Ok(Value::HOLE);
        }
        if is_open_array(s) {
            // (A number: a far array's indices go past an int32's.)
            let i = open_index(*slots.add(1));
            *slots.add(1) = Value::number(i as f64 + 1.0);
            return Ok(match open_array_element(vm, s, i)?.transpose() {
                Some(v) => v.peek(),
                None => {
                    *slots = Value::UNDEFINED;
                    Value::HOLE
                }
            });
        }
        iterator_next_other(vm, slots)
    }
}

/// [`iterator_next`] of a string's, a map's or a set's state, or a
/// record's.
#[inline(never)]
unsafe fn iterator_next_other(vm: &mut Vm, slots: *mut Value) -> Result<Value> {
    unsafe {
        let s = *slots;
        match Obj::of(s).class() {
            Class::String => {
                let i = (*slots.add(1)).as_i32_unchecked() as usize;
                let u = string_units(s).expect("a string");
                if i >= u.len() {
                    *slots = Value::UNDEFINED;
                    return Ok(Value::HOLE);
                }
                let c = u[i];
                let pair = (0xD800..0xDC00).contains(&c) && u.get(i + 1).is_some_and(|d| (0xDC00..0xE000).contains(d));
                *slots.add(1) = Value::from_i32((i + 1 + pair as usize) as i32);
                return Ok(if pair {
                    let piece = [c, u[i + 1]];
                    vm.mu().new_string(&piece).v()
                } else {
                    vm.single_char(c)
                });
            }
            Class::CollectionIterator => {
                return Ok(match crate::collections::step(vm, Obj::of(s))?.transpose() {
                    Some(v) => v.peek(),
                    None => {
                        *slots = Value::UNDEFINED;
                        Value::HOLE
                    }
                });
            }
            _ => {}
        }
        let (it, next) = record_parts(s);
        Ok(vm.step_b(it, next)?.take().unwrap_or(Value::HOLE))
    }
}

/// IteratorClose of one of [`fast_open`]'s states `[v, index]`: its
/// iterator's `return`, which the iterator prototypes and what they
/// inherit from don't have unless a script gave them one; then called
/// on its iterator (an array's or a string's made for it, at that
/// index).
pub(crate) fn open_state_close(vm: &mut Vm, a: &[Value]) -> Result<()> {
    if protector(vm) & ITER_NO_RETURN != 0 {
        return Ok(());
    }
    let it = match Obj::of(a[0]).class() {
        Class::CollectionIterator => a[0],
        Class::String => new_iterator(vm, a[0], 3, Root::StringIteratorPrototype)?.take(),
        _ => new_iterator(vm, a[0], 1, Root::ArrayIteratorPrototype)?.take(),
    };
    // (A new iterator, held across its state's write: rooted.)
    let s = Scope::new(vm);
    let it = s.root(it);
    if Obj::of(it.v()).class() == Class::ArrayIterator {
        let state = Value::from_bits(Obj::of(it.v()).code() as u64);
        vm.set_keyed(state, Value::from_i32(1), a[1])?;
    }
    close(vm, it.v())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An array's `IteratorOpen` state steps past index 2^31 - 1 (a far
    /// array's): its index a number, not an int32 that wraps to -2^31.
    #[test]
    fn array_states_step_past_int32_indices() {
        let mut vm = Vm::new();
        // raw: a test's; no JS runs while it is held (no setters on the way).
        let a = vm.mu().new_array().raw();
        let top = 2f64.powi(31);
        for (k, x) in [(top - 1.0, 1), (top, 2)] {
            vm.set_keyed(a.v(), Value::number(k), Value::from_i32(x)).unwrap();
        }
        let mut st = [a.v(), Value::number(top - 1.0)];
        let got: Vec<u64> =
            (0..3).map(|_| unsafe { iterator_next(&mut vm, st.as_mut_ptr()).unwrap() }.to_bits()).collect();
        assert_eq!(got, [Value::from_i32(1).to_bits(), Value::from_i32(2).to_bits(), Value::HOLE.to_bits()]);
        assert!(st[0].is_undefined(), "done");
    }
}
