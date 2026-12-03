//! `ArrayBuffer` and the typed arrays (`%TypedArray%` and its kinds), as
//! the spec has them with resizable buffers (ES2024) and `transfer`.
//!
//! A buffer is an object of class `ArrayBuffer`: `elems` points to its
//! bytes, `elems_len` is their count (0 once detached, flag `DETACHED`).
//! A resizable one (flag [`RESIZABLE`]) has room for its maximum byte
//! length (its `aux`, `Object::aux`) from the start, so its bytes never
//! move, and `code` holds a hidden weak set of the views on it (typed
//! arrays and `DataView`s; `collections::new_weak_set`), which a resize
//! brings up to date.
//!
//! A typed array (class `TypedArray`) has `elems` pointing to its first
//! element in its buffer's bytes, `elems_len` its length (what compiled
//! code bounds element accesses by: 0 once out of bounds), `kind` its
//! element type, `code` its buffer, and its `aux` the length it was
//! made with, or [`TRACKING`] if it follows its resizable buffer's length.
//! A `DataView` is laid out the same way, in bytes.
//!
//! An immutable buffer (ES2026: `transferToImmutable`,
//! `sliceToImmutable`) is a fixed-length one whose `code` is itself; its
//! views have flag `IMMUTABLE_VIEW`, and nothing writes through them. From
//! the first one on, compiled code leaves typed arrays' elements to the
//! runtime, as it does once a buffer has been detached
//! (`Vm::views_detached`).
//!
//! A length-tracking view of a growable shared buffer has flag
//! `RUNTIME_LENGTH`: where the spec reads its length seq-cst
//! ([`ta_length_seq_cst`], [`view_byte_length_seq_cst`]), it is read
//! from the buffer's block first, as another agent may have grown it,
//! and compiled code leaves its `length` to the runtime (see `shared`).
//! (Another view's length is fixed: a shared buffer never shrinks.) So
//! does a typed array longer than `i32::MAX`: its length is no int32,
//! which compiled code would box it as (#226).

use crate::brand::{Args, Fresh, Scope};
use crate::builtins::{getter, is_class, link_constructor};
use crate::interp::{to_boolean, to_number};
use crate::object::Obj;
use crate::object::{
    Class, DETACHED, DONT_DELETE, DONT_ENUM, IMMUTABLE_VIEW, Object, READ_ONLY, RUNTIME_LENGTH, TypedKind, as_object,
    object_value,
};
use crate::props::{is_callable, is_object};
use crate::raw::{Live, ObjectPtr};
use crate::value::Value;
use crate::vm::{Error, NativeFn, Result, Vm, string_units};

/// A buffer's flag: resizable (`DETACHED`'s neighbour).
pub(crate) const RESIZABLE: u8 = 128;
/// A view's `aux`: it tracks its buffer's length.
pub(crate) const TRACKING: u32 = u32::MAX;
/// The most bytes a buffer may have (a resizable one at its maximum).
pub(crate) const MAX_BYTES: usize = 1 << 31;
pub(crate) const MAX_RESIZABLE: usize = 1 << 30;
// (A resizable or growable buffer's views, which may track its length,
// are never longer than `i32::MAX`: `make_view` flags a longer one, of a
// fixed-length buffer, once, as it makes it.)
const _: () = assert!(MAX_RESIZABLE <= i32::MAX as usize, "long views are flagged only at creation (#226)");

fn arg(a: &[Value], i: usize) -> Value {
    a.get(i).copied().unwrap_or(Value::UNDEFINED)
}

fn str_value(vm: &mut Vm, s: &str) -> Value {
    let u: Vec<u16> = s.encode_utf16().collect();
    vm.mu().new_string(&u).v()
}

/// ToNumber, with what its `valueOf` threw.
fn number(vm: &mut Vm, v: Value) -> Result<f64> {
    let d = to_number(v);
    if vm.conv_failed() { Err(vm.take_conv_error()) } else { Ok(d) }
}

/// ToIntegerOrInfinity.
pub(crate) fn integer(vm: &mut Vm, v: Value) -> Result<f64> {
    if v.is_int32() {
        return Ok(v.as_i32_unchecked() as f64);
    }
    let d = number(vm, v)?;
    Ok(if d.is_nan() { 0.0 } else { d.trunc() + 0.0 })
}

/// ToIndex.
pub(crate) fn to_index(vm: &mut Vm, v: Value) -> Result<usize> {
    let d = if v.is_undefined() { 0.0 } else { integer(vm, v)? };
    if !(0.0..=9007199254740991.0).contains(&d) {
        return Err(Error::range_error(format!("Invalid index: {d}")));
    }
    Ok(d as usize)
}

/// A relative index (`begin` and such: from the end if negative) clamped
/// to `0..=len`.
pub(crate) fn relative(d: f64, len: usize) -> usize {
    if d < 0.0 { (len as f64 + d).max(0.0) as usize } else { d.min(len as f64) as usize }
}

/// SpeciesConstructor(o, default).
#[inline(always)]
pub(crate) fn species_constructor(vm: &mut Vm, o: Value, default: Value) -> Result<Fresh<'_>> {
    species_constructor_raw(vm, o, default).map(Fresh::new)
}

fn species_constructor_raw(vm: &mut Vm, o: Value, default: Value) -> Result<Value> {
    let a_constructor = vm.a_constructor;
    // (The constructor, maybe a getter's only, held across its species'.)
    let sc = Scope::new(vm);
    let c = vm.get_atom_b(o, a_constructor)?.root(&sc);
    if c.v().is_undefined() {
        return Ok(default);
    }
    if !is_object(c.v()) {
        return Err(Error::type_error("object.constructor is not an object"));
    }
    let a_species = vm.a_sym_species;
    let s = vm.get_atom_b(c.v(), a_species)?;
    if s.peek().is_undefined() || s.peek().is_null() {
        return Ok(default);
    }
    if crate::intrinsics::is_constructor(s.peek()) {
        return Ok(s.peek());
    }
    Err(Error::type_error("object.constructor[Symbol.species] is not a constructor"))
}

// ---- Buffers ----

pub(crate) fn is_detached(b: Obj) -> bool {
    b.flags() & DETACHED != 0
}

pub(crate) fn is_resizable(b: Obj) -> bool {
    b.flags() & RESIZABLE != 0
}

/// Whether buffer `b` is immutable.
pub(crate) fn is_immutable(b: Obj) -> bool {
    !is_resizable(b) && b.code() as *mut Object == b.ptr()
}

/// Whether view `o` (a typed array or a `DataView`) is of an immutable
/// buffer.
pub(crate) fn is_immutable_view(o: Obj) -> bool {
    o.flags() & IMMUTABLE_VIEW != 0
}

/// A TypeError unless view `o` is of a mutable buffer (ValidateTypedArray
/// for a write, before anything else is read).
pub(crate) fn writable_view(o: Obj) -> Result<()> {
    if is_immutable_view(o) {
        return Err(Error::type_error("Cannot write to an immutable ArrayBuffer"));
    }
    Ok(())
}

/// Make fixed-length buffer `b` immutable: from now on compiled code takes
/// typed arrays' elements through the runtime (see the module docs).
fn make_immutable(vm: &mut Vm, b: Obj) {
    unsafe { (*b.ptr()).code.publish(b.ptr().cast()) };
    if !vm.views_detached {
        vm.views_detached = true;
        vm.bump_code_epoch();
    }
}

/// IsTypedArrayFixedLength: whether typed array `o` neither tracks its
/// buffer's length nor views a resizable buffer that isn't shared (a
/// growable shared one only grows).
pub(crate) fn fixed_length(o: Obj) -> bool {
    let b = buffer_of(o);
    !tracks(o) && !(is_resizable(b) && !crate::shared::is_shared(b))
}

/// Whether typed array `o`'s length follows its buffer's.
fn tracks(o: Obj) -> bool {
    unsafe { *Object::aux(o.ptr()) == TRACKING }
}

/// A view's buffer.
pub(crate) fn buffer_of(o: Obj) -> Obj {
    unsafe { Obj::from_ptr(o.code() as *mut Object) }
}

/// Whether view `o`'s bytes are a shared buffer's, which other agents may
/// access meanwhile (see `racy`).
pub(crate) fn shares(o: Obj) -> bool {
    crate::shared::is_shared(buffer_of(o))
}

/// A new buffer of `n` zero bytes (resizable up to `max` bytes, if given).
#[inline(always)]
pub(crate) fn new_buffer_max(vm: &mut Vm, n: usize, max: Option<usize>) -> Result<Fresh<'_, Obj>> {
    new_buffer_max_raw(vm, n, max).map(Fresh::new)
}

fn new_buffer_max_raw(vm: &mut Vm, n: usize, max: Option<usize>) -> Result<Obj> {
    let room = max.unwrap_or(n);
    if n > MAX_BYTES || room > if max.is_some() { MAX_RESIZABLE } else { MAX_BYTES } {
        return Err(Error::range_error("Array buffer allocation failed"));
    }
    let abp = object_value(vm.array_buffer_prototype);
    // raw: only calls that don't collect follow (allocation, stores, filling it).
    let o = vm.mu().new_object_with(Class::ArrayBuffer, abp, 0).raw_obj();
    unsafe {
        (*o.v().ptr()).elems.set(vm.heap.alloc_bytes(8 * room.div_ceil(8).max(1)).cast());
        o.v().set_elems_len(n as u32);
        if let Some(max) = max {
            o.v().set_flags(o.v().flags() | RESIZABLE);
            *Object::aux(o.v().ptr()) = max as u32;
            let views = crate::collections::new_weak_set(vm)?;
            (*o.v().ptr()).code.init(object_value(views.peek().ptr()).to_bits() as *const crate::vm::Code);
        }
    }
    Ok(o.v())
}

/// A `Uint8Array` of `bytes`, on an immutable buffer (a bytes module's
/// value).
#[inline(always)]
pub(crate) fn immutable_bytes<'v>(vm: &'v mut Vm, bytes: &[u8]) -> Result<Fresh<'v>> {
    immutable_bytes_raw(vm, bytes).map(Fresh::new)
}

fn immutable_bytes_raw(vm: &mut Vm, bytes: &[u8]) -> Result<Value> {
    let sc_b = Scope::new(vm);
    let b = new_buffer_max(vm, bytes.len(), None)?.root(&sc_b);
    #[expect(clippy::disallowed_methods, reason = "a new buffer's bytes: no other thread reads them")]
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), b.obj().elems().cast::<u8>(), bytes.len())
    };
    make_immutable(vm, b.obj());
    new_view(vm, TypedKind::U8, b.obj(), 0, Some(bytes.len())).map(Fresh::take)
}

/// A new fixed-length buffer of `n` zero bytes.
pub(crate) fn new_buffer(vm: &mut Vm, n: usize) -> Obj {
    new_buffer_max(vm, n, None).expect("buffer too large").take()
}

/// Record view `v` of resizable buffer `b` (see the module's docs).
fn register(vm: &mut Vm, b: Obj, v: Value) -> Result<()> {
    if is_resizable(b) {
        let views = Obj::of(Value::from_bits(b.code() as u64));
        crate::collections::weak_set_insert(vm, views, v)?;
    }
    Ok(())
}

/// The views of resizable buffer `b` brought up to date (a resize, a
/// detach).
pub(crate) fn refresh_views(b: Obj) {
    if !is_resizable(b) {
        return;
    }
    let views = Obj::of(Value::from_bits(b.code() as u64));
    crate::collections::weak_set_each(views, |v| {
        let v = Obj::of(v);
        unsafe {
            (*v.ptr()).elems_len = if v.class() == Class::TypedArray {
                ta_length(v).unwrap_or(0) as u32
            } else {
                view_byte_length(v).unwrap_or(0) as u32
            };
        }
    });
}

/// DetachArrayBuffer. A fixed-length buffer doesn't keep its views, whose
/// lengths then stay what they were: from the first such detach on, what
/// reads elements by a view's length checks its buffer too (the
/// interpreter's direct accesses), or reads the length from it (compiled
/// code, dropped now and compiled through the runtime: see
/// `Vm::views_detached`).
pub(crate) fn detach(vm: &mut Vm, b: Obj) -> Result<()> {
    if is_immutable(b) {
        return Err(Error::type_error("Cannot detach an immutable ArrayBuffer"));
    }
    // SAFETY: 0, for a buffer (whose `elems_len` is its byte length).
    unsafe { b.set_elems_len(0) };
    // SAFETY: a detached buffer's flag, its length made 0 above (as `typed` reads them).
    unsafe { b.set_flags(b.flags() | DETACHED) };
    if !is_resizable(b) && !vm.views_detached {
        vm.views_detached = true;
        vm.bump_code_epoch();
    }
    refresh_views(b);
    Ok(())
}

/// A view's byte offset in its buffer.
pub(crate) fn offset_of(o: Obj) -> usize {
    unsafe { o.elems().cast::<u8>().offset_from((*buffer_of(o).ptr()).elems.get().cast::<u8>()) as usize }
}

/// A typed array's length, `None` if out of bounds (or its buffer
/// detached): TypedArrayLength of IsTypedArrayOutOfBounds's record.
pub(crate) fn ta_length(o: Obj) -> Option<usize> {
    let b = buffer_of(o);
    if is_detached(b) {
        return None;
    }
    let (len, off, size) = (b.elems_len() as usize, offset_of(o), kind_of(o).size());
    match unsafe { *Object::aux(o.ptr()) } {
        TRACKING => (off <= len).then(|| (len - off) / size),
        n => (off + n as usize * size <= len).then_some(n as usize),
    }
}

/// A `DataView`'s byte length, `None` if out of bounds (or its buffer
/// detached).
pub(crate) fn view_byte_length(o: Obj) -> Option<usize> {
    let b = buffer_of(o);
    if is_detached(b) {
        return None;
    }
    let (len, off) = (b.elems_len() as usize, offset_of(o));
    match unsafe { *Object::aux(o.ptr()) } {
        TRACKING => (off <= len).then(|| len - off),
        n => (off + n as usize <= len).then_some(n as usize),
    }
}

/// A view (`class` `TypedArray` of kind `k`, or `DataView`) of `len`
/// elements of `b` from byte `offset` (`None`: tracking its length).
#[inline(always)]
pub(crate) fn make_view(
    vm: &mut Vm,
    class: Class,
    proto: Value,
    k: TypedKind,
    b: Obj,
    offset: usize,
    len: Option<usize>,
) -> Result<Fresh<'_>> {
    make_view_raw(vm, class, proto, k, b, offset, len).map(Fresh::new)
}

fn make_view_raw(
    vm: &mut Vm,
    class: Class,
    proto: Value,
    k: TypedKind,
    b: Obj,
    offset: usize,
    len: Option<usize>,
) -> Result<Value> {
    if class == Class::TypedArray {
        note_proto(vm, k as u8, proto);
    }
    // raw: only allocation and stores into it follow: nothing collects.
    let o = vm.mu().new_object_with(class, proto, 0).raw_obj();
    unsafe {
        // (A `DataView`'s `kind` is its inline capacity, as other objects'.)
        if class == Class::TypedArray {
            (*o.v().ptr()).kind = k as u8;
        }
        (*o.v().ptr()).elems.set(b.elems().cast::<u8>().add(offset).cast());
        (*o.v().ptr()).code.init(b.ptr().cast());
        *Object::aux(o.v().ptr()) = len.map_or(TRACKING, |n| n as u32);
        (*o.v().ptr()).elems_len =
            if class == Class::TypedArray { ta_length(o.v()) } else { view_byte_length(o.v()) }.unwrap_or(0) as u32;
        if is_immutable(b) {
            o.v().set_flags(o.v().flags() | IMMUTABLE_VIEW);
        }
    }
    // (A fixed-length view's length can't change: its buffer never
    // shrinks, so it stays in bounds. One longer than `i32::MAX` is
    // fixed-length, no resizable buffer being that long (`MAX_RESIZABLE`):
    // its length stays one compiled code can't box, or 0 once detached.)
    let long = class == Class::TypedArray && o.v().elems_len() > i32::MAX as u32;
    if long || len.is_none() && is_resizable(b) && crate::shared::is_shared(b) {
        unsafe { (*o.v().ptr()).flags |= RUNTIME_LENGTH };
        // (Compiled code that read a known typed array's length unchecked
        // dropped: see `jit`'s `Prop::Length`.)
        if !vm.checked_length_views {
            vm.checked_length_views = true;
            vm.bump_code_epoch();
        }
    }
    register(vm, b, object_value(o.v().ptr()))?;
    Ok(object_value(o.v().ptr()))
}

/// View `o`'s buffer's length read from its block if it tracks a
/// growable shared one's (flag `RUNTIME_LENGTH`): another agent may have
/// grown it (#156; see `shared`). (A view longer than `i32::MAX`, with
/// the flag too, reads the length its fixed-length buffer has.)
#[inline]
fn read_view_length(vm: &mut Vm, o: Obj) {
    // (Out of line: inlined, its catch-up's loop made each caller save
    // every register, 5% on an interpreted `ta.length`.)
    #[cold]
    #[inline(never)]
    fn read(vm: &mut Vm, o: Obj) {
        crate::shared::read_length(vm, buffer_of(o));
    }
    if o.flags() & RUNTIME_LENGTH != 0 {
        read(vm, o);
    }
}

/// Typed array `o`'s length as by [`ta_length`], of its record made
/// seq-cst (MakeTypedArrayWithBufferWitnessRecord(o, seq-cst)): where the
/// spec makes one so, the getters, ValidateTypedArray and the like.
#[inline]
pub(crate) fn ta_length_seq_cst(vm: &mut Vm, o: Obj) -> Option<usize> {
    read_view_length(vm, o);
    ta_length(o)
}

/// `DataView` `o`'s byte length as by [`view_byte_length`], of its record
/// made seq-cst (GetViewByteLength of
/// MakeDataViewWithBufferWitnessRecord(o, seq-cst)).
#[inline]
pub(crate) fn view_byte_length_seq_cst(vm: &mut Vm, o: Obj) -> Option<usize> {
    read_view_length(vm, o);
    view_byte_length(o)
}

/// A typed array of kind `k` gets prototype `proto`. Compiled code takes
/// a typed array's kind from its shape's prototype (`jit::typed_kind`),
/// so from the first that gets another kind's (`Reflect.construct`'s new
/// target, `Object.setPrototypeOf`) on it can't: compiled code is dropped
/// and checks the kind of each (`Vm::typed_protos_crossed`).
pub(crate) fn note_proto(vm: &mut Vm, k: u8, proto: Value) {
    // (And whether its `length` is %TypedArray%.prototype's getter's as
    // for any of its kind: see `Vm::typed_length_unusual`. A kind's
    // prototype not one yet is checked here, before its first typed
    // array makes it one; one is checked where code is compiled, and a
    // change to it moves the prototype epoch.)
    if !vm.typed_length_unusual {
        let usual =
            proto.is_cell() && vm.realms.is_empty() && as_object(proto) == (vm.typed_prototypes[k as usize]).ptr() && {
                let p = Obj::of(proto);
                let s = p.shape().live();
                p.flags() & crate::object::PROTOTYPE != 0
                    || !s.dictionary
                        && s.lookup(vm.a_length).is_none()
                        && s.proto == object_value(vm.typed_array_prototype)
            };
        if !usual {
            vm.typed_length_unusual();
        }
    }
    if vm.typed_protos_crossed || !proto.is_cell() {
        return;
    }
    let p = Obj::of(proto);
    if vm.typed_prototypes.iter().enumerate().any(|(i, &q)| q == p && i != k as usize) {
        vm.typed_protos_crossed = true;
        vm.bump_code_epoch();
    }
}

#[inline(always)]
fn new_view(vm: &mut Vm, k: TypedKind, b: Obj, offset: usize, len: Option<usize>) -> Result<Fresh<'_>> {
    let proto = object_value((vm.typed_prototypes[k as usize]).ptr());
    make_view(vm, Class::TypedArray, proto, k, b, offset, len)
}

fn this_buffer(this: Value, what: &str) -> Result<Obj> {
    if is_class(this, Class::ArrayBuffer) {
        Ok(Obj::of(this))
    } else {
        Err(Error::type_error(format!("ArrayBuffer.prototype.{what} called on an incompatible receiver")))
    }
}

/// `new ArrayBuffer(length, {maxByteLength})`.
fn array_buffer_ctor(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    if !vm.is_construct() {
        return Err(Error::type_error("Constructor ArrayBuffer requires 'new'"));
    }
    let n = to_index(vm, arg(&a, 0))?;
    let options = arg(&a, 1);
    let mut max = None;
    if is_object(options) {
        let a_max = vm.intern_name("maxByteLength");
        let sc_m = Scope::new(vm);
        let m = vm.get_atom_b(options, a_max)?.root(&sc_m);
        if !m.peek().is_undefined() {
            max = Some(to_index(vm, m.peek())?);
        }
    }
    if max.is_some_and(|m| n > m) {
        return Err(Error::range_error("ArrayBuffer length exceeds its maxByteLength"));
    }
    let c = vm.typed_constructors[TypedKind::ALL.len()];
    let proto = vm.take_new_target(c, object_value(vm.array_buffer_prototype))?;
    // raw: nothing collects before its last use.
    let o = new_buffer_max(vm, n, max)?.raw();
    vm.set_prototype_of(o.v(), proto);
    Ok(object_value(o.v().ptr()))
}

fn buffer_byte_length(_: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    // (A number: 2^31 bytes is no int32.)
    Ok(Value::number(unsafe { (*(this_buffer(this, "byteLength")?).ptr()).elems_len } as f64))
}

fn buffer_max_byte_length(_: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let b = this_buffer(this, "maxByteLength")?;
    let n = unsafe {
        if is_detached(b) {
            0
        } else if is_resizable(b) {
            *Object::aux(b.ptr())
        } else {
            b.elems_len()
        }
    };
    Ok(Value::number(n as f64))
}

fn buffer_resizable(_: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    Ok(Value::from_bool(is_resizable(this_buffer(this, "resizable")?)))
}

fn buffer_detached(_: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    Ok(Value::from_bool(is_detached(this_buffer(this, "detached")?)))
}

/// `buffer.resize(newLength)`: its bytes from there on zero.
fn buffer_resize(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let b = this_buffer(this, "resize")?;
    if !is_resizable(b) {
        return Err(Error::type_error("ArrayBuffer.prototype.resize: the buffer is not resizable"));
    }
    let n = to_index(vm, arg(&a, 0))?;
    if is_detached(b) {
        return Err(Error::type_error("ArrayBuffer.prototype.resize: the buffer is detached"));
    }
    if n > unsafe { *Object::aux(b.ptr()) } as usize {
        return Err(Error::range_error("ArrayBuffer.prototype.resize: beyond maxByteLength"));
    }
    unsafe {
        let old = b.elems_len() as usize;
        if n > old {
            #[expect(
                clippy::disallowed_methods,
                reason = "an ArrayBuffer's bytes, never shared: no other thread reads them"
            )]
            std::ptr::write_bytes(b.elems().cast::<u8>().add(old), 0, n - old);
        }
        b.set_elems_len(n as u32);
    }
    refresh_views(b);
    Ok(Value::UNDEFINED)
}

/// `buffer.slice(begin, end)`: a copy of those bytes, in a buffer of the
/// species.
fn buffer_slice(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let b = this_buffer(this, "slice")?;
    if is_detached(b) {
        return Err(Error::type_error("ArrayBuffer.prototype.slice: the buffer is detached"));
    }
    let len = b.elems_len() as usize;
    let first = relative(integer(vm, arg(&a, 0))?, len);
    let end = arg(&a, 1);
    let last = if end.is_undefined() { len } else { relative(integer(vm, end)?, len) };
    let n = last.saturating_sub(first);
    let default = object_value((vm.typed_constructors[TypedKind::ALL.len()]).ptr());
    let sc_c = Scope::new(vm);
    let c = species_constructor(vm, this, default)?.root(&sc_c);
    // (What follows runs no JS: the new buffer held raw.)
    // raw: checked where nothing collects (see below).
    let out = vm.fresh(|vm| crate::intrinsics::construct(vm, c.peek(), &[Value::number(n as f64)]))?.raw();
    if !is_class(out.v(), Class::ArrayBuffer) {
        return Err(Error::type_error("ArrayBuffer.prototype.slice: the species made no ArrayBuffer"));
    }
    let o = Obj::of(out.v());
    if is_detached(o) {
        return Err(Error::type_error("ArrayBuffer.prototype.slice: the new buffer is detached"));
    }
    if is_immutable(o) {
        return Err(Error::type_error("ArrayBuffer.prototype.slice: the new buffer is immutable"));
    }
    if o == b {
        return Err(Error::type_error("ArrayBuffer.prototype.slice: the species returned the same buffer"));
    }
    if (o.elems_len() as usize) < n {
        return Err(Error::type_error("ArrayBuffer.prototype.slice: the new buffer is too small"));
    }
    if is_detached(b) {
        return Err(Error::type_error("ArrayBuffer.prototype.slice: the buffer is detached"));
    }
    let current = b.elems_len() as usize;
    if first < current {
        let count = n.min(current - first);
        #[expect(
            clippy::disallowed_methods,
            reason = "an ArrayBuffer's bytes, never shared: no other thread reads them"
        )]
        unsafe {
            std::ptr::copy(b.elems().cast::<u8>().add(first), o.elems().cast::<u8>(), count)
        };
    }
    Ok(out.v())
}

/// `transfer(newLength)` (`fixed`: `transferToFixedLength`): a new buffer
/// with the bytes (resizable if this one is, unless `fixed`), this one
/// detached.
fn transfer_with(vm: &mut Vm, this: Value, a: &[Value], fixed: bool) -> Result<Value> {
    let b = this_buffer(this, if fixed { "transferToFixedLength" } else { "transfer" })?;
    let n = match arg(a, 0) {
        v if v.is_undefined() => (b.elems_len()) as usize,
        v => to_index(vm, v)?,
    };
    if is_detached(b) || is_immutable(b) {
        return Err(Error::type_error("ArrayBuffer.prototype.transfer: the buffer is detached or immutable"));
    }
    let max = (!fixed && is_resizable(b)).then(|| unsafe { *Object::aux(b.ptr()) } as usize);
    if max.is_some_and(|m| n > m) {
        return Err(Error::range_error("ArrayBuffer.prototype.transfer: beyond maxByteLength"));
    }
    let sc_out = Scope::new(vm);
    let out = new_buffer_max(vm, n, max)?.root(&sc_out);
    let count = n.min(b.elems_len() as usize);
    #[expect(clippy::disallowed_methods, reason = "a new buffer's bytes: no other thread reads them")]
    unsafe {
        std::ptr::copy_nonoverlapping(b.elems().cast::<u8>(), out.obj().elems().cast::<u8>(), count)
    };
    detach(vm, b)?;
    Ok(object_value(out.obj().ptr()))
}

/// `transferToImmutable(newLength)`: a new immutable buffer with the bytes
/// (zeros past them), this one detached.
fn buffer_transfer_immutable(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let b = this_buffer(this, "transferToImmutable")?;
    let n = match arg(&a, 0) {
        v if v.is_undefined() => (b.elems_len()) as usize,
        v => to_index(vm, v)?,
    };
    if is_detached(b) || is_immutable(b) {
        return Err(Error::type_error(
            "ArrayBuffer.prototype.transferToImmutable: the buffer is detached or immutable",
        ));
    }
    let sc_out = Scope::new(vm);
    let out = new_buffer_max(vm, n, None)?.root(&sc_out);
    let count = n.min(b.elems_len() as usize);
    #[expect(clippy::disallowed_methods, reason = "a new buffer's bytes: no other thread reads them")]
    unsafe {
        std::ptr::copy_nonoverlapping(b.elems().cast::<u8>(), out.obj().elems().cast::<u8>(), count)
    };
    detach(vm, b)?;
    make_immutable(vm, out.obj());
    Ok(object_value(out.obj().ptr()))
}

/// `sliceToImmutable(start, end)`: a new immutable buffer with those
/// bytes, the bounds from the length before their conversions (a
/// RangeError if it shrank below them since).
fn buffer_slice_immutable(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let b = this_buffer(this, "sliceToImmutable")?;
    if is_detached(b) {
        return Err(Error::type_error("ArrayBuffer.prototype.sliceToImmutable: the buffer is detached"));
    }
    let len = b.elems_len() as usize;
    let first = relative(integer(vm, arg(&a, 0))?, len);
    let end = arg(&a, 1);
    let last = if end.is_undefined() { len } else { relative(integer(vm, end)?, len) };
    let n = last.saturating_sub(first);
    if is_detached(b) {
        return Err(Error::type_error("ArrayBuffer.prototype.sliceToImmutable: the buffer is detached"));
    }
    if first + n > b.elems_len() as usize {
        return Err(Error::range_error("ArrayBuffer.prototype.sliceToImmutable: the buffer shrank"));
    }
    // raw: nothing collects before its last use.
    let out = new_buffer_max(vm, n, None)?.raw();
    #[expect(clippy::disallowed_methods, reason = "a new buffer's bytes: no other thread reads them")]
    unsafe {
        std::ptr::copy_nonoverlapping(b.elems().cast::<u8>().add(first), out.v().elems().cast::<u8>(), n)
    };
    make_immutable(vm, out.v());
    Ok(object_value(out.v().ptr()))
}

fn buffer_immutable(_: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    Ok(Value::from_bool(is_immutable(this_buffer(this, "immutable")?)))
}

fn buffer_transfer(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    transfer_with(vm, this, &a, false)
}

fn buffer_transfer_fixed(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    transfer_with(vm, this, &a, true)
}

/// `ArrayBuffer.isView(v)`: a typed array or a `DataView`.
fn buffer_is_view(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let v = arg(&a, 0);
    Ok(Value::from_bool(is_class(v, Class::TypedArray) || is_class(v, Class::DataView)))
}

// ---- Typed arrays ----

pub(crate) fn kind_of(o: Obj) -> TypedKind {
    TypedKind::from_u8(o.kind())
}

fn this_typed(this: Value) -> Result<Obj> {
    if is_class(this, Class::TypedArray) {
        Ok(Obj::of(this))
    } else {
        Err(Error::type_error("this is not a typed array."))
    }
}

/// `this` as a typed array, and its length of a record made seq-cst
/// (`None` if out of bounds): the getters', 23.2.3.
fn this_typed_seq_cst(vm: &mut Vm, this: Value) -> Result<(Obj, Option<usize>)> {
    let o = this_typed(this)?;
    Ok((o, ta_length_seq_cst(vm, o)))
}

/// ValidateTypedArray(v, seq-cst): `v` a typed array in bounds, and its
/// length.
fn validate(vm: &mut Vm, v: Value) -> Result<(Obj, usize)> {
    let o = this_typed(v)?;
    match ta_length_seq_cst(vm, o) {
        Some(n) => Ok((o, n)),
        None => Err(Error::type_error("Cannot perform this operation on a detached or out of bounds typed array")),
    }
}

/// `v` converted for an element of kind `k`: ToBigInt for a BigInt kind
/// (a BigInt), else ToNumber (a number).
#[inline(always)]
pub(crate) fn to_element(vm: &mut Vm, k: TypedKind, v: Value) -> Result<Fresh<'_>> {
    to_element_raw(vm, k, v).map(Fresh::new)
}

fn to_element_raw(vm: &mut Vm, k: TypedKind, v: Value) -> Result<Value> {
    if k.is_big() {
        if crate::bigint::is_bigint(v) {
            return Ok(v);
        }
        let b = crate::bigint::to_bigint(vm, v)?;
        return Ok(crate::bigint::new_bigint(vm, b));
    }
    if v.is_number() {
        return Ok(v);
    }
    Ok(Value::number(number(vm, v)?))
}

/// `o[i]` (`! Get`): its element, `undefined` past its length.
fn get(o: Obj, i: usize) -> Value {
    match ta_length(o) {
        Some(n) if i < n => unsafe { kind_of(o).load(o.elems().cast(), i) },
        _ => Value::UNDEFINED,
    }
}

/// Element `i` of `o` set to `v`, already converted, if within its length.
fn put(o: Obj, i: usize, v: Value) {
    if ta_length(o).is_some_and(|n| i < n) {
        unsafe { kind_of(o).store_value(o.elems().cast(), i, v) };
    }
}

/// `o[i] = v` (TypedArraySetElement): `v` converted, then stored if `i`
/// is within its length.
fn set(vm: &mut Vm, o: Obj, i: usize, v: Value) -> Result<()> {
    let v = to_element(vm, kind_of(o), v)?;
    put(o, i, v.peek());
    Ok(())
}

/// The numeric index property key `key` is (CanonicalNumericIndexString:
/// an array index, or a canonical numeric string), `None` for another.
fn numeric_index(vm: &Vm, key: crate::vm::Key) -> Option<f64> {
    match key {
        crate::vm::Key::Index(i) => Some(i as f64),
        crate::vm::Key::Name(a) => {
            let s = vm.atom_name(a);
            canonical_numeric(s).then(|| s.parse::<f64>().unwrap_or(f64::NAN))
        }
    }
}

/// IsValidIntegerIndex(`o`, `index`): `index` as an element of `o`'s (an
/// integer, not -0, within its length), if it is one.
fn valid_index(vm: &mut Vm, o: Obj, index: f64) -> Option<usize> {
    if index.fract() != 0.0 || index < 0.0 || index == 0.0 && index.is_sign_negative() {
        return None;
    }
    ta_length_seq_cst(vm, o).filter(|&n| index < n as f64).map(|_| index as usize)
}

/// TypedArray [[HasProperty]] (ES2025, sec-typedarray-hasproperty) at
/// typed array `o` for a numeric `key`: whether `o` has that element
/// (`None`: another key, an ordinary property).
pub(crate) fn element_has(vm: &mut Vm, o: Obj, key: crate::vm::Key) -> Option<bool> {
    let index = numeric_index(vm, key)?;
    Some(valid_index(vm, o, index).is_some())
}

/// TypedArray [[Get]] (ES2025, sec-typedarray-get) at typed array `o` for
/// a numeric `key`: its element, `undefined` if none (`None`: another
/// key).
pub(crate) fn element_get(vm: &mut Vm, o: Obj, key: crate::vm::Key) -> Option<Value> {
    let index = numeric_index(vm, key)?;
    Some(valid_index(vm, o, index).map_or(Value::UNDEFINED, |i| get(o, i)))
}

/// Whether [`element_set`] ends the store at typed array `o` (`Some`),
/// which finding out doesn't collect.
pub(crate) fn ends_set(vm: &mut Vm, o: Obj, key: crate::vm::Key, receiver: Value) -> bool {
    numeric_index(vm, key)
        .is_some_and(|i| receiver == object_value(o.ptr()) || is_immutable_view(o) || valid_index(vm, o, i).is_none())
}

/// TypedArray [[Set]] (ES2025, sec-typedarray-set) at typed array `o`,
/// reached by a [[Set]] of `key` for `receiver` (`o` itself, or an object
/// inheriting from it): `Some` its result where a numeric key ends the store at `o`
/// (`o`'s buffer immutable: false, whatever the receiver, as the
/// immutable ArrayBuffer proposal's step 1.b.ii has it;
/// `receiver` `o`: TypedArraySetElement, true; another receiver and an
/// index `o` doesn't have: true, nothing done), `None` to go on with
/// OrdinarySet (another key, or a valid index for another receiver).
pub(crate) fn element_set(vm: &mut Vm, o: Obj, key: crate::vm::Key, v: Value, receiver: Value) -> Result<Option<bool>> {
    let Some(index) = numeric_index(vm, key) else {
        return Ok(None);
    };
    // (An immutable buffer's element can't be set, nor a numeric key
    // reaching it from another receiver be stored there.)
    if is_immutable_view(o) {
        return Ok(Some(false));
    }
    if receiver == object_value(o.ptr()) {
        // (Converted first: the conversion may detach or shrink the buffer,
        // and collect: `o` rooted, read again after.)
        let sc = Scope::new(vm);
        let held = sc.root(object_value(o.ptr()));
        // take: stored once the length is read, which doesn't collect.
        let v = to_element(vm, kind_of(o), v)?.take();
        let o = held.obj();
        if let Some(i) = valid_index(vm, o, index) {
            put(o, i, v);
        }
        return Ok(Some(true));
    }
    Ok(valid_index(vm, o, index).is_none().then_some(true))
}

/// `o[at + i] = values[i]` for each (TypedArraySetElement): a number is
/// stored at once (nothing runs, so `o`'s length is as it was), another
/// value converted first.
fn set_all(vm: &mut Vm, o: Obj, at: usize, values: &[Value]) -> Result<()> {
    let k = kind_of(o);
    let mut len = ta_length(o).unwrap_or(0);
    for (i, &v) in values.iter().enumerate() {
        if v.is_number() && !k.is_big() {
            if at + i < len {
                unsafe { k.store_value(o.elems().cast(), at + i, v) };
            }
        } else {
            set(vm, o, at + i, v)?;
            len = ta_length(o).unwrap_or(0);
        }
    }
    Ok(())
}

/// `o[at + i] = src[i]` for `i` below `n`, each read (`Get`) then stored
/// (TypedArraySetElement): a plain array's number read in place and
/// stored at once, while it is one (a conversion may run code).
fn set_from(vm: &mut Vm, o: Obj, at: usize, src: Value, n: usize) -> Result<()> {
    let k = kind_of(o);
    let s = Obj::of(src);
    let plain =
        |s: Obj| s.class() == Class::Array && s.flags() & !(crate::object::EXTERNAL | crate::object::PROTOTYPE) == 0;
    let mut direct = !k.is_big() && plain(s);
    let mut len = ta_length(o).unwrap_or(0);
    for i in 0..n {
        if direct && i < s.elems_len() as usize {
            let v = s.elem(i);
            if v.is_number() {
                if at + i < len {
                    unsafe { k.store_value(o.elems().cast(), at + i, v) };
                }
                continue;
            }
        }
        // take: given at once to the next call.
        let v = vm.get_keyed_b(src, Value::number(i as f64))?.take();
        set(vm, o, at + i, v)?;
        direct = !k.is_big() && plain(s);
        len = ta_length(o).unwrap_or(0);
    }
    Ok(())
}

/// Elements `s..e` of `o` (within its length, `s < e`) set to `v`, already
/// converted: the first stored, its bytes then copied over the rest.
fn fill_range(o: Obj, s: usize, e: usize, v: Value) {
    let k = kind_of(o);
    unsafe {
        let p = o.elems().cast::<u8>();
        k.store_value(p, s, v);
        if shares(o) {
            (s + 1..e).for_each(|i| k.store_value(p, i, v));
            return;
        }
        let (size, base) = (k.size(), p.add(s * k.size()));
        let total = (e - s) * size;
        if size == 1 {
            #[expect(
                clippy::disallowed_methods,
                reason = "an unshared buffer's bytes (a shared one's are handled above): no other thread reads them"
            )]
            std::ptr::write_bytes(base, *base, total);
            return;
        }
        let mut done = size;
        while done < total {
            let n = done.min(total - done);
            #[expect(
                clippy::disallowed_methods,
                reason = "an unshared buffer's bytes (a shared one's are handled above): no other thread reads them"
            )]
            std::ptr::copy_nonoverlapping(base, base.add(done), n);
            done += n;
        }
    }
}

/// The first of `o`'s elements `lo..hi` (within its length; the last, if
/// `back`) equal to `x`: strictly, or as SameValueZero (`zero`: a NaN
/// finds a NaN). The elements are compared as they are stored where
/// that tells: an integer kind's against `x`'s bytes of that kind.
fn find(o: Obj, lo: usize, hi: usize, x: Value, back: bool, zero: bool) -> Option<usize> {
    fn first(lo: usize, hi: usize, back: bool, f: impl Fn(usize) -> bool) -> Option<usize> {
        if back { (lo..hi).rev().find(|&i| f(i)) } else { (lo..hi).find(|&i| f(i)) }
    }
    use crate::racy::load;
    let k = kind_of(o);
    let p = o.elems().cast::<u8>().cast_const();
    if k.is_big() {
        if !crate::bigint::is_bigint(x) {
            return None;
        }
        return first(lo, hi, back, |i| crate::interp::strict_equals(unsafe { k.load(p, i) }, x));
    }
    if !x.is_number() {
        return None;
    }
    let d = x.to_number();
    unsafe {
        match k {
            TypedKind::F32 | TypedKind::F64 | TypedKind::F16 if d.is_nan() => {
                if !zero {
                    return None;
                }
                first(lo, hi, back, |i| k.load(p, i).to_number().is_nan())
            }
            TypedKind::F64 => first(lo, hi, back, |i| f64::from_bits(load::<8>(p.add(i * 8))) == d),
            TypedKind::F32 => first(lo, hi, back, |i| f32::from_bits(load::<4>(p.add(i * 4)) as u32) as f64 == d),
            TypedKind::F16 => first(lo, hi, back, |i| k.load(p, i).to_number() == d),
            _ => {
                // An integer kind's: `d` stored as one, if that is `d`.
                let mut word = 0u64;
                let w = (&raw mut word).cast::<u8>();
                k.store(w, 0, d);
                if k.load(w, 0).to_number() != d {
                    return None;
                }
                match k.size() {
                    1 => {
                        let b = load::<1>(w);
                        first(lo, hi, back, |i| load::<1>(p.add(i)) == b)
                    }
                    2 => {
                        let b = load::<2>(w);
                        first(lo, hi, back, |i| load::<2>(p.add(i * 2)) == b)
                    }
                    _ => {
                        let b = load::<4>(w);
                        first(lo, hi, back, |i| load::<4>(p.add(i * 4)) == b)
                    }
                }
            }
        }
    }
}

/// The intrinsic constructor of kind `k`.
fn constructor_of(vm: &mut Vm, k: TypedKind) -> Result<Value> {
    Ok(object_value((vm.typed_constructors[k as usize]).ptr()))
}

/// TypedArrayCreateFromConstructor(c, args): a typed array in bounds
/// (with `n`, at least that long).
#[inline(always)]
fn create_from<'a>(vm: &'a mut Vm, c: Value, args: &[Value], n: Option<usize>) -> Result<Fresh<'a, Obj>> {
    create_from_raw(vm, c, args, n).map(Fresh::new)
}

fn create_from_raw(vm: &mut Vm, c: Value, args: &[Value], n: Option<usize>) -> Result<Obj> {
    // raw: validated where nothing collects, then returned.
    let out = vm.fresh(|vm| crate::intrinsics::construct(vm, c, args))?.raw();
    // (Validated where nothing collects.)
    let (o, len) = validate(vm, out.v())?;
    // (With `n`, the caller writes into it.)
    if n.is_some() {
        writable_view(o)?;
    }
    if n.is_some_and(|n| len < n) {
        return Err(Error::type_error("The typed array constructor made too short a typed array"));
    }
    Ok(o)
}

/// TypedArraySpeciesCreate(exemplar, args).
#[inline(always)]
fn species_create<'a>(vm: &'a mut Vm, exemplar: Obj, args: &[Value], n: Option<usize>) -> Result<Fresh<'a, Obj>> {
    species_create_raw(vm, exemplar, args, n).map(Fresh::new)
}

fn species_create_raw(vm: &mut Vm, exemplar: Obj, args: &[Value], n: Option<usize>) -> Result<Obj> {
    let k = kind_of(exemplar);
    let default = constructor_of(vm, k)?;
    let sc_c = Scope::new(vm);
    let c = species_constructor(vm, object_value(exemplar.ptr()), default)?.root(&sc_c);
    // take: checked, then returned.
    let o = create_from(vm, c.peek(), args, n)?.take();
    if kind_of(o).is_big() != k.is_big() {
        return Err(Error::type_error("The species typed array's content type differs"));
    }
    Ok(o)
}

/// TypedArrayCreateSameType(exemplar, n).
fn create_same(vm: &mut Vm, exemplar: Obj, n: usize) -> Result<Fresh<'_, Obj>> {
    let c = constructor_of(vm, kind_of(exemplar))?;
    create_from(vm, c, &[Value::number(n as f64)], Some(n))
}

/// A new typed array of kind `k`, `n` zero elements.
#[inline(always)]
pub(crate) fn allocate(vm: &mut Vm, k: TypedKind, n: usize) -> Result<Fresh<'_>> {
    allocate_raw(vm, k, n).map(Fresh::new)
}

fn allocate_raw(vm: &mut Vm, k: TypedKind, n: usize) -> Result<Value> {
    if n.checked_mul(k.size()).is_none_or(|b| b > MAX_BYTES) {
        return Err(Error::range_error(format!("Invalid typed array length: {n}")));
    }
    let b = new_buffer(vm, n * k.size());
    new_view(vm, k, b, 0, Some(n)).map(Fresh::take)
}

/// `new X(length)`, `new X(typedArray)`, `new X(buffer, byteOffset,
/// length)`, or `new X(object)` (iterable, or array-like).
fn typed_ctor<const K: usize>(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let k = TypedKind::ALL[K];
    if !vm.is_construct() {
        return Err(Error::type_error(format!("Constructor {} requires 'new'", k.name())));
    }
    let first = arg(&a, 0);
    if !is_object(first) {
        let n = to_index(vm, first)?;
        return allocate(vm, k, n).map(Fresh::take);
    }
    let fo = Obj::of(first);
    match fo.class() {
        Class::TypedArray => {
            let Some(n) = ta_length_seq_cst(vm, fo) else {
                return Err(Error::type_error("Cannot construct from a detached or out of bounds typed array"));
            };
            let sk = kind_of(fo);
            if sk.is_big() != k.is_big() {
                return Err(Error::type_error(format!(
                    "Cannot mix BigInt and other types: {} from {}",
                    k.name(),
                    sk.name()
                )));
            }
            let out = allocate(vm, k, n)?;
            let o = Obj::of(out.peek());
            if sk == k {
                // (Its bytes, as they are.)
                let (from, to) = (fo.elems().cast::<u8>(), o.elems().cast::<u8>());
                unsafe { crate::racy::copy_if(shares(fo), from, to, n * k.size()) };
                return Ok(out.peek());
            }
            // (Converted and stored where nothing collects.)
            for i in 0..n {
                let v = unsafe { sk.load(fo.elems().cast(), i) };
                unsafe { k.store_value(o.elems().cast(), i, v) };
            }
            Ok(out.peek())
        }
        Class::ArrayBuffer | Class::SharedArrayBuffer => {
            let offset = to_index(vm, arg(&a, 1))?;
            if offset % k.size() != 0 {
                return Err(Error::range_error(format!(
                    "start offset of {} should be a multiple of {}",
                    k.name(),
                    k.size()
                )));
            }
            let length = arg(&a, 2);
            let n = if length.is_undefined() { None } else { Some(to_index(vm, length)?) };
            on_buffer(vm, k, fo, offset, n).map(Fresh::take)
        }
        _ => {
            let a_iter = vm.a_sym_iterator;
            let sc_m = Scope::new(vm);
            let m = vm.get_atom_b(first, a_iter)?.root(&sc_m);
            if !m.peek().is_undefined() && !m.peek().is_null() {
                if !is_callable(m.peek()) {
                    return Err(Error::type_error(format!("{} is not a function", crate::vm::shown(m.peek()))));
                }
                // (`iterate_with`'s values in `vm.handles`, the `Vec`'s copies
                // valid in this handle scope, where no cell moves.)
                return vm.handle_scope(|vm| {
                    // take: its values in vm.handles (iterate_with's).
                    let values = iterate_with(vm, first, m.peek())?.take();
                    let sc = Scope::new(vm);
                    let out = allocate(vm, k, values.len())?.root(&sc).v();
                    set_all(vm, Obj::of(out), 0, &values)?;
                    Ok(out)
                });
            }
            let n = vm.length_of_b(first)? as usize;
            let sc = Scope::new(vm);
            let out = allocate(vm, k, n)?.root(&sc).v();
            set_from(vm, Obj::of(out), 0, first, n)?;
            Ok(out)
        }
    }
}

/// A typed array of kind `k` on buffer `b` from byte `offset` (a multiple
/// of the element size), `n` elements (`None`: the rest, or tracking a
/// resizable buffer's length): InitializeTypedArrayFromArrayBuffer's
/// checks once its arguments are converted.
#[inline(always)]
fn on_buffer(vm: &mut Vm, k: TypedKind, b: Obj, offset: usize, n: Option<usize>) -> Result<Fresh<'_>> {
    on_buffer_raw(vm, k, b, offset, n).map(Fresh::new)
}

fn on_buffer_raw(vm: &mut Vm, k: TypedKind, b: Obj, offset: usize, n: Option<usize>) -> Result<Value> {
    let size = k.size();
    if is_detached(b) {
        return Err(Error::type_error("Cannot construct a typed array on a detached ArrayBuffer"));
    }
    // (ArrayBufferByteLength(b, seq-cst): a shared one's from its block.)
    let bytes = crate::shared::read_length(vm, b);
    let len = match n {
        None if is_resizable(b) => {
            if offset > bytes {
                return Err(Error::range_error(format!("Start offset {offset} is outside the bounds of the buffer")));
            }
            None
        }
        None => {
            if !bytes.is_multiple_of(size) || offset > bytes {
                return Err(Error::range_error(format!(
                    "Invalid typed array length: byte length of {} should be a multiple of {size}",
                    k.name()
                )));
            }
            Some((bytes - offset) / size)
        }
        Some(n) => {
            if offset + n * size > bytes {
                return Err(Error::range_error(format!("Invalid typed array length: {n}")));
            }
            Some(n)
        }
    };
    new_view(vm, k, b, offset, len).map(Fresh::take)
}

/// The values of iterating `v` with its `@@iterator` method `m` (rooted
/// in `Vm::handles`: the caller's in a handle scope).
#[inline(always)]
fn iterate_with(vm: &mut Vm, v: Value, m: Value) -> Result<Fresh<'_, Vec<Value>>> {
    iterate_with_raw(vm, v, m).map(Fresh::new)
}

fn iterate_with_raw(vm: &mut Vm, v: Value, m: Value) -> Result<Vec<Value>> {
    // (An array or a typed array the builtins iterate: its elements.)
    if let Some(values) = crate::symbol::dense_values(vm, v, m) {
        vm.handles.extend_from_slice(&values);
        return Ok(values);
    }
    // (Pushed into `vm.handles`, the caller's handle scope's: the values
    // outlive this function, read from the `Vec` while no cell moves.)
    // (No Scope here: its end would drop them.)
    // take: pushed to vm.handles after the check.
    let it = vm.call_b(m, v, &[])?.take();
    if !is_object(it) {
        return Err(Error::type_error("Result of the Symbol.iterator method is not an object"));
    }
    vm.handles.push(it);
    let a_next = vm.intern_name("next");
    // take: pushed to vm.handles on the next line.
    let next = vm.get_atom_b(it, a_next)?.take();
    vm.handles.push(next);
    let mut out = Vec::new();
    while let Some(x) = vm.step_b(it, next)?.take() {
        vm.handles.push(x);
        out.push(x);
    }
    Ok(out)
}

/// `%TypedArray%` itself: not to be called or constructed.
fn typed_array_abstract(_: &mut Vm, _: Value, _: Args<'_>) -> Result<Value> {
    Err(Error::type_error("Abstract class TypedArray not directly constructable"))
}

/// `TA.from(source, mapFn, thisArg)`.
fn typed_from(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    if !crate::intrinsics::is_constructor(this) {
        return Err(Error::type_error("TypedArray.from: this is not a constructor"));
    }
    let (source, f, this_arg) = (arg(&a, 0), arg(&a, 1), arg(&a, 2));
    if !f.is_undefined() && !is_callable(f) {
        return Err(Error::type_error("TypedArray.from: the mapping function is not callable"));
    }
    let a_iter = vm.a_sym_iterator;
    let sc_m = Scope::new(vm);
    let m = vm.get_atom_b(source, a_iter)?.root(&sc_m);
    // (`iterate_with`'s values in `vm.handles`, the `Vec`'s copies valid in
    // this handle scope, where no cell moves.)
    vm.handle_scope(|vm| {
        let (values, src) = if !m.peek().is_undefined() && !m.peek().is_null() {
            if !is_callable(m.peek()) {
                return Err(Error::type_error(format!("{} is not a function", crate::vm::shown(m.peek()))));
            }
            (Some(iterate_with(vm, source, m.peek())?.take()), Value::UNDEFINED)
        } else {
            // (A wrapper held across getters: rooted in the handle scope.)
            // take: pushed to vm.handles on the next line.
            let w = vm.to_object_b(source)?.take();
            vm.handles.push(w);
            (None, w)
        };
        // (After `iterate_with`'s values, pushed into the handle scope: its
        // end would drop them.)
        let sc = Scope::new(vm);
        let n = match &values {
            Some(v) => v.len(),
            None => vm.length_of(src)? as usize,
        };
        let o = Obj::of(create_from(vm, this, &[Value::number(n as f64)], Some(n))?.root(&sc).v());
        // (`Set(o, i, v, true)` of a typed array's index is
        // TypedArraySetElement.)
        if let (Some(v), true) = (&values, f.is_undefined()) {
            set_all(vm, o, 0, v)?;
            return Ok(object_value(o.ptr()));
        }
        for i in 0..n {
            let v = match &values {
                Some(v) => v[i],
                None => vm.get_keyed_b(src, Value::number(i as f64))?.take(),
            };
            let v = if f.is_undefined() { v } else { vm.call_b(f, this_arg, &[v, Value::number(i as f64)])?.take() };
            vm.set_keyed(object_value(o.ptr()), Value::number(i as f64), v)?;
        }
        Ok(object_value(o.ptr()))
    })
}

/// `TA.of(...items)`.
fn typed_of(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    if !crate::intrinsics::is_constructor(this) {
        return Err(Error::type_error("TypedArray.of: this is not a constructor"));
    }
    // (Held across the values' conversions: rooted.)
    let sc = Scope::new(vm);
    let o = create_from(vm, this, &[Value::number(a.len() as f64)], Some(a.len()))?.root(&sc).v();
    for (i, &v) in a.iter().enumerate() {
        vm.set_keyed(o, Value::number(i as f64), v)?;
    }
    Ok(o)
}

fn typed_buffer(_: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    Ok(object_value((buffer_of(this_typed(this)?)).ptr()))
}

fn typed_byte_length(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let (o, len) = this_typed_seq_cst(vm, this)?;
    Ok(Value::number((len.unwrap_or(0) * kind_of(o).size()) as f64))
}

fn typed_byte_offset(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let (o, len) = this_typed_seq_cst(vm, this)?;
    Ok(Value::number(if len.is_some() { offset_of(o) as f64 } else { 0.0 }))
}

fn typed_length_getter(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    Ok(Value::number(this_typed_seq_cst(vm, this)?.1.unwrap_or(0) as f64))
}

/// Whether `v` is `get %TypedArray%.prototype.length` (any realm's): for a
/// typed array receiver, its length (0 if detached or out of bounds).
pub(crate) fn is_length_getter(v: Value) -> bool {
    v.is_cell() && {
        let o = Obj::of(v);
        o.class() == Class::Native
            && !o.code().is_null()
            && o.code().live().native.is_some_and(|g| g as usize == (typed_length_getter as NativeFn) as usize)
    }
}

/// `get %TypedArray%.prototype[Symbol.toStringTag]`: the kind's name.
pub(crate) fn typed_to_string_tag(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    if !is_class(this, Class::TypedArray) {
        return Ok(Value::UNDEFINED);
    }
    Ok(str_value(vm, kind_of(Obj::of(this)).name()))
}

/// The callback argument, checked callable.
fn callback(a: &[Value], what: &str) -> Result<Value> {
    let f = arg(a, 0);
    if !is_callable(f) {
        return Err(Error::type_error(format!(
            "{} is not a function (%TypedArray%.prototype.{what})",
            crate::vm::shown(f)
        )));
    }
    Ok(f)
}

fn typed_at(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let (o, len) = validate(vm, this)?;
    let r = integer(vm, arg(&a, 0))?;
    let k = if r >= 0.0 { r } else { len as f64 + r };
    if k < 0.0 || k >= len as f64 {
        return Ok(Value::UNDEFINED);
    }
    Ok(get(o, k as usize))
}

fn typed_copy_within(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let (o, len) = validate(vm, this)?;
    writable_view(o)?;
    let to = relative(integer(vm, arg(&a, 0))?, len);
    let from = relative(integer(vm, arg(&a, 1))?, len);
    let end = arg(&a, 2);
    let last = if end.is_undefined() { len } else { relative(integer(vm, end)?, len) };
    let count = (last as isize - from as isize).min(len as isize - to as isize);
    if count > 0 {
        let Some(len) = ta_length(o) else {
            return Err(Error::type_error("Cannot perform copyWithin on a detached or out of bounds typed array"));
        };
        let size = kind_of(o).size();
        let limit = len * size;
        let (to, from) = (to * size, from * size);
        let n = (count as usize * size).min(limit.saturating_sub(from)).min(limit.saturating_sub(to));
        if n > 0 {
            unsafe {
                let base = o.elems().cast::<u8>();
                crate::racy::copy_if(shares(o), base.add(from), base.add(to), n);
            }
        }
    }
    Ok(this)
}

/// `every`'s, `some`'s and the `find`s' loop: `f(value, index, o)` for each
/// index from the start (`back`: the end), until `stop` of its result.
fn search(vm: &mut Vm, this: Value, a: &[Value], what: &str, back: bool, stop: bool) -> Result<Option<(usize, Value)>> {
    let (o, len) = validate(vm, this)?;
    let f = callback(a, what)?;
    let this_arg = arg(a, 1);
    for j in 0..len {
        let i = if back { len - 1 - j } else { j };
        // (`v`, a BigInt maybe new, the callback's argument: on the VM
        // stack while it runs, nothing collecting after.)
        let v = get(o, i);
        let r = vm.call_b(f, this_arg, &[v, Value::number(i as f64), this])?;
        if to_boolean(r.peek()) == stop {
            return Ok(Some((i, v)));
        }
    }
    Ok(None)
}

fn typed_every(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    Ok(Value::from_bool(search(vm, this, &a, "every", false, false)?.is_none()))
}

fn typed_some(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    Ok(Value::from_bool(search(vm, this, &a, "some", false, true)?.is_some()))
}

fn typed_find(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    Ok(search(vm, this, &a, "find", false, true)?.map_or(Value::UNDEFINED, |(_, v)| v))
}

fn typed_find_index(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    Ok(Value::number(search(vm, this, &a, "findIndex", false, true)?.map_or(-1.0, |(i, _)| i as f64)))
}

fn typed_find_last(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    Ok(search(vm, this, &a, "findLast", true, true)?.map_or(Value::UNDEFINED, |(_, v)| v))
}

fn typed_find_last_index(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    Ok(Value::number(search(vm, this, &a, "findLastIndex", true, true)?.map_or(-1.0, |(i, _)| i as f64)))
}

fn typed_for_each(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let (o, len) = validate(vm, this)?;
    let f = callback(&a, "forEach")?;
    let this_arg = arg(&a, 1);
    for i in 0..len {
        let v = get(o, i);
        vm.call_b(f, this_arg, &[v, Value::number(i as f64), this])?.take();
    }
    Ok(Value::UNDEFINED)
}

fn typed_fill(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let (o, len) = validate(vm, this)?;
    writable_view(o)?;
    // (A BigInt held across the conversions: rooted.)
    let sc = Scope::new(vm);
    let v = to_element(vm, kind_of(o), arg(&a, 0))?.root(&sc);
    let s = relative(integer(vm, arg(&a, 1))?, len);
    let end = arg(&a, 2);
    let e = if end.is_undefined() { len } else { relative(integer(vm, end)?, len) };
    let v = v.v();
    let Some(len) = ta_length(o) else {
        return Err(Error::type_error("Cannot perform fill on a detached or out of bounds typed array"));
    };
    let e = e.min(len);
    if s < e {
        fill_range(o, s, e, v);
    }
    Ok(this)
}

fn typed_filter(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let (o, len) = validate(vm, this)?;
    let f = callback(&a, "filter")?;
    let this_arg = arg(&a, 1);
    vm.handle_scope(|vm| {
        let mut kept = Vec::new();
        for i in 0..len {
            let v = get(o, i);
            vm.handles.push(v);
            if to_boolean(vm.call_b(f, this_arg, &[v, Value::number(i as f64), this])?.take()) {
                kept.push(v);
            }
        }
        let sc = Scope::new(vm);
        let out = Obj::of(species_create(vm, o, &[Value::number(kept.len() as f64)], Some(kept.len()))?.root(&sc).v());
        for (i, &v) in kept.iter().enumerate() {
            set(vm, out, i, v)?;
        }
        Ok(object_value(out.ptr()))
    })
}

/// `includes`' and `indexOf`'s start: `fromIndex` relative to `len`
/// (`None`: past the end).
fn from_index(vm: &mut Vm, v: Value, len: usize) -> Result<Option<usize>> {
    let n = integer(vm, v)?;
    if n == f64::INFINITY {
        return Ok(None);
    }
    let k = if n >= 0.0 { n } else { (len as f64 + n).max(0.0) };
    Ok((k < len as f64).then_some(k as usize))
}

fn typed_includes(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let (o, len) = validate(vm, this)?;
    if len == 0 {
        return Ok(Value::FALSE);
    }
    let Some(start) = from_index(vm, arg(&a, 1), len)? else { return Ok(Value::FALSE) };
    let x = arg(&a, 0);
    // (An element past its length now, the conversion having run code,
    // is undefined.)
    let now = ta_length(o).unwrap_or(0).min(len);
    Ok(Value::from_bool(find(o, start.min(now), now, x, false, true).is_some() || x.is_undefined() && now < len))
}

fn typed_index_of(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let (o, len) = validate(vm, this)?;
    if len == 0 {
        return Ok(Value::from_i32(-1));
    }
    let Some(start) = from_index(vm, arg(&a, 1), len)? else { return Ok(Value::from_i32(-1)) };
    let x = arg(&a, 0);
    let n = ta_length(o).unwrap_or(0).min(len);
    let found = find(o, start.min(n), n, x, false, false);
    Ok(Value::number(found.map_or(-1.0, |i| i as f64)))
}

fn typed_last_index_of(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let (o, len) = validate(vm, this)?;
    if len == 0 {
        return Ok(Value::from_i32(-1));
    }
    let n = if a.len() > 1 { integer(vm, a[1])? } else { len as f64 - 1.0 };
    if n == f64::NEG_INFINITY {
        return Ok(Value::from_i32(-1));
    }
    let k = if n >= 0.0 { n.min(len as f64 - 1.0) } else { len as f64 + n };
    if k < 0.0 {
        return Ok(Value::from_i32(-1));
    }
    let x = arg(&a, 0);
    let now = ta_length(o).unwrap_or(0);
    let found = find(o, 0, (k as usize + 1).min(now), x, true, false);
    Ok(Value::number(found.map_or(-1.0, |i| i as f64)))
}

pub(crate) fn typed_join(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let (o, len) = validate(vm, this)?;
    let sep: Vec<u16> = match arg(&a, 0) {
        s if s.is_undefined() => vec![b',' as u16],
        s => {
            let s = vm.to_string_b(s)?;
            // (Its separators alone past the longest string: thrown before
            // a long one is read, as `Array.prototype.join` does.)
            let n = crate::vm::string_len(s.peek()).unwrap_or(0);
            if len > 1 && (len - 1) as f64 * n as f64 > crate::vm::MAX_STRING_LEN as f64 {
                return Err(Error::range_error("Invalid string length"));
            }
            string_units(s.peek()).unwrap_or(&[]).to_vec()
        }
    };
    let mut out = Vec::new();
    for i in 0..len {
        if i > 0 {
            out.extend_from_slice(&sep);
        }
        let v = get(o, i);
        if !v.is_undefined() {
            out.extend(crate::vm::display_raw(v).encode_utf16());
        }
        crate::vm::check_string_len(out.len())?;
    }
    vm.try_new_string(&out)
}

fn typed_map(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let (o, len) = validate(vm, this)?;
    let f = callback(&a, "map")?;
    let this_arg = arg(&a, 1);
    let sc = Scope::new(vm);
    let out = species_create(vm, o, &[Value::number(len as f64)], Some(len))?.root(&sc).v();
    for i in 0..len {
        let v = get(o, i);
        // take: given at once to the next call.
        let r = vm.call_b(f, this_arg, &[v, Value::number(i as f64), this])?.take();
        vm.set_keyed(out, Value::number(i as f64), r)?;
    }
    Ok(out)
}

/// `reduce` (`back`: `reduceRight`).
fn reduce(vm: &mut Vm, this: Value, a: &[Value], back: bool) -> Result<Value> {
    let (o, len) = validate(vm, this)?;
    let f = callback(a, if back { "reduceRight" } else { "reduce" })?;
    let mut order: Box<dyn Iterator<Item = usize>> = if back { Box::new((0..len).rev()) } else { Box::new(0..len) };
    let mut acc = if a.len() >= 2 {
        a[1]
    } else {
        match order.next() {
            Some(i) => get(o, i),
            None => return Err(Error::type_error("Reduce of empty array with no initial value")),
        }
    };
    for i in order {
        let v = get(o, i);
        acc = vm.call_b(f, Value::UNDEFINED, &[acc, v, Value::number(i as f64), this])?.take();
    }
    Ok(acc)
}

fn typed_reduce(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    reduce(vm, this, &a, false)
}

fn typed_reduce_right(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    reduce(vm, this, &a, true)
}

fn typed_reverse(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let (o, len) = validate(vm, this)?;
    writable_view(o)?;
    if shares(o) {
        for i in 0..len / 2 {
            let (x, y) = (get(o, i), get(o, len - 1 - i));
            put(o, i, y);
            put(o, len - 1 - i, x);
        }
        return Ok(this);
    }
    let size = kind_of(o).size();
    unsafe {
        let p = o.elems().cast::<u8>();
        if size == 1 {
            #[expect(
                clippy::disallowed_methods,
                reason = "an unshared buffer's bytes (a shared one's are handled above): no other thread reads them"
            )]
            std::slice::from_raw_parts_mut(p, len).reverse();
        } else {
            for i in 0..len / 2 {
                std::ptr::swap_nonoverlapping(p.add(i * size), p.add((len - 1 - i) * size), size);
            }
        }
    }
    Ok(this)
}

/// `t.set(source, offset)`: `source`'s elements (a typed array's, or an
/// array-like's) stored from `offset` on.
fn typed_set(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let o = this_typed(this)?;
    writable_view(o)?;
    let offset = integer(vm, arg(&a, 1))?;
    if offset < 0.0 {
        return Err(Error::range_error("offset is out of bounds"));
    }
    let Some(len) = ta_length_seq_cst(vm, o) else {
        return Err(Error::type_error("Cannot perform set on a detached or out of bounds typed array"));
    };
    let src = arg(&a, 0);
    let k = kind_of(o);
    if is_class(src, Class::TypedArray) {
        let s = Obj::of(src);
        let Some(n) = ta_length_seq_cst(vm, s) else {
            return Err(Error::type_error("Cannot set from a detached or out of bounds typed array"));
        };
        if offset == f64::INFINITY || n as f64 + offset > len as f64 {
            return Err(Error::range_error("offset is out of bounds"));
        }
        let sk = kind_of(s);
        if sk.is_big() != k.is_big() {
            return Err(Error::type_error("Cannot mix BigInt and other types"));
        }
        let offset = offset as usize;
        if sk == k {
            let (from, to) = unsafe { (s.elems().cast::<u8>(), o.elems().cast::<u8>().add(offset * k.size())) };
            unsafe { crate::racy::copy_if(shares(s) || shares(o), from, to, n * k.size()) };
            return Ok(Value::UNDEFINED);
        }
        // (Each converted in place where the two don't share bytes.)
        let (from, to) = (s.elems() as usize, o.elems() as usize + offset * k.size());
        if !k.is_big() && (from + n * sk.size() <= to || to + n * k.size() <= from) {
            for i in 0..n {
                unsafe { k.store_value(o.elems().cast(), offset + i, sk.load(s.elems().cast(), i)) };
            }
            return Ok(Value::UNDEFINED);
        }
        // (Read them all first: the source may share the bytes.)
        return vm.handle_scope(|vm| {
            let values: Vec<Value> = (0..n).map(|i| unsafe { sk.load(s.elems().cast(), i) }).collect();
            if sk.is_big() {
                vm.handles.extend_from_slice(&values);
            }
            for (i, v) in values.into_iter().enumerate() {
                unsafe { k.store_value(o.elems().cast(), offset + i, v) };
            }
            Ok(Value::UNDEFINED)
        });
    }
    // (A wrapper held across getters: rooted.)
    let sc = Scope::new(vm);
    let src = vm.to_object_b(src)?.root(&sc).v();
    let n = vm.length_of_b(src)?;
    if offset == f64::INFINITY || n + offset > len as f64 {
        return Err(Error::range_error("offset is out of bounds"));
    }
    set_from(vm, o, offset as usize, src, n as usize)?;
    Ok(Value::UNDEFINED)
}

fn typed_slice(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let (o, len) = validate(vm, this)?;
    let s = relative(integer(vm, arg(&a, 0))?, len);
    let end = arg(&a, 1);
    let e = if end.is_undefined() { len } else { relative(integer(vm, end)?, len) };
    let count = e.saturating_sub(s);
    let sc = Scope::new(vm);
    let out = Obj::of(species_create(vm, o, &[Value::number(count as f64)], Some(count))?.root(&sc).v());
    if count > 0 {
        let Some(len) = ta_length(o) else {
            return Err(Error::type_error("Cannot perform slice on a detached or out of bounds typed array"));
        };
        let e = e.min(len);
        let (k, ok) = (kind_of(o), kind_of(out));
        if k == ok {
            let size = k.size();
            let n = e.saturating_sub(s) * size;
            let room = ta_length(out).unwrap_or(0) * size;
            // (Byte by byte, first to last, as the spec has it: where `out`
            // views the same bytes, not as `memmove` would.)
            unsafe {
                let (from, to) = (o.elems().cast::<u8>().add(s * size), out.elems().cast::<u8>());
                for b in 0..n.min(room) {
                    crate::racy::store::<1>(to.add(b), crate::racy::load::<1>(from.add(b)));
                }
            }
        } else {
            for (n, i) in (s..e).enumerate() {
                let v = get(o, i);
                set(vm, out, n, v)?;
            }
        }
    }
    Ok(object_value(out.ptr()))
}

/// Sort `values`, numbers or BigInts, (stably) by `cmp` (a function, or
/// `undefined`: numeric order, -0 before +0, NaN last).
fn sort_numbers(vm: &mut Vm, values: &mut Vec<Value>, cmp: Value) -> Result<()> {
    let after = |vm: &mut Vm, x: Value, y: Value| -> Result<bool> {
        if cmp.is_undefined() {
            if crate::bigint::is_bigint(x) {
                let (p, q) = (crate::bigint::big_of(x), crate::bigint::big_of(y));
                return Ok(p.cmp(&q) == std::cmp::Ordering::Greater);
            }
            let (x, y) = (x.to_number(), y.to_number());
            return Ok(match (x.is_nan(), y.is_nan()) {
                (true, _) => !y.is_nan(),
                (false, true) => false,
                _ => x > y || (x == 0.0 && y == 0.0 && x.is_sign_positive() && y.is_sign_negative()),
            });
        }
        // take: given at once to the next call.
        let r = vm.call_b(cmp, Value::UNDEFINED, &[x, y])?.take();
        Ok(number(vm, r)? > 0.0)
    };
    // A merge sort: a comparator that isn't consistent still ends.
    let mut width = 1;
    let n = values.len();
    let mut buf = values.clone();
    while width < n {
        let mut lo = 0;
        while lo < n {
            let mid = (lo + width).min(n);
            let hi = (lo + 2 * width).min(n);
            let (mut i, mut j, mut k) = (lo, mid, lo);
            while i < mid && j < hi {
                if after(vm, values[i], values[j])? {
                    buf[k] = values[j];
                    j += 1;
                } else {
                    buf[k] = values[i];
                    i += 1;
                }
                k += 1;
            }
            buf[k..k + mid - i].copy_from_slice(&values[i..mid]);
            k += mid - i;
            buf[k..k + hi - j].copy_from_slice(&values[j..hi]);
            lo = hi;
        }
        std::mem::swap(values, &mut buf);
        width *= 2;
    }
    Ok(())
}

fn comparator(a: &[Value]) -> Result<Value> {
    let cmp = arg(a, 0);
    if !cmp.is_undefined() && !is_callable(cmp) {
        return Err(Error::type_error("The comparison function must be either a function or undefined"));
    }
    Ok(cmp)
}

/// Typed array `o`'s first `len` elements (rooted in `Vm::handles`: the
/// caller's in a handle scope).
fn values(vm: &mut Vm, o: Obj, len: usize) -> Vec<Value> {
    let values: Vec<Value> = (0..len).map(|i| get(o, i)).collect();
    if kind_of(o).is_big() {
        vm.handles.extend_from_slice(&values);
    }
    values
}

fn typed_sort(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let cmp = comparator(&a)?;
    let (o, len) = validate(vm, this)?;
    writable_view(o)?;
    vm.handle_scope(|vm| {
        let mut values = values(vm, o, len);
        sort_numbers(vm, &mut values, cmp)?;
        for (i, e) in values.into_iter().enumerate() {
            put(o, i, e);
        }
        Ok(this)
    })
}

fn typed_to_sorted(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let cmp = comparator(&a)?;
    let (o, len) = validate(vm, this)?;
    let sc = Scope::new(vm);
    let out = Obj::of(create_same(vm, o, len)?.root(&sc).v());
    // (`values`' copies valid in this handle scope, where no cell moves.)
    vm.handle_scope(|vm| {
        let mut values = values(vm, o, len);
        sort_numbers(vm, &mut values, cmp)?;
        for (i, e) in values.into_iter().enumerate() {
            put(out, i, e);
        }
        Ok(object_value(out.ptr()))
    })
}

fn typed_to_reversed(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let (o, len) = validate(vm, this)?;
    // (Its values stored where nothing collects.)
    // raw: filled where nothing collects, then returned.
    let out = create_same(vm, o, len)?.raw();
    for i in 0..len {
        put(out.v(), i, get(o, len - 1 - i));
    }
    Ok(object_value(out.v().ptr()))
}

fn typed_with(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let (o, len) = validate(vm, this)?;
    let r = integer(vm, arg(&a, 0))?;
    let i = if r >= 0.0 { r } else { len as f64 + r };
    // (The value, maybe a new BigInt, held across the new array's making.)
    let sc = Scope::new(vm);
    let v = to_element(vm, kind_of(o), arg(&a, 1))?.root(&sc);
    if !(i >= 0.0 && ta_length(o).is_some_and(|n| i < n as f64)) {
        return Err(Error::range_error("Invalid typed array index"));
    }
    // (Each other element copied by Set(A, Pk, Get(O, Pk)) (step 11): one
    // past a length the conversions shrank reads undefined, which a
    // BigInt kind's ToBigInt rejects, and a Number kind stores as NaN.)
    if kind_of(o).is_big() && ta_length(o).is_none_or(|n| n < len) {
        return Err(Error::type_error("Cannot convert undefined to a BigInt"));
    }
    // raw: filled where nothing collects, then returned.
    let out = create_same(vm, o, len)?.raw();
    for k in 0..len {
        put(out.v(), k, if k == i as usize { v.v() } else { get(o, k) });
    }
    Ok(object_value(out.v().ptr()))
}

fn typed_subarray(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let o = this_typed(this)?;
    let b = buffer_of(o);
    let len = ta_length_seq_cst(vm, o).unwrap_or(0);
    let s = relative(integer(vm, arg(&a, 0))?, len);
    let k = kind_of(o);
    let begin = offset_of(o) + s * k.size();
    let end = arg(&a, 1);
    let n = if tracks(o) && end.is_undefined() {
        None
    } else {
        let e = if end.is_undefined() { len } else { relative(integer(vm, end)?, len) };
        Some(e.saturating_sub(s))
    };
    // (The species the kind's own constructor: its view at once.)
    let default = constructor_of(vm, k)?;
    let sc_c = Scope::new(vm);
    let c = species_constructor(vm, this, default)?.root(&sc_c);
    if c.peek() == default {
        return on_buffer(vm, k, b, begin, n).map(Fresh::take);
    }
    let mut args = vec![object_value(b.ptr()), Value::number(begin as f64)];
    args.extend(n.map(|n| Value::number(n as f64)));
    // take: checked, then returned.
    let out = create_from(vm, c.peek(), &args, None)?.take();
    if kind_of(out).is_big() != k.is_big() {
        return Err(Error::type_error("The species typed array's content type differs"));
    }
    Ok(object_value(out.ptr()))
}

fn typed_to_locale_string(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let (o, len) = validate(vm, this)?;
    let mut out = Vec::new();
    let a_tls = vm.intern_name("toLocaleString");
    for i in 0..len {
        if i > 0 {
            out.push(b',' as u16);
        }
        // (`v`, a BigInt maybe new, held across its getter: rooted.)
        let step = Scope::new(vm);
        let v = step.root(get(o, i));
        if v.v().is_undefined() || v.v().is_null() {
            continue;
        }
        let sc_f = Scope::new(vm);
        let f = vm.get_atom_b(v.v(), a_tls)?.root(&sc_f);
        let sc_s = Scope::new(vm);
        let s = vm.call_b(f.peek(), v.v(), &[])?.root(&sc_s);
        let s = vm.to_string_b(s.peek())?;
        out.extend_from_slice(string_units(s.peek()).unwrap_or(&[]));
    }
    Ok(vm.mu().new_string(&out).v())
}

/// `keys()`, `values()` and `entries()` (`K`: 0, 1, 2): an array iterator
/// over a typed array in bounds.
fn typed_iterator<const K: i32>(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    validate(vm, this)?;
    crate::symbol::array_iterator(vm, this, K).map(Fresh::take)
}

/// `%TypedArray%.prototype.values`, `[@@iterator]` too (one function,
/// for `symbol::protector` to tell).
pub(crate) fn typed_values(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    typed_iterator::<1>(vm, this, a)
}

/// Typed array `o`'s elements, if in bounds.
pub(crate) fn elements(vm: &mut Vm, o: Obj) -> Option<Vec<Value>> {
    let n = ta_length_seq_cst(vm, o)?;
    let k = kind_of(o);
    Some((0..n).map(|i| unsafe { k.load(o.elems().cast(), i) }).collect())
}

pub(crate) fn install(vm: &mut Vm) {
    let g = vm.global_obj();
    let op = object_value(vm.object_prototype);
    let any = crate::jit::Ty::Any;
    // raw: only calls that don't collect follow (allocation, stores, the VM's fields).
    let abp = vm.mu().new_plain(op).raw_obj();
    vm.array_buffer_prototype = abp.v().ptr();
    let ab = vm.define_native(g, "ArrayBuffer", array_buffer_ctor, 1, any, true);
    link_constructor(vm, ab, abp.v());
    getter(vm, abp.v(), "byteLength", buffer_byte_length);
    getter(vm, abp.v(), "maxByteLength", buffer_max_byte_length);
    getter(vm, abp.v(), "resizable", buffer_resizable);
    getter(vm, abp.v(), "detached", buffer_detached);
    getter(vm, abp.v(), "immutable", buffer_immutable);
    vm.define_natives(
        abp.v(),
        &[
            ("slice", buffer_slice as NativeFn, 2),
            ("resize", buffer_resize, 1),
            ("transfer", buffer_transfer, 0),
            ("transferToFixedLength", buffer_transfer_fixed, 0),
            ("transferToImmutable", buffer_transfer_immutable, 0),
            ("sliceToImmutable", buffer_slice_immutable, 2),
        ],
    );
    vm.define_native(ab, "isView", buffer_is_view, 1, any, false);

    // `%TypedArray%` (abstract) and its prototype, the concrete kinds'.
    // raw: only calls that don't collect follow (allocation, stores, the VM's fields).
    let shared = vm.mu().new_plain(op).raw_obj();
    vm.typed_array_prototype = shared.v().ptr();
    let ta = vm.native_function("TypedArray", typed_array_abstract, 0, any, true);
    link_constructor(vm, ta, shared.v());
    vm.define_natives(ta, &[("from", typed_from as NativeFn, 1), ("of", typed_of, 0)]);
    vm.define_natives(
        shared.v(),
        &[
            ("at", typed_at as NativeFn, 1),
            ("copyWithin", typed_copy_within, 2),
            ("entries", typed_iterator::<2>, 0),
            ("every", typed_every, 1),
            ("fill", typed_fill, 1),
            ("filter", typed_filter, 1),
            ("find", typed_find, 1),
            ("findIndex", typed_find_index, 1),
            ("findLast", typed_find_last, 1),
            ("findLastIndex", typed_find_last_index, 1),
            ("forEach", typed_for_each, 1),
            ("includes", typed_includes, 1),
            ("indexOf", typed_index_of, 1),
            ("join", typed_join, 1),
            ("keys", typed_iterator::<0>, 0),
            ("lastIndexOf", typed_last_index_of, 1),
            ("map", typed_map, 1),
            ("reduce", typed_reduce, 1),
            ("reduceRight", typed_reduce_right, 1),
            ("reverse", typed_reverse, 0),
            ("set", typed_set, 1),
            ("slice", typed_slice, 2),
            ("some", typed_some, 1),
            ("sort", typed_sort, 1),
            ("subarray", typed_subarray, 2),
            ("toLocaleString", typed_to_locale_string, 0),
            ("toReversed", typed_to_reversed, 0),
            ("toSorted", typed_to_sorted, 1),
            ("with", typed_with, 2),
        ],
    );
    vm.define_native(shared.v(), "values", typed_values, 0, any, false);
    // (`toString` is `Array.prototype.toString` itself.)
    let a_to_string = vm.intern_name("toString");
    let to_string = vm.get(object_value(vm.array_prototype), a_to_string).unwrap_or(Value::UNDEFINED);
    vm.add_property_with(shared.v(), a_to_string, to_string, DONT_ENUM);
    getter(vm, shared.v(), "buffer", typed_buffer);
    getter(vm, shared.v(), "byteLength", typed_byte_length);
    getter(vm, shared.v(), "byteOffset", typed_byte_offset);
    getter(vm, shared.v(), "length", typed_length_getter);
    const CTORS: [NativeFn; 12] = [
        typed_ctor::<0>,
        typed_ctor::<1>,
        typed_ctor::<2>,
        typed_ctor::<3>,
        typed_ctor::<4>,
        typed_ctor::<5>,
        typed_ctor::<6>,
        typed_ctor::<7>,
        typed_ctor::<8>,
        typed_ctor::<9>,
        typed_ctor::<10>,
        typed_ctor::<11>,
    ];
    let a_bpe = vm.intern_name("BYTES_PER_ELEMENT");
    for (k, kind) in TypedKind::ALL.iter().enumerate() {
        // raw: only calls that don't collect follow (allocation, stores, filling it).
        let proto = vm.mu().new_plain(object_value(shared.v().ptr())).raw_obj();
        let c = vm.define_native(g, kind.name(), CTORS[k], 3, any, true);
        link_constructor(vm, c, proto.v());
        vm.set_prototype_of(c, object_value(ta.ptr()));
        let size = Value::from_i32(kind.size() as i32);
        vm.add_property_with(c, a_bpe, size, READ_ONLY | DONT_ENUM | DONT_DELETE);
        vm.add_property_with(proto.v(), a_bpe, size, READ_ONLY | DONT_ENUM | DONT_DELETE);
        vm.typed_prototypes.push(proto.v());
        vm.typed_constructors.push(c);
    }
    vm.typed_constructors.push(ab);
    crate::shared::install(vm);
    crate::base64::install(vm);
}

/// What needs the well-known symbols (`symbol::install` calls it):
/// `%TypedArray%.prototype[@@iterator]` (its `values`) and
/// `[@@toStringTag]`, `ArrayBuffer.prototype[@@toStringTag]`.
pub(crate) fn install_symbols(vm: &mut Vm) {
    let shared = Obj::of(unsafe { (*(*(vm.typed_prototypes[0]).ptr()).shape.get()).proto });
    let a_values = vm.intern_name("values");
    let values = vm.get(object_value(shared.ptr()), a_values).unwrap_or(Value::UNDEFINED);
    let a_iter = vm.a_sym_iterator;
    vm.add_property_with(shared, a_iter, values, DONT_ENUM);
    // raw: only calls that don't collect follow (allocation, stores, the VM's fields).
    let holder = vm.mu().new_plain(Value::NULL).raw_obj();
    let tag =
        vm.define_native(holder.v(), "get [Symbol.toStringTag]", typed_to_string_tag, 0, crate::jit::Ty::Any, false);
    let a_tag = vm.a_sym_to_string_tag;
    vm.define_accessor(shared, a_tag, Some(object_value(tag.ptr())), None, DONT_ENUM);
    let abp = vm.array_buffer_prototype;
    crate::symbol::to_string_tag(vm, unsafe { Obj::from_ptr(abp) }, "ArrayBuffer");
    crate::shared::install_symbols(vm);
}

/// Whether property name `s` is a canonical numeric string (but an array
/// index's, a `Key::Index`): a typed array's such properties are none,
/// never ordinary ones (`"-0"`, `"1.5"`, `"-1"`, `"NaN"`, …).
pub(crate) fn canonical_numeric(s: &str) -> bool {
    if s == "-0" {
        return true;
    }
    let Some(c) = s.bytes().next() else { return false };
    if !(c.is_ascii_digit() || c == b'-' || c == b'I' || c == b'N') {
        return false;
    }
    match s.parse::<f64>() {
        Ok(d) => crate::vm::number_to_string(d) == s,
        Err(_) => false,
    }
}

#[cfg(all(test, target_pointer_width = "64"))]
mod tests {
    use super::*;

    /// A view of `i32::MAX` elements keeps compiled code's unchecked
    /// length reads; one of an element more is left to the runtime (#226).
    /// (One test: each buffer reserves 2 GiB, never touched.)
    #[test]
    fn only_views_past_i32_max_leave_their_length_to_the_runtime() {
        for (src, long) in
            [("new Uint8Array(new ArrayBuffer(2 ** 31), 1)", false), ("new Uint8Array(new ArrayBuffer(2 ** 31))", true)]
        {
            let mut vm = Vm::new();
            let v = vm.run_raw(&crate::js::compile(src).unwrap()).unwrap();
            let flagged = Obj::of(v).flags() & RUNTIME_LENGTH != 0;
            assert_eq!((flagged, vm.checked_length_views), (long, long), "{src}");
        }
    }
}
