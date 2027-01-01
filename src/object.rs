//! Objects, shapes and the heap (step 1 of `docs/object-model.md`'s plan).
//!
//! Every object is a heap cell with a fixed header and in-object slots:
//!
//! ```text
//!  0  shape       *const Shape     names → slots, prototype, inline capacity
//!  8  class u8, flags u8, inline_cap u16, elems_len u32
//! 16  props       *mut Value       out-of-line slots beyond the inline ones
//! 24  elems       *mut Value       indexed elements (arrays, mostly)
//! 32  code        *const Code      not in plain objects and arrays
//! 40  aux u32                      in buffers, views, natives, a few more
//! 32, 40 or 48  inline slots …
//! ```
//!
//! The capacities of `props` and `elems` are their cells' (an array of
//! values' header word, `VALUES | cap << 32`). Plain objects and arrays have
//! no `code` (what most programs make most of: 16 bytes less each); every
//! other class has it, and a few an `aux` word too, so where the slots
//! start depends on the class (`layout::slots_offset`).
//!
//! The shape decides the layout: its first `capacity` slots are in-object,
//! the rest are out of line. So an inline cache that has checked the shape
//! knows where a property lives, and caches it as one `i32`
//! ([`Shape::location`]): a byte offset from the object if non-negative,
//! otherwise `!index` into `props`.
//!
//! Shapes form transition trees from roots keyed by class, prototype and
//! inline capacity, so objects built the same way share shapes. An object
//! that becomes a prototype gets a *unique* shape, never shared and never
//! cached as a transition source. A property added to it bumps
//! [`crate::vm::Vm::proto_epoch`], which invalidates every cached
//! prototype-chain load at once. (V8 and JSC invalidate per prototype with
//! validity cells; a global epoch is the simple version.)
//!
//! `inline_cap` is the number of in-object slots the object was allocated
//! with (a shape's capacity may shrink later: see `Vm::construct_done`),
//! so the collector knows the object's size without its shape (see
//! `heap::cell_size`). A typed array has none, and its element type in the
//! low byte instead (`kind`).
//!
//! Every object has the external bit set: the internal heap of
//! `docs/object-model.md` is not there. The heap is `crate::heap`.
//!
//! Shapes, their slots and their fields' cells are the VM's own, and
//! crate-private: their constructors take the cells' addresses on trust
//! (a VM's `CellSlab`'s), which safe code outside could make up.
//!
//! ```compile_fail,E0603
//! use cloison::object::{Atom, FieldCell, Slots};
//! let s = Slots::new(&[Atom(1)], &[0], &[std::ptr::null::<FieldCell>()]);
//! ```
//!
//! ```compile_fail,E0603
//! let t = cloison::object::Slots::empty().with(cloison::object::Atom(1), 0, std::ptr::null());
//! ```
//!
//! ```compile_fail,E0603
//! let mut cells = cloison::object::CellSlab::default();
//! let c = cells.alloc();
//! ```
//!
//! An object's header words are read outside, not written: the
//! collector follows them.
//!
//! ```compile_fail,E0624
//! fn repoint(o: &cloison::object::Object) {
//!     o.props.set(std::ptr::null_mut());
//! }
//! ```
//!
//! ```compile_fail,E0624
//! fn repoint(o: &cloison::object::Object) {
//!     o.code.publish(std::ptr::null());
//! }
//! ```

use crate::raw::{Live, ObjectPtr};
use std::cell::{Cell, RefCell};

use crate::value::Value;
use crate::vm::Code;

/// An interned property name.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Atom(pub u32);

/// What an object is (defined with the layouts compiled code shares).
pub use crate::layout::Class;

impl Class {
    /// Whether an object of this class has no elements at all (a
    /// buffer's or data view's `elems` are bytes, a collection's and an
    /// iterator's none): to JS, no own indexed properties.
    #[inline(always)]
    pub fn no_elements(self) -> bool {
        matches!(
            self,
            Class::ArrayBuffer
                | Class::SharedArrayBuffer
                | Class::Temporal
                | Class::Map
                | Class::Set
                | Class::WeakMap
                | Class::WeakSet
                | Class::DataView
                | Class::CollectionIterator
                | Class::Promise
                | Class::Symbol
                | Class::BigInt
                | Class::ArrayIterator
                | Class::RegExpStringIterator
                | Class::IteratorHelper
                | Class::DisposableStack
                | Class::Generator
                | Class::Proxy
                | Class::WeakRef
        )
    }
}

/// A typed array's element type, as `Object::kind` holds it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum TypedKind {
    I8,
    U8,
    U8Clamped,
    I16,
    U16,
    I32,
    U32,
    F32,
    F64,
    /// `BigInt64Array`'s: BigInts (see [`TypedKind::is_big`]).
    I64,
    U64,
    /// `Float16Array`'s: IEEE binary16 (`math::f16_bits`).
    F16,
}

impl TypedKind {
    pub const ALL: [TypedKind; 12] = [
        TypedKind::I8,
        TypedKind::U8,
        TypedKind::U8Clamped,
        TypedKind::I16,
        TypedKind::U16,
        TypedKind::I32,
        TypedKind::U32,
        TypedKind::F32,
        TypedKind::F64,
        TypedKind::I64,
        TypedKind::U64,
        TypedKind::F16,
    ];

    /// Whether its elements are BigInts (which compiled code leaves to
    /// the runtime: their loads allocate, their stores convert with
    /// ToBigInt).
    pub fn is_big(self) -> bool {
        matches!(self, TypedKind::I64 | TypedKind::U64)
    }

    /// Whether compiled code loads and stores its elements itself (not a
    /// BigInt kind's, nor binary16's, which the runtime converts).
    pub fn compiled(self) -> bool {
        !matches!(self, TypedKind::I64 | TypedKind::U64 | TypedKind::F16)
    }

    pub fn from_u8(k: u8) -> TypedKind {
        TypedKind::ALL[k as usize]
    }

    /// Bytes per element.
    pub fn size(self) -> usize {
        match self {
            TypedKind::I8 | TypedKind::U8 | TypedKind::U8Clamped => 1,
            TypedKind::I16 | TypedKind::U16 | TypedKind::F16 => 2,
            TypedKind::I32 | TypedKind::U32 | TypedKind::F32 => 4,
            TypedKind::F64 | TypedKind::I64 | TypedKind::U64 => 8,
        }
    }

    /// The constructor's name.
    pub fn name(self) -> &'static str {
        match self {
            TypedKind::I8 => "Int8Array",
            TypedKind::U8 => "Uint8Array",
            TypedKind::U8Clamped => "Uint8ClampedArray",
            TypedKind::I16 => "Int16Array",
            TypedKind::U16 => "Uint16Array",
            TypedKind::I32 => "Int32Array",
            TypedKind::U32 => "Uint32Array",
            TypedKind::F32 => "Float32Array",
            TypedKind::F64 => "Float64Array",
            TypedKind::I64 => "BigInt64Array",
            TypedKind::U64 => "BigUint64Array",
            TypedKind::F16 => "Float16Array",
        }
    }

    /// Element `i` at `p` (the first element), as a number (a BigInt,
    /// allocated, of a BigInt kind).
    ///
    /// # Safety
    /// `p` must point to at least `i + 1` elements of this kind.
    #[inline(always)]
    pub unsafe fn load(self, p: *const u8, i: usize) -> Value {
        use crate::racy::load;
        unsafe {
            let at = p.add(i * self.size());
            match self {
                TypedKind::I8 => Value::from_i32(load::<1>(at) as i8 as i32),
                TypedKind::U8 | TypedKind::U8Clamped => Value::from_i32(load::<1>(at) as i32),
                TypedKind::I16 => Value::from_i32(load::<2>(at) as i16 as i32),
                TypedKind::U16 => Value::from_i32(load::<2>(at) as i32),
                TypedKind::I32 => Value::from_i32(load::<4>(at) as i32),
                TypedKind::U32 => Value::number(load::<4>(at) as u32 as f64),
                TypedKind::F32 => Value::number(f32::from_bits(load::<4>(at) as u32) as f64),
                TypedKind::F64 => Value::number(f64::from_bits(load::<8>(at))),
                TypedKind::F16 => Value::number(crate::math::f16_value(load::<2>(at) as u16)),
                TypedKind::I64 | TypedKind::U64 => crate::bigint::from_bits(load::<8>(at), self == TypedKind::I64),
            }
        }
    }

    /// Store int32 `v` as element `i` at `p`: as [`TypedKind::store`] of
    /// it, without the conversions through `f64`.
    ///
    /// # Safety
    /// As [`TypedKind::load`].
    #[inline(always)]
    pub unsafe fn store_i32(self, p: *mut u8, i: usize, v: i32) {
        use crate::racy::store;
        unsafe {
            let at = p.add(i * self.size());
            match self {
                TypedKind::I8 | TypedKind::U8 => store::<1>(at, v as u64),
                TypedKind::U8Clamped => store::<1>(at, v.clamp(0, 255) as u64),
                TypedKind::I16 | TypedKind::U16 => store::<2>(at, v as u64),
                TypedKind::I32 | TypedKind::U32 => store::<4>(at, v as u32 as u64),
                TypedKind::F32 => store::<4>(at, (v as f32).to_bits() as u64),
                TypedKind::F64 => store::<8>(at, (v as f64).to_bits()),
                TypedKind::F16 => store::<2>(at, crate::math::f16_bits(v as f64) as u64),
                // (Not for BigInts: see `store_value`.)
                TypedKind::I64 | TypedKind::U64 => {}
            }
        }
    }

    /// Store number `d` (ToNumber of the value) as element `i` at `p`.
    ///
    /// # Safety
    /// As [`TypedKind::load`].
    #[inline(always)]
    pub unsafe fn store(self, p: *mut u8, i: usize, d: f64) {
        use crate::racy::store;
        let int = || crate::interp::to_int32(d) as u32 as u64;
        unsafe {
            let at = p.add(i * self.size());
            match self {
                TypedKind::I8 | TypedKind::U8 => store::<1>(at, int()),
                TypedKind::U8Clamped => {
                    // Round half to even, clamped to 0..=255 (NaN is 0).
                    let c = if d.is_nan() { 0.0 } else { d.clamp(0.0, 255.0) };
                    let r = c.round();
                    let r = if (c - c.floor()) == 0.5 && r % 2.0 != 0.0 { r - 1.0 } else { r };
                    store::<1>(at, r as u8 as u64);
                }
                TypedKind::I16 | TypedKind::U16 => store::<2>(at, int()),
                TypedKind::I32 | TypedKind::U32 => store::<4>(at, int()),
                TypedKind::F32 => store::<4>(at, (d as f32).to_bits() as u64),
                TypedKind::F64 => store::<8>(at, d.to_bits()),
                TypedKind::F16 => store::<2>(at, crate::math::f16_bits(d) as u64),
                TypedKind::I64 | TypedKind::U64 => {}
            }
        }
    }

    /// Store `v`, a number (a BigInt of a BigInt kind: see
    /// `builtins::to_element`), as element `i` at `p`.
    ///
    /// # Safety
    /// As [`TypedKind::load`].
    pub unsafe fn store_value(self, p: *mut u8, i: usize, v: Value) {
        unsafe {
            if self.is_big() {
                crate::racy::store::<8>(p.add(i * 8), crate::bigint::to_bits(v));
            } else if v.is_int32() {
                // (No double conversion: ToInt32 and the clamp of an int32.)
                self.store_i32(p, i, v.as_i32_unchecked());
            } else {
                self.store(p, i, v.to_number());
            }
        }
    }
}

/// The object is reachable from outside the internal heap. Always set for
/// now (see the module docs). (Compiled code writes it.)
pub use crate::layout::EXTERNAL;
/// The object is some shape's prototype.
pub const PROTOTYPE: u8 = 2;
/// The object has integer keys too far past its elements, its elements
/// are sealed or frozen, an array's `length` is read-only. (Compiled code
/// reads them.)
pub use crate::layout::{FROZEN, LENGTH_READ_ONLY, MAPPED, SEALED, SPARSE};
/// The object takes no new properties (`Object.preventExtensions`).
pub const NOT_EXTENSIBLE: u8 = 8;
/// A function's `length` was deleted (it has no slot: see
/// `Vm::own_property`); `LENGTH_READ_ONLY`'s bit, as arrays aren't functions.
pub const FN_LENGTH_DELETED: u8 = 64;
/// A function's `name` was deleted.
pub const FN_NAME_DELETED: u8 = 128;
/// An `ArrayBuffer` detached (`$262.detachArrayBuffer`): its views throw;
/// `LENGTH_READ_ONLY`'s bit, as buffers aren't arrays.
pub const DETACHED: u8 = 64;
/// A typed array or `DataView` of an immutable buffer (see `typed`):
/// stores into it fail; `LENGTH_READ_ONLY`'s bit, as views aren't arrays.
pub const IMMUTABLE_VIEW: u8 = 64;
/// A typed array or `DataView` whose length compiled code leaves to the
/// runtime: one tracking a growable shared buffer's length, which the
/// runtime reads from the block where the spec reads it seq-cst (see
/// `shared`), or a typed array longer than `i32::MAX` (a byte view of a
/// whole 2 GiB buffer), whose length is no int32, as compiled code boxes
/// it (#226). The runtime tells neither apart: it reads either's buffer's
/// length seq-cst, a fixed-length buffer's being the one it has. `FAR`'s
/// bit, as views aren't arrays, so compiled code's length reads, which
/// check `FAR`, leave it to the runtime.
pub const RUNTIME_LENGTH: u8 = 128;
/// A plain object made by `JSON.rawJSON` ([[IsRawJSON]]), frozen;
/// `LENGTH_READ_ONLY`'s bit, as plain objects aren't arrays, and
/// `MAPPED`'s, which no frozen object has.
pub const RAW_JSON: u8 = 64;
/// A `RegExp` made by a subclass's constructor ([[LegacyFeaturesEnabled]]
/// false: see `builtins::note_legacy`); `LENGTH_READ_ONLY`'s bit, as
/// regular expressions aren't arrays.
pub const LEGACY_DISABLED: u8 = 64;
/// A symbol in `Symbol.for`'s registry (`Vm::symbol_registry`), which
/// `Symbol.keyFor` and `CanBeHeldWeakly` ask; `LENGTH_READ_ONLY`'s bit, as
/// symbols aren't arrays.
pub const REGISTERED_SYMBOL: u8 = 64;
/// A plain object made by an `Error` constructor (`[object Error]`);
/// `FN_NAME_DELETED`'s bit, as errors aren't functions, and `FAR`'s,
/// `RESIZABLE`'s, `RUNTIME_LENGTH`'s: asked through [`is_error`].
pub const ERROR: u8 = 128;

/// Whether `o` is an error object ([[ErrorData]]): a plain object with
/// flag `ERROR` (the bit is other flags in other classes).
pub(crate) fn is_error(o: *mut Object) -> bool {
    // SAFETY: a live cell, never null here.
    let o = unsafe { Obj::from_ptr(o) };
    o.class() == Class::Plain && o.flags() & ERROR != 0
}

#[repr(C)]
pub struct Object {
    /// Read concurrently by the marker thread: changed only through
    /// [`set_shape`] (see "The header word" at `layout::Header`).
    pub(crate) shape: crate::layout::Racy<*const Shape>,
    pub class: Class,
    pub flags: u8,
    /// A typed array's element type (see [`TypedKind`]); for any other
    /// object the low byte of its in-object capacity (see the module docs).
    pub kind: u8,
    cap_hi: u8,
    pub elems_len: u32,
    pub props: crate::layout::Racy<*mut Value>,
    pub elems: crate::layout::Racy<*mut Value>,
    /// Past the header (`HEADER_BYTES`): only for the classes with it
    /// (`layout::extra_words`), a plain object's or an array's first slot
    /// otherwise.
    pub code: crate::layout::Published<*const Code>,
}

/// Set in a string's cached atom ([`Object::string_atom`]): `code`'s bit
/// 63 then, in a value's number tag, so the word never reads as a cell.
/// Untagged, `(atom + 1) << 32` read as one, an address in the heaps'
/// reservation (from `0x1000 << 32`) for atoms of 4095 up.
pub const ATOM_TAG: u32 = 1 << 31;

/// An object's header in bytes: where a plain object's or an array's
/// in-object slots start (see `layout::slots_offset`).
pub const HEADER_BYTES: usize = crate::layout::HEADER_BYTES;
const _: () = assert!(std::mem::offset_of!(Object, code) == HEADER_BYTES);
crate::layout::same_layout!(Object, crate::layout::Header:
    shape, class, flags, kind, cap_hi, elems_len, props, elems, code);

/// A new object's header, as words: `shape`, external, its in-object
/// capacity the shape's, no elements, nothing out of line. (A class's
/// words after it, `code` and `aux`, are the allocator's to zero.)
pub(crate) fn object_header(shape: &Shape) -> [u64; crate::layout::HEADER_WORDS] {
    let cap = shape.capacity.get();
    let cap = u16::try_from(cap).expect("in-object capacity above 65535");
    assert!(cap == 0 || shape.class != Class::TypedArray, "a typed array with in-object slots");
    [shape as *const Shape as u64, crate::layout::header_word(shape.class, EXTERNAL, cap as u64), 0, 0]
}

impl Object {
    /// The number of in-object slots `this` was allocated with. (`this`
    /// trusted live, see `raw`.)
    #[inline(always)]
    pub(crate) fn inline_cap(this: *const Object) -> usize {
        // SAFETY: a live cell, never null here.
        let o = unsafe { Obj::from_ptr(this.cast_mut()) };
        if o.class() == Class::TypedArray { 0 } else { o.kind() as usize | (unsafe { (*this).cap_hi } as usize) << 8 }
    }

    /// The capacity of `this`'s out-of-line slots: their cell's (see
    /// `layout::props_cap`).
    ///
    /// # Safety
    /// `this` must be an object, not a string (whose `props` is a cons
    /// string's half).
    #[inline(always)]
    pub unsafe fn props_cap(this: *const Object) -> u32 {
        unsafe { crate::layout::props_cap(crate::layout::header(this)) }
    }

    /// The capacity of `this`'s elements: their cell's (see
    /// `layout::elems_cap`), less the last slot of a far array's, which
    /// holds its far store (see `far`).
    ///
    /// # Safety
    /// `this` must be an object whose `elems` are values (not a string, a
    /// typed array, a buffer or another class whose `elems` are bytes).
    #[inline(always)]
    pub unsafe fn elems_cap(this: *const Object) -> u32 {
        unsafe {
            crate::layout::elems_cap(crate::layout::header(this))
                - crate::far::is_far(Obj::from_ptr(this.cast_mut())) as u32
        }
    }

    /// `this`'s elements, the first `elems_len`: none if `elems` is null,
    /// as an array without elements' is (a slice's pointer may not be,
    /// even an empty one's).
    ///
    /// # Safety
    /// As [`Object::elems_cap`]'s; and nothing may reallocate the elements
    /// or write them while the slice is used. (No mutable one: the marker
    /// may be reading them, see `layout::Word`.)
    #[inline(always)]
    pub unsafe fn elems<'a>(this: *const Object) -> &'a [Value] {
        unsafe {
            let o = Obj::from_ptr(this.cast_mut());
            if o.elems().is_null() { &[] } else { std::slice::from_raw_parts(o.elems(), o.elems_len() as usize) }
        }
    }

    /// The `aux` word of a class with one (`layout::extra_words` 2), after
    /// `code`: a buffer's maximum byte length, a view's length (or
    /// `typed::TRACKING`), a collection iterator's `IterMode` and stride, a
    /// BigInt's sign, a native function's realm (`realm::init_native`).
    ///
    /// # Safety
    /// `this` must be an object of such a class.
    #[inline(always)]
    pub unsafe fn aux(this: *mut Object) -> *mut u32 {
        unsafe {
            debug_assert_eq!(crate::layout::extra_words(Obj::from_ptr(this).class()), 2);
            this.cast::<u8>().add(HEADER_BYTES + 8).cast()
        }
    }

    /// The address of a host object's `aux` word, which holds the slots
    /// the host keeps JavaScript values in: the payload of a buffer of
    /// values (`Heap::alloc_values`, as a promise's state), or null for
    /// an object made without any. Written once, when the object is
    /// made (`Vm::host_object_with_slots`), and read by the marker
    /// thread (`gc::trace_with`'s `Class::Host`): nothing replaces it.
    ///
    /// # Safety
    /// `this` must be a host object.
    #[inline(always)]
    pub unsafe fn host_slots(this: *mut Object) -> *mut *mut Value {
        unsafe {
            debug_assert_eq!((*this).class, crate::layout::Class::Host);
            this.cast::<u8>().add(HEADER_BYTES + 8).cast()
        }
    }

    /// The words of units after a string's `code` (see `heap::cell_size`):
    /// a flat one's, in `code`'s low half; a cons string's (`elems` null),
    /// whose `code` is its right half, none.
    ///
    /// The marker thread sizes old strings while `vm::flatten` may be
    /// making one flat: it publishes `elems` last (Release), `code` null by
    /// then, so `elems` is read first (Acquire), `code` after it (atomic:
    /// the mutator may be caching the atom, [`Object::set_string_atom`]).
    ///
    /// # Safety
    /// `this` must be a string.
    #[inline(always)]
    pub unsafe fn string_words(this: *const Object) -> usize {
        unsafe { if (*this).elems.acquire().is_null() { 0 } else { (*this).code.load() as usize as u32 as usize } }
    }

    /// Set [`Object::string_words`] (and no atom).
    ///
    /// # Safety
    /// `this` must be a new flat string.
    #[inline(always)]
    pub unsafe fn set_string_words(this: *mut Object, words: usize) {
        unsafe { (*this).code.init(u32::try_from(words).expect("string too long") as usize as *const Code) }
    }

    /// A flat string's atom as a property key plus one, once found (0:
    /// none yet); see `Vm::property_key`): `code`'s high half, but for its
    /// [`ATOM_TAG`].
    ///
    /// # Safety
    /// `this` must be a flat string (`elems` not null: a cons string's
    /// `code` is its right half).
    #[inline(always)]
    pub unsafe fn string_atom(this: *const Object) -> u32 {
        // SAFETY: a live cell (a string), never null here.
        let o = unsafe { Obj::from_ptr(this.cast_mut()) };
        debug_assert!(o.class() == Class::String && !o.elems().is_null());
        (o.code() as usize >> 32) as u32 & !ATOM_TAG
    }

    /// Set [`Object::string_atom`] to `a` (below [`ATOM_TAG`]): `code` as a
    /// whole, atomically, tagged so that it is no cell as a value. The
    /// word was the right half while the string was a cons string, so the
    /// marker thread may still read it as one (see `gc::trace`), and a
    /// marking may have recorded it as a slot into an evacuation candidate
    /// then, which the final pause rewrites if it holds a cell moved.
    ///
    /// # Safety
    /// As [`Object::string_atom`].
    #[inline(always)]
    pub unsafe fn set_string_atom(this: *mut Object, a: u32) {
        // SAFETY: a live cell, never null here.
        let this = unsafe { Obj::from_ptr(this) };
        unsafe {
            debug_assert!(this.class() == Class::String && !this.elems().is_null());
            debug_assert!(a < ATOM_TAG);
            let words = this.code() as usize as u32 as u64;
            let code = words | ((a | ATOM_TAG) as u64) << 32;
            debug_assert!(!Value::from_bits(code).is_cell());
            (*this.ptr()).code.set_relaxed(code as *const Code);
        }
    }

    /// The slot at `loc` (see [`Shape::location`]).
    ///
    /// # Safety
    /// `this` must be a live object and `loc` a location in its shape.
    #[inline(always)]
    pub unsafe fn slot(this: *mut Object, loc: i32) -> *mut Value {
        unsafe {
            if loc >= 0 {
                this.cast::<u8>().add(loc as usize).cast()
            } else {
                Obj::from_ptr(this).props().add(!loc as usize)
            }
        }
    }

    /// In-object slot `i`.
    ///
    /// # Safety
    /// `this` must be a live object with more than `i` inline slots.
    #[inline(always)]
    pub unsafe fn inline(this: *mut Object, i: usize) -> *mut Value {
        unsafe {
            this.cast::<u8>().add(crate::layout::slots_offset(Obj::from_ptr(this).class())).cast::<Value>().add(i)
        }
    }
}

/// A field's type ([`FieldType`]), and whether it is constant: on the
/// global object and on functions (constructors' statics, such as
/// DeltaBlue's `Direction.FORWARD`), compiled code takes a constant field's
/// value as a constant without checking it (`jit`'s `fold_constant_loads`).
///
/// A field stays constant while every store to it, on any object with the
/// field, either filled it (it held `undefined`: a new property, or a
/// declared global) or stored what it held; `Vm::store_field` makes it
/// mutable at any other store, and bumps `Vm::field_epoch` if compiled code
/// took its value (`folded`). So every store to a constant field must go
/// through `Vm::store_field`: inline caches cache stores to the global
/// object's and functions' constant fields only once they are mutable, and
/// caching any other store makes the field mutable first.
///
/// So a store of what the field holds (a flag set again, a counter stuck at
/// `NaN`) takes the slow path for as long as the field is constant, some
/// 500 instructions: after [`KEEPS`] of them the field is made mutable, for
/// the stores to be cached, and later loads check the slot. Not one
/// compiled code took the value of, which stays constant: making it mutable
/// drops all compiled code (Mandreel's hot functions ran out of
/// compilations, +7% instructions).
pub(crate) struct FieldCell {
    ty: Cell<FieldType>,
    /// The stores counted that kept the field constant ([`KEEPS`] at most),
    /// or [`MUTABLE`].
    keeps: Cell<u8>,
    folded: Cell<bool>,
    /// Compiled code took the field's type (`Shape::field_type_relied`):
    /// the functions whose code did are in `Vm::field_deps`, keyed by the
    /// cell's address; generalizing it makes them recompile, and no other.
    relied: Cell<bool>,
    /// It went from `Int` to `Num` and may still hold int32s in objects'
    /// own memory, until `Vm::int_fields_to_doubles` (see `FieldType::Num`).
    ints: Cell<bool>,
    /// The slot tables that have it: none, and `Vm::free_condemned_shapes`
    /// frees it.
    tables: Cell<u32>,
}

thread_local! {
    /// The function being compiled (a `vm::Code`'s address; 0: none), which
    /// the field types its code reads are recorded for (see `FieldCell`).
    pub static COMPILING: Cell<usize> = const { Cell::new(0) };
}

/// Stores that keep a field constant before it is made mutable (see
/// [`FieldCell`]). (A program's setup, run again and again by a benchmark,
/// stores its functions' methods and the globals a few times each.)
const KEEPS: u8 = 100;
/// [`FieldCell::keeps`] of a mutable field.
const MUTABLE: u8 = u8::MAX;

impl FieldCell {
    pub fn new() -> FieldCell {
        FieldCell {
            ty: Cell::new(FieldType::None),
            keeps: Cell::new(0),
            folded: Cell::new(false),
            relied: Cell::new(false),
            ints: Cell::new(false),
            tables: Cell::new(0),
        }
    }

    /// Kept for good, as if a table had it (`Vm::dictionary_cell`'s).
    pub(crate) fn hold(&self) {
        self.tables.set(self.tables.get() + 1);
    }

    /// Whether no slot table has it any more.
    pub(crate) fn unused(&self) -> bool {
        self.tables.get() == 0
    }

    /// Whether objects may still hold int32s in the field (a `Num` one).
    pub fn holds_ints(&self) -> bool {
        self.ints.get()
    }

    pub(crate) fn set_ints(&self, ints: bool) {
        self.ints.set(ints)
    }

    pub fn get(&self) -> FieldType {
        self.ty.get()
    }

    pub fn set(&self, ty: FieldType) {
        self.ty.set(ty)
    }

    pub fn is_constant(&self) -> bool {
        self.keeps.get() != MUTABLE
    }

    /// Count a store on a slow path that left the constant field so; whether
    /// it had its share of them, and should be made mutable: never if
    /// compiled code folded it.
    pub fn kept(&self) -> bool {
        debug_assert!(self.is_constant());
        let n = self.keeps.get();
        self.keeps.set((n + 1).min(KEEPS));
        n + 1 >= KEEPS && !self.folded.get()
    }

    /// Compiled code takes the field's value as a constant.
    pub fn fold(&self) {
        self.folded.set(true)
    }

    /// Whether compiled code took the field's type, forgotten.
    pub fn take_relied(&self) -> bool {
        self.relied.replace(false)
    }

    /// Make the field mutable; whether compiled code had folded it.
    pub fn make_mutable(&self) -> bool {
        self.keeps.set(MUTABLE);
        self.folded.replace(false)
    }
}

impl Default for FieldCell {
    fn default() -> Self {
        Self::new()
    }
}

/// What every value ever stored in a field has been, for each field of a
/// shape. The JIT types values loaded from the field with it.
///
/// A field's type lives in a cell made by the transition that added the
/// field and shared by every shape descending from it, so it covers every
/// object that has the field at that slot. It starts as the type of the
/// first value stored and only generalizes: `Vm::store_field` joins the
/// stored value's type in before writing, and bumps
/// `Vm::field_epoch` when that changes it, which drops compiled code that
/// assumed the old type.
///
/// `Obj(s)` means the values were objects of shape `s` when stored (an
/// object stored into the field it is getting, `this.$val = this`: its
/// shape before, see `Vm::add_property_shaped`). They may have gained
/// properties since, so a load gives an object of *at least* shape `s`
/// (`jit::Ty::Ext`): transitions only append slots, so `s`'s own
/// properties are where `s` has them.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum FieldType {
    /// Nothing stored yet.
    None,
    Int,
    /// A number, stored as a double, never an int32, so that compiled code
    /// reads one in an object's own memory without a check (V8's double
    /// fields, boxed the NaN way): every store converts int32s. A field that
    /// was `Int` keeps its int32s until the JIT compiles such a load from
    /// it (`FieldCell::holds_ints`); then those in objects' own memory
    /// become doubles (`Vm::int_fields_to_doubles`). Out of line they may
    /// stay, so loads from there check.
    Num,
    Obj(*const Shape),
    Any,
}

impl FieldType {
    /// The type of a value, as a field type.
    pub(crate) fn of(v: Value) -> FieldType {
        if v.is_int32() {
            FieldType::Int
        } else if v.is_number() {
            FieldType::Num
        } else if v.is_cell() {
            // (Not a dictionary shape, changed in place: V8's field types
            // are maps only of stable maps.)
            let s = Obj::of(v).shape();
            if s.live().dictionary { FieldType::Any } else { FieldType::Obj(s) }
        } else {
            FieldType::Any
        }
    }

    pub fn join(self, other: FieldType) -> FieldType {
        use FieldType::*;
        match (self, other) {
            (a, b) if a == b => a,
            (None, t) | (t, None) => t,
            (Int, Num) | (Num, Int) => Num,
            _ => Any,
        }
    }

    /// The type as a store's inline cache keeps it, to check stored values
    /// against on its fast path (see [`field_fits`]): 0 for no check (`Any`,
    /// or nothing yet), 1 for an int32, 2 for a number, else the shape.
    pub fn encode(self) -> u64 {
        match self {
            FieldType::None | FieldType::Any => crate::layout::FIELD_ANY,
            FieldType::Int => crate::layout::FIELD_INT,
            FieldType::Num => crate::layout::FIELD_NUM,
            FieldType::Obj(s) => s as u64,
        }
    }
}

/// Whether `v` fits a field type encoded by [`FieldType::encode`] (not 0).
#[inline(always)]
pub(crate) fn field_fits(want: u64, v: Value) -> bool {
    match want {
        crate::layout::FIELD_INT => v.is_int32(),
        crate::layout::FIELD_NUM => v.is_number(),
        s => v.is_cell() && Obj::of(v).shape() as u64 == s,
    }
}

/// A shape's transitions of one kind: none until its first, a list then.
/// Most shapes have none (MathJax's 805,000 of 830,000): two empty
/// `RefCell<Vec>`s took 64 of a shape's 184 bytes, these take 32 (the
/// box is what keeps an empty one a word).
#[allow(clippy::box_collection)]
pub(crate) struct Transitions<T>(RefCell<Option<Box<Vec<T>>>>);

impl<T> Default for Transitions<T> {
    fn default() -> Self {
        Transitions(RefCell::new(None))
    }
}

impl<T> Transitions<T> {
    /// The transitions, borrowed.
    pub(crate) fn borrow(&self) -> std::cell::Ref<'_, [T]> {
        std::cell::Ref::map(self.0.borrow(), |l| l.as_deref().map_or(&[][..], |v| &v[..]))
    }

    /// The list, borrowed to change it (made if there is none).
    pub(crate) fn borrow_mut(&self) -> std::cell::RefMut<'_, Vec<T>> {
        std::cell::RefMut::map(self.0.borrow_mut(), |l| &mut **l.get_or_insert_with(Default::default))
    }

    /// Keep those `f` keeps (the list goes if none are).
    pub(crate) fn retain(&self, f: impl FnMut(&T) -> bool) {
        let mut l = self.0.borrow_mut();
        if let Some(v) = l.as_mut() {
            v.retain(f);
            if v.is_empty() {
                *l = None;
            }
        }
    }

    /// Forget them all.
    pub(crate) fn clear(&self) {
        self.0.take();
    }

    /// Bytes they take outside the shape.
    pub(crate) fn bytes(&self) -> usize {
        self.0.borrow().as_ref().map_or(0, |v| size_of::<Vec<T>>() + v.capacity() * size_of::<T>())
    }
}

/// Shape exotic-host flags (`Shape::exotic`): mutator-only, never read
/// by the concurrent marker thread. Zero for every ordinary object,
/// array, function, and plain host object whose prototype chain contains
/// no exotic or lazy-resolve host object.
pub(crate) const SHAPE_HOST_RESOLVE: u8 = 1;
/// `Class::Host` with `TrapOrder::PrototypeFirst` exotic traps (static prototype).
pub(crate) const SHAPE_HOST_PROTO_FIRST: u8 = 2;
/// `Class::Host` with `TrapOrder::TrapsFirst` exotic traps.
pub(crate) const SHAPE_HOST_TRAPS_FIRST: u8 = 4;
/// `Class::Host` with a dynamic `get_prototype` trap.
pub(crate) const SHAPE_HOST_DYN_PROTO: u8 = 8;
/// Some prototype on this shape's prototype chain has any of the bits
/// above (an exotic or lazy-resolve host object sits on its chain).
pub(crate) const SHAPE_EXOTIC_PROTO: u8 = 16;
/// `Class::Host` with `TrapOrder::PrototypeFirst` AND a
/// `define_own_property` trap: kept distinct from `SHAPE_HOST_PROTO_FIRST`
/// alone so classes with and without a definition trap never share shapes
/// or store ICs.
pub(crate) const SHAPE_HOST_DEFINE: u8 = 32;
/// `Class::Host` with `[[Call]]` (`HostTraps::call` or `HostTraps::construct`).
pub(crate) const SHAPE_HOST_CALLABLE: u8 = 64;
/// `Class::Host` with `[[Construct]]` (`HostTraps::construct`).
pub(crate) const SHAPE_HOST_CONSTRUCT: u8 = 128;
/// Bits describing exotic property/prototype traps or lazy-resolve hooks
/// on the object itself (excluding callability-only bits).
pub(crate) const SHAPE_HOST_PROP_EXOTIC: u8 =
    SHAPE_HOST_RESOLVE | SHAPE_HOST_PROTO_FIRST | SHAPE_HOST_TRAPS_FIRST | SHAPE_HOST_DYN_PROTO | SHAPE_HOST_DEFINE;
/// Bits indicating that this object or its prototype chain participates in
/// exotic property/prototype MOP dispatch (everything except callability).
pub(crate) const SHAPE_EXOTIC_MOP: u8 = SHAPE_HOST_PROP_EXOTIC | SHAPE_EXOTIC_PROTO;
/// All bits describing host-class behaviour on the object itself
/// (as opposed to `SHAPE_EXOTIC_PROTO`, inherited from its chain).
pub(crate) const SHAPE_HOST_OWN: u8 = SHAPE_HOST_PROP_EXOTIC | SHAPE_HOST_CALLABLE | SHAPE_HOST_CONSTRUCT;

/// A hidden class. `repr(C)`: compiled code reads its first fields
/// (`layout::ShapeHead`, checked against them below).
#[repr(C)]
pub(crate) struct Shape {
    /// [`Shape::elems`] encoded for store checks ([`FieldType::encode`]);
    /// an array that has no elements' type yet has `NO_ELEMENTS`, which no
    /// value fits, so its first store moves it to a typed shape.
    pub elems_code: Cell<u64>,
    /// The shape this one is a variant of by its elements' type alone (see
    /// `Vm::elements_transition`), itself if none: shapes of one family
    /// differ in nothing else, so they find the same property in the same
    /// prototype. Compiled code reads it (`family_jeq`).
    pub family: *const Shape,
    /// Element transitions the `array_push` stencils make themselves
    /// (`Vm::store_element` records them), out of line as few shapes have
    /// any: null until one is recorded.
    pub push: Cell<*mut PushCache>,
    pub class: Class,
    /// An object, or null.
    pub proto: Value,
    /// Number of in-object slots. Shrinks once, in place, for the shapes
    /// of a constructor's first objects (see `Vm::construct_done`).
    pub capacity: Cell<u32>,
    /// Its slots: the property in each, its attributes and its field's
    /// cell, a prefix of a table its lineage shares (see [`Slots`]).
    pub slots: ShapeSlots,
    /// The type of every element stored in objects of this shape. Unlike a field's
    /// type it is part of the shape, as V8's elements kinds are part of the
    /// map: an element store that doesn't fit moves the object to a shape
    /// with a more general type (`Vm::store_element`), so a shape guard
    /// also guarantees the elements' type. Holes are not elements.
    pub elems: FieldType,
    /// Owned by a single (prototype) object: transitions from it are not
    /// shared, so inline caches must not cache them.
    pub unique: bool,
    /// Shared by objects that may not get properties (made not extensible:
    /// `Vm::fix_shape`): a transition from it, for a property added
    /// regardless (`Vm::transition_with`), is not shared either.
    pub fixed: bool,
    /// By the property added and its attributes.
    pub(crate) transitions: Transitions<(Atom, u8, *const Shape)>,
    /// The shapes this one moves to when its elements' type generalizes.
    pub(crate) elem_transitions: Transitions<(FieldType, *const Shape)>,
    /// Compiled code takes an object that has at least this shape for one
    /// that has exactly it, as the shape is stable ([`Shape::is_stable`]):
    /// a transition from it drops the code (`Vm::shape_left_stable`).
    pub(crate) relied: Cell<bool>,
    /// An object of this shape or of one made from it ([`Shape::parent`])
    /// lost a property or changed one's attributes or its prototype
    /// (`Vm::shape_left`): an object typed as having at least this shape
    /// (`Ty::Ext`, as from a field typed `FieldType::Obj`) may not have
    /// its slots, and the shape is never stable again.
    pub(crate) left: Cell<bool>,
    /// Compiled code takes an object typed as having at least this shape
    /// to have its slots, as no object has left it ([`Shape::left`]): one
    /// leaving drops the code.
    pub(crate) lineage_relied: Cell<bool>,
    /// The shape this one was made from (by a transition, or a copy of its
    /// own for an object), null for a root: objects that leave this one
    /// leave it too. Null too for the copy an object leaving its shape gets
    /// (a property deleted, attributes or the prototype changed): the
    /// shape left, with those it was made from, has nothing more to learn,
    /// and kept by its copy would keep an object's every delete's shape.
    pub(crate) parent: *const Shape,
    /// The latest full marking that found it live ([`crate::gc::code_epoch`],
    /// as `Code::mark`): an object of it was traced, it was made or given
    /// to an object since the marking began ([`set_shape`]), a live shape
    /// was made from it. One a full marking leaves older is dead: a
    /// zombie (see `Vm::sweep_shapes`).
    pub(crate) mark: std::sync::atomic::AtomicU32,
    /// The final pause that marked its prototype (and its ancestors'), by
    /// the marking's epoch (see `gc::trace_shape`).
    pub(crate) traced: Cell<u32>,
    /// Live whatever the marking finds: compiled code gives it to objects
    /// (an allocation's or a transition's constant, a `new`'s `this`).
    pub(crate) pinned: Cell<bool>,
    /// A dictionary shape (V8's dictionary-mode maps): one object's own,
    /// unique, changed in place as the object gains and loses properties
    /// (`dict`), its slots in a table of its own and its fields all
    /// `Vm::dictionary_cell`'s (`Any`). No cache holds one, nor a field's
    /// or elements' type, nor compiled code: what they would rely on
    /// changes without the shape changing.
    pub(crate) dictionary: bool,
    /// A prototype's shape that compiled code relied on
    /// (`jit::rely_on_protos`): that the prototype keeps its properties,
    /// their attributes and slots, and its own prototype, as a lookup
    /// through it found them. `Vm::jit_proto_epoch` plus one as of then,
    /// 0 for never: the mark holds while that epoch does (each bump of it
    /// drops all compiled code). A prototype moving to another shape
    /// carries it there ([`set_shape`]), whatever the change, so
    /// that the next one compiled code may see is still asked about.
    pub(crate) proto_relied: Cell<u32>,
    /// An object of this shape, or of one made from it, became a prototype
    /// (`Vm::make_prototype`), with a copy of its shape of its own: an
    /// object typed as having at least this shape (`Ty::Ext`) may be a
    /// prototype, whose slots compiled code may fold, so stores to one go
    /// through the runtime (`Vm::store_field`), which drops that code. Set
    /// too where an object left this shape for one that no transition
    /// leads to (`Vm::shape_extended_apart`), for [`Shape::is_stable`]; and
    /// on every shape a prototype is given ([`set_shape`]), which tells it
    /// from another object's own (`unique`: a class, whose `prototype` is
    /// read-only).
    pub(crate) proto_lineage: Cell<bool>,
    /// Compiled code stores to an object typed as having at least this
    /// shape straight into its slot, as no prototype has it
    /// ([`Shape::proto_lineage`]): one getting it drops the code.
    pub(crate) ext_store_relied: Cell<bool>,
    /// A delete's shared successor, or made from one by adding
    /// properties: a further delete takes the object to dictionary mode
    /// (see `Vm::delete_named`). Set when the shape is made.
    pub(crate) from_delete: bool,
    /// Host exotic / lazy-resolve flags for this shape and its prototype
    /// chain (`SHAPE_HOST_*`, `SHAPE_EXOTIC_PROTO`). Zero for every
    /// ordinary object, leaving inline and megamorphic caches untouched.
    pub(crate) exotic: Cell<u8>,
}

/// Field cells per chunk of a [`CellSlab`].
const SLAB_CELLS: usize = 512;

/// A VM's field cells, in chunks (returned to the allocator with the VM)
/// and the free ones of them, for the next cells made. (Each one `malloc`ed
/// on its own, and found unused by a walk of them all: del.js's million a
/// collection took 4.8 s of its 7.5 s of pauses.)
#[derive(Default)]
pub(crate) struct CellSlab {
    chunks: Vec<*mut FieldCell>,
    free: Vec<*mut FieldCell>,
    /// The latest chunk's cells not used yet.
    next: usize,
    live: usize,
}

impl CellSlab {
    fn layout() -> std::alloc::Layout {
        std::alloc::Layout::array::<FieldCell>(SLAB_CELLS).unwrap()
    }

    /// A new cell, for a slot table to have.
    pub fn alloc(&mut self) -> *const FieldCell {
        let p = self.free.pop().unwrap_or_else(|| {
            if self.next == 0 {
                let c = unsafe { std::alloc::alloc(CellSlab::layout()) }.cast::<FieldCell>();
                if c.is_null() {
                    std::alloc::handle_alloc_error(CellSlab::layout());
                }
                self.chunks.push(c);
                self.next = SLAB_CELLS;
            }
            self.next -= 1;
            unsafe { self.chunks.last().unwrap().add(self.next) }
        });
        unsafe { p.write(FieldCell::new()) };
        self.live += 1;
        p
    }

    /// Free `c`, for the next cell made.
    ///
    /// # Safety
    /// `c` must be one of its cells, which no slot table has, nor anything
    /// will read again.
    pub unsafe fn free(&mut self, c: *const FieldCell) {
        self.free.push(c.cast_mut());
        self.live -= 1;
    }

    /// The cells in use.
    pub fn len(&self) -> usize {
        self.live
    }
}

impl Drop for CellSlab {
    fn drop(&mut self) {
        for &c in &self.chunks {
            unsafe { std::alloc::dealloc(c.cast(), CellSlab::layout()) };
        }
    }
}

thread_local! {
    /// The field cells the slot tables dropped have left unused (their
    /// `tables` reached 0), for `Vm::free_condemned_shapes` to free.
    static UNUSED_CELLS: RefCell<Vec<*const FieldCell>> = RefCell::default();
}

/// Forget the cells slot tables have left unused, and return those that
/// `drop` leaves unused (see [`UNUSED_CELLS`]).
pub(crate) fn cells_left_unused(drop: impl FnOnce()) -> Vec<*const FieldCell> {
    UNUSED_CELLS.with_borrow_mut(Vec::clear);
    drop();
    UNUSED_CELLS.take()
}

/// A shape, owned like a box but in a slot of a chunk of shapes (each
/// thread's [`SHAPE_SLAB`]): freed into the chunk, for the next shape
/// made, rather than to the allocator. (Sass's 4.4M shapes that die, each
/// freed to `malloc` on its own, cost its collections' pauses twice as
/// long: cold memory, and `malloc_consolidate`.)
pub(crate) struct ShapeBox(std::ptr::NonNull<Shape>);

/// Shapes per chunk of [`SHAPE_SLAB`].
const SLAB_SHAPES: usize = 256;

/// A slot of a chunk of shapes: its shape (at its address), and whether
/// one is there (see [`is_shape_address`]).
#[repr(C)]
struct ShapeSlot {
    shape: std::mem::MaybeUninit<Shape>,
    used: bool,
}

/// Each thread's chunks of shapes (never returned to the allocator till
/// the thread ends, or its last shape is freed after) and their free
/// slots.
#[derive(Default)]
pub(crate) struct ShapeSlab {
    chunks: Vec<*mut ShapeSlot>,
    /// Their addresses, in order.
    sorted: Vec<usize>,
    free: Vec<*mut ShapeSlot>,
    /// The latest chunk's slots not used yet.
    next: usize,
}

thread_local! {
    static SHAPE_SLAB: RefCell<ShapeSlab> = RefCell::default();
    /// [`SHAPE_SLAB`] as it was destroyed with shapes still in its chunks
    /// (`None` if not): a VM outlives it, one the embedder keeps in a
    /// thread-local of its own, which the thread reached first so destroys
    /// last. Its shapes are freed into it, and the last frees it. (Without
    /// a destructor: never destroyed, reachable from any other's. A VM
    /// forgotten or leaked leaves its thread's slab here for good, as it
    /// leaves its heap.)
    static ORPHANED: Cell<Option<&'static mut ShapeSlab>> = const { Cell::new(None) };
}

impl ShapeSlab {
    fn layout() -> std::alloc::Layout {
        std::alloc::Layout::array::<ShapeSlot>(SLAB_SHAPES).unwrap()
    }

    /// Make `m`, memory of [`ShapeSlab::layout`] as the allocator gave it
    /// (null if it failed), the chunk the next shapes are made in.
    /// Zeroed: [`is_shape_address`] reads the `used` of slots not handed
    /// out yet, and the allocator may give back memory it had filled
    /// (#56).
    fn add_chunk(&mut self, m: *mut u8) {
        if m.is_null() {
            std::alloc::handle_alloc_error(ShapeSlab::layout());
        }
        // SAFETY: `m` is a block of the layout's size, this slab's from now.
        #[expect(clippy::disallowed_methods, reason = "fresh `malloc` memory, not the heap")]
        unsafe {
            std::ptr::write_bytes(m, 0, ShapeSlab::layout().size())
        };
        let c = m.cast::<ShapeSlot>();
        self.chunks.push(c);
        let i = self.sorted.partition_point(|&a| a < c as usize);
        self.sorted.insert(i, c as usize);
        self.next = SLAB_SHAPES;
    }

    /// The shapes in its chunks, made and not freed.
    fn handed_out(&self) -> usize {
        self.chunks.len() * SLAB_SHAPES - self.next - self.free.len()
    }
}

impl Drop for ShapeSlab {
    fn drop(&mut self) {
        if self.handed_out() != 0 {
            // `SHAPE_SLAB` destroyed before a VM: its chunks are left to
            // its shapes (see `ORPHANED`).
            ORPHANED.set(Some(Box::leak(Box::new(std::mem::take(self)))));
            return;
        }
        for &c in &self.chunks {
            unsafe { std::alloc::dealloc(c.cast(), ShapeSlab::layout()) };
        }
    }
}

/// Whether `a` is the address of a shape made on this thread and not yet
/// freed (live, a zombie, or condemned; any VM's): to tell a shape among
/// compiled code's constants, and the zombies among the words caches and
/// the JIT hold. (A set of the shapes' addresses took each shape an insert
/// and a remove: 9% of del.js, 130K shapes made and dropped a collection.)
pub(crate) fn is_shape_address(a: usize) -> bool {
    SHAPE_SLAB.with_borrow(|slab| {
        let i = slab.sorted.partition_point(|&c| c <= a);
        if i == 0 {
            return false;
        }
        let off = a - slab.sorted[i - 1];
        let size = size_of::<ShapeSlot>();
        off < SLAB_SHAPES * size && off.is_multiple_of(size) && unsafe { (*(a as *const ShapeSlot)).used }
    })
}

impl ShapeBox {
    pub fn new(s: Shape) -> ShapeBox {
        let p = SHAPE_SLAB.with_borrow_mut(|slab| {
            if let Some(p) = slab.free.pop() {
                return p;
            }
            if slab.next == 0 {
                slab.add_chunk(unsafe { std::alloc::alloc(ShapeSlab::layout()) });
            }
            slab.next -= 1;
            unsafe { slab.chunks.last().unwrap().add(slab.next) }
        });
        unsafe {
            p.write(ShapeSlot { shape: std::mem::MaybeUninit::new(s), used: true });
            ShapeBox(std::ptr::NonNull::new_unchecked(p.cast()))
        }
    }

    /// The shape's address, for what refers to it: the slab's own pointer,
    /// which no reference made of the box ends.
    pub fn as_ptr(&self) -> *const Shape {
        self.0.as_ptr()
    }
}

impl std::ops::Deref for ShapeBox {
    type Target = Shape;
    fn deref(&self) -> &Shape {
        unsafe { self.0.as_ref() }
    }
}

impl std::ops::DerefMut for ShapeBox {
    fn deref_mut(&mut self) -> &mut Shape {
        unsafe { self.0.as_mut() }
    }
}

impl Drop for ShapeBox {
    fn drop(&mut self) {
        let p = self.0.as_ptr();
        unsafe { std::ptr::drop_in_place(p) };
        let slot = p.cast::<ShapeSlot>();
        unsafe { (*slot).used = false };
        if SHAPE_SLAB.try_with(|slab| slab.borrow_mut().free.push(slot)).is_err() {
            free_orphaned(slot);
        }
    }
}

/// Free `slot` into [`ORPHANED`], the slab destroyed before the VM its
/// shape was of (the only way [`SHAPE_SLAB`] is gone while a shape is
/// not), and that slab with its last shape.
#[cold]
fn free_orphaned(slot: *mut ShapeSlot) {
    let Some(slab) = ORPHANED.take() else { return };
    slab.free.push(slot);
    if slab.handed_out() != 0 {
        ORPHANED.set(Some(slab));
        return;
    }
    // SAFETY: leaked from a `Box` by `ShapeSlab::drop`, and taken out of
    // `ORPHANED`, its only reference.
    drop(unsafe { Box::from_raw(slab) });
}

/// Keep shape `s` live for good: compiled code gives it to objects. (`s`
/// trusted live, see `raw`.)
#[inline]
pub(crate) fn pin_shape(s: *const Shape) {
    s.live().pinned.set(true)
}

/// Shape `s` found live by a full marking under way (if any). The marker
/// reads its mark for every object of it: written only if older. (`s`
/// trusted live, see `raw`.)
#[inline]
pub(crate) fn mark_shape(s: *const Shape) {
    use std::sync::atomic::Ordering::Relaxed;
    let epoch = crate::gc::code_epoch();
    if s.live().mark.load(Relaxed) < epoch {
        s.live().mark.store(epoch, Relaxed);
    }
}

/// Give object `o` shape `s`, which a full marking under way then finds
/// live: `o` may have been traced with its old shape (the collector's
/// barrier for shapes, which are Rust structures). (`o` and `s` trusted
/// live, see `raw`.) Panics if `s` is of another class than `o`, or has
/// more slots than `o` has room for (its out-of-line slots are grown
/// first).
#[inline]
pub(crate) fn set_shape(o: *mut Object, s: *const Shape) {
    // SAFETY: a live cell, never null here.
    let o = unsafe { Obj::from_ptr(o) };
    // (Where the slots are depends on the class: `layout::slots_offset`.)
    assert_eq!(s.live().class, o.class(), "a shape of another class");
    // Room for its slots: the first `capacity` in the object, the rest
    // out of line (`Shape::location`), which the caller grows first.
    if o.class() != Class::String {
        let (n, cap) = (s.live().slots.len(), s.live().capacity.get() as usize);
        assert!(
            n.min(cap) <= Object::inline_cap(o.ptr().cast_const())
                && n.saturating_sub(cap) <= crate::raw::values_cap(o.props()).unwrap_or(0),
            "no room for the shape's slots"
        );
    }
    if o.flags() & PROTOTYPE != 0 {
        prototype_moves(o.shape(), s);
    }
    // SAFETY: of `o`'s class, checked above. (Not `set_shape_unchecked`,
    // which asserts `o` is no prototype.) Atomic: see there.
    unsafe {
        (*o.ptr()).shape.set(s);
        mark_shape(s);
    }
}

/// [`set_shape`] without its tests of the class and of a prototype, for
/// the interpreter's cached transitions (the test of the class cost 1%
/// instructions on Octane's RayTrace and Splay without the JIT, that of
/// a prototype 1-2% more), which start from shared shapes: no prototype
/// has one (see [`prototype_moves`]).
///
/// # Safety
/// `s` must be a shape of `o`'s class.
#[inline]
pub(crate) unsafe fn set_shape_unchecked(o: *mut Object, s: *const Shape) {
    debug_assert_eq!(s.live().class, unsafe { Obj::from_ptr(o) }.class(), "a shape of another class");
    unsafe {
        debug_assert!((*o).flags & PROTOTYPE == 0, "a prototype's shape set unchecked");
        // (Atomic: the marker thread reads an old object's header while
        // the mutator gives it a shape; `Vm::add_shape`'s fence orders a
        // new shape's fields before this store.)
        (*o).shape.set(s);
        mark_shape(s);
    }
}

/// A prototype moves from shape `old` to `new`: compiled code's mark on
/// `old` ([`Shape::proto_relied`]) goes with it, whatever the change. One
/// that changes what lookups through the prototype find also drops the
/// code that relied on it (`Vm::prototype_reshaped`, asked before);
/// others (its elements' type generalized, say) keep the code, and the
/// next change is asked about `new`. Every shape write comes here but the
/// interpreter's cached transitions (`set_shape_unchecked`) and compiled
/// code's, which give shapes only to new objects and objects of shared
/// shapes, which no prototype has: so no path loses the mark.
#[cold]
#[inline(never)]
fn prototype_moves(old: *const Shape, new: *const Shape) {
    let (old, new) = (old.live(), new.live());
    // (A prototype's shape is its own (`Vm::make_prototype`): a shared one
    // would take inline caches' and compiled code's transitions, which
    // skip the prototype epoch, and carry the mark to other objects.)
    debug_assert!(new.unique, "a prototype given a shared shape");
    // (Compiled code may fold its slots: no store of its goes straight to
    // an object of this shape, see `Shape::proto_lineage`.)
    new.proto_lineage.set(true);
    // (The latest mark: an earlier epoch's is void.)
    let (o, n) = (old.proto_relied.get(), new.proto_relied.get());
    if o != 0 && (n == 0 || (o.wrapping_sub(n) as i32) > 0) {
        new.proto_relied.set(o);
    }
}

/// Property attributes: not writable, not enumerable, not configurable
/// (`Object.defineProperty`'s defaults; ordinary properties have none).
pub const READ_ONLY: u8 = 1;
pub const DONT_ENUM: u8 = 2;
pub const DONT_DELETE: u8 = 4;
/// An accessor property: its slot holds an array of the getter and the
/// setter (`undefined` where missing). Inline caches never cache one; the
/// runtime calls them (see `Vm::get`, `Vm::set`).
pub const ACCESSOR: u8 = 8;
/// Not an attribute: the attributes of a delete's transition, under the
/// name deleted (see `Vm::delete_named`).
pub const DELETED: u8 = 0x80;

crate::layout::same_layout!(Shape, crate::layout::ShapeHead: elems_code, family, push, class, proto);

/// The slots of a lineage of shapes, as V8 shares a descriptor array along
/// a transition chain: each shape has a prefix of it ([`Slots`]), and a
/// transition from the shape that has all of it appends in place, rather
/// than each shape copying its parent's slots (memory quadratic in an
/// object's properties: 114 MiB of PdfJS's, its literals having thousands).
///
/// Append-only and within a capacity fixed when made: what a prefix holds
/// never moves or changes, so its slices stay valid while the table grows
/// past them; a full table is copied, twice as large.
pub(crate) struct SlotTable {
    /// The property in each slot.
    keys: *mut Atom,
    /// Each slot's attributes ([`READ_ONLY`], [`DONT_ENUM`], [`DONT_DELETE`],
    /// [`ACCESSOR`]; 0 for an ordinary property).
    attrs: *mut u8,
    /// The type of the field in each slot, and whether it is constant (see
    /// [`FieldCell`]).
    fields: *mut *const FieldCell,
    len: Cell<u32>,
    cap: u32,
    /// Slot by property, over the first `indexed` slots: a long prefix is
    /// searched there (a table's keys are distinct, a lineage's slots).
    index: RefCell<crate::jit::HashMap<Atom, u32>>,
    indexed: Cell<u32>,
    /// Slots the lookups of a long prefix searched linearly, before it was
    /// indexed (see [`INDEX_AFTER`]).
    scanned: Cell<u32>,
}

/// Prefixes up to this long are searched linearly (V8's limit too).
const LINEAR_LOOKUP: u32 = 8;

/// A table is indexed once its lookups searched that many times its slots
/// linearly: as many as its index costs to build, about. (Indexed at their
/// first lookup, the tables of del.js's unique shapes, 31 slots each looked
/// up a few times, took 17% of it.)
const INDEX_AFTER: u32 = 4;

impl SlotTable {
    /// One allocation for a table's arrays (one each took sass three
    /// `malloc`s a shape): its field cells, keys and attributes, the
    /// offsets of the last two.
    fn layout(cap: u32) -> (std::alloc::Layout, usize, usize) {
        use std::alloc::Layout;
        let n = cap as usize;
        let (l, keys) =
            Layout::array::<*const FieldCell>(n).unwrap().extend(Layout::array::<Atom>(n).unwrap()).unwrap();
        let (l, attrs) = l.extend(Layout::array::<u8>(n).unwrap()).unwrap();
        (l, keys, attrs)
    }

    fn with_capacity(cap: u32) -> SlotTable {
        let (layout, keys, attrs) = SlotTable::layout(cap);
        let p = if layout.size() == 0 {
            std::ptr::NonNull::<*const FieldCell>::dangling().as_ptr().cast::<u8>()
        } else {
            let p = unsafe { std::alloc::alloc(layout) };
            if p.is_null() {
                std::alloc::handle_alloc_error(layout);
            }
            p
        };
        SlotTable {
            keys: unsafe { p.add(keys) }.cast(),
            attrs: unsafe { p.add(attrs) },
            fields: p.cast(),
            len: Cell::new(0),
            cap,
            index: RefCell::default(),
            indexed: Cell::new(0),
            scanned: Cell::new(0),
        }
    }

    fn push(&self, key: Atom, attrs: u8, field: *const FieldCell) {
        let n = self.len.get();
        assert!(n < self.cap);
        // (Past every prefix: no slice covers it.)
        unsafe {
            self.keys.add(n as usize).write(key);
            self.attrs.add(n as usize).write(attrs);
            self.fields.add(n as usize).write(field);
            (*field).tables.set((*field).tables.get() + 1);
        }
        self.len.set(n + 1);
    }

    /// The field cells of all its slots (of the lineage's longest shape).
    pub(crate) fn all_fields(&self) -> &[*const FieldCell] {
        unsafe { std::slice::from_raw_parts(self.fields, self.len.get() as usize) }
    }

    /// The bytes it takes (for `Vm::memory_stats`).
    pub(crate) fn bytes(&self) -> usize {
        size_of::<SlotTable>()
            + self.cap as usize * (size_of::<Atom>() + 1 + size_of::<*const FieldCell>())
            + self.index.borrow().capacity() * (size_of::<(Atom, u32)>() + 1)
    }
}

impl Drop for SlotTable {
    fn drop(&mut self) {
        // (The VM drops its shapes before its cells.)
        for &f in self.all_fields() {
            let n = unsafe { (*f).tables.get() } - 1;
            unsafe { (*f).tables.set(n) };
            if n == 0 {
                // (Destroyed, a VM dropped as its thread ends after it: no
                // `cells_left_unused` is collecting them, and the VM frees
                // its cells with its `CellSlab`.)
                let _ = UNUSED_CELLS.try_with(|u| u.borrow_mut().push(f));
            }
        }
        let (layout, ..) = SlotTable::layout(self.cap);
        if layout.size() != 0 {
            unsafe { std::alloc::dealloc(self.fields.cast(), layout) };
        }
    }
}

/// A shape's slots: the first `len` of a [`SlotTable`]. The field cells
/// they are made with must be live cells of the VM's `CellSlab`: each
/// counts the tables that have it, through its pointer.
#[derive(Clone)]
pub(crate) struct Slots {
    table: std::rc::Rc<SlotTable>,
    len: u32,
    /// The slots buried, of a dictionary shape's (see `bury`): none of any
    /// other shape's.
    holes: u32,
}

impl Slots {
    /// No slots.
    pub fn empty() -> Slots {
        Slots { table: std::rc::Rc::new(SlotTable::with_capacity(0)), len: 0, holes: 0 }
    }

    /// These slots, in a table of their own.
    pub fn new(keys: &[Atom], attrs: &[u8], fields: &[*const FieldCell]) -> Slots {
        assert!(keys.len() == attrs.len() && keys.len() == fields.len());
        let n = keys.len() as u32;
        let table = SlotTable::with_capacity(n);
        for i in 0..keys.len() {
            table.push(keys[i], attrs[i], fields[i]);
        }
        Slots { table: std::rc::Rc::new(table), len: n, holes: 0 }
    }

    /// These slots and one more: in place if they are all of their table
    /// and it has room, else in a copy (a branch of the lineage, or a full
    /// table) with room to grow.
    pub fn with(&self, key: Atom, attrs: u8, field: *const FieldCell) -> Slots {
        let t = &self.table;
        if t.len.get() == self.len && self.len < t.cap {
            t.push(key, attrs, field);
            return Slots { table: t.clone(), len: self.len + 1, holes: self.holes };
        }
        self.copy_with(key, attrs, field, (self.len + 1).max(4).next_power_of_two())
    }

    /// [`Slots::with`] in a table of their own with room for `size` slots
    /// (0: some).
    pub fn with_room(&self, key: Atom, attrs: u8, field: *const FieldCell, size: u32) -> Slots {
        let n = self.len + 1;
        self.copy_with(key, attrs, field, if size < n { n.max(4).next_power_of_two() } else { size })
    }

    fn copy_with(&self, key: Atom, attrs: u8, field: *const FieldCell, cap: u32) -> Slots {
        let table = SlotTable::with_capacity(cap);
        for i in 0..self.len as usize {
            table.push(self.keys()[i], self.attrs()[i], self.fields()[i]);
        }
        table.push(key, attrs, field);
        Slots { table: std::rc::Rc::new(table), len: self.len + 1, holes: self.holes }
    }

    pub fn len(&self) -> usize {
        self.len as usize
    }

    /// How many of the slots are buried (see `bury`).
    pub(crate) fn holes(&self) -> u32 {
        self.holes
    }

    /// A dictionary shape's slots (all of their table, its own): slot `k`
    /// removed in place. The last slot is dropped, and the buried ones
    /// before it; another is buried: its key becomes `hole` (a private
    /// name's atom no lookup asks for and no reflection lists), the slots
    /// after it staying where they are, as their values do
    /// (`Vm::dict_remove`, which compacts the slots once half are buried:
    /// moving them down at each removal made deleting a third of a
    /// table's 300,000 keys take 37 s).
    pub(crate) fn bury(&mut self, k: u32, hole: Atom) {
        let t = &self.table;
        debug_assert!(std::rc::Rc::strong_count(t) == 1 && t.len.get() == self.len && k < self.len);
        let mut index = t.index.borrow_mut();
        unsafe {
            let name = *t.keys.add(k as usize);
            if k < t.indexed.get() {
                index.remove(&name);
            }
            if k + 1 < self.len {
                t.keys.add(k as usize).write(hole);
                t.attrs.add(k as usize).write(READ_ONLY | DONT_ENUM | DONT_DELETE);
                self.holes += 1;
                return;
            }
            let mut n = self.len;
            loop {
                n -= 1;
                let f = *t.fields.add(n as usize);
                (*f).tables.set((*f).tables.get() - 1);
                if n == 0 || *t.keys.add(n as usize - 1) != hole {
                    break;
                }
                self.holes -= 1;
            }
            // (The buried slots' entry in the index, if any, is `hole`'s.)
            if n < t.indexed.get() {
                index.remove(&hole);
                t.indexed.set(n);
            }
            t.len.set(n);
            self.len = n;
        }
    }

    /// A dictionary shape's slots without the buried ones (`hole`'s), the
    /// others moved down in order: `moved(from, to)` for each that moves.
    /// Its index is made again as lookups come.
    pub(crate) fn compact(&mut self, hole: Atom, mut moved: impl FnMut(u32, u32)) {
        let t = &self.table;
        debug_assert!(std::rc::Rc::strong_count(t) == 1 && t.len.get() == self.len);
        let mut to = 0;
        unsafe {
            for from in 0..self.len {
                if *t.keys.add(from as usize) == hole {
                    let f = *t.fields.add(from as usize);
                    (*f).tables.set((*f).tables.get() - 1);
                    continue;
                }
                if to != from {
                    t.keys.add(to as usize).write(*t.keys.add(from as usize));
                    t.attrs.add(to as usize).write(*t.attrs.add(from as usize));
                    t.fields.add(to as usize).write(*t.fields.add(from as usize));
                    moved(from, to);
                }
                to += 1;
            }
        }
        debug_assert!(to + self.holes == self.len);
        t.len.set(to);
        self.len = to;
        self.holes = 0;
        t.index.borrow_mut().clear();
        t.indexed.set(0);
        t.scanned.set(0);
    }

    pub fn keys(&self) -> &[Atom] {
        unsafe { std::slice::from_raw_parts(self.table.keys, self.len as usize) }
    }

    pub fn attrs(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.table.attrs, self.len as usize) }
    }

    pub fn fields(&self) -> &[*const FieldCell] {
        unsafe { std::slice::from_raw_parts(self.table.fields, self.len as usize) }
    }

    /// The slot of `name`.
    pub fn lookup(&self, name: Atom) -> Option<u32> {
        if self.len <= LINEAR_LOOKUP {
            return self.keys().iter().position(|&k| k == name).map(|i| i as u32);
        }
        let t = &self.table;
        let all = t.len.get();
        if t.indexed.get() == 0 && t.scanned.get() < INDEX_AFTER * all {
            let i = self.keys().iter().position(|&k| k == name);
            t.scanned.set(t.scanned.get() + i.map_or(self.len, |i| i as u32 + 1));
            return i.map(|i| i as u32);
        }
        let mut index = t.index.borrow_mut();
        if t.indexed.get() < all {
            let keys = unsafe { std::slice::from_raw_parts(t.keys, all as usize) };
            for (i, &k) in keys.iter().enumerate().skip(t.indexed.get() as usize) {
                index.insert(k, i as u32);
            }
            t.indexed.set(all);
        }
        index.get(&name).copied().filter(|&i| i < self.len)
    }

    /// Whether `other`'s slots are the first of these. Slots of one table
    /// are, without a look at the keys: a table others share only grows
    /// at its end, and `bury` and `compact`, which change slots in
    /// place, are for a dictionary's table, its own.
    pub fn starts_with(&self, other: &Slots) -> bool {
        other.len <= self.len
            && (std::rc::Rc::ptr_eq(&self.table, &other.table)
                || (self.keys().starts_with(other.keys())
                    && self.attrs().starts_with(other.attrs())
                    && self.fields().starts_with(other.fields())))
    }

    /// The table, to count it once (`Vm::memory_stats`).
    pub(crate) fn table(&self) -> &SlotTable {
        &self.table
    }
}

/// The [`Slots`] of a shape: read as they are, and changed in place in the
/// two shapes of a single object that may be, through the shape's shared
/// references as its `Cell`s are:
///
/// - a dictionary shape's ([`Shape::dictionary`]), at any time;
/// - that of a builtin being made (`Vm::add_builtin_property`), before any
///   cache or compiled code has seen it.
///
/// Only the thread of the VM does, which only it reads them on: the marker
/// reads a shape's `mark`, `proto` and `parent` (`gc::mark_object_shape`).
/// So a change needs no more than that no reference into the slots
/// (`Shape::keys`, `attrs`, `fields`) be held across it.
pub(crate) struct ShapeSlots(std::cell::UnsafeCell<Slots>);

impl ShapeSlots {
    /// Put `slots` in their place.
    ///
    /// # Safety
    /// They must be one of the two shapes' above, and nothing hold a
    /// reference into them.
    pub(crate) unsafe fn set(&self, slots: Slots) {
        unsafe { *self.0.get() = slots };
    }
}

impl From<Slots> for ShapeSlots {
    fn from(slots: Slots) -> ShapeSlots {
        ShapeSlots(slots.into())
    }
}

impl std::ops::Deref for ShapeSlots {
    type Target = Slots;
    #[inline(always)]
    fn deref(&self) -> &Slots {
        // SAFETY: no reference is held across a change (`ShapeSlots::set`,
        // `Shape::dictionary_slots`).
        unsafe { &*self.0.get() }
    }
}

pub use crate::layout::{PUSH_WAYS, PushCache};

impl Drop for Shape {
    fn drop(&mut self) {
        let p = self.push.get();
        if !p.is_null() {
            drop(unsafe { Box::from_raw(p) });
        }
    }
}

impl Shape {
    /// `f` of the shape's [`PushCache`], made if it has none. (A borrow
    /// that can't outlive `f`: no two overlap. Compiled code reads the
    /// cache through `push`, never while this runs.)
    pub(crate) fn with_push_cache<T>(&self, f: impl FnOnce(&mut PushCache) -> T) -> T {
        if self.push.get().is_null() {
            self.push.set(Box::into_raw(Box::default()));
        }
        f(unsafe { &mut *self.push.get() })
    }
}

/// A value's key for [`PushCache`]: 1 for an int32, 2 for another
/// number, an object's shape, else 0 (its type is `Any`). Values of one key
/// have one [`FieldType`].
pub(crate) fn push_key(v: Value) -> u64 {
    if v.is_int32() {
        crate::layout::FIELD_INT
    } else if v.is_number() {
        crate::layout::FIELD_NUM
    } else if v.is_cell() && unsafe { !(*Obj::of(v).shape()).dictionary } {
        Obj::of(v).shape() as u64
    } else {
        crate::layout::FIELD_ANY
    }
}

impl Shape {
    /// The slots of dictionary shape `s` (see [`Shape::dictionary`]), to
    /// change in place (see [`ShapeSlots`]).
    ///
    /// # Safety
    /// `s` must be a live dictionary shape, and nothing hold a reference
    /// into its slots while the result is used.
    #[allow(clippy::mut_from_ref)]
    pub(crate) unsafe fn dictionary_slots<'a>(s: *const Shape) -> &'a mut Slots {
        debug_assert!(s.live().dictionary);
        unsafe { &mut *s.live().slots.0.get() }
    }

    pub fn lookup(&self, name: Atom) -> Option<u32> {
        self.slots.lookup(name)
    }

    /// Whether a full collection found no object could have it (see
    /// `Vm::sweep_shapes`).
    pub fn is_zombie(&self) -> bool {
        self.capacity.get() == u32::MAX
    }

    /// The property in each slot.
    pub fn keys(&self) -> &[Atom] {
        self.slots.keys()
    }

    /// Each slot's attributes.
    pub fn attrs(&self) -> &[u8] {
        self.slots.attrs()
    }

    /// Each slot's field cell.
    pub fn fields(&self) -> &[*const FieldCell] {
        self.slots.fields()
    }

    /// Whether no object of this shape has gained a property or moved to
    /// more general elements yet (V8's stable maps): an object known to have
    /// at least this shape has exactly it. Not for a prototype's (unique)
    /// shape, nor for arrays and strings, whose elements' type changes in
    /// compiled code (`array_push`). Nor once an object of it became a
    /// prototype ([`Shape::proto_lineage`]): it left for a copy of its
    /// own, which extends this one (`jit::extends`) and gains properties
    /// in no transition from it, so an object typed as having at least
    /// this shape (a join with the copy's, a field's type) may have them,
    /// shadowing what a load as cached for this shape takes from a
    /// prototype or as absent.
    pub fn is_stable(&self) -> bool {
        !self.unique
            && !self.left.get()
            && !self.proto_lineage.get()
            && !matches!(self.class, Class::Array | Class::String)
            && self.transitions.borrow().is_empty()
            && self.elem_transitions.borrow().is_empty()
    }

    /// The type of the field in slot `i`.
    pub fn field_type(&self, i: u32) -> FieldType {
        self.field_cell(i).get()
    }

    /// The type of the field in slot `i`, for the code of the function
    /// being compiled, which relies on it (see `FieldCell::deps`).
    pub fn field_type_relied(&self, i: u32) -> FieldType {
        let cell = self.field_cell(i);
        let code = COMPILING.with(Cell::get);
        if code != 0 {
            cell.relied.set(true);
            let vm = unsafe { &mut *crate::interp::current_vm() };
            let deps = vm.field_deps.entry(cell as *const FieldCell as usize).or_default();
            if deps.last() != Some(&code) && !deps.contains(&code) {
                deps.push(code);
                vm.relied_cells.entry(code).or_default().push(cell as *const FieldCell as usize);
            }
        }
        cell.get()
    }

    /// The cell of the field in slot `i`.
    pub fn field_cell(&self, i: u32) -> &FieldCell {
        unsafe { &*self.fields()[i as usize] }
    }

    /// Where slot `i` lives, as an inline cache records it: the byte offset
    /// of an in-object slot, or `!index` into the out-of-line slots.
    pub fn location(&self, i: u32) -> i32 {
        Shape::location_of(self.class, self.capacity.get(), i)
    }

    /// [`Shape::location`] for a shape of `class` with `capacity`
    /// in-object slots: what it depends on, read before its slots are
    /// borrowed to change (`Shape::dictionary_slots`).
    pub(crate) fn location_of(class: Class, capacity: u32, i: u32) -> i32 {
        if i < capacity {
            (crate::layout::slots_offset(class) + 8 * i as usize) as i32
        } else {
            !((i - capacity) as i32)
        }
    }
}

/// A cell (heap pointer) value as an object. All cells are objects so far.
#[inline(always)]
pub fn as_object(v: Value) -> *mut Object {
    v.to_bits() as *mut Object
}

/// A cell, as a handle whose header fields read without `unsafe` (through
/// `raw::ObjectPtr`).
///
/// The trust is where one is made: [`Obj::of`] takes a cell value, which
/// the crate alone makes (`Value::from_bits` is crate-internal, #71) and
/// which, held by Rust code, the native stack's conservative scan keeps
/// alive and in place.
/// The accessors read through the pointer, never through an `&Object`, so
/// they don't assert the absence of writes elsewhere (the marker thread
/// reads the header concurrently, the code writes through `*mut Object`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(transparent)]
pub(crate) struct Obj(std::ptr::NonNull<Object>);

impl Obj {
    /// `v` as a cell, if it is one.
    #[inline(always)]
    pub(crate) fn cell(v: Value) -> Option<Obj> {
        // (Not 0: `is_cell` excludes it.)
        v.is_cell().then(|| Obj(unsafe { std::ptr::NonNull::new_unchecked(as_object(v)) }))
    }

    /// The cell `v` is. Panics if `v` isn't one (where a test of
    /// `is_cell` came first, the check folds away).
    #[inline(always)]
    #[track_caller]
    pub(crate) fn of(v: Value) -> Obj {
        Obj::cell(v).expect("a cell")
    }

    /// The cell `o` points to: where code not converted to `Obj` yet hands
    /// one over.
    ///
    /// # Safety
    /// `o` must point to a live cell (as every `*mut Object` in the crate
    /// is trusted to, see `raw`), and not be null.
    #[inline(always)]
    pub(crate) unsafe fn from_ptr(o: *mut Object) -> Obj {
        debug_assert!(!o.is_null());
        Obj(unsafe { std::ptr::NonNull::new_unchecked(o) })
    }

    #[inline(always)]
    pub(crate) fn ptr(self) -> *mut Object {
        self.0.as_ptr()
    }
}

/// Cells `v` as slots, for a collection that moves them (`gc::Root`).
///
/// # Safety
/// Only a cell's new address, never null, may be written through them
/// (as the collector does when it moves one): `Obj` holds a non-null
/// pointer to a live cell.
#[expect(clippy::disallowed_methods, reason = "a slice of `Obj`s in Rust memory, not the heap")]
pub(crate) unsafe fn obj_slots(v: &mut [Obj]) -> &mut [*mut Object] {
    // SAFETY: `Obj` is a transparent `NonNull<Object>`, of `*mut Object`'s
    // layout.
    unsafe { std::slice::from_raw_parts_mut(v.as_mut_ptr().cast(), v.len()) }
}

/// The object `o` as a value. Crate-internal: a cell value is trusted to
/// be one (#71); a host gets the VM's objects as values (`Vm::global_object`).
#[inline(always)]
pub(crate) fn object_value(o: *mut Object) -> Value {
    Value::from_bits(o as u64)
}

pub(crate) use crate::heap::page_size;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locations() {
        let cells = [FieldCell::new(), FieldCell::new(), FieldCell::new()];
        let s = Shape {
            class: Class::Plain,
            proto: Value::NULL,
            capacity: Cell::new(2),
            slots: Slots::new(&[Atom(7), Atom(8), Atom(9)], &[0; 3], &[&cells[0], &cells[1], &cells[2]]).into(),
            elems: FieldType::None,
            elems_code: Cell::new(0),
            family: std::ptr::null(),
            push: Cell::new(std::ptr::null_mut()),
            unique: false,
            fixed: false,
            transitions: Default::default(),
            elem_transitions: Default::default(),
            relied: Cell::new(false),
            left: Cell::new(false),
            lineage_relied: Cell::new(false),
            parent: std::ptr::null(),
            mark: Default::default(),
            traced: Cell::new(0),
            pinned: Cell::new(false),
            dictionary: false,
            proto_relied: Cell::new(0),
            proto_lineage: Cell::new(false),
            ext_store_relied: Cell::new(false),
            from_delete: false,
            exotic: Cell::new(0),
        };
        assert_eq!(s.location(0), 32);
        assert_eq!(s.location(1), 40);
        assert_eq!(s.location(2), !0);
        assert_eq!(s.lookup(Atom(9)), Some(2));
        let mut heap = crate::heap::Heap::new();
        let o = heap.alloc_object(&s);
        assert!(object_value(o).is_cell());
        unsafe {
            *Object::slot(o, s.location(1)) = Value::from_i32(5);
            assert_eq!(*Object::inline(o, 1), Value::from_i32(5));
            assert_eq!(Obj::from_ptr(o).flags() & EXTERNAL, EXTERNAL);
        }
    }

    /// A shape of no properties, for the slab's tests.
    fn empty_shape() -> Shape {
        Shape {
            class: Class::Plain,
            proto: Value::NULL,
            capacity: Cell::new(0),
            slots: Slots::empty().into(),
            elems: FieldType::None,
            elems_code: Cell::new(0),
            family: std::ptr::null(),
            push: Cell::new(std::ptr::null_mut()),
            unique: false,
            fixed: false,
            transitions: Default::default(),
            elem_transitions: Default::default(),
            relied: Cell::new(false),
            left: Cell::new(false),
            lineage_relied: Cell::new(false),
            parent: std::ptr::null(),
            mark: Default::default(),
            traced: Cell::new(0),
            pinned: Cell::new(false),
            dictionary: false,
            proto_relied: Cell::new(0),
            proto_lineage: Cell::new(false),
            ext_store_relied: Cell::new(false),
            from_delete: false,
            exotic: Cell::new(0),
        }
    }

    /// A shape's slots change under the pointers and the shared references
    /// to it that objects and the VM have, which go on reading it. (For
    /// Miri: a write they don't allow shows nothing here otherwise.)
    #[test]
    fn slots_change_under_references_to_their_shape() {
        let cells = [FieldCell::new(), FieldCell::new()];
        let mut b = ShapeBox::new(empty_shape());
        let p = b.as_ptr();
        // (As `Vm::add_shape`.)
        b.family = p;
        let s = unsafe { &*p };
        // In a vector, as `Vm::shapes`.
        let all = vec![b];
        for (i, c) in cells.iter().enumerate() {
            let slots = s.slots.with(Atom(7 + i as u32), 0, c);
            // (From a shared reference, as `Live::live` gives.)
            let q: *const Shape = s;
            unsafe { (*q).slots.set(slots) };
            assert_eq!(s.lookup(Atom(7 + i as u32)), Some(i as u32));
            assert_eq!(unsafe { &*p }.keys().len(), i + 1);
            assert_eq!(all[0].keys().len(), i + 1);
        }
        drop(all);
    }

    /// The slots of a chunk of shapes not handed out yet are no shape's,
    /// even in memory the allocator had filled (#56).
    #[test]
    fn slots_not_handed_out_are_no_shapes() {
        std::thread::spawn(|| {
            let s = empty_shape();
            // The thread's first chunk in memory filled, `used` and all set,
            // as the allocator may give: given to the slab directly, not
            // freed for `malloc` to give back (which it may not: another
            // thread may take the block first).
            let m = unsafe {
                let m = std::alloc::alloc(ShapeSlab::layout());
                #[expect(clippy::disallowed_methods, reason = "fresh `malloc` memory, not the heap")]
                std::ptr::write_bytes(m, 1, ShapeSlab::layout().size());
                m
            };
            SHAPE_SLAB.with_borrow_mut(|slab| slab.add_chunk(m));
            let s = ShapeBox::new(s);
            let a = &*s as *const Shape as usize;
            let chunk = SHAPE_SLAB.with_borrow(|slab| (slab.chunks.len(), slab.chunks[0] as usize));
            assert_eq!(chunk, (1, m as usize), "the shape is not in the memory filled");
            let chunk = chunk.1;
            let size = size_of::<ShapeSlot>();
            let shapes = (0..SLAB_SHAPES).map(|i| chunk + i * size).filter(|&p| is_shape_address(p));
            assert_eq!(shapes.count(), 1);
            assert!(is_shape_address(a));
        })
        .join()
        .unwrap();
    }

    /// A shape outliving its thread's [`SHAPE_SLAB`], as one of a VM the
    /// embedder keeps in a thread-local of its own, reached first so
    /// destroyed last: its slot is freed into the chunks the slab left
    /// (not into freed memory, nor the destroyed slab), and the chunks
    /// with the last shape.
    #[test]
    fn shapes_outlive_their_slab() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        // (Observed in the destructor, checked after `join`: a failed
        // assert in a thread-local destructor would abort the process.)
        static FREED: AtomicUsize = AtomicUsize::new(0);
        static WRONG: AtomicUsize = AtomicUsize::new(0);
        struct Held(Vec<ShapeBox>);
        fn orphaned() -> bool {
            let s = ORPHANED.take();
            let r = s.is_some();
            ORPHANED.set(s);
            r
        }
        impl Drop for Held {
            fn drop(&mut self) {
                // The slab destroyed first (bit 0); orphaned while a shape
                // is out (bit 1); freed with the last shape (bit 2).
                if SHAPE_SLAB.try_with(|_| ()).is_ok() {
                    WRONG.fetch_or(1, SeqCst);
                }
                while let Some(b) = self.0.pop() {
                    if !orphaned() {
                        WRONG.fetch_or(2, SeqCst);
                    }
                    drop(b);
                    FREED.fetch_add(1, SeqCst);
                }
                if orphaned() {
                    WRONG.fetch_or(4, SeqCst);
                }
            }
        }
        thread_local!(static HELD: RefCell<Held> = const { RefCell::new(Held(Vec::new())) });
        std::thread::spawn(|| {
            HELD.with(|_| ());
            // Two chunks' worth, some freed before the thread ends.
            let mut b: Vec<_> = (0..SLAB_SHAPES + 10).map(|_| ShapeBox::new(empty_shape())).collect();
            b.truncate(SLAB_SHAPES - 5);
            HELD.with_borrow_mut(|h| h.0 = b);
        })
        .join()
        .unwrap();
        assert_eq!(WRONG.load(SeqCst), 0);
        assert_eq!(FREED.load(SeqCst), SLAB_SHAPES - 5);
    }
}
