//! `Map`, `Set`, `WeakMap` and `WeakSet` (ECMA-262 §24.1–24.4), their
//! iterators, and `DataView` (§25.3). Installed by [`install`].
//!
//! A collection keeps its entries in a hidden array (`Class::Array`, which
//! JS never sees) whose value is in the object's `code` bits (traced by the
//! collector as a wrapper's primitive is): after a header (see [`BASE`]),
//! the elements are `k0, v0, k1, v1, …` for maps, `k0, k1, …` for sets, in
//! insertion order, and a deleted entry's slots are holes. Lookups go
//! through a hash index (see [`new_index`]) and compare by SameValueZero.
//! Adding an entry to an array more than half holes first copies the live
//! ones into a fresh array, as `clear` does, and the old one forwards to
//! it: an iteration in progress moves there (see [`current`]), so it sees
//! entries added after. The weak kinds' entries are a buffer the
//! collector doesn't trace (`heap::WEAK_VALUES`): it keeps the value of
//! each entry whose key is live and clears the others (`Vm::ephemerons`).

use crate::brand::Fresh;
use crate::brand::{Args, Handle, Scope};
use crate::builtins::{getter, is_class, link_constructor};
use crate::interp::{to_boolean, to_int32, to_number};
use crate::jit::Ty;
use crate::object::{Class, DONT_ENUM, Obj, Object, as_object, object_value};
use crate::props::{is_callable, is_object, same_value};
use crate::raw::ObjectPtr;
use crate::value::Value;
use crate::vm::{Error, NativeFn, Result, Vm, array_push, is_string, string_units};

/// Indices into `Vm::collection_prototypes`.
#[derive(Clone, Copy)]
#[repr(usize)]
pub(crate) enum Proto {
    Map,
    Set,
    WeakMap,
    WeakSet,
    DataView,
    MapIterator,
    SetIterator,
    WeakRef,
    FinalizationRegistry,
}

/// What an iterator yields; its `aux`'s low two bits (`Object::aux`).
#[derive(Clone, Copy)]
#[repr(u32)]
enum IterMode {
    Keys,
    Values,
    Entries,
}

pub(crate) fn install(vm: &mut Vm) {
    let g = vm.global_obj();
    let op = object_value(vm.object_prototype);
    let any = Ty::Any;
    for _ in 0..9 {
        // raw: only calls that don't collect follow (allocation, stores, the VM's fields).
        let p = vm.mu().new_plain(op).raw_obj();
        vm.collection_prototypes.push(p.v());
    }
    let protos = vm.collection_prototypes.clone();
    let ctors: [(&str, NativeFn); 4] =
        [("Map", map_ctor), ("Set", set_ctor), ("WeakMap", weak_map_ctor), ("WeakSet", weak_set_ctor)];
    for (k, (name, f)) in ctors.into_iter().enumerate() {
        let c = vm.define_native(g, name, f, 0, any, true);
        link_constructor(vm, c, protos[k]);
        if name == "Map" {
            vm.define_native(c, "groupBy", map_group_by, 2, any, false);
        }
    }
    let mp = protos[Proto::Map as usize];
    vm.define_natives(
        mp,
        &[
            ("get", map_get as NativeFn, 1),
            ("set", map_set, 2),
            ("has", map_has, 1),
            ("delete", map_delete, 1),
            ("clear", map_clear, 0),
            ("forEach", map_for_each, 1),
            ("keys", map_keys, 0),
            ("values", map_values, 0),
            ("entries", map_entries, 0),
            ("getOrInsert", get_or_insert::<false>, 2),
            ("getOrInsertComputed", get_or_insert_computed::<false>, 2),
        ],
    );
    getter(vm, mp, "size", map_size);
    let sp = protos[Proto::Set as usize];
    vm.define_natives(
        sp,
        &[
            ("add", set_add as NativeFn, 1),
            ("has", set_has, 1),
            ("delete", set_delete, 1),
            ("clear", set_clear, 0),
            ("forEach", set_for_each, 1),
            ("entries", set_entries, 0),
            ("union", set_union, 1),
            ("intersection", set_intersection, 1),
            ("difference", set_difference, 1),
            ("symmetricDifference", set_symmetric_difference, 1),
            ("isSubsetOf", set_is_subset_of, 1),
            ("isSupersetOf", set_is_superset_of, 1),
            ("isDisjointFrom", set_is_disjoint_from, 1),
        ],
    );
    // `keys` is the very function `values` is.
    let values = vm.define_native(sp, "values", set_values, 0, any, false);
    let a_keys = vm.intern_name("keys");
    vm.add_property_with(sp, a_keys, object_value(values.ptr()), DONT_ENUM);
    getter(vm, sp, "size", set_size);
    vm.define_natives(
        protos[Proto::WeakMap as usize],
        &[
            ("get", weak_map_get as NativeFn, 1),
            ("set", weak_map_set, 2),
            ("has", weak_map_has, 1),
            ("delete", weak_map_delete, 1),
            ("getOrInsert", get_or_insert::<true>, 2),
            ("getOrInsertComputed", get_or_insert_computed::<true>, 2),
        ],
    );
    vm.define_natives(
        protos[Proto::WeakSet as usize],
        &[("add", weak_set_add as NativeFn, 1), ("has", weak_set_has, 1), ("delete", weak_set_delete, 1)],
    );
    let wr = vm.define_native(g, "WeakRef", weak_ref_ctor, 1, any, true);
    link_constructor(vm, wr, protos[Proto::WeakRef as usize]);
    vm.define_native(protos[Proto::WeakRef as usize], "deref", weak_ref_deref, 0, any, false);
    let fr = vm.define_native(g, "FinalizationRegistry", finalization_ctor, 1, any, true);
    let frp = protos[Proto::FinalizationRegistry as usize];
    link_constructor(vm, fr, frp);
    vm.define_natives(
        frp,
        &[("register", finalization_register as NativeFn, 2), ("unregister", finalization_unregister, 1)],
    );
    vm.define_native(protos[Proto::MapIterator as usize], "next", iterator_next, 0, any, false);
    vm.define_native(protos[Proto::SetIterator as usize], "next", iterator_next, 0, any, false);

    let dp = protos[Proto::DataView as usize];
    let c = vm.define_native(g, "DataView", data_view_ctor, 1, any, true);
    link_constructor(vm, c, dp);
    getter(vm, dp, "buffer", view_buffer);
    getter(vm, dp, "byteLength", view_byte_length);
    getter(vm, dp, "byteOffset", view_byte_offset);
    const GETS: [NativeFn; 11] = [
        view_get::<0>,
        view_get::<1>,
        view_get::<2>,
        view_get::<3>,
        view_get::<4>,
        view_get::<5>,
        view_get::<6>,
        view_get::<7>,
        view_get::<8>,
        view_get::<9>,
        view_get::<10>,
    ];
    const SETS: [NativeFn; 11] = [
        view_set::<0>,
        view_set::<1>,
        view_set::<2>,
        view_set::<3>,
        view_set::<4>,
        view_set::<5>,
        view_set::<6>,
        view_set::<7>,
        view_set::<8>,
        view_set::<9>,
        view_set::<10>,
    ];
    let names: Vec<(String, NativeFn, u32)> = (0..VIEW_TYPES.len())
        .flat_map(|t| {
            [(format!("get{}", VIEW_TYPES[t].0), GETS[t], 1), (format!("set{}", VIEW_TYPES[t].0), SETS[t], 2)]
        })
        .collect();
    let fs: Vec<(&str, NativeFn, u32)> = names.iter().map(|(n, f, k)| (n.as_str(), *f, *k)).collect();
    vm.define_natives(dp, &fs);
}

// ---- Helpers ----

fn arg(a: &[Value], i: usize) -> Value {
    a.get(i).copied().unwrap_or(Value::UNDEFINED)
}

/// `this` as an object of class `c`, else a TypeError from `what`.
fn this_of(this: Value, c: Class, what: &str) -> Result<Obj> {
    if is_class(this, c) {
        Ok(Obj::of(this))
    } else {
        Err(Error::type_error(format!("{what} called on incompatible receiver")))
    }
}

/// ToIndex of `v`: an integer in `0..2^53`, else a RangeError (what a
/// `valueOf` threw propagates).
fn to_index(vm: &mut Vm, v: Value) -> Result<usize> {
    if v.is_undefined() {
        return Ok(0);
    }
    let d = to_number(v);
    if vm.conv_thrown {
        return Err(vm.take_conv_error());
    }
    let d = if d.is_nan() { 0.0 } else { d.trunc() };
    if !(0.0..=9007199254740991.0).contains(&d) {
        return Err(Error::range_error(format!("Invalid index {d}")));
    }
    Ok(d as usize)
}

/// SameValueZero: SameValue, but the zeros are equal.
pub(crate) fn same_value_zero(a: Value, b: Value) -> bool {
    // (The same bits: the same value. A lookup's usual find.)
    if a == b {
        return true;
    }
    if let (Some(x), Some(y)) = (a.as_number(), b.as_number()) {
        return x == y || x.is_nan() && y.is_nan();
    }
    same_value(a, b)
}

/// `k` as a map key: -0 is +0.
fn normalize(k: Value) -> Value {
    if k.is_double() && k.as_f64_unchecked() == 0.0 { Value::from_i32(0) } else { k }
}

/// The entries array's header: its hash index (see [`new_index`]), the
/// array it was compacted into (`undefined` until then: see [`current`]),
/// and the number of live entries. The entries follow, from [`BASE`].
const INDEX: usize = 0;
const FORWARD: usize = 1;
pub(crate) const COUNT: usize = 2;
pub(crate) const BASE: usize = 3;
/// The header's length: what the collector traces of a weak collection's
/// entries array (see `gc::trace_weak_entries`).
pub(crate) const WEAK_HEADER: usize = BASE;

/// No entry, in a hash index.
const NONE: i32 = -1;

/// A key's hash, equal for keys SameValueZero finds equal: a number's by
/// its value (an integral double as the int32), a string's by its units,
/// a BigInt's by its value, anything else's by its bits (a cell's
/// address: evacuation pins the cells collections hash so, see
/// [`address_keys`], and no other collection moves a cell).
fn hash(k: Value) -> u32 {
    let bits = if k.is_int32() {
        k.as_i32_unchecked() as u32 as u64
    } else if let Some(f) = k.as_number() {
        if f.is_nan() {
            f64::NAN.to_bits()
        } else if f == f as i32 as f64 {
            f as i32 as u32 as u64
        } else {
            f.to_bits()
        }
    } else if let Some(u) = string_units(k) {
        hash_units(u)
    } else if crate::bigint::is_bigint(k) {
        crate::bigint::hash(k) as u64
    } else {
        k.to_bits()
    };
    (bits.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 32) as u32
}

/// A string's hash, by its units read four at a time (a unit at a time,
/// FNV-1a, was half of a `has` of a 17-unit string: 3 instructions a
/// unit), its length mixed in (for units of 0 past the last four), the
/// result mixed so that every bit of it counts in the bucket [`hash`]
/// takes from its high half.
fn hash_units(u: &[u16]) -> u64 {
    const K: u64 = 0x517c_c1b7_2722_0a95;
    let word = |w: &[u16]| w.iter().rev().fold(0u64, |x, &c| x << 16 | c as u64);
    let mut h = u.len() as u64;
    let (chunks, rest) = u.as_chunks::<4>();
    for w in chunks {
        h = (h.rotate_left(23) ^ word(w)).wrapping_mul(K);
    }
    if !rest.is_empty() {
        h = (h.rotate_left(23) ^ word(rest)).wrapping_mul(K);
    }
    h ^ h >> 32
}

/// Whether `k` is hashed by its address (see [`hash`]): a cell that isn't
/// a string or a BigInt.
pub(crate) fn hashed_by_address(k: Value) -> bool {
    k.is_cell() && k.as_number().is_none() && !is_string(k) && !crate::bigint::is_bigint(k)
}

/// The keys of collection `o` that are hashed by their address: what
/// evacuation pins (and `CLOISON_GC_FRAG` reports as unable to move).
pub(crate) fn address_keys(o: Obj, f: &mut dyn FnMut(usize)) {
    if !matches!(o.class(), Class::Map | Class::Set | Class::WeakMap | Class::WeakSet | Class::FinalizationRegistry) {
        return;
    }
    let e = Value::from_bits(o.code() as u64);
    if !e.is_cell() {
        return;
    }
    let (e, s) = (Obj::of(e), stride(o));
    for i in (BASE..len(e)).step_by(s) {
        let k = slot(e, i);
        if hashed_by_address(k) {
            f(k.to_bits() as usize);
        }
    }
}

/// The entries array of collection (or iterator) `o`.
fn entries(o: Obj) -> Obj {
    Obj::of(Value::from_bits(o.code() as u64))
}

/// Set `o`'s entries array to `e`.
fn hold_entries(o: Obj, e: Value) {
    unsafe {
        // (A value: marked as any slot's.)
        (*o.ptr()).code.set_relaxed(e.to_bits() as *const crate::vm::Code);
        crate::heap::barrier(o.ptr().cast(), (*o.ptr()).code.addr(), e);
    }
}

/// Element `i` of entries array `e` (within its length).
///
/// Every caller reads an entries array (one `new_entries` made, or its
/// index, one `new_index` made) below its length: the header slots and
/// `find`'s chains are by construction, the loops test `len`. Anything
/// else is a bug here, so it panics.
fn slot(e: Obj, i: usize) -> Value {
    assert!(i < e.elems_len() as usize && e.class() == Class::Array, "entry {i} not in the entries");
    // (Release builds trust `elems_len` to be within the capacity, as
    // `set_elems_len` asks; debug builds check it.)
    debug_assert!(i < crate::raw::values_cap(e.elems()).unwrap_or(0), "entry {i} past the elements");
    // SAFETY: an array's elements are values, `i` below their length.
    // (Not `elem`, whose checks on each entry a lookup reads cost 0.55%
    // instructions on typescript, 0.3% on sass and mathjax: over the 0.5%
    // the rule asks on typescript alone, and by a margin near the noise.)
    unsafe { *e.elems().add(i) }
}

/// Set element `i` of `e` (an array of any values) to `v`.
fn put(e: Obj, i: usize, v: Value) {
    unsafe {
        let at = e.elems().add(i);
        crate::heap::store(e.ptr().cast(), at, v);
    }
}

fn len(e: Obj) -> usize {
    e.elems_len() as usize
}

/// An int32 element of a header or an index.
fn int(e: Obj, i: usize) -> i32 {
    slot(e, i).as_i32_unchecked()
}

/// A collection's entry width: 2 for the maps, 1 for the sets.
fn stride(o: Obj) -> usize {
    if matches!(o.class(), Class::Map | Class::WeakMap | Class::FinalizationRegistry) { 2 } else { 1 }
}

/// The entries array `e` was compacted into, or itself: an iterator's
/// position `pos` in `e` moves with it, past as many live entries.
fn current(mut e: Obj, pos: &mut usize, s: usize) -> Obj {
    while slot(e, FORWARD).is_cell() {
        let live = (BASE..(*pos).min(len(e))).step_by(s).filter(|&i| slot(e, i) != Value::EMPTY).count();
        e = Obj::of(slot(e, FORWARD));
        *pos = BASE + live * s;
    }
    e
}

/// A hash index of entries array `e` (entries `s` wide) with `n` (a power
/// of 2) buckets: an array of int32s, `n`, then each bucket's last entry,
/// then each entry's previous one in its bucket ([`NONE`] for none). An
/// entry is numbered by its position: `BASE + number * s`.
#[inline(always)]
fn new_index(vm: &mut Vm, e: Obj, s: usize, n: usize) -> Result<Fresh<'_>> {
    new_index_raw(vm, e, s, n).map(Fresh::new)
}

fn new_index_raw(vm: &mut Vm, e: Obj, s: usize, n: usize) -> Result<Value> {
    let total = (len(e) - BASE) / s;
    let mut ix = vec![Value::from_i32(NONE); 1 + n + total];
    ix[0] = Value::from_i32(n as i32);
    for j in 0..total {
        let k = slot(e, BASE + j * s);
        if k != Value::EMPTY {
            let b = 1 + (hash(k) as usize & (n - 1));
            ix[1 + n + j] = ix[b];
            ix[b] = Value::from_i32(j as i32);
        }
    }
    // raw: only calls that don't collect follow (allocation, stores, filling it).
    let a = vm.mu().new_array().raw();
    array_push(vm, a.v(), &ix)?;
    Ok(a.v())
}

/// The position of `key`'s entry in collection `o`, if it has one.
///
/// (Over the entries' and the index's elements as slices, each checked
/// to be an array once, not at each of `slot`'s reads: a `has` of an
/// int32 key took 240 instructions, half of them here.)
fn find(o: Obj, key: Value) -> Option<usize> {
    // SAFETY: what follows only reads the arrays and hashes the key: it
    // changes no array, allocates nothing and runs no JS.
    let (e, ix) = unsafe {
        let e = values(entries(o));
        (e, values(Obj::of(e[INDEX])))
    };
    let s = stride(o);
    let n = ix[0].as_i32_unchecked() as usize;
    let mut j = ix[1 + (hash(key) as usize & (n - 1))].as_i32_unchecked();
    while j != NONE {
        let at = BASE + j as usize * s;
        let k = e[at];
        if k == key || k != Value::EMPTY && same_value_zero(k, key) {
            return Some(at);
        }
        j = ix[1 + n + j as usize].as_i32_unchecked();
    }
    None
}

/// The elements of entries array (or index) `e`, which must be an array
/// (it panics otherwise, as [`slot`]).
///
/// # Safety
///
/// The slice is bound to no borrow: while it is used, no array may be
/// changed (`set_elems_len`, a store, growth), nothing may allocate or
/// collect, and no JS may run.
unsafe fn values<'a>(e: Obj) -> &'a [Value] {
    assert!(e.class() == Class::Array, "entries not an array");
    let n = e.elems_len() as usize;
    if n == 0 {
        return &[];
    }
    debug_assert!(n <= crate::raw::values_cap(e.elems()).unwrap_or(0), "entries past the elements");
    // SAFETY: an array's elements are values, `elems_len` of them within
    // its capacity (`set_elems_len` asks it).
    unsafe { std::slice::from_raw_parts(e.elems(), n) }
}

/// The entries collection `o` has.
fn live(o: Obj) -> usize {
    int(entries(o), COUNT) as usize
}

/// The entries collection `o` has (for `Vm::weak_entry_count`).
pub(crate) fn live_entries(o: Obj) -> usize {
    live(o)
}

/// A new entries array for entries `s` wide: `entries`' live ones (none if
/// null), indexed.
#[inline(always)]
fn new_entries(vm: &mut Vm, from: Option<Obj>, s: usize) -> Result<Fresh<'_, Obj>> {
    new_entries_raw(vm, from, s).map(Fresh::new)
}

fn new_entries_raw(vm: &mut Vm, from: Option<Obj>, s: usize) -> Result<Obj> {
    let mut kv = vec![Value::UNDEFINED, Value::UNDEFINED, Value::from_i32(0)];
    if let Some(old) = from {
        for i in (BASE..len(old)).step_by(s) {
            if slot(old, i) != Value::EMPTY {
                kv.extend((0..s).map(|j| slot(old, i + j)));
            }
        }
    }
    let count = (kv.len() - BASE) / s;
    kv[COUNT] = Value::from_i32(count as i32);
    // raw: only calls that don't collect follow (allocation, stores, filling it).
    let fresh = vm.mu().new_array().raw();
    array_push(vm, fresh.v(), &kv)?;
    let e = Obj::of(fresh.v());
    let ix = new_index(vm, e, s, (count * 2).next_power_of_two().max(8))?;
    put(e, INDEX, ix.peek());
    Ok(e)
}

/// Move collection `o` to a new entries array of its live entries: the old
/// one forwards to it, for iterators in progress (see [`current`]).
fn move_entries(vm: &mut Vm, o: Obj) -> Result<()> {
    let old = entries(o);
    let fresh = new_entries(vm, Some(old), stride(o))?;
    put(old, FORWARD, object_value(fresh.peek().ptr()));
    hold_entries(o, object_value(fresh.peek().ptr()));
    weaken(o);
    Ok(())
}

/// Append `entry` (a key, or a key and value) to collection `o`'s
/// entries, compacting them first when more than half are holes, and
/// index it (the index grown once entries outnumber its buckets).
fn append(vm: &mut Vm, o: Obj, entry: &[Value]) -> Result<()> {
    let s = stride(o);
    let total = (len(entries(o)) - BASE) / s;
    if total >= 32 && live(o) * 2 < total {
        move_entries(vm, o)?;
    }
    let e = entries(o);
    let j = (len(e) - BASE) / s;
    array_push(vm, object_value(e.ptr()), entry)?;
    weaken(o);
    put(e, COUNT, Value::from_i32(int(e, COUNT) + 1));
    let mut ix = as_object(slot(e, INDEX));
    let n = int(unsafe { Obj::from_ptr(ix) }, 0) as usize;
    if j >= n {
        let fresh = new_index(vm, e, s, n * 2)?;
        put(e, INDEX, fresh.peek());
        return Ok(());
    }
    array_push(vm, object_value(ix), &[Value::from_i32(NONE)])?;
    ix = as_object(slot(e, INDEX));
    let b = 1 + (hash(entry[0]) as usize & (n - 1));
    put(unsafe { Obj::from_ptr(ix) }, 1 + n + j, slot(unsafe { Obj::from_ptr(ix) }, b));
    put(unsafe { Obj::from_ptr(ix) }, b, Value::from_i32(j as i32));
    Ok(())
}

/// Remove the entry at `i` of collection `o`: its slots become holes.
fn remove(o: Obj, i: usize) {
    let e = entries(o);
    for j in 0..stride(o) {
        e.clear_elem(i + j);
    }
    put(e, COUNT, Value::from_i32(int(e, COUNT) - 1));
}

/// A new, empty collection of class `class`.
#[inline(always)]
fn new_collection(vm: &mut Vm, class: Class, proto: Proto) -> Result<Fresh<'_, Obj>> {
    new_collection_raw(vm, class, proto).map(Fresh::new)
}

fn new_collection_raw(vm: &mut Vm, class: Class, proto: Proto) -> Result<Obj> {
    let s = if matches!(class, Class::Map | Class::WeakMap | Class::FinalizationRegistry) { 2 } else { 1 };
    // raw: nothing collects before its last use.
    let e = new_entries(vm, None, s)?.raw();
    let p = object_value((vm.collection_prototypes[proto as usize]).ptr());
    // raw: only calls that don't collect follow (allocation, stores, filling it).
    let o = vm.mu().new_object_with(class, p, 0).raw_obj();
    hold_entries(o.v(), object_value(e.v().ptr()));
    if class != Class::WeakRef {
        vm.collections.push(o.v().ptr());
    }
    // (The collector's to find: see `Vm::ephemerons`.)
    if matches!(class, Class::WeakMap | Class::WeakSet | Class::WeakRef | Class::FinalizationRegistry) {
        vm.weak_tables.push(o.v().ptr());
        weaken(o.v());
    }
    Ok(o.v())
}

/// A new weak set for the runtime's own use, never seen by scripts (a
/// resizable buffer's views: see `typed`).
#[inline(always)]
pub(crate) fn new_weak_set(vm: &mut Vm) -> Result<Fresh<'_, Obj>> {
    new_collection(vm, Class::WeakSet, Proto::WeakSet)
}

/// Add object `v`, which isn't in it, to weak set `o` (see
/// [`new_weak_set`]).
pub(crate) fn weak_set_insert(vm: &mut Vm, o: Obj, v: Value) -> Result<()> {
    append(vm, o, &[v])
}

/// The values of weak set `o` (see [`new_weak_set`]) not collected.
pub(crate) fn weak_set_values(o: Obj) -> Vec<Value> {
    let e = entries(o);
    (BASE..len(e)).map(|i| slot(e, i)).filter(|&v| v != Value::EMPTY).collect()
}

/// `f` called with each value of weak set `o` not collected, with no
/// allocation (`f` mustn't change the set, nor allocate in the heap).
pub(crate) fn weak_set_each(o: Obj, mut f: impl FnMut(Value)) {
    let e = entries(o);
    for i in BASE..len(e) {
        let v = slot(e, i);
        if v != Value::EMPTY {
            f(v);
        }
    }
}

/// A weak collection `o`'s entries buffer (new, or grown) tagged so the
/// collector leaves its keys and values to the ephemeron pass (see
/// `heap::WEAK_VALUES`).
fn weaken(o: Obj) {
    unsafe {
        if !matches!(o.class(), Class::WeakMap | Class::WeakSet | Class::WeakRef | Class::FinalizationRegistry) {
            return;
        }
        let e = entries(o);
        let elems = e.elems();
        if elems.is_null() {
            return;
        }
        // (Atomic: a buffer promoted since it was made may be traced by
        // the marker thread meanwhile, which reads its header word once,
        // either kind, and the same capacity: see "The header word" at
        // `layout::Header`.)
        let w = &*elems.cast::<u64>().sub(1).cast::<std::sync::atomic::AtomicU64>();
        let h = w.load(std::sync::atomic::Ordering::Relaxed);
        if h & 7 == crate::heap::VALUES {
            w.store((h & !7) | crate::heap::WEAK_VALUES, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// Call `f` with each value iterating `v` yields: an array's or typed
/// array's elements, a string's code points, a map's `[key, value]` pairs
/// or a set's keys. (No `Symbol.iterator`: anything else is a TypeError.)
pub(crate) fn iterate(vm: &mut Vm, v: Value, f: impl FnMut(&mut Vm, Value) -> Result<()>) -> Result<()> {
    crate::symbol::iterate(vm, v, f)
}

/// `new Map(iterable)` and the others: each item the iterable yields (a
/// `[key, value]` pair for the maps) is added through the new object's
/// `set` or `add` method, as JS sees it.
fn collection_ctor(vm: &mut Vm, a: &[Value], class: Class, proto: Proto, name: &str) -> Result<Value> {
    if !vm.is_construct() {
        return Err(Error::type_error(format!("Constructor {name} requires 'new'")));
    }
    // OrdinaryCreateFromConstructor: a subclass's prototype first, where
    // its adder is looked up (an override of `set` or `add` called).
    let f = vm.callee_obj();
    let default = object_value((vm.collection_prototypes[proto as usize]).ptr());
    let p = vm.take_new_target(f, default)?;
    // raw: nothing collects before its last use.
    let c = new_collection(vm, class, proto)?.raw();
    if p != default {
        vm.set_prototype_of(c.v(), p);
    }
    let iterable = arg(a, 0);
    if iterable.is_undefined() || iterable.is_null() {
        return Ok(object_value(c.v().ptr()));
    }
    let pairs = matches!(class, Class::Map | Class::WeakMap);
    let a_adder = vm.intern_name(if pairs { "set" } else { "add" });
    // (The collection across the adder's getter and the iteration, the
    // adder across the iteration.)
    let sc = Scope::new(vm);
    let o = sc.root(object_value(c.v().ptr()));
    let adder = vm.get_atom_b(o.v(), a_adder)?.root(&sc);
    if !is_callable(adder.v()) {
        return Err(Error::type_error(format!(
            "'{}' returned for property '{}' of object '#<{name}>' is not a function",
            crate::vm::shown(adder.v()),
            if pairs { "set" } else { "add" }
        )));
    }
    iterate(vm, iterable, |vm, item| {
        if pairs {
            if !is_object(item) {
                return Err(Error::type_error(format!(
                    "Iterator value {} is not an entry object",
                    crate::vm::shown(item)
                )));
            }
            // (The key across the value's getter.)
            let step = Scope::new(vm);
            let k = vm.get_keyed_b(item, Value::from_i32(0))?.root(&step);
            // take: given at once to the next call.
            let v = vm.get_keyed_b(item, Value::from_i32(1))?.take();
            vm.call_b(adder.v(), o.v(), &[k.v(), v])?.take();
        } else {
            vm.call_b(adder.v(), o.v(), &[item])?.take();
        }
        Ok(())
    })?;
    Ok(o.v())
}

/// `{ value, done }`.
fn iter_result(vm: &mut Vm, value: Value, done: bool) -> Value {
    let op = object_value(vm.object_prototype);
    let mu = vm.mu();
    let r = mu.new_plain(op);
    let (a_value, a_done) = (mu.intern_name("value"), mu.intern_name("done"));
    mu.add_property(r, a_value, value);
    mu.add_property(r, a_done, Value::from_bool(done));
    r.v()
}

/// An iterator over collection `o`'s entries from the start.
fn new_iterator(vm: &mut Vm, o: Obj, mode: IterMode) -> Value {
    let s = stride(o);
    let proto = vm.collection_prototypes[if s == 2 { Proto::MapIterator } else { Proto::SetIterator } as usize];
    let it = vm.mu().new_object_with(Class::CollectionIterator, object_value(proto.ptr()), 0);
    hold_entries(it.obj(), Value::from_bits(o.code() as u64));
    unsafe {
        *Object::aux(it.obj().ptr()) = mode as u32 | (s as u32) << 2;
        it.obj().set_elems_len(BASE as u32);
    }
    object_value(it.obj().ptr())
}

// ---- Map ----

fn map_ctor(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    collection_ctor(vm, &a, Class::Map, Proto::Map, "Map")
}

pub(crate) fn map_get(_: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let o = this_of(this, Class::Map, "Map.prototype.get")?;
    Ok(map_get_of(o, arg(&a, 0)))
}

/// Map `o`'s value for `key`, or undefined.
fn map_get_of(o: Obj, key: Value) -> Value {
    find(o, key).map_or(Value::UNDEFINED, |i| slot(entries(o), i + 1))
}

/// `map.set(key, value)`: the map.
fn map_set(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let o = this_of(this, Class::Map, "Map.prototype.set")?;
    map_set_of(vm, o, arg(&a, 0), arg(&a, 1))?;
    Ok(this)
}

/// Map `o`'s value for `k` set to `v` (stores and an append: no JS runs).
fn map_set_of(vm: &mut Vm, o: Obj, k: Value, v: Value) -> Result<()> {
    let k = normalize(k);
    match find(o, k) {
        Some(i) => vm.set_keyed(object_value(entries(o).ptr()), Value::from_i32(i as i32 + 1), v)?,
        None => append(vm, o, &[k, v])?,
    };
    Ok(())
}

pub(crate) fn map_has(_: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let o = this_of(this, Class::Map, "Map.prototype.has")?;
    Ok(Value::from_bool(find(o, arg(&a, 0)).is_some()))
}

fn map_delete(_: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let o = this_of(this, Class::Map, "Map.prototype.delete")?;
    Ok(Value::from_bool(find(o, arg(&a, 0)).inspect(|&i| remove(o, i)).is_some()))
}

/// `map.clear()`: every entry's slots become holes, and the map moves to
/// a new entries array (iterators in progress go on there, from its start,
/// as the spec has it).
fn map_clear(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let o = this_of(this, Class::Map, "Map.prototype.clear")?;
    clear(vm, o)?;
    Ok(Value::UNDEFINED)
}

fn clear(vm: &mut Vm, o: Obj) -> Result<()> {
    let e = entries(o);
    for i in BASE..len(e) {
        e.clear_elem(i);
    }
    move_entries(vm, o)
}

/// `map.forEach(f, thisArg)`: `f(value, key, map)` for each entry, in
/// insertion order, entries added meanwhile included.
fn map_for_each(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let o = this_of(this, Class::Map, "Map.prototype.forEach")?;
    for_each(vm, o, &a, this)
}

fn for_each(vm: &mut Vm, o: Obj, a: &[Value], this: Value) -> Result<Value> {
    let f = arg(a, 0);
    if !is_callable(f) {
        return Err(Error::type_error(format!("{} is not a function", crate::vm::shown(f))));
    }
    let t = arg(a, 1);
    let s = stride(o);
    let mut i = BASE;
    // (The entries array, in a slot of its own read again after each
    // callback: it may move the collection to new entries, the old ones
    // forwarding to them, or a collection the entries.)
    let sc = Scope::new(vm);
    let entries_root = sc.root(object_value(entries(o).ptr()));
    loop {
        // (The callback may have compacted or cleared the entries.)
        let e = current(Obj::of(entries_root.v()), &mut i, s);
        if i >= len(e) {
            break;
        }
        entries_root.set(object_value(e.ptr()));
        let k = slot(e, i);
        if k != Value::EMPTY {
            let v = if s == 2 { slot(e, i + 1) } else { k };
            vm.call_b(f, t, &[v, k, this])?.take();
        }
        i += s;
    }
    Ok(Value::UNDEFINED)
}

fn map_size(_: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let o = this_of(this, Class::Map, "get Map.prototype.size")?;
    Ok(Value::from_i32(live(o) as i32))
}

fn map_keys(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let o = this_of(this, Class::Map, "Map.prototype.keys")?;
    Ok(new_iterator(vm, o, IterMode::Keys))
}

fn map_values(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let o = this_of(this, Class::Map, "Map.prototype.values")?;
    Ok(new_iterator(vm, o, IterMode::Values))
}

pub(crate) fn map_entries(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let o = this_of(this, Class::Map, "Map.prototype.entries")?;
    Ok(new_iterator(vm, o, IterMode::Entries))
}

// ---- Set ----

fn set_ctor(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    collection_ctor(vm, &a, Class::Set, Proto::Set, "Set")
}

/// `set.add(value)`: the set.
pub(crate) fn set_add(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let o = this_of(this, Class::Set, "Set.prototype.add")?;
    let k = normalize(arg(&a, 0));
    if find(o, k).is_none() {
        append(vm, o, &[k])?;
    }
    Ok(this)
}

pub(crate) fn set_has(_: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let o = this_of(this, Class::Set, "Set.prototype.has")?;
    Ok(Value::from_bool(find(o, arg(&a, 0)).is_some()))
}

fn set_delete(_: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let o = this_of(this, Class::Set, "Set.prototype.delete")?;
    Ok(Value::from_bool(find(o, arg(&a, 0)).inspect(|&i| remove(o, i)).is_some()))
}

fn set_clear(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let o = this_of(this, Class::Set, "Set.prototype.clear")?;
    clear(vm, o)?;
    Ok(Value::UNDEFINED)
}

/// `set.forEach(f, thisArg)`: `f(value, value, set)` for each value.
fn set_for_each(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let o = this_of(this, Class::Set, "Set.prototype.forEach")?;
    for_each(vm, o, &a, this)
}

fn set_size(_: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let o = this_of(this, Class::Set, "get Set.prototype.size")?;
    Ok(Value::from_i32(live(o) as i32))
}

pub(crate) fn set_values(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let o = this_of(this, Class::Set, "Set.prototype.values")?;
    Ok(new_iterator(vm, o, IterMode::Values))
}

fn set_entries(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let o = this_of(this, Class::Set, "Set.prototype.entries")?;
    Ok(new_iterator(vm, o, IterMode::Entries))
}

// ---- Iterators ----

/// `%MapIteratorPrototype%.next()` and the set one's: the next entry not
/// deleted, as the iterator's mode has it; exhausted for good at the end.
pub(crate) fn iterator_next(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let it = this_of(this, Class::CollectionIterator, "Iterator.prototype.next")?;
    // take: given at once to iter_result, which only allocates.
    Ok(match step(vm, it)?.take() {
        Some(v) => iter_result(vm, v, false),
        None => iter_result(vm, Value::UNDEFINED, true),
    })
}

/// A map's or a set's iterator as its `@@iterator` makes it (`entries`,
/// `values`): for `IteratorOpen`.
pub(crate) fn default_iterator(vm: &mut Vm, o: Obj) -> Value {
    new_iterator(vm, o, if stride(o) == 2 { IterMode::Entries } else { IterMode::Values })
}

/// [`iterator_next`]'s value, without its result object: `None` once
/// exhausted (for good).
#[inline(always)]
pub(crate) fn step(vm: &mut Vm, it: Obj) -> Result<Fresh<'_, Option<Value>>> {
    step_raw(vm, it).map(Fresh::new)
}

fn step_raw(vm: &mut Vm, it: Obj) -> Result<Option<Value>> {
    if it.code().is_null() {
        return Ok(None);
    }
    let (mode, s) = unsafe { (*Object::aux(it.ptr()) & 3, (*Object::aux(it.ptr()) >> 2) as usize) };
    let mut i = it.elems_len() as usize;
    let e = current(entries(it), &mut i, s);
    hold_entries(it, object_value(e.ptr()));
    while i < len(e) {
        let k = slot(e, i);
        i += s;
        if k == Value::EMPTY {
            continue;
        }
        unsafe { (*it.ptr()).elems_len = i as u32 };
        let v = if s == 2 { slot(e, i - 1) } else { k };
        let value = match mode {
            0 => k,
            1 => v,
            _ => {
                // raw: only calls that don't collect follow (allocation, stores, filling it).
                let pair = vm.mu().new_array().raw();
                array_push(vm, pair.v(), &[k, v])?;
                pair.v()
            }
        };
        return Ok(Some(value));
    }
    // (`it` may be old: the marker may be reading `code`.)
    unsafe { (*it.ptr()).code.publish(std::ptr::null()) };
    Ok(None)
}

// ---- WeakMap and WeakSet ----

fn weak_map_ctor(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    collection_ctor(vm, &a, Class::WeakMap, Proto::WeakMap, "WeakMap")
}

fn weak_map_get(_: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let o = this_of(this, Class::WeakMap, "WeakMap.prototype.get")?;
    Ok(find(o, arg(&a, 0)).map_or(Value::UNDEFINED, |i| slot(entries(o), i + 1)))
}

/// `weakMap.set(key, value)`: the key must be an object or a symbol not
/// in the registry.
fn weak_map_set(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let o = this_of(this, Class::WeakMap, "WeakMap.prototype.set")?;
    let (k, v) = (arg(&a, 0), arg(&a, 1));
    if !can_be_held_weakly(k) {
        return Err(Error::type_error("Invalid value used as weak map key"));
    }
    match find(o, k) {
        Some(i) => vm.set_keyed(object_value(entries(o).ptr()), Value::from_i32(i as i32 + 1), v)?,
        None => append(vm, o, &[k, v])?,
    }
    Ok(this)
}

fn weak_map_has(_: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let o = this_of(this, Class::WeakMap, "WeakMap.prototype.has")?;
    Ok(Value::from_bool(find(o, arg(&a, 0)).is_some()))
}

/// `map.getOrInsert(key, value)` (`WEAK`: a `WeakMap`'s): `key`'s value,
/// `value` added for it first if it has none.
fn get_or_insert<const WEAK: bool>(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let o = this_of_map::<WEAK>(this, "getOrInsert")?;
    let k = key_of::<WEAK>(arg(&a, 0))?;
    if let Some(i) = find(o, k) {
        return Ok(slot(entries(o), i + 1));
    }
    let v = arg(&a, 1);
    append(vm, o, &[k, v])?;
    Ok(v)
}

/// `map.getOrInsertComputed(key, f)`: `key`'s value, `f(key)` added for
/// it first if it has none (set over what `f` itself added for it).
fn get_or_insert_computed<const WEAK: bool>(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let o = this_of_map::<WEAK>(this, "getOrInsertComputed")?;
    let f = arg(&a, 1);
    if !is_callable(f) {
        return Err(Error::type_error("getOrInsertComputed: the callback is not a function"));
    }
    let k = key_of::<WEAK>(arg(&a, 0))?;
    if let Some(i) = find(o, k) {
        return Ok(slot(entries(o), i + 1));
    }
    let sc = Scope::new(vm);
    let v = vm.call_b(f, Value::UNDEFINED, &[k])?.root(&sc);
    match find(o, k) {
        Some(i) => vm.set_keyed(object_value(entries(o).ptr()), Value::from_i32(i as i32 + 1), v.v())?,
        None => append(vm, o, &[k, v.v()])?,
    }
    Ok(v.v())
}

fn this_of_map<const WEAK: bool>(this: Value, method: &str) -> Result<Obj> {
    if WEAK {
        this_of(this, Class::WeakMap, &format!("WeakMap.prototype.{method}"))
    } else {
        this_of(this, Class::Map, &format!("Map.prototype.{method}"))
    }
}

/// A key as a map holds it: -0 as +0; for a `WeakMap`, only one that can
/// be held weakly.
fn key_of<const WEAK: bool>(k: Value) -> Result<Value> {
    if WEAK {
        if !can_be_held_weakly(k) {
            return Err(Error::type_error("Invalid value used as weak map key"));
        }
        Ok(k)
    } else {
        Ok(normalize(k))
    }
}

fn weak_map_delete(_: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let o = this_of(this, Class::WeakMap, "WeakMap.prototype.delete")?;
    Ok(Value::from_bool(find(o, arg(&a, 0)).inspect(|&i| remove(o, i)).is_some()))
}

fn weak_set_ctor(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    collection_ctor(vm, &a, Class::WeakSet, Proto::WeakSet, "WeakSet")
}

/// `weakSet.add(value)`: the value must be an object or a symbol not in
/// the registry.
fn weak_set_add(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let o = this_of(this, Class::WeakSet, "WeakSet.prototype.add")?;
    let k = arg(&a, 0);
    if !can_be_held_weakly(k) {
        return Err(Error::type_error("Invalid value used in weak set"));
    }
    if find(o, k).is_none() {
        append(vm, o, &[k])?;
    }
    Ok(this)
}

fn weak_set_has(_: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let o = this_of(this, Class::WeakSet, "WeakSet.prototype.has")?;
    Ok(Value::from_bool(find(o, arg(&a, 0)).is_some()))
}

fn weak_set_delete(_: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let o = this_of(this, Class::WeakSet, "WeakSet.prototype.delete")?;
    Ok(Value::from_bool(find(o, arg(&a, 0)).inspect(|&i| remove(o, i)).is_some()))
}

// ---- DataView ----

/// The element types of `DataView`'s `get` and `set` methods, and their
/// sizes (`view_get`'s and `view_set`'s `T` indexes them).
const VIEW_TYPES: [(&str, usize); 11] = [
    ("Int8", 1),
    ("Uint8", 1),
    ("Int16", 2),
    ("Uint16", 2),
    ("Int32", 4),
    ("Uint32", 4),
    ("Float32", 4),
    ("Float64", 8),
    ("BigInt64", 8),
    ("BigUint64", 8),
    ("Float16", 2),
];

/// `new DataView(buffer, byteOffset, byteLength)`: a view of the buffer's
/// bytes from `byteOffset` (0), `byteLength` of them (the rest).
fn data_view_ctor(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    if !vm.is_construct() {
        return Err(Error::type_error("Constructor DataView requires 'new'"));
    }
    let buffer = arg(&a, 0);
    if !is_class(buffer, Class::ArrayBuffer) && !is_class(buffer, Class::SharedArrayBuffer) {
        return Err(Error::type_error("First argument to DataView constructor must be an ArrayBuffer"));
    }
    let b = Obj::of(buffer);
    let offset = to_index(vm, arg(&a, 1))?;
    if crate::typed::is_detached(b) {
        return Err(Error::type_error("Cannot construct a DataView on a detached ArrayBuffer"));
    }
    // (ArrayBufferByteLength(b, seq-cst): a shared one's from its block.)
    let bytes = crate::shared::read_length(vm, b);
    if offset > bytes {
        return Err(Error::range_error(format!("Start offset {offset} is outside the bounds of the buffer")));
    }
    // (A resizable buffer's view without a length tracks its length.)
    let len = match a.get(2) {
        Some(&v) if !v.is_undefined() => {
            let n = to_index(vm, v)?;
            if offset + n > bytes {
                return Err(Error::range_error(format!("Invalid DataView length {n}")));
            }
            Some(n)
        }
        _ if crate::typed::is_resizable(b) => None,
        _ => Some(bytes - offset),
    };
    // (Again: `byteLength`'s conversion may have detached or shrunk it.)
    if crate::typed::is_detached(b) {
        return Err(Error::type_error("Cannot construct a DataView on a detached ArrayBuffer"));
    }
    let bytes = crate::shared::read_length(vm, b);
    if offset > bytes || len.is_some_and(|n| offset + n > bytes) {
        return Err(Error::range_error(format!("Invalid DataView length {}", len.unwrap_or(0))));
    }
    let proto = object_value((vm.collection_prototypes[Proto::DataView as usize]).ptr());
    crate::typed::make_view(vm, Class::DataView, proto, crate::object::TypedKind::U8, b, offset, len).map(Fresh::take)
}

fn this_view(this: Value) -> Result<Obj> {
    this_of(this, Class::DataView, "DataView.prototype method")
}

/// `DataView` `o` and its byte length if in bounds (`n`, its buffer
/// attached), else a TypeError.
fn live_view(o: Obj, n: Option<usize>) -> Result<(Obj, usize)> {
    match n {
        Some(n) => Ok((o, n)),
        None => Err(Error::type_error("Cannot perform DataView operation on a detached or out of bounds ArrayBuffer")),
    }
}

/// `this` as a `DataView` in bounds (its buffer attached), and its byte
/// length.
fn this_live_view(this: Value) -> Result<(Obj, usize)> {
    let o = this_view(this)?;
    live_view(o, crate::typed::view_byte_length(o))
}

fn view_buffer(_: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    Ok(object_value(this_view(this)?.code() as *mut Object))
}

/// `this` as a `DataView`, and its byte length if in bounds (its buffer
/// attached), of its record made seq-cst (the getters, 25.3.4): a
/// growable shared buffer's length read from its block.
fn this_view_seq_cst(vm: &mut Vm, this: Value) -> Result<(Obj, Option<usize>)> {
    let o = this_view(this)?;
    Ok((o, crate::typed::view_byte_length_seq_cst(vm, o)))
}

/// `get DataView.prototype.byteLength`: 0 if out of bounds or detached
/// (ecma262 pull request 3972, 2026-10-31: it threw before).
fn view_byte_length(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    Ok(Value::number(this_view_seq_cst(vm, this)?.1.unwrap_or(0) as f64))
}

/// `get DataView.prototype.byteOffset`: 0 if out of bounds or detached,
/// as `byteLength`.
fn view_byte_offset(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let (o, n) = this_view_seq_cst(vm, this)?;
    Ok(Value::number(if n.is_some() { crate::typed::offset_of(o) as f64 } else { 0.0 }))
}

/// The address of the `size` bytes at `i` in view `o`, if within it.
fn view_bytes(o: Obj, i: usize, size: usize) -> Result<*mut u8> {
    let (o, len) = this_live_view(object_value(o.ptr()))?;
    if i + size > len {
        return Err(Error::range_error("Offset is outside the bounds of the DataView"));
    }
    Ok(unsafe { o.elems().cast::<u8>().add(i) })
}

/// `view.getInt8(byteOffset)`, …, `view.getFloat64(byteOffset,
/// littleEndian)`: the value of type `VIEW_TYPES[T]` there (big-endian
/// unless `littleEndian`).
fn view_get<const T: usize>(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let o = this_view(this)?;
    let i = to_index(vm, arg(&a, 0))?;
    let little = to_boolean(arg(&a, 1));
    let size = VIEW_TYPES[T].1;
    let p = view_bytes(o, i, size)?;
    let mut b = [0u8; 8];
    unsafe { crate::racy::copy(p, b.as_mut_ptr(), size) };
    if !little {
        b[..size].reverse();
    }
    Ok(match T {
        0 => Value::from_i32(b[0] as i8 as i32),
        1 => Value::from_i32(b[0] as i32),
        2 => Value::from_i32(i16::from_le_bytes([b[0], b[1]]) as i32),
        3 => Value::from_i32(u16::from_le_bytes([b[0], b[1]]) as i32),
        4 => Value::from_i32(i32::from_le_bytes([b[0], b[1], b[2], b[3]])),
        5 => Value::number(u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64),
        6 => Value::number(f32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64),
        7 => Value::number(f64::from_le_bytes(b)),
        10 => Value::number(crate::math::f16_value(u16::from_le_bytes([b[0], b[1]]))),
        _ => crate::bigint::from_bits(u64::from_le_bytes(b), T == 8),
    })
}

/// `view.setInt8(byteOffset, value)`, …, `view.setFloat64(byteOffset,
/// value, littleEndian)`: the offset is converted, then the value, then
/// the offset checked (as the spec orders it).
fn view_set<const T: usize>(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let o = this_view(this)?;
    crate::typed::writable_view(o)?;
    let i = to_index(vm, arg(&a, 0))?;
    let is_big = T == 8 || T == 9;
    let big = if is_big {
        crate::bigint::to_bits(crate::typed::to_element(vm, crate::object::TypedKind::I64, arg(&a, 1))?.take())
    } else {
        0
    };
    let d = if is_big { 0.0 } else { to_number(arg(&a, 1)) };
    if vm.conv_thrown {
        return Err(vm.take_conv_error());
    }
    let little = to_boolean(arg(&a, 2));
    let size = VIEW_TYPES[T].1;
    let p = view_bytes(o, i, size)?;
    let mut b = [0u8; 8];
    match T {
        0 | 1 => b[0] = to_int32(d) as u8,
        2 | 3 => b[..2].copy_from_slice(&(to_int32(d) as u16).to_le_bytes()),
        4 | 5 => b[..4].copy_from_slice(&(to_int32(d) as u32).to_le_bytes()),
        6 => b[..4].copy_from_slice(&(d as f32).to_le_bytes()),
        7 => b = d.to_le_bytes(),
        10 => b[..2].copy_from_slice(&crate::math::f16_bits(d).to_le_bytes()),
        _ => b = big.to_le_bytes(),
    }
    if !little {
        b[..size].reverse();
    }
    unsafe { crate::racy::copy(b.as_ptr(), p, size) };
    Ok(Value::UNDEFINED)
}

/// `Map.groupBy(items, callback)`: a Map of arrays.
fn map_group_by(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    // (Its data made directly, as the spec has it: not through `get` and
    // `set`, which code may have replaced. Rooted across the callbacks.)
    let sc = Scope::new(vm);
    let out = sc.root(object_value((new_collection(vm, Class::Map, Proto::Map)?).peek().ptr()));
    crate::props::group_by(vm, &a, |vm, key, v| {
        // (-0 as +0, as `set` keeps it.)
        let key = if key.is_number() && key.to_number() == 0.0 { Value::from_i32(0) } else { key };
        let group = map_get_of(Obj::of(out.v()), key);
        if !group.is_undefined() {
            // (Given at once.)
            array_push(vm, group, &[v])?;
            return Ok(());
        }
        // (A new group, held across its entry's making.)
        let step = Scope::new(vm);
        let group = vm.mu().new_array().root(&step);
        map_set_of(vm, Obj::of(out.v()), key, group.v())?;
        array_push(vm, group.v(), &[v])?;
        Ok(())
    })?;
    Ok(out.v())
}

// ---- Set methods (ES2025) ----

/// GetSetRecord(other): its object (an argument, rooted), size, and its
/// `has` and `keys`, rooted in the caller's scope.
struct SetRecord<'s> {
    set: Value,
    size: f64,
    has: Handle<'s>,
    keys: Handle<'s>,
}

fn set_record<'s>(vm: &mut Vm, sc: &'s Scope, other: Value) -> Result<SetRecord<'s>> {
    if !is_object(other) {
        return Err(Error::type_error("The argument must be a set-like object"));
    }
    let a_size = vm.intern_name("size");
    let n = to_number(vm.get_atom_b(other, a_size)?.take());
    if vm.conv_failed() {
        return Err(vm.take_conv_error());
    }
    if n.is_nan() {
        return Err(Error::type_error("The set-like's size is not a number"));
    }
    let size = n.trunc();
    if size < 0.0 {
        return Err(Error::range_error("The set-like's size is negative"));
    }
    let (a_has, a_keys) = (vm.intern_name("has"), vm.intern_name("keys"));
    let has = vm.get_atom_b(other, a_has)?.root(sc);
    if !is_callable(has.v()) {
        return Err(Error::type_error("The set-like's has is not a function"));
    }
    let keys = vm.get_atom_b(other, a_keys)?.root(sc);
    if !is_callable(keys.v()) {
        return Err(Error::type_error("The set-like's keys is not a function"));
    }
    Ok(SetRecord { set: other, size, has, keys })
}

/// `rec.has(v)`, as a boolean.
fn record_has(vm: &mut Vm, rec: &SetRecord, v: Value) -> Result<bool> {
    Ok(to_boolean(vm.call_b(rec.has.v(), rec.set, &[v])?.take()))
}

/// `rec.keys()`'s iterator and its `next` (GetIteratorFromMethod),
/// rooted in `sc`.
fn record_iterator<'s>(vm: &mut Vm, sc: &'s Scope, rec: &SetRecord) -> Result<(Handle<'s>, Handle<'s>)> {
    let it = vm.call_b(rec.keys.v(), rec.set, &[])?.root(sc);
    if !is_object(it.v()) {
        return Err(Error::type_error("The set-like's keys() is not an iterator"));
    }
    let a_next = vm.intern_name("next");
    let next = vm.get_atom_b(it.v(), a_next)?.root(sc);
    Ok((it, next))
}

/// Each value of `rec.keys()`'s iterator to `f` until it returns false
/// (the iterator then closed): whether it went through all of them.
fn record_keys(vm: &mut Vm, rec: &SetRecord, f: impl FnMut(&mut Vm, Value) -> Result<bool>) -> Result<bool> {
    let sc = Scope::new(vm);
    let iterator = record_iterator(vm, &sc, rec)?;
    each_key(vm, iterator, f)
}

/// [`record_keys`] of an iterator already got (`record_iterator`).
fn each_key(
    vm: &mut Vm,
    (it, next): (Handle, Handle),
    mut f: impl FnMut(&mut Vm, Value) -> Result<bool>,
) -> Result<bool> {
    let (a_done, a_value) = (vm.intern_name("done"), vm.a_value);
    // (Each result across its own getters, in one slot.)
    let sc = Scope::new(vm);
    let r = sc.root(Value::UNDEFINED);
    loop {
        r.set(vm.call_b(next.v(), it.v(), &[])?.take());
        if !is_object(r.v()) {
            return Err(Error::type_error("Iterator result is not an object"));
        }
        if to_boolean(vm.get_atom_b(r.v(), a_done)?.take()) {
            return Ok(true);
        }
        // take: given at once to the next call.
        let v = vm.get_atom_b(r.v(), a_value)?.take();
        if !f(vm, normalize(v))? {
            crate::symbol::close(vm, it.v())?;
            return Ok(false);
        }
    }
}

/// Each value set `o` has (its entries read as the loop goes on, so a
/// value added meanwhile is seen) to `f` until it returns false: whether
/// it went through all of them.
fn each_value(vm: &mut Vm, o: Obj, mut f: impl FnMut(&mut Vm, Value) -> Result<bool>) -> Result<bool> {
    let mut pos = BASE;
    // (The entries array and the value, in slots of their own: `f` may
    // move the set to new entries or delete the value.)
    let sc = Scope::new(vm);
    let entries_root = sc.root(object_value(entries(o).ptr()));
    let value_root = sc.root(Value::UNDEFINED);
    loop {
        let e = current(Obj::of(entries_root.v()), &mut pos, 1);
        if pos >= len(e) {
            return Ok(true);
        }
        let v = slot(e, pos);
        pos += 1;
        entries_root.set(object_value(e.ptr()));
        value_root.set(v);
        if v != Value::EMPTY && !f(vm, v)? {
            return Ok(false);
        }
    }
}

/// A new set of set `o`'s values, rooted in `sc`.
fn copy_set<'s>(vm: &mut Vm, sc: &'s Scope, o: Obj) -> Result<Handle<'s>> {
    let out = sc.root(object_value(new_collection(vm, Class::Set, Proto::Set)?.peek().ptr()));
    each_value(vm, o, |vm, v| append(vm, Obj::of(out.v()), &[v]).map(|()| true))?;
    Ok(out)
}

fn set_add_value(vm: &mut Vm, o: Obj, v: Value) -> Result<()> {
    if find(o, v).is_none() {
        append(vm, o, &[v])?;
    }
    Ok(())
}

fn set_remove_value(o: Obj, v: Value) {
    if let Some(i) = find(o, v) {
        remove(o, i);
    }
}

fn set_union(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let o = this_of(this, Class::Set, "Set.prototype.union")?;
    let sc = Scope::new(vm);
    let rec = set_record(vm, &sc, arg(&a, 0))?;
    // (The iterator got before the copy: `keys` and `next`'s getter may
    // change this set.)
    let iterator = record_iterator(vm, &sc, &rec)?;
    let out = copy_set(vm, &sc, o)?;
    each_key(vm, iterator, |vm, v| set_add_value(vm, Obj::of(out.v()), v).map(|()| true))?;
    Ok(out.v())
}

fn set_intersection(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let o = this_of(this, Class::Set, "Set.prototype.intersection")?;
    let sc = Scope::new(vm);
    let rec = set_record(vm, &sc, arg(&a, 0))?;
    let out = sc.root(object_value(new_collection(vm, Class::Set, Proto::Set)?.peek().ptr()));
    if live(o) as f64 <= rec.size {
        each_value(vm, o, |vm, v| {
            if record_has(vm, &rec, v)? {
                set_add_value(vm, Obj::of(out.v()), v)?;
            }
            Ok(true)
        })?;
    } else {
        record_keys(vm, &rec, |vm, v| {
            if find(o, v).is_some() {
                set_add_value(vm, Obj::of(out.v()), v)?;
            }
            Ok(true)
        })?;
    }
    Ok(out.v())
}

fn set_difference(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let o = this_of(this, Class::Set, "Set.prototype.difference")?;
    let sc = Scope::new(vm);
    let rec = set_record(vm, &sc, arg(&a, 0))?;
    let out = copy_set(vm, &sc, o)?;
    if live(o) as f64 <= rec.size {
        // (The copy's values, which `has` can't change: not this set's.)
        each_value(vm, Obj::of(out.v()), |vm, v| {
            if record_has(vm, &rec, v)? {
                set_remove_value(Obj::of(out.v()), v);
            }
            Ok(true)
        })?;
    } else {
        record_keys(vm, &rec, |_, v| {
            set_remove_value(Obj::of(out.v()), v);
            Ok(true)
        })?;
    }
    Ok(out.v())
}

fn set_symmetric_difference(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let o = this_of(this, Class::Set, "Set.prototype.symmetricDifference")?;
    let sc = Scope::new(vm);
    let rec = set_record(vm, &sc, arg(&a, 0))?;
    let iterator = record_iterator(vm, &sc, &rec)?;
    let out = copy_set(vm, &sc, o)?;
    each_key(vm, iterator, |vm, v| {
        let out = Obj::of(out.v());
        if find(o, v).is_some() {
            set_remove_value(out, v);
        } else {
            set_add_value(vm, out, v)?;
        }
        Ok(true)
    })?;
    Ok(out.v())
}

fn set_is_subset_of(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let o = this_of(this, Class::Set, "Set.prototype.isSubsetOf")?;
    let sc = Scope::new(vm);
    let rec = set_record(vm, &sc, arg(&a, 0))?;
    if live(o) as f64 > rec.size {
        return Ok(Value::FALSE);
    }
    Ok(Value::from_bool(each_value(vm, o, |vm, v| record_has(vm, &rec, v))?))
}

fn set_is_superset_of(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let o = this_of(this, Class::Set, "Set.prototype.isSupersetOf")?;
    let sc = Scope::new(vm);
    let rec = set_record(vm, &sc, arg(&a, 0))?;
    if (live(o) as f64) < rec.size {
        return Ok(Value::FALSE);
    }
    Ok(Value::from_bool(record_keys(vm, &rec, |_, v| Ok(find(o, v).is_some()))?))
}

fn set_is_disjoint_from(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let o = this_of(this, Class::Set, "Set.prototype.isDisjointFrom")?;
    let sc = Scope::new(vm);
    let rec = set_record(vm, &sc, arg(&a, 0))?;
    let r = if live(o) as f64 <= rec.size {
        each_value(vm, o, |vm, v| Ok(!record_has(vm, &rec, v)?))?
    } else {
        record_keys(vm, &rec, |_, v| Ok(find(o, v).is_none()))?
    };
    Ok(Value::from_bool(r))
}

// ---- WeakRef ----

/// Whether `v` can be held weakly: an object, or a symbol not in the
/// registry (`Symbol.for`'s).
fn can_be_held_weakly(v: Value) -> bool {
    if is_object(v) {
        return true;
    }
    crate::symbol::is_symbol(v) && !crate::symbol::is_registered(v)
}

/// `new WeakRef(target)`.
fn weak_ref_ctor(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    if !vm.is_construct() {
        return Err(Error::type_error("Constructor WeakRef requires 'new'"));
    }
    let t = arg(&a, 0);
    if !can_be_held_weakly(t) {
        return Err(Error::type_error("WeakRef: target must be an object or a non-registered symbol"));
    }
    let sc_o = Scope::new(vm);
    let o = new_collection(vm, Class::WeakRef, Proto::WeakRef)?.root(&sc_o);
    append(vm, o.obj(), &[t])?;
    vm.kept_alive.push(t);
    Ok(object_value(o.obj().ptr()))
}

/// `weakRef.deref()`: its target, or `undefined` once collected.
fn weak_ref_deref(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let o = this_of(this, Class::WeakRef, "WeakRef.prototype.deref")?;
    let e = entries(o);
    if len(e) <= BASE {
        return Ok(Value::UNDEFINED);
    }
    let t = slot(e, BASE);
    if t == Value::EMPTY {
        return Ok(Value::UNDEFINED);
    }
    vm.kept_alive.push(t);
    Ok(t)
}

// ---- FinalizationRegistry ----

/// `new FinalizationRegistry(cleanup)`. (Its callback is never called:
/// the spec lets an implementation not; registering a target keeps
/// nothing alive.)
fn finalization_ctor(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    if !vm.is_construct() {
        return Err(Error::type_error("Constructor FinalizationRegistry requires 'new'"));
    }
    if !is_callable(arg(&a, 0)) {
        return Err(Error::type_error("FinalizationRegistry: cleanup must be callable"));
    }
    let o = new_collection(vm, Class::FinalizationRegistry, Proto::FinalizationRegistry)?;
    Ok(object_value(o.peek().ptr()))
}

/// `registry.register(target, held, token)`.
fn finalization_register(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let o = this_of(this, Class::FinalizationRegistry, "FinalizationRegistry.prototype.register")?;
    let (target, held, token) = (arg(&a, 0), arg(&a, 1), arg(&a, 2));
    if !can_be_held_weakly(target) {
        return Err(Error::type_error("FinalizationRegistry.prototype.register: invalid target"));
    }
    if same_value(target, held) {
        return Err(Error::type_error("FinalizationRegistry.prototype.register: target and holdings must not be same"));
    }
    if !token.is_undefined() {
        if !can_be_held_weakly(token) {
            return Err(Error::type_error("FinalizationRegistry.prototype.register: invalid unregister token"));
        }
        match find(o, token) {
            Some(i) => put(entries(o), i + 1, Value::from_i32(slot(entries(o), i + 1).as_i32_unchecked() + 1)),
            None => append(vm, o, &[token, Value::from_i32(1)])?,
        }
    }
    Ok(Value::UNDEFINED)
}

/// `registry.unregister(token)`: whether anything was registered with it.
fn finalization_unregister(_: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let o = this_of(this, Class::FinalizationRegistry, "FinalizationRegistry.prototype.unregister")?;
    let token = arg(&a, 0);
    if !can_be_held_weakly(token) {
        return Err(Error::type_error("FinalizationRegistry.prototype.unregister: invalid unregister token"));
    }
    Ok(Value::from_bool(find(o, token).inspect(|&i| remove(o, i)).is_some()))
}
