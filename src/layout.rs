//! The memory compiled code shares with the runtime: cells, the heap's
//! side tables, inline caches, call sites, compiled regular expressions.
//!
//! The stencils (`stencils/stencils.rs`) are compiled on their own by
//! `build.rs`, without the runtime's crate, so what they read and write of
//! the runtime's memory is defined here, in a file both include (as
//! `value.rs`), and nowhere else. A type compiled code reads all of, or
//! that holds nothing but numbers and pointers, is defined here and used
//! by the runtime as is. A runtime type compiled code reads part of keeps
//! its own definition, with a mirror here whose fields [`same_layout!`]
//! checks at compile time against it, beside the runtime's definition.
//!
//! Stencils read cells through raw pointers: every accessor here is
//! `unsafe`, its contract that the pointer is to a live cell (or table)
//! of the kind it names.

use core::sync::atomic::{
    AtomicPtr, AtomicU8, AtomicU64, AtomicUsize,
    Ordering::{Acquire, Relaxed, Release},
};

use crate::value::Value;

/// Check at compile time that runtime type `$t` has `$m`'s fields at the
/// same offsets, `$m` a mirror of it or of its first fields. Invoked where
/// `$t`'s fields are visible.
macro_rules! same_layout {
    ($t:ty, $m:ty: $($f:ident),+ $(,)?) => {
        const _: () = {
            $(assert!(core::mem::offset_of!($t, $f) == core::mem::offset_of!($m, $f));)+
            assert!(size_of::<$m>() <= size_of::<$t>());
        };
    };
}
#[allow(unused_imports)]
pub(crate) use same_layout;

// ---- Cells ----

/// What an object is: its header's byte 8 (`Header::class`).
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Class {
    Plain,
    Array,
    /// A bytecode function: `code` is set, and its slot 0 is `prototype`.
    Function,
    /// A function implemented in Rust: `code` is set, with `native`.
    Native,
    /// A string: its UTF-16 code units follow its `code` word; `elems`
    /// points to them and `elems_len` is the length (as arrays', so
    /// `length` reads the same field). `code` holds the units' words (and
    /// the string's atom, once found: `object::Object::string_atom`); a
    /// cons string's (`elems` null) are its halves, `props` and `code`. A
    /// slice (`Vm::slice_string`) has no units of its own: its `elems`
    /// points into its parent's, in a large cell, and `props` holds that
    /// parent (null in any other flat string).
    String,
    /// A BigInt (a primitive: see `bigint`): its sign in its `aux`, its
    /// magnitude's 32-bit limbs in `elems` (a byte buffer), their count in
    /// `elems_len`.
    /// (Next to `Native` and `String`: ToBoolean of a cell of the three
    /// classes, and of no other, depends on more than its class, which
    /// compiled code tells with one range check, see the stencils'
    /// `jtotrue_dda`.)
    BigInt,
    /// A `Date`: its time value (milliseconds since the epoch, an `f64`) is
    /// kept in `code`'s bits (see `vm::date_value`).
    Date,
    /// An `ArrayBuffer`: `elems` points to its bytes, `elems_len` is their
    /// count.
    ArrayBuffer,
    /// A typed array (`Uint8Array`, …): `elems` points to its first
    /// element in its buffer's bytes, `elems_len` is its length, `kind` its
    /// element type (`object::TypedKind`), and `code` holds its buffer.
    TypedArray,
    /// A `RegExp`: `code` holds its compiled `regexp::Regex`.
    RegExp,
    /// A symbol (a primitive: see `symbol`): its key atom in `elems_len`,
    /// its description in `code`'s bits.
    Symbol,
    /// An array's or a string's iterator: `code`'s bits are its state, a
    /// hidden array (see `symbol::new_iterator`).
    ArrayIterator,
    /// A generator object: `code`'s bits are its state, a hidden array
    /// (see `generator`).
    Generator,
    /// A wrapper object (`new Number(1)`, `new String("s")`, `new
    /// Boolean(true)`): `code`'s bits are the primitive (a value, which the
    /// collector traces: a string is a cell).
    Wrapper,
    /// A `Map`: `code`'s bits are a hidden array holding a header (its hash
    /// index, …) and its entries, `k0, v0, k1, v1, …` (a deleted entry's
    /// slots are holes). See `collections`.
    Map,
    /// A `Set`: as [`Class::Map`], the entries `k0, k1, …`.
    Set,
    /// A `WeakMap`: as [`Class::Map`], its keys held weakly (see
    /// `collections`).
    WeakMap,
    /// A `WeakSet`: as [`Class::Set`].
    WeakSet,
    /// A `DataView`: laid out as a [`Class::TypedArray`] (`elems` points
    /// to its first byte in its buffer, `elems_len` is its byte length,
    /// `code` holds its buffer), with no element type.
    DataView,
    /// A `Map` or `Set` iterator: `code`'s bits are the entries array it
    /// walks, `elems_len` its next position, its `aux` what it yields (see
    /// `collections::IterMode`).
    CollectionIterator,
    /// A `Promise`: `code`'s bits are a hidden array holding its state,
    /// result and reactions. See `promise`.
    Promise,
    /// A proxy whose target isn't callable (one whose target is, is a
    /// native function): see `proxy`.
    Proxy,
    /// A `WeakRef`: as a [`Class::WeakSet`] of its target alone (cleared
    /// once the target dies).
    WeakRef,
    /// A `FinalizationRegistry`: as a [`Class::WeakMap`] of its
    /// unregister tokens' registration counts, its cleanup callback in
    /// slot 0 (see `collections`).
    FinalizationRegistry,
    /// An iterator helper, or `Iterator.from`'s wrapper: `code`'s bits
    /// are its state, a hidden array (see `iterator`).
    IteratorHelper,
    /// A `DisposableStack` or `AsyncDisposableStack`: `code`'s bits are
    /// its state, a hidden array (see `dispose`).
    DisposableStack,
    /// A `SharedArrayBuffer`: as [`Class::ArrayBuffer`], its bytes in a
    /// block outside the heap, which agents share (see `typed::Block`).
    SharedArrayBuffer,
    /// A Temporal object: its internal slots in bytes `elems` points to
    /// (see `temporal`).
    Temporal,
    /// An `Intl` object (an `Intl.Collator`): its internal slots in hidden
    /// in-object slots, beyond its shape's capacity, as a native closure's
    /// data (see `promise::native_closure`, and `intl`).
    Intl,
    /// A RegExp String Iterator (`matchAll`'s): `code`'s bits are its
    /// state, a hidden array (see `builtins::regexp_string_iterator`).
    RegExpStringIterator,
    /// An object of the host's, carrying data of the host's: `code` holds
    /// the `cx::HostData` box the VM owns for it, which the marking
    /// follows (`gc::mark_host_data`) and a full one drops when nothing
    /// holds it (`Vm::prune_host_data`). `aux` holds the slots the host
    /// keeps JavaScript values in, a buffer of values the marking traces
    /// as it traces a promise's state, or null for none
    /// (`Vm::host_object_with_slots`). A plain object in everything
    /// JavaScript can see (see `crate::cx`, `Vm::host_object`).
    Host,
}

/// [`Class`] numbers as a header's byte holds them, for patterns.
pub mod class {
    use super::Class;
    pub const PLAIN: u8 = Class::Plain as u8;
    pub const ARRAY: u8 = Class::Array as u8;
    pub const FUNCTION: u8 = Class::Function as u8;
    pub const NATIVE: u8 = Class::Native as u8;
    pub const STRING: u8 = Class::String as u8;
    pub const DATE: u8 = Class::Date as u8;
    pub const TYPED_ARRAY: u8 = Class::TypedArray as u8;
    pub const SYMBOL: u8 = Class::Symbol as u8;
    pub const BIGINT: u8 = Class::BigInt as u8;
    // (`NATIVE..=BIGINT` is the three classes whose cells' ToBoolean
    // needs more than the class: see `Class::BigInt`.)
    const _: () = assert!(NATIVE + 1 == STRING && STRING + 1 == BIGINT);
}

/// Flag of [`Header::flags`]: the object is reachable from outside the
/// internal heap (`object::EXTERNAL`, with the other flags).
pub const EXTERNAL: u8 = 1;
/// Flag: the object has integer keys too far past its elements to store
/// there: named properties (their decimal strings), which keyed accesses
/// check after the elements (`object::SPARSE`; see `Vm::set_keyed`).
pub const SPARSE: u8 = 4;
/// Flag: its elements can't be deleted (`Object.seal`).
pub const SEALED: u8 = 16;
/// Flag: its elements can't be written either (`Object.freeze`).
pub const FROZEN: u8 = 32;
/// Flag: an array's `length` is read-only (`Object.freeze`, or
/// `Object.defineProperty` with `writable: false`).
pub const LENGTH_READ_ONLY: u8 = 64;
/// Flag: a plain object is a mapped `arguments` object whose frame runs
/// (`object::MAPPED`): its elements may be stale copies of its
/// parameters, so compiled code reading elements in place leaves it to
/// the runtime (`Vm::mapped_get`). The bit is `LENGTH_READ_ONLY` in
/// arrays and `RAW_JSON` in other plain objects, which are frozen (a
/// frozen `arguments` object maps nothing).
pub const MAPPED: u8 = 64;
/// Flag: an array's `length` isn't `elems_len`, which counts its dense
/// prefix only: it and the elements past the prefix are in the far store
/// (`far::FAR`). The bit is another flag in functions, errors and buffers.
pub const FAR: u8 = 128;

/// An object's header: `object::Object`'s fields, as compiled code sees
/// them (the shape and the code as addresses), 32 bytes ([`HEADER_BYTES`]).
/// A plain object's or an array's in-object slots follow it; the other
/// classes' first have the words [`extra_words`] counts: `code`, and for a
/// few a word of their own (`object::Object::aux`). So a slot's offset
/// depends on the class ([`slots_offset`]).
///
/// # The header word
///
/// A cell's first word is its header word: an object's shape (bit 0
/// clear), or another cell's kind and length (`heap::VALUES` and the
/// others). It is the one word of a cell's header that changes while the
/// marker thread may read it concurrently, so every access to it follows
/// this contract:
/// - **Writers** are the mutator thread alone. An old object's shape
///   changes through `object::set_shape` (a Relaxed atomic store) and the
///   stencils' `set_shape` (`set_tr*`, `set_tro*`, the megamorphic store,
///   `array_push`'s transition: the same store). A weak collection's
///   entries buffer turns from `VALUES` to `WEAK_VALUES`
///   (`collections::weaken`, Relaxed, length kept). Every other write is
///   to a young cell, which the marker skips, or in a pause.
/// - **A shape stored is published:** it was made by `Vm::add_shape`,
///   whose `fence(Release)` comes after the shape's initialization and
///   before any store of its address, on the same thread. Compiled code
///   stores only shapes that already existed (patched in, or read from a
///   cache Rust filled after making them). Each store is one aligned
///   64-bit store, never split or merged (atomic, Relaxed), so an
///   aligned `mov` on x86-64 or `str` on arm64, both single-copy atomic.
///   In hardware terms: on arm64 the fence is a `dmb ish`, which orders
///   every store before it ahead of every store after it, compiled
///   code's plain `str` included; on x86-64 it is a compiler barrier
///   only, stores becoming visible in program order (TSO).
/// - **The concurrent reader** is the marker thread's `drain_to_in`. It
///   loads the word once, with Acquire (`ldar`, or `ldapr` with RCpc, on
///   arm64, which orders the loads through the shape after it; a `mov`
///   on x86-64), and passes it down (`trace_with`, `heap::cell_size_with`,
///   `mark_object_shape`, `mark_function_code`): nothing on that path
///   reads the word again, so the shape it follows is the one it
///   acquired. The class and the in-object capacity it reads too (the
///   next word's `class`, `kind`, `cap_hi`) never change once a cell is
///   allocated; the mutator writes that word's `flags` and `elems_len`
///   bytes, which the marker doesn't read.
/// - Code with the mutator stopped (pauses, `drain_parallel`, card
///   scanning, the verifier) reads the word plainly; the mutator's own
///   reads are plain too (it is the only writer).
///
/// # The other words, and what the marker relies on
///
/// The marker thread reads a cell's other words while the mutator
/// writes them too: an object's slots, `props`, `elems` and `code`, an
/// array's values, a function's upvalue pointers, an upvalue's `closed`.
/// Each store to one of a cell that may be old, and each of the marker's
/// loads, is a Relaxed atomic access ([`Word`]); the metadata bytes,
/// which both threads write, are accessed as [`meta_load`] says. Two
/// invariants make Relaxed enough, and the marker's reads of memory no
/// atomic orders safe:
/// - **The marker never follows a pointer to a young cell.** A cell is
///   allocated young (`YOUNG` in its metadata), and only a pause makes it
///   old: the marker reads a young cell's metadata byte (`YOUNG`, or the
///   0 it had before, either of which it stops at) and nothing else of
///   it. So every cell it traces was initialized before a pause handed
///   the marking over to it, under a mutex (`gc::Marker`): that is the
///   happens-before its plain reads of the cell's class and capacity
///   need, and of the Rust data the cell pointed to then (a shape given
///   since is published as the header word's contract above says).
/// - **Nothing the marker may reach is freed while it marks.** Cells
///   die only in pauses (large cells, `free_large`; young ones, in a
///   minor collection) or once marking ended (the sweep, its blocks
///   given back to allocation in `absorb_sweep`); shapes, codes,
///   compiled patterns, the host's data and compiled code only in pauses
///   (`free_condemned_shapes`, `free_zombies`, `condemn_codes`,
///   `prune_regexps`, `prune_host_data`, `jit::free_retired`).
///
/// Of the Rust data cells point to, the marker reads: of a `Shape`,
/// `mark` (atomic, which it stores), `proto` and `parent`
/// (`gc::mark_object_shape`, only in a marking that collects shapes);
/// of a function's `vm::Code`, `upvalues`' length (sizing and tracing
/// the closure, never changed once loaded) and `mark` (atomic, stored);
/// of a RegExp's `regexp::Regex`, `mark` (atomic, stored), reached
/// through `code` loaded with Acquire, which `RegExp.prototype.compile`
/// stores with Release; of a host object's `cx::HostData`, `mark`
/// (atomic, stored), reached through `code` loaded Relaxed, which is
/// written once when the object is made and never replaced
/// (`Vm::host_object`, whose `aux` word is written once there too). The
/// mutator never takes a `&mut` to a whole `Code` or `Shape` the marker
/// may be reading: it writes the fields it changes through raw places
/// (`Vm::load_functions`) or a cell (`object::ShapeSlots`).
#[repr(C)]
pub struct Header {
    pub shape: u64,
    /// A [`Class`], as a byte: compiled code compares it with [`class`]'s
    /// numbers (as a `Class`, every load would assert it is one).
    pub class: u8,
    pub flags: u8,
    /// A typed array's element type; for any other object the low byte of
    /// its in-object capacity.
    pub kind: u8,
    pub cap_hi: u8,
    pub elems_len: u32,
    /// The out-of-line slots: an array of values, its capacity in its
    /// header word ([`props_cap`]).
    pub props: *mut Value,
    /// Elements (an array of values, as `props`: [`elems_cap`]), a
    /// string's units, a typed array's first element.
    pub elems: *mut u8,
    /// The word after the header, of the classes with one (not of a plain
    /// object nor an array, whose first slot is there): a function's code,
    /// the bits of what other classes hold.
    pub code: u64,
}

/// An object's header in bytes: where a plain object's or an array's
/// in-object slots start.
pub const HEADER_BYTES: usize = core::mem::offset_of!(Header, code);
const _: () = assert!(HEADER_BYTES == 32);

// The four words the concurrent marker loads once and follows, at the
// offsets `build/verify.rs`'s `MARKER_WORDS` checks the stencils' stores
// against: moving one without moving those fails here.
const _: () = {
    assert!(core::mem::offset_of!(Header, shape) == 0);
    assert!(core::mem::offset_of!(Header, props) == 16);
    assert!(core::mem::offset_of!(Header, elems) == 24);
    assert!(core::mem::offset_of!(Header, code) == 32);
};
/// An object's header in words: a cell for a plain object or an array has
/// this many and its in-object slots.
pub const HEADER_WORDS: usize = HEADER_BYTES / 8;

/// Words between an object's header and its in-object slots, by class:
/// none for plain objects and arrays (most objects), else `code` (see
/// [`Class`]), and an `aux` word too for buffers, views, collection
/// iterators, BigInts, native functions (`object::Object::aux`) and the
/// host's objects (`object::Object::host_slots`). Indexed by the class's byte.
pub const EXTRA_WORDS: [u8; 32] = {
    let mut t = [1u8; 32];
    t[Class::Plain as usize] = 0;
    t[Class::Array as usize] = 0;
    t[Class::ArrayBuffer as usize] = 2;
    t[Class::SharedArrayBuffer as usize] = 2;
    t[Class::TypedArray as usize] = 2;
    t[Class::DataView as usize] = 2;
    t[Class::CollectionIterator as usize] = 2;
    t[Class::BigInt as usize] = 2;
    t[Class::Host as usize] = 2;
    t[Class::Native as usize] = 2;
    t
};
const _: () = assert!((Class::Host as usize) < 32);

/// [`EXTRA_WORDS`] of `class`.
#[inline(always)]
pub const fn extra_words(class: Class) -> usize {
    EXTRA_WORDS[class as usize] as usize
}

/// The byte offset of the first in-object slot of an object of `class`.
#[inline(always)]
pub const fn slots_offset(class: Class) -> usize {
    HEADER_BYTES + 8 * extra_words(class)
}

/// Concatenations at least this long make cons strings (`Vm::new_cons`);
/// shorter ones are copied flat, compiled code's too (`concat_short`).
/// V8 makes cons strings from 13 units: copying until 256 made `+=` a
/// character at a time copy its string over and over (Crypto: 65% of its
/// allocation), and Splay's keys flat.
pub const CONS_MIN: usize = 24;

/// The header of the cell at `p`.
#[inline(always)]
pub fn header<T>(p: *const T) -> *mut Header {
    p as *mut Header
}

/// The header of cell `v`.
#[inline(always)]
pub fn cell(v: Value) -> *mut Header {
    v.to_bits() as *mut Header
}

/// The cell payload pointer `p` points into (an object's `props` or
/// `elems`, an upvalue): its header word comes first.
///
/// # Safety
/// `p` must point at a cell's payload.
#[inline(always)]
pub unsafe fn payload_cell<T>(p: *const T) -> *const u8 {
    unsafe { (p as *const u8).sub(8) }
}

/// The header's second word, from `class` through `elems_len`: an object
/// of class `class` with flags `flags` and `cap` in-object slots (below
/// 65536), no elements.
#[inline(always)]
pub const fn header_word(class: Class, flags: u8, cap: u64) -> u64 {
    class as u64 | (flags as u64) << 8 | cap << 16
}

/// The capacity of the array of values whose payload `p` is, from its
/// header word (`VALUES | cap << 32`: the 32 bits before `p`, as both
/// targets are little-endian); 0 for none (`p` null).
///
/// # Safety
/// `p` must be null or an array of values' payload.
#[inline(always)]
pub unsafe fn values_cap<T>(p: *const T) -> u32 {
    const _: () = assert!(cfg!(target_endian = "little"));
    if p.is_null() { 0 } else { unsafe { *(p as *const u32).sub(1) } }
}

/// The out-of-line slots' capacity of the object at `h`: their cell's.
///
/// # Safety
/// `h` must be an object's header, its `props` null or out-of-line slots.
#[inline(always)]
pub unsafe fn props_cap(h: *const Header) -> u32 {
    unsafe { values_cap((*h).props) }
}

/// The elements' capacity of the object at `h`: their cell's.
///
/// # Safety
/// `h` must be an object's header, its `elems` null or an array of values.
#[inline(always)]
pub unsafe fn elems_cap(h: *const Header) -> u32 {
    unsafe { values_cap((*h).elems) }
}

/// Write the header word of a new object at `h` ([`header_word`]).
///
/// # Safety
/// `h` must be a new object's header.
#[inline(always)]
pub unsafe fn set_header_word(h: *mut Header, word: u64) {
    unsafe { *(&raw mut (*h).class).cast::<u64>() = word }
}

/// The bits of [`Header`]'s third 32-bit word that hold `class` and `kind`
/// (`flags` masked off): a typed array of kind `k` has `TypedArray as u32
/// | k << 16` there.
pub const CLASS_KIND: u32 = 0x00ff_00ff;

/// The 32 bits of the header at `h` from `class`, masked by [`CLASS_KIND`].
///
/// # Safety
/// `h` must be an object's header.
#[inline(always)]
pub unsafe fn class_kind(h: *const Header) -> u32 {
    unsafe { *(&raw const (*h).class).cast::<u32>() & CLASS_KIND }
}

// ---- Words the marker reads ----

/// A word of a cell, other than its header word, that the marker thread
/// may read while the mutator writes it: an object's slots, `props`,
/// `elems` and `code`, an array's values, a function's upvalue pointers,
/// an upvalue's `closed`. A plain access racing any other access is
/// undefined behavior in Rust's memory model, so the stores to such a
/// word of a cell that may be old, and the marker's loads, are Relaxed
/// atomic accesses ([`load_word`], [`store_word`], [`copy_words`]): each
/// one aligned 64-bit access, never split or merged, a plain `mov` on
/// x86-64 and `ldr`/`str` on arm64, both single-copy atomic. The
/// mutator's own loads may stay plain (it is the only writer), and so
/// may stores to a young cell (the marker skips it) or made in a pause.
///
/// Relaxed is enough for a word that is a value or a payload pointer:
/// the marker follows it only to an old cell, which a pause handed over
/// to it (see "The other words" at [`Header`]). A word the marker
/// follows into Rust data, a RegExp's `code`, is stored with Release and
/// loaded with Acquire instead.
pub trait Word: Copy {
    /// The word at `p`, with a Relaxed atomic load.
    ///
    /// # Safety
    /// `p` must be aligned and point to a readable word.
    unsafe fn load(p: *const Self) -> Self;

    /// `v` stored at `p`, with a Relaxed atomic store.
    ///
    /// # Safety
    /// `p` must be aligned and point to a writable word.
    unsafe fn store(p: *mut Self, v: Self);

    /// `v` stored at `p`, with a Release atomic store.
    ///
    /// # Safety
    /// As [`Word::store`].
    unsafe fn store_release(p: *mut Self, v: Self);

    /// The word at `p`, with an Acquire atomic load.
    ///
    /// # Safety
    /// As [`Word::load`].
    unsafe fn load_acquire(p: *const Self) -> Self;
}

impl Word for Value {
    #[inline(always)]
    unsafe fn load(p: *const Self) -> Self {
        unsafe { Value::from_bits(AtomicU64::from_ptr(p as *mut u64).load(Relaxed)) }
    }
    #[inline(always)]
    unsafe fn store(p: *mut Self, v: Self) {
        unsafe { AtomicU64::from_ptr(p.cast()).store(v.to_bits(), Relaxed) }
    }
    #[inline(always)]
    unsafe fn store_release(p: *mut Self, v: Self) {
        unsafe { AtomicU64::from_ptr(p.cast()).store(v.to_bits(), Release) }
    }
    #[inline(always)]
    unsafe fn load_acquire(p: *const Self) -> Self {
        unsafe { Value::from_bits(AtomicU64::from_ptr(p as *mut u64).load(Acquire)) }
    }
}

impl Word for u64 {
    #[inline(always)]
    unsafe fn load(p: *const Self) -> Self {
        unsafe { AtomicU64::from_ptr(p.cast_mut()).load(Relaxed) }
    }
    #[inline(always)]
    unsafe fn store(p: *mut Self, v: Self) {
        unsafe { AtomicU64::from_ptr(p).store(v, Relaxed) }
    }
    #[inline(always)]
    unsafe fn store_release(p: *mut Self, v: Self) {
        unsafe { AtomicU64::from_ptr(p).store(v, Release) }
    }
    #[inline(always)]
    unsafe fn load_acquire(p: *const Self) -> Self {
        unsafe { AtomicU64::from_ptr(p.cast_mut()).load(Acquire) }
    }
}

impl Word for usize {
    #[inline(always)]
    unsafe fn load(p: *const Self) -> Self {
        unsafe { AtomicUsize::from_ptr(p.cast_mut()).load(Relaxed) }
    }
    #[inline(always)]
    unsafe fn store(p: *mut Self, v: Self) {
        unsafe { AtomicUsize::from_ptr(p).store(v, Relaxed) }
    }
    #[inline(always)]
    unsafe fn store_release(p: *mut Self, v: Self) {
        unsafe { AtomicUsize::from_ptr(p).store(v, Release) }
    }
    #[inline(always)]
    unsafe fn load_acquire(p: *const Self) -> Self {
        unsafe { AtomicUsize::from_ptr(p.cast_mut()).load(Acquire) }
    }
}

impl<T> Word for *mut T {
    #[inline(always)]
    unsafe fn load(p: *const Self) -> Self {
        unsafe { AtomicPtr::from_ptr(p.cast_mut()).load(Relaxed) }
    }
    #[inline(always)]
    unsafe fn store(p: *mut Self, v: Self) {
        unsafe { AtomicPtr::from_ptr(p).store(v, Relaxed) }
    }
    #[inline(always)]
    unsafe fn store_release(p: *mut Self, v: Self) {
        unsafe { AtomicPtr::from_ptr(p).store(v, Release) }
    }
    #[inline(always)]
    unsafe fn load_acquire(p: *const Self) -> Self {
        unsafe { AtomicPtr::from_ptr(p.cast_mut()).load(Acquire) }
    }
}

impl<T> Word for *const T {
    #[inline(always)]
    unsafe fn load(p: *const Self) -> Self {
        unsafe { AtomicPtr::<T>::from_ptr(p.cast_mut().cast()).load(Relaxed).cast_const() }
    }
    #[inline(always)]
    unsafe fn store(p: *mut Self, v: Self) {
        unsafe { AtomicPtr::from_ptr(p.cast()).store(v.cast_mut(), Relaxed) }
    }
    #[inline(always)]
    unsafe fn store_release(p: *mut Self, v: Self) {
        unsafe { AtomicPtr::from_ptr(p.cast()).store(v.cast_mut(), Release) }
    }
    #[inline(always)]
    unsafe fn load_acquire(p: *const Self) -> Self {
        unsafe { AtomicPtr::<T>::from_ptr(p.cast_mut().cast()).load(Acquire).cast_const() }
    }
}

/// The word at `p`, which the mutator may be writing (see [`Word`]).
///
/// # Safety
/// As [`Word::load`].
#[inline(always)]
pub unsafe fn load_word<T: Word>(p: *const T) -> T {
    unsafe { T::load(p) }
}

/// Store `v` at `p`, a word the marker may be reading (see [`Word`]).
///
/// # Safety
/// As [`Word::store`].
#[inline(always)]
pub unsafe fn store_word<T: Word>(p: *mut T, v: T) {
    unsafe { T::store(p, v) }
}

/// `memmove` of `n` values from `src` to `dst`, either in a cell the
/// marker may be reading: word by word ([`store_word`]), first to last
/// unless `dst` overlaps the end of `src`. (Not `ptr::copy`: `memmove`
/// may copy in pieces smaller than a word, `rep movsb` on x86-64, and the
/// marker would follow a torn value as a cell.)
///
/// # Safety
/// `src` must point to `n` readable values and `dst` to `n` writable ones.
#[inline]
pub unsafe fn copy_words(src: *const Value, dst: *mut Value, n: usize) {
    unsafe {
        if dst.cast_const() <= src || dst.cast_const() >= src.add(n) {
            for k in 0..n {
                store_word(dst.add(k), *src.add(k));
            }
        } else {
            for k in (0..n).rev() {
                store_word(dst.add(k), *src.add(k));
            }
        }
    }
}

/// Swap the values at `a` and `b`, in a cell the marker may be reading
/// ([`store_word`]).
///
/// # Safety
/// `a` and `b` must point to writable values.
#[inline(always)]
pub unsafe fn swap_words(a: *mut Value, b: *mut Value) {
    unsafe {
        let (x, y) = (*a, *b);
        store_word(a, y);
        store_word(b, x);
    }
}

/// A field of an object's header the marker thread reads while the
/// mutator writes it (`object::Object`'s `shape`, `props`, `elems`): its
/// stores are Relaxed atomic ones ([`Racy::set`]), or Release ones where
/// the marker follows the word into memory written just before
/// ([`Racy::publish`]), and there is no plain store, so that one can't be
/// written by mistake (#217, #220). The mutator, its only writer, reads it
/// plainly ([`Racy::get`]); another thread reads it with an atomic load
/// ([`Racy::load`]). A store costs what a plain one does: a `mov`, a
/// `str` (`stlr` for `publish` on arm64). The stores are the crate's
/// alone: the collector follows the word, so safe code outside, given an
/// `&Object`, must not be able to point it anywhere.
#[repr(transparent)]
pub struct Racy<T: Word>(core::cell::UnsafeCell<T>);

impl<T: Word> Racy<T> {
    /// The word, read by the mutator (which alone writes it), or in a
    /// pause.
    #[inline(always)]
    pub fn get(&self) -> T {
        unsafe { *self.0.get() }
    }

    /// The word, read on another thread than the mutator's (the marker's).
    #[inline(always)]
    pub fn load(&self) -> T {
        unsafe { T::load(self.0.get()) }
    }

    /// Store `v`, with a Relaxed atomic store.
    #[inline(always)]
    pub(crate) fn set(&self, v: T) {
        unsafe { T::store(self.0.get(), v) }
    }

    /// Store `v` with a Release store, for the marker to read with
    /// [`Racy::acquire`]: what was written before it is seen with it.
    #[inline(always)]
    pub(crate) fn publish(&self, v: T) {
        unsafe { T::store_release(self.0.get(), v) }
    }

    /// The word, read on another thread with an Acquire load (see
    /// [`Racy::publish`]).
    #[inline(always)]
    pub fn acquire(&self) -> T {
        unsafe { T::load_acquire(self.0.get()) }
    }

    /// Where the word is (for a barrier's card, or compiled code).
    #[inline(always)]
    pub fn addr(&self) -> *const T {
        self.0.get()
    }
}

/// A field of an object's header the marker reads and follows into Rust
/// data (`object::Object`'s `code`: a function's `Code`, a `RegExp`'s
/// compiled pattern): stored with Release ([`Published::publish`]) and
/// loaded by the marker with Acquire ([`Published::acquire`]), so that it
/// never sees the pointer before what it points to (#217). A new cell's,
/// which no other thread reads yet, may be stored plainly
/// ([`Published::init`]: `stlr` costs on arm64, and every closure made
/// stores one).
#[repr(transparent)]
pub struct Published<T: Word>(core::cell::UnsafeCell<T>);

impl<T: Word> Published<T> {
    /// The word, read by the mutator (which alone writes it), or in a
    /// pause.
    #[inline(always)]
    pub fn get(&self) -> T {
        unsafe { *self.0.get() }
    }

    /// The word, read on another thread with a Relaxed load: where it
    /// isn't followed into memory written before it (a string's count),
    /// or is never replaced once the cell is old (a function's code),
    /// stored before a pause, which orders it.
    #[inline(always)]
    pub fn load(&self) -> T {
        unsafe { T::load(self.0.get()) }
    }

    /// Store `v` with a Relaxed store.
    ///
    /// # Safety
    /// The marker must not follow the word into memory written before it,
    /// for this cell's class: a number (a string's count and atom, a
    /// date's time), or a value, which it marks as any slot's.
    #[inline(always)]
    pub unsafe fn set_relaxed(&self, v: T) {
        unsafe { T::store(self.0.get(), v) }
    }

    /// Store `v` with a Release store.
    #[inline(always)]
    pub(crate) fn publish(&self, v: T) {
        unsafe { T::store_release(self.0.get(), v) }
    }

    /// Store `v` in a new cell's header.
    ///
    /// # Safety
    /// The cell must be young (the marker skips it), or the store made in
    /// a pause: no other thread reads the word meanwhile.
    #[inline(always)]
    pub unsafe fn init(&self, v: T) {
        unsafe { *self.0.get() = v }
    }

    /// The word, read on another thread with an Acquire load.
    #[inline(always)]
    pub fn acquire(&self) -> T {
        unsafe { T::load_acquire(self.0.get()) }
    }

    /// Where the word is.
    #[inline(always)]
    pub fn addr(&self) -> *const T {
        self.0.get()
    }
}

/// The runtime functions compiled code calls that take its frame's
/// registers as their third argument: those that may collect, which the
/// collector then knows the VM stack's top from. The stencils call them
/// through `rt_call_at!` and the others through `rt_call!`, which check
/// it as they compile; the JIT's runtime wrapper passes the frame on to
/// these (`jit::takes_frame`).
pub const TAKES_FRAME: [&str; 9] = [
    "cloison_rt_add",
    "cloison_rt_alloc_this",
    "cloison_rt_for_in_keys",
    "cloison_rt_create_object",
    "cloison_rt_set_keyed",
    "cloison_rt_from_char_code",
    "cloison_rt_array_push",
    "cloison_rt_intrinsic",
    "cloison_rt_iter",
];

/// The runtime functions compiled code calls that may answer `RT_REDO`
/// (`jit::RT_REDO`, `u64::MAX`) instead of a result: the operation needed
/// a `valueOf` or `toString` written in JavaScript, which compiled code
/// doesn't call, so it leaves before the instruction and the interpreter
/// does the whole of it again.
///
/// A caller must branch on the sentinel before using the result as a
/// value, or it would take `u64::MAX` for one. The stencils call these
/// through `rt_call_redo!`, which branches, and the others through
/// `rt_call!`/`rt_call_at!`, which don't: checked both ways as the
/// stencils compile (`redo_check!`), as the frame contract above is.
pub const RETURNS_REDO: [&str; 11] = [
    "cloison_rt_add",
    "cloison_rt_compare",
    "cloison_rt_div",
    "cloison_rt_inc",
    "cloison_rt_less_than",
    "cloison_rt_loose_eq",
    "cloison_rt_mod",
    "cloison_rt_mul",
    "cloison_rt_strict_eq",
    "cloison_rt_sub",
    "cloison_rt_to_int32",
];

/// Whether `name` is one of `list`.
const fn listed(list: &[&str], name: &str) -> bool {
    let n = name.as_bytes();
    let mut i = 0;
    while i < list.len() {
        let t = list[i].as_bytes();
        if t.len() == n.len() {
            let mut j = 0;
            while j < n.len() && t[j] == n[j] {
                j += 1;
            }
            if j == n.len() {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// Whether runtime function `name` takes the frame ([`TAKES_FRAME`]).
pub const fn takes_frame(name: &str) -> bool {
    listed(&TAKES_FRAME, name)
}

/// Whether runtime function `name` may answer `RT_REDO`
/// ([`RETURNS_REDO`]).
pub const fn returns_redo(name: &str) -> bool {
    listed(&RETURNS_REDO, name)
}

// ---- Shapes ----

/// `object::Shape`'s first fields, which compiled code reads.
#[repr(C)]
pub struct ShapeHead {
    /// The elements' type, encoded for store checks (`FIELD_*`, or a
    /// shape's address); [`NO_ELEMENTS`] for an array with none yet.
    pub elems_code: u64,
    /// The shape this one is a variant of by its elements' type alone
    /// (`family_jeq`).
    pub family: u64,
    /// Element transitions pushes make, or null.
    pub push: *const PushCache,
    pub class: Class,
    /// The prototype: an object, or null (`Op::SuperConstructor` reads a
    /// class's).
    pub proto: u64,
}

/// The shape of the object at `p`.
///
/// # Safety
/// `p` must be an object.
#[inline(always)]
pub unsafe fn shape_of<T>(p: *const T) -> *const ShapeHead {
    unsafe { (*header(p)).shape as *const ShapeHead }
}

/// A field type encoded for a store's check (`object::FieldType::encode`):
/// no check.
pub const FIELD_ANY: u64 = 0;
/// An int32.
pub const FIELD_INT: u64 = 1;
/// A number.
pub const FIELD_NUM: u64 = 2;
/// An elements' type code (`ShapeHead::elems_code`) that no value fits:
/// not a field type (0–2) nor a shape's address.
pub const NO_ELEMENTS: u64 = 3;

/// Entries of [`PushCache::to`]. DeltaBlue's collections start with
/// objects of several constructors.
pub const PUSH_WAYS: usize = 4;

/// `Shape::push`: an array of the shape, with no elements yet, moves to
/// `to[k].1` when a value whose key (`object::push_key`) is `to[k].0` is
/// pushed onto it (null: no entry; the latest first); `any`, if not null,
/// is the shape with elements of any type it moves to.
#[repr(C)]
#[derive(Default)]
pub struct PushCache {
    pub to: [(u64, u64); PUSH_WAYS],
    pub any: u64,
}

// ---- The heap ----

/// Allocation granule: cell addresses and sizes are multiples of it.
pub const GRANULE: usize = 16;
/// Bytes per card.
/// (128 rather than 512: a minor collection scans what dirty cards hold,
/// and a random store dirties a fourth as much. cards.js's longest pause
/// 33 ms -> 25 ms.)
pub const CARD: usize = 1 << 7;
/// Cells larger than this get blocks of their own.
pub const LARGE: usize = 8 << 10;

/// Metadata byte of a cell's first granule: allocated since the last
/// collection.
pub const YOUNG: u8 = 0x80;
/// Metadata bits of an old cell's first granule: the color it was marked
/// with (never 0).
pub const COLOR: u8 = 0x03;
/// Metadata bit of an old cell's first granule: in an evacuation candidate
/// block during a marking cycle that moves it (`gc::Vm::evacuate`). In the
/// barrier's mask, so a store of one into an old cell marks the card: the
/// final pause must find every slot holding it.
pub const EVAC: u8 = 0x08;

/// Header word of an array of values: `VALUES | capacity << 32`.
pub const VALUES: u64 = 1;

/// Where the side tables are, past their share of the reservation's
/// addresses: a granule's metadata byte at `SIDE + addr / 16`, a card at
/// `SIDE + addr / 128` (see [`meta`], [`card`]). One constant, which arm64
/// builds in one instruction, so the barrier needs no operand. (macOS
/// grants addresses asked for only from 8 TiB up.)
#[cfg(not(cloison_tsan))]
pub const SIDE: usize = 1 << 43;
/// Under ThreadSanitizer (`scripts/tsan.sh`), whose shadow and metadata
/// take 16 to 64 TiB on x86-64 Linux and which maps nothing for us
/// outside its application ranges, in the lowest of those (below 2 TiB),
/// with a smaller reservation (`heap::SPACE`): the tables from 1.3 TiB,
/// past the reservation's 256 GiB to 1.25 TiB.
#[cfg(cloison_tsan)]
pub const SIDE: usize = 0x150 << 32;
/// Address space one heap may use (`CLOISON_HEAP_LIMIT`, in MiB, lowers
/// it), aligned to it: the metadata of its first granule is the heap's
/// current color ([`color_byte`]).
#[cfg(not(cloison_tsan))]
pub const SLICE: usize = 32 << 30;
/// Under ThreadSanitizer, 8 GiB: its smaller reservation still has room
/// for more heaps than tests/js.rs has agents and test threads.
#[cfg(cloison_tsan)]
pub const SLICE: usize = 8 << 30;

/// The metadata byte of the granule at `a` (in a heap).
#[inline(always)]
pub fn meta(a: usize) -> *mut u8 {
    (SIDE + a / GRANULE) as *mut u8
}

// The metadata is written by both threads while both read it: the
// mutator writes `YOUNG` into the bytes of the cells it allocates, the
// marker an old cell's color and `END`, and the sweeper clears the dead
// cells'; the barrier, allocation and the walks of the blocks read them
// meanwhile. So outside a pause each access of a byte is a Relaxed
// atomic one, a plain byte load or store on both targets ([`meta_load`],
// [`meta_store`]), and the scans that read eight granules' bytes at a
// time read each of them whole ([`meta_word`]).

/// The metadata byte of the granule at `a`, with a Relaxed atomic load.
///
/// # Safety
/// The granule's metadata must be mapped (`a` in a heap).
#[inline(always)]
pub unsafe fn meta_load(a: usize) -> u8 {
    unsafe { AtomicU8::from_ptr(meta(a)).load(Relaxed) }
}

/// Store `b` as the metadata byte of the granule at `a`, with a Relaxed
/// atomic store.
///
/// # Safety
/// The granule's metadata must be mapped (`a` in a heap).
#[inline(always)]
pub unsafe fn meta_store(a: usize, b: u8) {
    unsafe { AtomicU8::from_ptr(meta(a)).store(b, Relaxed) }
}

/// The metadata bytes of the eight granules from `a`, the first's the
/// lowest, each read whole: one unaligned 64-bit load, in asm. Its effect
/// is that of eight Relaxed byte loads, each byte of a load being
/// single-copy atomic on both processors, aligned or not, and a scan
/// needs no more (the bytes are independent). Rust has no unaligned
/// atomic load, and an aligned one (or two making up an unaligned one)
/// puts a few cycles more on a scan's path from a cell to the next: Splay
/// swept 70% slower, and allocation's `next_hole` likewise.
///
/// It is `pure, readonly` asm: LLVM may merge two of these at one address
/// with no write it sees between them, as it may two Relaxed loads. Fine
/// for a scan, not for a loop waiting for a byte to change.
///
/// # Safety
/// The eight granules' metadata must be mapped (in one block, say).
#[inline(always)]
pub unsafe fn meta_word(a: usize) -> u64 {
    let p = meta(a);
    #[cfg(target_arch = "x86_64")]
    unsafe {
        let w: u64;
        core::arch::asm!("mov {w}, qword ptr [{p}]", w = out(reg) w, p = in(reg) p, options(pure, readonly, nostack, preserves_flags));
        w
    }
    #[cfg(target_arch = "aarch64")]
    unsafe {
        let w: u64;
        core::arch::asm!("ldr {w}, [{p}]", w = out(reg) w, p = in(reg) p, options(pure, readonly, nostack, preserves_flags));
        w
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    unsafe {
        let mut w = 0;
        for k in 0..8 {
            w |= (AtomicU8::from_ptr(p.add(k)).load(Relaxed) as u64) << (8 * k);
        }
        w
    }
}

/// Zero the metadata bytes of the `n` granules from `a` (`n` a multiple
/// of 64), in asm: `rep stosb` on x86-64, 32-byte `stp`s of a zero vector
/// on arm64. As [`meta_word`]'s loads, its effect is that of `n` Relaxed
/// byte stores, each byte of a store being single-copy atomic, and the
/// marker, which may read those bytes meanwhile, needs no more: the 2048
/// [`meta_store`]s of a block, which LLVM doesn't merge, made a block
/// taken while a marking runs cost 4% of a constructor-bound micro's
/// instructions. Under ThreadSanitizer, which sees no asm, they are
/// [`meta_store`]s still, so that it checks them.
///
/// # Safety
/// The granules' metadata must be mapped (in one block, say).
#[inline]
pub unsafe fn meta_clear(a: usize, n: usize) {
    let p = meta(a);
    debug_assert!(n.is_multiple_of(64));
    #[cfg(all(target_arch = "x86_64", not(cloison_tsan)))]
    unsafe {
        core::arch::asm!("rep stosb", inout("rdi") p => _, inout("rcx") n => _, in("al") 0u8, options(nostack, preserves_flags));
    }
    #[cfg(all(target_arch = "aarch64", not(cloison_tsan)))]
    unsafe {
        core::arch::asm!(
            "movi {z:v}.16b, #0",
            "2:",
            "stp {z:q}, {z:q}, [{p}], #32",
            "subs {n}, {n}, #32",
            "b.ne 2b",
            z = out(vreg) _, p = inout(reg) p => _, n = inout(reg) n => _,
            options(nostack),
        );
    }
    #[cfg(any(cloison_tsan, not(any(target_arch = "x86_64", target_arch = "aarch64"))))]
    for k in 0..n {
        unsafe { AtomicU8::from_ptr(p.add(k)).store(0, Relaxed) };
    }
}

/// The card byte of address `a` (in a heap).
#[inline(always)]
pub fn card(a: usize) -> *mut u8 {
    (SIDE + a / CARD) as *mut u8
}

/// Mark the card of `a`. A minor collection scans the old cells' words on
/// dirty cards, and the whole of an object that starts on one: so for a
/// store to an object's in-object slot, or to its `props` or `elems`, `a`
/// may be the object's own address (what compiled code passes).
#[inline(always)]
pub fn card_mark<T>(a: *const T) {
    unsafe { *card(a as usize) = 1 };
}

/// The byte holding the current color of the heap address `a` is in: the
/// metadata of its slice's first granule (a block of no cells).
#[inline(always)]
pub fn color_byte(a: usize) -> *mut u8 {
    meta(a & !(SLICE - 1))
}

/// `heap::Heap`'s first words, which compiled code bumps
/// (`Heap::bump`): the free space's next byte and its end.
#[repr(C)]
pub struct HeapPtrs {
    pub ptr: *mut u64,
    pub end: *mut u64,
}

/// An enclosing function's variable as a closure sees it (Lua's design):
/// while that function's frame is live, `at` points to its register
/// (open: the function itself reads and writes the register as any
/// other); when the frame ends, the value moves to `closed` and `at`
/// points there. Closures of one frame share it. It is the payload of an
/// upvalue cell (`heap::UPVALUE`): a pointer to it points past the cell's
/// header word.
#[repr(C)]
pub struct Upvalue {
    pub at: *mut Value,
    pub closed: Value,
}

// ---- Inline caches ----

/// Entries of `Vm::megas` and `Vm::mega_stores` past the first (a power of
/// two).
pub const MEGAS: usize = 2048;

/// An entry of `Vm::megas`: a named load's data property, by the
/// receiver's shape and the name, for compiled code to probe inline (the
/// `get_named_rt` stencils, at sites given up on as megamorphic): in the
/// receiver at `off` bytes (`!off` bytes into its out-of-line slots if
/// negative) if `addr` is 0, else at `addr`, a prototype's slot, while
/// the prototype epoch is still `epoch`. An entry whose `name` has
/// [`MEGA_GETTER`] set is a prototype's accessor's slot instead, at
/// `addr`, whose getter (a bytecode function when noted) the loads made
/// calls call (`get_named_rt_j` stencils); the other loads miss it (by its
/// name). Entry 0 holds, in `addr`, the address of `Vm::proto_epoch`
/// instead.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct MegaEntry {
    pub shape: u64,
    pub name: u32,
    pub epoch: u32,
    pub off: i32,
    pub _pad: u32,
    pub addr: u64,
}

/// Set in the name of a [`MegaEntry`] of a prototype's getter (no atom's
/// number has it).
pub const MEGA_GETTER: u32 = 1 << 31;

/// What the runtime returns to a load made a call for a function to call
/// (`jit::cloison_rt_get_named_call`, for `get_named_rt_j` stencils): its
/// bits with this one set, the top 16 bits 1, which no value's are (a
/// cell's are 0, a double's 2 and up).
pub const CALL_TAG: u64 = 1 << 48;

/// Whether `bits`, returned for a load made a call, are a function to call
/// (tagged with [`CALL_TAG`]), not a value.
#[inline(always)]
pub const fn is_call_tagged(bits: u64) -> bool {
    bits >> 48 == 1
}

impl MegaEntry {
    pub const EMPTY: MegaEntry = MegaEntry { shape: 0, name: 0, epoch: 0, off: 0, _pad: 0, addr: 0 };
}

/// An entry of `Vm::mega_stores`: how compiled code stores a named
/// property (the `set_named_rt` stencils, at sites given up on as
/// megamorphic), by the receiver's shape and the name, as the interpreter's
/// store cache does (`interp::op_set_named`): into the slot at `loc` if the
/// value fits field type `ft` (`FIELD_*`, or a shape), moving the object to
/// `new_shape` first if not null, while the prototype epoch is `epoch` and
/// the object has room. Entry 0 holds, in `new_shape`, the address of
/// `Vm::proto_epoch`.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct MegaStore {
    pub shape: u64,
    pub name: u32,
    pub epoch: u32,
    pub ft: u64,
    pub new_shape: u64,
    pub loc: i32,
    pub _pad: u32,
}

impl MegaStore {
    pub const EMPTY: MegaStore = MegaStore { shape: 0, name: 0, epoch: 0, ft: 0, new_shape: 0, loc: 0, _pad: 0 };
}

/// The entry of `shape` and `name` in `Vm::megas` and `Vm::mega_stores`.
#[inline(always)]
pub fn mega_index(shape: u64, name: u32) -> usize {
    // (The product's top bits, which every bit of the shape and the name
    // reach: shapes come at strides that left the low bits few values, and
    // TypeScript's syntax tree's stores collided in three of four probes.)
    1 + ((shape ^ (name as u64) << 32).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - MEGAS.trailing_zeros())) as usize
}

/// The other way of entry `k` of `Vm::mega_stores`.
#[inline(always)]
pub fn mega_pair(k: usize) -> usize {
    ((k - 1) ^ 1) + 1
}

/// An entry of an `instanceof` site's cache (two entries, then two of
/// functions'; `jit`'s `Prop::InstanceOf`): a receiver of shape `shape`
/// against prototype `proto` gives `result`. A shape fixes its prototype
/// chain. The third and fourth: a function of shape `shape` has its
/// `prototype` at byte `proto` of it, and `instanceof` is the prototype on
/// the receiver's chain (`jit::plain_has_instance`); the fourth for the
/// plain function shape, the third for any other.
#[derive(Clone, Copy, Default)]
#[repr(C)]
pub struct InstanceOfEntry {
    pub shape: u64,
    pub proto: u64,
    pub result: u64,
}

// ---- Calls ----

/// The callee's register's offset in bytes below a frame's registers
/// (`interp::FUNC_OFF`): compiled code reads a function's upvalues
/// through it.
pub const FUNC_OFF: usize = 80;

/// The flags' offset in bytes below a frame's registers
/// (`interp::FLAGS`), and the flag of a frame `new` made there
/// (`interp::CONSTRUCT`): compiled code's `new.target` reads them.
pub const FLAGS_OFF: usize = 72;
pub const CONSTRUCT_FLAG: u64 = 1;

/// The header slot an exit of compiled code writes its code's address to
/// (`interp::OSR_PC`'s offset in bytes below a frame's registers, a slot
/// read only where a tier-up request wrote it): an exit of a direct call
/// is decoded with the version that ran, not the one its site binds now.
pub const EXIT_CODE_OFF: usize = 16;

/// What compiled code's `IteratorOpen` and iterator closes check before
/// doing them themselves (`iter_open`, `iter_close` in the stencils): while
/// `fast` is not 0, arrays iterate by the builtins and no iterator
/// prototype has `return` (`symbol::ITER_ARRAY`, `ITER_NO_RETURN`), and
/// `family` is the shape family of the current realm's plain arrays
/// (`Array.prototype` their prototype, no property of their own). The
/// VM's (`Vm::iter_guard`): set by `symbol::protector`, cleared when the
/// prototype epoch moves or the realm changes.
#[repr(C)]
pub struct IterGuard {
    pub fast: u64,
    pub family: u64,
}

/// `jit::CallSite`'s first fields, which `call_direct` and
/// `construct_direct` read.
#[repr(C)]
pub struct DirectSite {
    /// The callee's compiled entry; 0: call through the runtime.
    pub entry: u64,
    /// The function compiled: the callee register must hold it.
    pub closure: u64,
    pub f_off: u64,
    /// Where the callee's compiled frame ends: before `stack_end`.
    pub end_off: u64,
    pub stack_end: u64,
    pub native_limit: u64,
    pub this_shape: u64,
    /// For `new`: how to allocate `this` (null if not a direct `new`).
    pub ctor: *mut CtorSite,
    /// Sites for other callees, by the callee's address (bits 4 and up),
    /// or null (`jit::Dispatch`).
    pub table: *const *const DirectSite,
}

/// Slots of a dispatch table (`DirectSite::table`).
pub const DISPATCH: usize = 1024;

/// The slot of callee `key` (a function, or a code) in a dispatch table.
#[inline(always)]
pub fn dispatch_slot(key: u64) -> usize {
    (key >> 4) as usize % DISPATCH
}

/// How `construct_direct` allocates `this` for a direct `new` (see
/// `jit::Lowering::ctor_site`): from the heap's free space, as long as
/// what the constructor's root shape depends on (`Vm::ctor_root`) is
/// unchanged: the constructor's `prototype` slot and its objects'
/// in-object capacity. Otherwise, or when the heap's chunk is full,
/// `cloison_rt_construct` allocates.
#[repr(C)]
#[derive(Clone, PartialEq)]
pub struct CtorSite {
    /// The heap's free space (`Heap::bump`).
    pub heap: *mut HeapPtrs,
    /// The constructor's `prototype` slot, and its value then.
    pub proto_at: *const u64,
    pub proto: u64,
    /// The constructor's `Code::ctor_capacity`, and its value then.
    pub cap_at: *const u32,
    pub cap: u64,
    /// In-object slots of the shape, set to `undefined`.
    pub slots: u64,
    /// Where `this` goes: the callee frame's `r0`, in bytes from the
    /// caller's registers.
    pub this_off: u64,
    /// A shape for which `Vm::construct_done` has nothing to do: the
    /// constructor's objects end with it (see `cloison_rt_construct_done`).
    pub done_shape: u64,
    /// The header of `this`.
    pub header: [u64; HEADER_WORDS],
}

// ---- Compiled regular expressions ----

/// What compiled regular expressions (`jit::rx`, the `rx_*` stencils)
/// share with the code that runs them.
pub mod rx {
    /// A run's context.
    #[repr(C)]
    pub struct Ctx {
        /// The backtracking stack's end, less room for two entries.
        pub limit: *mut usize,
        /// Classes past ASCII, by `Class`'s `k`.
        pub classes: *const Class,
        /// How case is folded: 0 not, 1 as without `u`, 2 by Unicode simple
        /// case folding (`u` or `v`). A unit past ASCII in a class or a
        /// folded character goes to `wide` or `fold` then (2), or bails (1).
        pub ic: usize,
        /// The program (`regexp::Program`) the runtime's tests below read.
        pub prog: *const u8,
        /// Whether unit `c`, past ASCII, is in class `k`, case folded (as
        /// the interpreter's `Program::class_matches`): 0 or 1, or
        /// [`LEAVE`], as the two below.
        pub wide: unsafe extern "C" fn(*const Ctx, usize, u64) -> u64,
        /// Whether unit `c`, past ASCII, folds as character `x`: 0 or 1.
        pub fold: unsafe extern "C" fn(*const Ctx, u64, u64) -> u64,
        /// Whether astral code point `c` is in the program's astral ranges
        /// `k` (`regexp::Insn::Astral`): 0 or 1.
        pub astral: unsafe extern "C" fn(*const Ctx, usize, u64) -> u64,
    }

    /// A class's ranges, for units past ASCII.
    #[repr(C)]
    pub struct Class {
        pub ranges: *const [u16; 2],
        pub n: usize,
        /// Negated (bit 0), and matching a unit only where it is no
        /// surrogate pair's half (bit 1: `regexp::Insn::Alone`; a surrogate
        /// bails).
        pub neg: usize,
    }

    /// A repetition of one unit (`Run`, `LazyRun`) and its backtracking
    /// piece.
    #[repr(C)]
    #[derive(Default)]
    pub struct Run {
        pub min: usize,
        pub max: usize,
        /// The backtracking piece's address.
        pub back: usize,
        /// The unit: a class's ASCII bits and `k`; a character in `k`
        /// (folded: `c | canon << 16`).
        pub lo: u64,
        pub hi: u64,
        pub k: usize,
    }

    /// A counted repetition's head (`Head`).
    #[repr(C)]
    #[derive(Default)]
    pub struct Head {
        pub c: usize,
        pub min: usize,
        pub max: usize,
        /// The addresses of what follows the loop and of its body.
        pub exit: usize,
        pub body: usize,
    }

    /// A backtracking stack entry restoring register `r`: `TAG | r`.
    pub const TAG: usize = 1 << 63;
    /// A group's start when it is unset.
    pub const NONE: usize = usize::MAX;
    /// What compiled code returns when the pattern doesn't match.
    pub const NOMATCH: usize = usize::MAX;
    /// What it returns to leave the attempt to the interpreter.
    pub const BAIL: usize = usize::MAX - 1;
    /// What `Ctx`'s tests return where they panicked (see
    /// `jit::unwinding`): the piece leaves the attempt at once, as on a
    /// bail, nothing more of it matched, for the panic to go on.
    pub const LEAVE: u64 = 2;

    /// Compiled code's entry: `(s, end, pos, bt, regs, ctx)`.
    pub type Entry =
        unsafe extern "rust-preserve-none" fn(*const u16, usize, usize, *mut usize, *mut usize, *const Ctx) -> usize;
}

#[cfg(test)]
mod tests {
    use crate::value::Value;

    /// [`super::copy_words`] as `ptr::copy`, at every overlap.
    #[test]
    #[expect(clippy::disallowed_methods, reason = "a test's own memory")]
    fn copy_words_is_memmove() {
        for n in [0, 1, 2, 7, 16] {
            for src in 0..9 {
                for dst in 0..9 {
                    let init: Vec<Value> = (0..32).map(Value::from_i32).collect();
                    let (mut a, mut b) = (init.clone(), init.clone());
                    unsafe {
                        std::ptr::copy(a.as_ptr().add(src), a.as_mut_ptr().add(dst), n);
                        super::copy_words(b.as_ptr().add(src), b.as_mut_ptr().add(dst), n);
                    }
                    assert!(a == b, "n {n} src {src} dst {dst}");
                }
            }
        }
    }
}
