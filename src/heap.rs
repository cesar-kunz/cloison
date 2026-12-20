//! The heap the collector manages (`docs/gc.md`).
//!
//! All heaps of the process share one reservation of address space; each
//! takes a slice of it, carved into 32 KiB blocks and committed as used. A
//! cell up to [`LARGE`] bytes is allocated by bumping a pointer through a
//! *hole* (free granules) of a block, and never crosses a block's end; a
//! larger one gets a run of blocks of its own. Cells are 16-byte aligned
//! and sized in 16-byte granules. A cell stays where it was allocated,
//! unless a full collection's evacuation moves it out of a fragmented
//! block (`Vm::evacuate`), which it does only to cells nothing pins (a
//! native stack word, compiled code, a table keyed by address): see
//! `docs/gc.md`. Large cells never move.
//!
//! Beside the reservation, two side tables, shared too, so that the write
//! barrier needs no heap at hand ([`card_mark`]):
//!
//! - **Metadata**, one byte per granule ([`meta`]). Allocation writes
//!   [`YOUNG`] at a cell's first granule; a collection that finds the cell
//!   alive replaces it with the mark color ([`COLOR`]) and writes [`END`]
//!   at the cell's last granule. So a granule's byte says whether a cell
//!   starts there and how old it is, without reading the cell: what a
//!   conservative root is checked against, and what holes are found from.
//! - **Cards**, one byte per [`CARD`] bytes, set by a store into an old
//!   cell of a cell not marked with the current color ([`barrier`]), or
//!   by a store of a whole record into one ([`barrier_range`], which asks
//!   nothing of the values and marks the cards they fall on): what a
//!   minor collection scans old cells for young referents in.
//!
//! Every cell says how big it is from its first words ([`cell_size`]): an
//! object starts with its shape's address (8-aligned), anything else with
//! a header word whose low bit is set ([`VALUES`], [`BYTES`], [`UPVALUE`]).
//! Pointers to arrays of values (an object's `props` and `elems`) and to
//! upvalues point past that header word, at the payload.
//!
//! A hole's memory is not zeroed when allocation takes it: each cell's
//! maker writes all of it a collection reads (an object's header and
//! slots, an array's values; a string's units are never read past its
//! length), and zeroes what must start zero (a byte buffer's).
//!
//! The shared reservation sits where its side tables can be at a 16th and
//! a 128th of its addresses past one constant ([`SIDE`]): a granule's
//! metadata byte is at `SIDE + (addr >> 4)`, a card at `SIDE + (addr >>
//! 7)`, and the barrier needs no operands.
//!
//! Compiled code allocates too, bumping `ptr` while it stays within `end`
//! and writing the metadata byte of the new cell: they come first, in that
//! order (see [`Heap::bump`]).
//!
//! Code outside the crate gets the sizes and the side tables' addresses,
//! not what writes there: a card mark stores at the card of any address
//! it is given, which safe code could point at memory it doesn't own.
//!
//! ```compile_fail,E0603
//! let text = vec![b'a'; 8];
//! cloison::heap::card_mark(&text[5] as *const u8);
//! ```
//!
//! Nor a heap to scan or verify alone: a VM's is its own.
//!
//! ```compile_fail,E0603
//! let heap = cloison::heap::Heap::new();
//! ```

use crate::object::{Class, HEADER_BYTES, Object, Shape, object_header};
use crate::value::Value;

// What compiled code knows of the heap is defined with the other layouts
// it shares: the granule, card and large-cell sizes, the metadata bytes,
// the side tables' place, the address space of a heap.
pub use crate::layout::{CARD, COLOR, EVAC, GRANULE, LARGE, SIDE, SLICE, VALUES, YOUNG, card, color_byte, meta};
// (A card mark stores at the address it computes: crate-private, as the
// barriers that call it, so that safe code outside can't make it write
// anywhere: see the module's doctests.)
pub(crate) use crate::layout::{card_mark, meta_clear, meta_load, meta_store, meta_word};
/// Block size: allocation's unit of memory.
pub const BLOCK: usize = 32 << 10;
const GRANULES_PER_BLOCK: usize = BLOCK / GRANULE;
/// Address space all heaps share: room for 512 heaps of a [`SLICE`] each.
/// Only reserved (no page is touched until committed); from any of
/// [`BASES`] it ends below 128 TiB, and its side tables stay between
/// [`SIDE`] and the first base.
#[cfg(not(cloison_tsan))]
const SPACE: usize = 16 << 40;
/// Under ThreadSanitizer, 1 TiB (128 heaps) from 256 GiB, in application
/// memory as TSan lays it out, as are its side tables (see [`SIDE`]).
#[cfg(cloison_tsan)]
const SPACE: usize = 1 << 40;
/// Heaps alive at once, at most (one per [`SLICE`] of [`SPACE`]).
pub const HEAPS: usize = SPACE / SLICE;
/// Memory is committed this much at a time (its metadata and cards are
/// then whole pages).
const CHUNK: usize = 8 << 20;

/// The system's page size: what `mmap`, `mprotect` and `munmap` round to.
/// Read at run time (`sysconf`): 16 KiB on Apple silicon, 4 KiB on most
/// Linux, but a Linux arm64 kernel may be built with 16 or 64 KiB pages
/// (#55).
pub(crate) fn page_size() -> usize {
    static PAGE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let page = PAGE.load(std::sync::atomic::Ordering::Relaxed);
    if page != 0 {
        return page;
    }
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    assert!(page.is_power_of_two(), "sysconf(_SC_PAGESIZE) gave {page}");
    PAGE.store(page, std::sync::atomic::Ordering::Relaxed);
    page
}

/// Metadata bit of an old cell's last granule.
pub const END: u8 = 0x04;

/// Header word of a byte buffer: `BYTES | length << 32`.
pub const BYTES: u64 = 3;
/// Header word of an upvalue (`vm::Upvalue` follows).
pub const UPVALUE: u64 = 5;
/// Header word of a weak collection's entries (see `collections`): as
/// [`VALUES`]'s, but the collector traces only its header slots, leaving
/// the keys and values to the ephemeron pass (`Vm::ephemerons`).
pub const WEAK_VALUES: u64 = 7;
const KIND: u64 = 7;

/// A block is allocated in again after a minor collection only if it took
/// at least this many bytes of holes in the cycle before, and after a full
/// one only if that much of it is free.
const RECYCLE: usize = 4 << 10;

/// Holes smaller than this are left unused until the next collection.
pub(crate) fn min_hole() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("CLOISON_GC_MIN_HOLE").ok().and_then(|s| s.parse().ok()).unwrap_or(256))
}

/// What a block holds.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Block {
    /// Nothing: its memory may hold dead cells.
    Free,
    /// Cells of up to [`LARGE`] bytes.
    Small,
    /// The first of a large cell's `n` blocks.
    LargeHead(u32),
    LargeTail,
    /// The slice's first block: no cells; the metadata byte of its first
    /// granule is the heap's current color (see [`barrier`]).
    Header,
}

/// The reservation all heaps share, and its side tables.
struct Space {
    base: usize,
    /// Slices no heap has, by index.
    free: std::sync::Mutex<Vec<usize>>,
}

static SPACE_: std::sync::OnceLock<Space> = std::sync::OnceLock::new();

/// `len` bytes of address space at `at`, inaccessible until committed,
/// if they are free.
fn reserve_at(at: usize, len: usize) -> bool {
    let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
    let p = unsafe { libc::mmap(at as *mut libc::c_void, len, libc::PROT_NONE, flags, -1, 0) };
    if p == libc::MAP_FAILED {
        return false;
    }
    if p as usize != at {
        unsafe { libc::munmap(p, len) };
        return false;
    }
    true
}

/// Candidate addresses for the reservation (16, 32, 48, 64 TiB): above
/// [`SIDE`] plus their side tables, all where Linux and macOS leave room.
#[cfg(not(cloison_tsan))]
const BASES: [usize; 4] = [0x1000 << 32, 0x2000 << 32, 0x3000 << 32, 0x4000 << 32];
#[cfg(cloison_tsan)]
const BASES: [usize; 1] = [0x40 << 32];

fn space() -> &'static Space {
    SPACE_.get_or_init(|| {
        // Committed a chunk at a time, the cards (the smallest side table)
        // must be whole pages.
        let page = page_size();
        assert!((CHUNK / CARD).is_multiple_of(page), "{page}-byte pages");
        for base in BASES {
            if !reserve_at(base, SPACE) {
                continue;
            }
            if !reserve_at(SIDE + base / GRANULE, SPACE / GRANULE) {
                unsafe { libc::munmap(base as *mut libc::c_void, SPACE) };
                continue;
            }
            if !reserve_at(SIDE + base / CARD, SPACE / CARD) {
                unsafe {
                    libc::munmap(base as *mut libc::c_void, SPACE);
                    libc::munmap((SIDE + base / GRANULE) as *mut libc::c_void, SPACE / GRANULE);
                }
                continue;
            }
            return Space { base, free: std::sync::Mutex::new((0..SPACE / SLICE).rev().collect()) };
        }
        panic!("no room for the heap's reservation at any of {BASES:x?}");
    })
}

/// Make `len` bytes at `a` (chunk-aligned) usable, with their metadata
/// and cards. Fresh memory is zero.
fn commit(a: usize, len: usize) {
    let rw = libc::PROT_READ | libc::PROT_WRITE;
    for (p, n) in [(a, len), (meta(a) as usize, len / GRANULE), (card(a) as usize, len / CARD)] {
        let r = unsafe { libc::mprotect(p as *mut libc::c_void, n, rw) };
        assert!(r == 0, "heap commit failed");
    }
}

/// Give `len` bytes at `a` (chunk-aligned) back to the system with their
/// metadata and cards, inaccessible and zero when committed again.
fn decommit(a: usize, len: usize) {
    let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE | libc::MAP_FIXED;
    for (p, n) in [(a, len), (meta(a) as usize, len / GRANULE), (card(a) as usize, len / CARD)] {
        let r = unsafe { libc::mmap(p as *mut libc::c_void, n, libc::PROT_NONE, flags, -1, 0) };
        assert!(r != libc::MAP_FAILED, "heap decommit failed");
    }
}

/// Whether memory given back by [`release`] reads zero when used again
/// (Linux drops the pages; macOS may hand them back as they were).
const RELEASED_ZERO: bool = !cfg!(target_os = "macos");

/// Let the system take back the memory of `len` bytes at `a` (blocks that
/// hold nothing).
fn release(a: usize, len: usize) {
    #[cfg(target_os = "macos")]
    let advice = libc::MADV_FREE_REUSABLE;
    #[cfg(not(target_os = "macos"))]
    let advice = libc::MADV_DONTNEED;
    unsafe { libc::madvise(a as *mut libc::c_void, len, advice) };
}

/// The VM running with the heap the cell at `a` is in, null if none runs:
/// the first word of its slice's header block, set while `Vm::run` and its
/// like run (`interp::Running`). A value can reach another VM's run (a host
/// keeps it), which mustn't allocate for it in its own heap.
pub(crate) fn owner(a: usize) -> *mut crate::vm::Vm {
    unsafe { *((a & !(SLICE - 1)) as *const *mut crate::vm::Vm) }
}

/// The write barrier: `v` was stored at `a`, in the cell at `host`. A
/// reference from an old cell to one that isn't marked with the heap's
/// current color is recorded, by marking the card of `a`: outside a
/// marking cycle, a young cell (the next minor collection must find it);
/// during one, also an old cell not marked yet (the marker may have traced
/// `host` already), and one in an evacuation candidate (`EVAC`: the final
/// pause must find every slot that holds it). The current color is the
/// metadata byte of the heap's slice's first granule ([`color_byte`]).
#[inline(always)]
pub(crate) fn barrier<T>(host: *const u8, a: *const T, v: Value) {
    unsafe {
        if v.is_cell()
            && meta_load(v.to_bits() as usize) & (YOUNG | COLOR | EVAC) != *color_byte(host as usize)
            && meta_load(host as usize) != YOUNG
        {
            card_mark(a);
        }
    }
}

/// The write barrier for a store at `a`, in the cell at `host`, of a
/// pointer to a young array (an object's new `props` or `elems`).
#[inline(always)]
pub(crate) fn barrier_young<T>(host: *const u8, a: *const T) {
    if unsafe { meta_load(host as usize) } != YOUNG {
        card_mark(a);
    }
}

/// The most values [`barrier_range`] can mark the cards of: a card's
/// worth, since it marks two and a wider record would have a card between
/// them that neither does. Named so that the guard and the test that pins
/// it (`tests::a_records_two_cards_cover_it_up_to_a_cards_worth_of_values`)
/// cannot drift apart.
pub(crate) const RANGE_VALUES: usize = CARD / size_of::<Value>();

/// The write barrier for a store of `N` values at `a` on, in the cell at
/// `host`: the cards they fall on, for a caller that wrote them as one
/// (`vm::push_words`) instead of calling [`store`] for each.
///
/// A card is scanned whole, so marking the first value's and the last's
/// covers every value between them: value slots are eight-aligned and a
/// card is sixteen of them, so `N` of them end within 127 bytes of the
/// first and the two cards are the same or next to each other, with none
/// in between. It marks where [`barrier`] would not have -- it does not
/// ask whether each value is a cell the marker has yet to reach -- which
/// costs the next minor collection the scan of a card and loses nothing:
/// the barrier's own rule is that a card too many is sound and a card too
/// few is not. A young host needs none, as in [`barrier_young`].
///
/// The width is the type parameter so that it is this function's own
/// guarantee and not its caller's: a range of no values or of more than a
/// card's worth fails the `const` block below, which a `debug_assert!`
/// here would have let through a release build -- and a card between the
/// first and the last, left clean because neither marked it, is the
/// unsound direction and would have had no diagnostic at all.
///
/// # Safety
/// `a` must be the first of `N` value slots of the cell at `host`, which
/// must be that cell's first granule (where its metadata byte says
/// whether it is young), and the slots must be within the cell: a card
/// marked for a slot past what the cell's header gives as its capacity is
/// never scanned, because tracing stops there.
pub(crate) unsafe fn barrier_range<const N: usize>(host: *const u8, a: *const Value) {
    const {
        assert!(N > 0, "a range of no values");
        assert!(N <= RANGE_VALUES, "a range past the cards it marks");
    }
    barrier_young(host, a);
    barrier_young(host, unsafe { a.add(N - 1) });
}

/// Store `v` at `a`, in the cell at `host`, which may be old: a word the
/// marker may be reading (`layout::Word`), then the [`barrier`].
///
/// # Safety
/// `a` must be a value slot of the cell at `host`.
#[inline(always)]
pub(crate) unsafe fn store(host: *const u8, a: *mut Value, v: Value) {
    unsafe { crate::layout::store_word(a, v) };
    barrier(host, a, v);
}

/// Store `p`, a young array's or upvalue's payload pointer, at `a`, in the
/// cell at `host` (an object's new `props`, `elems` or state), which may
/// be old: as [`store`], with [`barrier_young`].
///
/// # Safety
/// `a` must be a payload pointer's word of the cell at `host`.
#[inline(always)]
pub(crate) unsafe fn store_young<T: crate::layout::Word>(host: *const u8, a: &crate::layout::Racy<T>, p: T) {
    a.set(p);
    barrier_young(host, a.addr());
}

/// [`store_young`] of a word the marker follows into Rust data or reads
/// as a value (an object's `code`): a Release store, then the barrier.
///
/// # Safety
/// As [`store_young`].
#[inline(always)]
pub(crate) unsafe fn publish_young<T: crate::layout::Word>(host: *const u8, a: &crate::layout::Published<T>, p: T) {
    a.publish(p);
    barrier_young(host, a.addr());
}

crate::layout::same_layout!(Heap, crate::layout::HeapPtrs: ptr, end);

#[repr(C)]
pub(crate) struct Heap {
    // Read by compiled code (`Heap::bump`, `layout::HeapPtrs`): keep first,
    // in this order.
    // gc: rust (the allocation buffer's bounds)
    ptr: *mut u8,
    // gc: rust (the allocation buffer's bounds)
    end: *mut u8,
    /// Where the current hole started (allocations since are a region).
    // gc: rust (the allocation buffer's bounds)
    hole: *mut u8,
    /// The slice's start, its index, and how much of it may be used.
    // gc: rust (the slice's address: the heap's own memory)
    base: usize,
    // gc: none (an index)
    slice: usize,
    // gc: none (a byte count)
    limit: usize,
    /// Bytes from `base` committed so far.
    // gc: none (a byte count)
    committed: usize,
    /// Blocks handed out of the slice so far.
    // gc: none (a count of blocks)
    top: usize,
    // gc: none (each block's kind)
    blocks: Vec<Block>,
    /// Blocks with free granules to allocate in, and the one being
    /// allocated in: where its next hole may start, and its end.
    recycle: Vec<u32>,
    // gc: rust (an address in the block allocated in: the heap's own memory)
    cursor: usize,
    // gc: rust (an address in the block allocated in: the heap's own memory)
    cursor_end: usize,
    /// Blocks that hold nothing: given back to the system (their memory
    /// zero, their metadata not), and kept (see `add_swept`).
    free: Vec<u32>,
    empty: Vec<u32>,
    /// The ranges cells were allocated in since the last collection, in
    /// order, the current hole's not yet (its end is `ptr`).
    // gc: rust (ranges of the heap's blocks cells were made in, cleared by each collection)
    pub(crate) regions: Vec<(usize, usize)>,
    /// The room a minor collection left in each of `regions` (see
    /// `free_young`).
    // gc: rust (byte counts)
    pub(crate) room: Vec<usize>,
    /// Bytes handed out since the last collection, and blocks in use.
    // gc: none (a byte count)
    since: usize,
    // gc: none (a count of blocks)
    used: usize,
    /// Bytes cells took since the last collection (`gc::ALLOCATED`): the
    /// regions' and large cells', not the holes' room left unused.
    // gc: none (a byte count)
    filled: usize,
    /// Bytes handed out after which the next collection is requested.
    // gc: none (a byte count)
    pub(crate) budget: usize,
    /// A collection is due at the next safepoint (`Vm::safepoint`); the
    /// marker thread sets it too, for the final pause: it shares it, as an
    /// `Arc` (not its address in the heap, which moves with the VM).
    pub(crate) requested: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// The color the latest collection marked with (`COLOR`).
    pub(crate) color: u8,
    /// Since the last collection: holes taken, holes too small for the
    /// cell asked for, granules looked at to find them (`CLOISON_GC_STATS`).
    // gc: none (counts)
    pub(crate) holes: [usize; 3],
    /// Since the last full collection's sweep began: blocks it left with
    /// cells, the bytes free in them, those of them allocated in again,
    /// and blocks it emptied (`CLOISON_GC_STATS`).
    // gc: none (counts)
    pub(crate) swept: [usize; 4],
    // gc: rust (the collector's state, checked as `gc::Gc`)
    pub(crate) gc: crate::gc::Gc,
    /// The small blocks the next full collection stopping the world, or
    /// the cycle under way, evacuates, a byte per block (see
    /// `Vm::evacuate`). Allocation still takes their room (kept from it
    /// until the next full collection, they grew MathJax's peak 66%): what
    /// it puts there moves too, up to the budget.
    pub(crate) candidates: Vec<u8>,
    /// The blocks the last full collection's sweep left in use, with their
    /// free bytes (those swept so far, if it runs), which evacuation's
    /// candidates are chosen from.
    // gc: rust (blocks' addresses and free bytes, made anew by each sweep)
    pub(crate) swept_free: Vec<(usize, usize)>,
}

impl Default for Heap {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Heap {
    fn drop(&mut self) {
        // The marker thread first: it reads the heap.
        self.gc.marker = None;
        decommit(self.base, self.committed);
        space().free.lock().unwrap().push(self.slice);
    }
}

/// A slice of the space reserved for a heap ([`Heap::with_slice`]):
/// one taken where a failure can be thrown, the heap made elsewhere (an
/// agent's, on its thread). Dropped unused, it is free again.
pub(crate) struct Slice(usize);

impl Drop for Slice {
    fn drop(&mut self) {
        space().free.lock().unwrap().push(self.0);
    }
}

/// A slice for a heap, or `None` if [`HEAPS`] are alive.
pub(crate) fn reserve() -> Option<Slice> {
    space().free.lock().unwrap().pop().map(Slice)
}

/// The most of its slice a heap uses: all but its last block, so that
/// compiled code's `ptr + size`, for a size up to [`LARGE`] checked
/// against the hole's end after it is made, is an address in the space
/// even in the last slice (see `bump_to` in the stencils).
pub(crate) const ROOM: usize = SLICE - BLOCK;
const _: () = assert!(LARGE <= BLOCK);

/// The heap limit for `CLOISON_HEAP_LIMIT=mb`, in bytes: `mb` MiB, not
/// wrapping when that overflows, clamped to `[CHUNK, ROOM]`.
fn limit(mb: usize) -> usize {
    mib(mb).clamp(CHUNK, ROOM)
}

/// How the panic of a heap past its limit starts (see `Heap::fresh_blocks`).
pub const OUT_OF_MEMORY: &str = "out of memory";

#[cold]
#[inline(never)]
fn out_of_memory(limit: usize) -> ! {
    panic!("{OUT_OF_MEMORY}: the heap is limited to {} MiB (CLOISON_HEAP_LIMIT)", limit >> 20)
}

/// `mb` MiB in bytes, saturating rather than wrapping.
pub(crate) fn mib(mb: usize) -> usize {
    mb.saturating_mul(1 << 20)
}

impl Heap {
    /// A heap; panics if [`HEAPS`] are alive (see [`Heap::try_new`]).
    /// Only the VM allocates in it (#340: a cell of a size not a
    /// multiple of [`GRANULE`], or not written as the collector reads it,
    /// corrupted the heap of the [`Vm`](crate::vm::Vm) given it):
    ///
    /// ```compile_fail,E0624
    /// let mut heap = cloison::heap::Heap::new();
    /// heap.alloc(8);
    /// ```
    pub fn new() -> Heap {
        Self::try_new().unwrap_or_else(|| panic!("more than {HEAPS} heaps alive at once"))
    }

    /// A heap, or `None` if [`HEAPS`] are alive.
    pub fn try_new() -> Option<Heap> {
        reserve().map(Heap::with_slice)
    }

    /// A heap in the slice `slice` reserved (see [`reserve`]).
    pub fn with_slice(slice: Slice) -> Heap {
        let limit = std::env::var("CLOISON_HEAP_LIMIT").ok().and_then(|s| s.parse::<usize>().ok()).map_or(ROOM, limit);
        let s = space();
        // (The heap gives it back when dropped.)
        let slice = std::mem::ManuallyDrop::new(slice).0;
        let gc = crate::gc::Gc::new();
        let mut heap = Heap {
            budget: gc.budget(),
            holes: [0; 3],
            swept: [0; 4],
            requested: Default::default(),
            color: 1,
            gc,
            candidates: Vec::new(),
            swept_free: Vec::new(),
            // (No hole yet: the slice's base, not null, so that compiled
            // code's `ptr + size` is an address in the slice. See `bump_to`.)
            ptr: (s.base + slice * SLICE) as *mut u8,
            end: (s.base + slice * SLICE) as *mut u8,
            hole: (s.base + slice * SLICE) as *mut u8,
            base: s.base + slice * SLICE,
            slice,
            limit,
            committed: 0,
            top: 0,
            blocks: Vec::new(),
            recycle: Vec::new(),
            cursor: 0,
            cursor_end: 0,
            free: Vec::new(),
            empty: Vec::new(),
            regions: Vec::new(),
            room: Vec::new(),
            since: 0,
            used: 0,
            filled: 0,
        };
        // The header block, and the current color in it.
        let b = heap.fresh_blocks(1);
        heap.blocks[b] = Block::Header;
        heap.set_color(1);
        heap
    }

    /// Make `c` the heap's current color (see [`barrier`]).
    pub(crate) fn set_color(&mut self, c: u8) {
        self.color = c;
        unsafe { *color_byte(self.base) = c };
    }

    /// Where compiled code finds the free space: `ptr`, then `end`.
    pub(crate) fn bump(&mut self) -> *mut crate::layout::HeapPtrs {
        (&raw mut self.ptr).cast()
    }

    /// Whether `a` is an address in the heap.
    #[inline(always)]
    pub fn contains(&self, a: usize) -> bool {
        // (Not the header block: its color byte would read as a cell's.)
        a.wrapping_sub(self.base + BLOCK) < self.top.saturating_sub(1) * BLOCK
    }

    /// The metadata byte of the granule at `a` (in the heap).
    #[inline(always)]
    pub fn meta(&self, a: usize) -> *mut u8 {
        meta(a)
    }

    /// A new cell of `bytes` (a multiple of [`GRANULE`]), its metadata
    /// [`YOUNG`]: what it holds is left from before, for the caller to
    /// write all a collection may read.
    #[inline]
    pub(crate) fn alloc(&mut self, bytes: usize) -> *mut u8 {
        #[cfg(any(debug_assertions, feature = "gc-check"))]
        assert_eq!(self.gc.in_finalize, 0, "allocation inside a host finalizer");
        debug_assert!(bytes.is_multiple_of(GRANULE) && bytes > 0);
        let p = self.ptr;
        // (Past `LARGE`, a cell of its own blocks: in a small block, a card
        // that far into it would find no cell start, see
        // `cell_start_before`.)
        if bytes > LARGE || (self.end as usize - p as usize) < bytes {
            return self.alloc_slow(bytes);
        }
        self.ptr = unsafe { p.add(bytes) };
        unsafe { meta_store(p as usize, YOUNG) };
        p
    }

    #[cold]
    #[inline(never)]
    fn alloc_slow(&mut self, bytes: usize) -> *mut u8 {
        if bytes > LARGE {
            return self.alloc_large(bytes);
        }
        self.end_region();
        let (s, e) = loop {
            // Smaller holes would send compiled code's inline allocation
            // to the runtime every few cells.
            if let Some((s, e)) = self.next_hole(bytes.max(min_hole())) {
                self.holes[0] += 1;
                break (s, e);
            }
            if let Some(b) = self.recycle.pop() {
                self.cursor = self.block_addr(b as usize) as usize;
                self.cursor_end = self.cursor + BLOCK;
                continue;
            }
            // Blocks the marker thread swept since: allocate in those, or
            // sweep some here before taking a new one.
            if self.gc.sweeping {
                self.absorb_sweep();
                if !self.recycle.is_empty() || (self.free.is_empty() && self.empty.is_empty() && self.help_sweep()) {
                    continue;
                }
            }
            let b = if let Some(b) = self.empty.pop() {
                self.clean(b as usize, 1);
                b as usize
            } else if let Some(b) = self.free.pop() {
                self.clear_meta(self.block_addr(b as usize) as usize, 1);
                b as usize
            } else {
                self.fresh_blocks(1)
            };
            self.blocks[b] = Block::Small;
            self.used += BLOCK;
            let a = self.block_addr(b) as usize;
            break (a, a + BLOCK);
        };
        self.hole = s as *mut u8;
        self.ptr = s as *mut u8;
        self.end = e as *mut u8;
        self.since += e - s;
        if self.since >= self.budget {
            self.requested.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        self.alloc(bytes)
    }

    /// The next hole of at least `min` bytes in the block being allocated
    /// in: a run of granules no cell covers.
    ///
    /// From the metadata alone: a block allocation comes back to holds old
    /// cells only (a collection made every survivor old), each with its
    /// color at its first granule and `END` at its last, and 0 elsewhere.
    /// Eight granules' bytes are looked at at a time.
    fn next_hole(&mut self, min: usize) -> Option<(usize, usize)> {
        const ENDS: u64 = 0x0404_0404_0404_0404;
        let end = self.cursor_end;
        let mut p = self.cursor;
        let from = p;
        unsafe {
            while p < end {
                let m = meta_load(p);
                if m != 0 {
                    // A cell: on to the granule after its `END`.
                    debug_assert!(m & COLOR != 0, "a young cell where allocation comes back");
                    let cell = p;
                    // (Eight bytes at a time within the block: the
                    // metadata past the heap's end may not be mapped.)
                    while p + 8 * GRANULE <= end {
                        let w = meta_word(p) & ENDS;
                        if w != 0 {
                            p += w.trailing_zeros() as usize / 8 * GRANULE;
                            break;
                        }
                        p += 8 * GRANULE;
                    }
                    while p < end && meta_load(p) & END == 0 {
                        p += GRANULE;
                    }
                    if p == end {
                        no_end(cell);
                    }
                    p += GRANULE;
                    continue;
                }
                let s = p;
                // Free granules: the bytes up to the next nonzero one.
                loop {
                    if p + 8 * GRANULE <= end {
                        let w = meta_word(p);
                        if w == 0 {
                            p += 8 * GRANULE;
                            continue;
                        }
                        p += w.trailing_zeros() as usize / 8 * GRANULE;
                        break;
                    }
                    if p == end || meta_load(p) != 0 {
                        break;
                    }
                    p += GRANULE;
                }
                if p - s < min {
                    self.holes[1] += 1;
                    continue;
                }
                self.cursor = p;
                self.holes[2] += (p - from) / GRANULE;
                return Some((s, p));
            }
        }
        self.holes[2] += (end - from) / GRANULE;
        self.cursor = end;
        None
    }

    /// A collection finished: count afresh, give the blocks allocated in
    /// since the last one to allocation again, and request the next one
    /// after `budget` bytes.
    pub(crate) fn collected(&mut self, budget: usize, full: bool) {
        self.end_region();
        // The current hole's unused end is room too.
        let tail = (self.end as usize).saturating_sub(self.ptr as usize);
        if tail > 0 {
            self.regions.push((self.ptr as usize, self.end as usize));
        }
        if !full {
            // Once each: a block a second time would be allocated in again
            // over cells it holds since (holes of one block need not be
            // consecutive regions: a large cell's comes between). And only
            // a block with at least `RECYCLE` bytes of room in them, in
            // holes allocation takes: one with small holes between old
            // cells costs a scan of its metadata for little room (Splay's
            // blocks of promoted nodes, scanned at every cycle, were a
            // tenth of its time). The room `free_young` left, not what the
            // regions held: most of Splay's young cells survive, and its
            // allocation scanned twice the granules counting those. (The
            // hole's unused end, after them, is all room.)
            let mut bs: Vec<(u32, usize)> = (self.regions.iter().enumerate())
                .map(|(k, &(s, e))| (((s - self.base) / BLOCK) as u32, self.room.get(k).map_or(e - s, |&r| r)))
                .filter(|&(b, _)| self.blocks[b as usize] == Block::Small)
                .collect();
            bs.sort_unstable();
            let mut k = 0;
            while k < bs.len() {
                let b = bs[k].0;
                let mut room = 0;
                while k < bs.len() && bs[k].0 == b {
                    room += bs[k].1;
                    k += 1;
                }
                if room >= RECYCLE {
                    self.recycle.push(b);
                }
            }
            self.recycle.reverse();
        }
        self.regions.clear();
        self.room.clear();
        // The block being allocated in is among them: start afresh (at the
        // base, not null: see `Heap::with_slice`).
        self.ptr = self.base as *mut u8;
        self.end = self.base as *mut u8;
        self.hole = self.base as *mut u8;
        self.cursor = 0;
        self.cursor_end = 0;
        self.since = 0;
        // (Near the limit, the next one before half the room left is
        // taken: see `near_limit`.)
        self.budget = budget.min(self.limit.saturating_sub(self.used) / 2);
        self.requested.store(false, std::sync::atomic::Ordering::Relaxed);
    }

    /// Bytes handed out since the last collection.
    pub(crate) fn since(&self) -> usize {
        self.since
    }

    /// Bytes cells took since the last call (regions ended so far).
    pub(crate) fn take_filled(&mut self) -> usize {
        std::mem::take(&mut self.filled)
    }

    /// Where cells may be: from the block after the header to the end of
    /// the last handed out.
    pub(crate) fn cells_range(&self) -> (usize, usize) {
        (self.base + BLOCK, self.base + self.top * BLOCK)
    }

    /// The heap's address range: from its first block to the end of the
    /// last handed out.
    pub(crate) fn space_range(&self) -> (usize, usize) {
        (self.base, self.base + self.top * BLOCK)
    }

    /// Whether `p` is a large cell's first granule.
    pub(crate) fn is_large_start(&self, p: usize) -> bool {
        p.is_multiple_of(BLOCK) && matches!(self.blocks[(p - self.base) / BLOCK], Block::LargeHead(_))
    }

    /// After a full collection: allocate in the blocks at `partly` again
    /// (with their free bytes), those with room (see [`RECYCLE`]), and free
    /// those at `empty`, giving their memory back to the system.
    pub(crate) fn reset_blocks(&mut self, partly: &[(usize, usize)], empty: &[usize]) {
        self.recycle.clear();
        self.swept_free.clear();
        self.add_swept(partly, empty);
    }

    /// Blocks a sweep found: allocate in those at `partly` again (with
    /// their free bytes) if they have room (see [`RECYCLE`]), and free
    /// those at `empty`. Up to the room's bytes of free blocks keep their
    /// memory, the heap growing by about that much before the next cycle
    /// (`Gc::room`): the others' goes back to the system. (Splay, whose
    /// sweeps empty a hundred MiB a cycle that it allocates in again, took
    /// 444,000 page faults a run giving all back.)
    pub(crate) fn add_swept(&mut self, partly: &[(usize, usize)], empty: &[usize]) {
        self.swept[0] += partly.len();
        self.swept[1] += partly.iter().map(|&(_, free)| free).sum::<usize>();
        self.swept[2] += partly.iter().filter(|&&(_, free)| free >= RECYCLE).count();
        self.swept[3] += empty.len();
        self.swept_free.extend_from_slice(partly);
        self.recycle.extend(
            (partly.iter().rev()).filter(|&&(_, free)| free >= RECYCLE).map(|&(a, _)| ((a - self.base) / BLOCK) as u32),
        );
        let keep = self.kept_blocks();
        let mut empty = empty.to_vec();
        empty.sort_unstable();
        let mut given = Vec::new();
        for &a in &empty {
            let b = (a - self.base) / BLOCK;
            self.blocks[b] = Block::Free;
            self.used -= BLOCK;
            if self.empty.len() < keep {
                self.empty.push(b as u32);
            } else {
                given.push(b as u32);
            }
        }
        self.give_back(&given);
    }

    /// Free blocks kept beyond the room go back to the system: after a full
    /// collection that found less live than the last, whose room the sweep
    /// kept them by (a stop-the-world one sweeps before it sets the room).
    /// Dropping 400 MB and collecting kept all of it.
    pub(crate) fn trim_empty(&mut self) {
        let keep = self.kept_blocks();
        if self.empty.len() > keep {
            let mut given = self.empty.split_off(keep);
            given.sort_unstable();
            self.give_back(&given);
        }
    }

    /// Free blocks `bs` (in order) go back to the system, onto the free
    /// list; contiguous ones in one call.
    fn give_back(&mut self, bs: &[u32]) {
        let mut run: Option<(usize, usize)> = None;
        for &b in bs {
            self.free.push(b);
            let a = self.block_addr(b as usize) as usize;
            run = match run {
                Some((s, e)) if e == a => Some((s, a + BLOCK)),
                Some((s, e)) => {
                    release(s, e - s);
                    Some((a, a + BLOCK))
                }
                None => Some((a, a + BLOCK)),
            };
        }
        if let Some((s, e)) = run {
            release(s, e - s);
        }
    }

    /// Free blocks that keep their memory (see `add_swept`).
    pub(crate) fn kept_empty(&self) -> usize {
        self.empty.len()
    }

    /// How many free blocks keep their memory: the room the heap may grow
    /// by before the next cycle (see `add_swept`).
    fn kept_blocks(&self) -> usize {
        self.gc.room.max(self.gc.headroom()) / BLOCK
    }

    /// Free the large cell at `p` (its blocks become free, kept like an
    /// empty block's while there's room: see `add_swept`).
    pub(crate) fn free_large(&mut self, p: usize) {
        let b = (p - self.base) / BLOCK;
        let Block::LargeHead(n) = self.blocks[b] else { panic!("no large cell at {p:#x}") };
        let n = n as usize;
        unsafe { *meta(p) = 0 };
        let kept = self.empty.len() + n <= self.kept_blocks();
        for k in b..b + n {
            self.blocks[k] = Block::Free;
            if kept { self.empty.push(k as u32) } else { self.free.push(k as u32) }
        }
        self.used -= n * BLOCK;
        if !kept {
            release(p, n * BLOCK);
        }
    }

    /// The address range of each block in use: a small block's, or a large
    /// cell's first granule.
    /// Whether `a` is in a small block (`Some(false)`: a large cell's).
    pub(crate) fn block_kind(&self, a: usize) -> Option<bool> {
        match *self.blocks.get(a.checked_sub(self.base)? / BLOCK)? {
            Block::Small => Some(true),
            Block::LargeHead(_) | Block::LargeTail => Some(false),
            Block::Free | Block::Header => None,
        }
    }

    pub(crate) fn block_ranges(&self) -> Vec<(usize, usize)> {
        let mut v = Vec::with_capacity(self.blocks.len());
        for (b, &k) in self.blocks.iter().enumerate() {
            let a = self.base + b * BLOCK;
            match k {
                Block::Small => v.push((a, a + BLOCK)),
                Block::LargeHead(_) => v.push((a, a + GRANULE)),
                Block::LargeTail | Block::Free | Block::Header => {}
            }
        }
        v
    }

    /// The first granule of the cell that address `a` (in the heap) may be
    /// in: the nearest one before it where a cell starts, unless a cell
    /// ends in between.
    pub(crate) fn cell_start_before(&self, a: usize) -> Option<usize> {
        self.blocks_view().cell_start_before(a)
    }

    /// What the card-scanning threads read of the heap's own fields.
    pub(crate) fn blocks_view(&self) -> Blocks<'_> {
        Blocks { base: self.base, blocks: &self.blocks }
    }
}

/// A heap's blocks, as the threads of a pause read them (see
/// [`Heap::blocks_view`]): `Sync` by its fields', with no `unsafe impl`,
/// so that what such a thread reads of the heap is what is here. (Its
/// cells' memory and metadata, which they also read, are read with
/// atomic loads: `meta_load`, `meta_word`.)
#[derive(Clone, Copy)]
pub(crate) struct Blocks<'h> {
    base: usize,
    blocks: &'h [Block],
}

impl Blocks<'_> {
    /// [`Heap::cell_start_before`].
    pub(crate) fn cell_start_before(&self, a: usize) -> Option<usize> {
        let mut b = (a - self.base) / BLOCK;
        match *self.blocks.get(b)? {
            Block::Free | Block::Header => None,
            Block::Small => {
                let block = self.base + b * BLOCK;
                let g = a & !(GRANULE - 1);
                let mut p = g;
                loop {
                    let m = unsafe { meta_load(p) };
                    if m & (YOUNG | COLOR) != 0 {
                        return Some(p);
                    }
                    if m & END != 0 && p < g || p == block || g - p >= LARGE {
                        return None;
                    }
                    p -= GRANULE;
                }
            }
            Block::LargeHead(_) | Block::LargeTail => {
                while self.blocks[b] == Block::LargeTail {
                    b -= 1;
                }
                let p = self.base + b * BLOCK;
                (unsafe { meta_load(p) } & (YOUNG | COLOR) != 0).then_some(p)
            }
        }
    }
}

impl Heap {
    /// Record the current hole's allocations as a region.
    pub(crate) fn end_region(&mut self) {
        if self.ptr > self.hole {
            self.regions.push((self.hole as usize, self.ptr as usize));
            self.filled += self.ptr as usize - self.hole as usize;
        }
        self.hole = self.ptr;
    }

    /// A large cell: blocks of its own, all zero but its first granule's
    /// metadata (fresh blocks are, and `free_run` zeroes the others).
    fn alloc_large(&mut self, bytes: usize) -> *mut u8 {
        let n = bytes.div_ceil(BLOCK);
        let b = self.free_run(n).unwrap_or_else(|| self.fresh_blocks(n));
        self.blocks[b] = Block::LargeHead(n as u32);
        for k in 1..n {
            self.blocks[b + k] = Block::LargeTail;
        }
        let p = self.block_addr(b);
        self.regions.push((p as usize, p as usize + bytes));
        self.filled += bytes;
        self.since += n * BLOCK;
        self.used += n * BLOCK;
        if self.since >= self.budget {
            self.requested.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        unsafe { meta_store(p as usize, YOUNG) };
        p
    }

    /// `n` contiguous free blocks, zeroed and taken off the free list: the
    /// first's index.
    fn free_run(&mut self, n: usize) -> Option<usize> {
        if self.free.len() + self.empty.len() < n {
            return None;
        }
        let mut run = 0;
        let b = (0..self.top).find(|&b| {
            run = if self.blocks[b] == Block::Free { run + 1 } else { 0 };
            run == n
        })? + 1
            - n;
        let run = b as u32..(b + n) as u32;
        self.free.retain(|k| !run.contains(k));
        // Only the kept blocks hold old bytes, where released ones are
        // zero (see `RELEASED_ZERO`).
        let mut kept = Vec::new();
        self.empty.retain(|&k| {
            !run.contains(&k) || {
                kept.push(k);
                false
            }
        });
        self.clear_meta(self.block_addr(b) as usize, n);
        if RELEASED_ZERO {
            for k in kept {
                #[expect(clippy::disallowed_methods, reason = "free blocks: nothing reads them")]
                unsafe {
                    std::ptr::write_bytes(self.block_addr(k as usize), 0, BLOCK)
                };
            }
        } else {
            #[expect(clippy::disallowed_methods, reason = "free blocks: nothing reads them")]
            unsafe {
                std::ptr::write_bytes(self.block_addr(b), 0, n * BLOCK)
            };
        }
        Some(b)
    }

    /// Zero `n` blocks from `b` that held cells, with their metadata.
    fn clean(&mut self, b: usize, n: usize) {
        let a = self.block_addr(b);
        self.clear_meta(a as usize, n);
    }

    /// Zero the metadata of the `n` blocks from `a`, which no cell lives
    /// in: with [`meta_clear`]'s byte stores while a marking runs, else
    /// `write_bytes`. The marker may read the metadata of the cells
    /// allocated there next (`Marking::cell`, by a reference it finds),
    /// as it reads the [`YOUNG`] [`Heap::alloc`] stores, and `marking` is
    /// set and cleared in pauses (see `Heap::move_values`).
    fn clear_meta(&self, a: usize, n: usize) {
        let len = n * BLOCK / GRANULE;
        unsafe {
            if self.gc.marking {
                meta_clear(a, len);
            } else {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "not marking: no other thread reads this metadata (see above)"
                )]
                std::ptr::write_bytes(meta(a), 0, len);
            }
        }
    }

    /// A block to copy cells into while evacuating (`Vm::evacuate`): an
    /// empty one or a free one, its metadata clear, in use; with `fresh`,
    /// a fresh one if there is neither and the limit has room for it (or,
    /// with `stress`, `CLOISON_GC_EVACUATE=all`'s, even if not: a
    /// collection that reaches the limit, for tests).
    pub(crate) fn evacuation_block(&mut self, fresh: bool, stress: bool) -> Option<usize> {
        let b = if let Some(b) = self.empty.pop() {
            self.clean(b as usize, 1);
            b as usize
        } else if let Some(b) = self.free.pop() {
            self.clear_meta(self.block_addr(b as usize) as usize, 1);
            b as usize
        } else if fresh && (stress || self.fresh_room(1)) {
            self.fresh_blocks(1)
        } else {
            return None;
        };
        self.blocks[b] = Block::Small;
        self.used += BLOCK;
        Some(self.block_addr(b) as usize)
    }

    /// Make the blocks at `blocks` the evacuation candidates (none if
    /// empty).
    pub(crate) fn set_candidates(&mut self, blocks: &[usize]) {
        self.candidates.clear();
        if blocks.is_empty() {
            return;
        }
        self.candidates.resize(self.blocks.len(), 0);
        for &a in blocks {
            self.candidates[(a - self.base) / BLOCK] = 1;
        }
    }

    /// How many small blocks are in use.
    pub(crate) fn small_blocks(&self) -> usize {
        self.blocks.iter().filter(|&&b| b == Block::Small).count()
    }

    /// The slice's start (block 0's address).
    pub(crate) fn base(&self) -> usize {
        self.base
    }

    /// Make `vm` the VM running with this heap (see [`owner`]); returns
    /// the one before.
    pub(crate) fn set_owner(&mut self, vm: *mut crate::vm::Vm) -> *mut crate::vm::Vm {
        unsafe { std::ptr::replace(self.base as *mut *mut crate::vm::Vm, vm) }
    }

    /// No more than `bytes` more of fresh blocks (`usize::MAX`: as many
    /// as the slice has room for), for tests (`CLOISON_HEAP_LIMIT` is the process's).
    #[cfg(test)]
    pub(crate) fn limit_growth(&mut self, bytes: usize) {
        self.limit = (self.top * BLOCK).saturating_add(bytes).min(ROOM);
    }

    /// The most bytes of blocks the heap may hand out (`CLOISON_HEAP_LIMIT`,
    /// [`Heap::set_limit`]).
    pub fn limit(&self) -> usize {
        self.limit
    }

    /// Hand out no more than `bytes` of blocks (clamped to between 8 MiB
    /// and the slice's room). Blocks already handed out stay: below them,
    /// the heap takes no fresh one.
    pub fn set_limit(&mut self, bytes: usize) {
        self.limit = bytes.clamp(CHUNK, ROOM);
    }

    /// Whether the blocks in use are within a quarter of the limit:
    /// collections are then full ones, and requested before the limit is
    /// (see `Heap::collected`, `Vm::collect`), so that the garbage is
    /// freed before the limit ends the run.
    pub(crate) fn near_limit(&self) -> bool {
        self.used > self.limit - self.limit / 4
    }

    /// Whether `n` more fresh blocks are within the limit.
    fn fresh_room(&self, n: usize) -> bool {
        (self.top + n) * BLOCK <= self.limit
    }

    /// `n` contiguous blocks never used before: the first's index.
    ///
    /// Past the limit, a panic whose message starts with
    /// [`OUT_OF_MEMORY`]: an embedder's `catch_unwind` gets the VM back as
    /// between runs (or poisoned, if a collection's copies reached it),
    /// and the shell ends with that message and an exit code of its own,
    /// not a crash. Not a JS exception: most of what allocates has no way
    /// to fail. (The builtins that know how big what they make will be
    /// throw a RangeError first, see `Vm::check_array_room`.)
    fn fresh_blocks(&mut self, n: usize) -> usize {
        let b = self.top;
        let end = (b + n) * BLOCK;
        if !self.fresh_room(n) {
            out_of_memory(self.limit);
        }
        if end > self.committed {
            let more = (end - self.committed).next_multiple_of(CHUNK);
            commit(self.base + self.committed, more);
            self.committed += more;
        }
        self.top += n;
        self.blocks.resize(self.top, Block::Free);
        b
    }

    fn block_addr(&self, b: usize) -> *mut u8 {
        (self.base + b * BLOCK) as *mut u8
    }

    /// A new object of `shape`, with its in-object slots `undefined`.
    pub(crate) fn alloc_object(&mut self, shape: &Shape) -> *mut Object {
        self.alloc_object_extra(shape, 0)
    }

    /// A new object of `shape` with `extra` words after its in-object
    /// slots (a closure's upvalues), its class's words after the header
    /// (`code`, `aux`) and the extra words zero, the slots `undefined`.
    pub(crate) fn alloc_object_extra(&mut self, shape: &Shape, extra: usize) -> *mut Object {
        self.alloc_object_with(shape, object_header(shape), crate::layout::extra_words(shape.class), extra)
    }

    /// [`Heap::alloc_object`] of a plain object (no words past the header):
    /// inlined where objects are made most, literals and `new`. `shape`
    /// must be a `Class::Plain` one whose capacity fits the header, as
    /// `object_header` checks (here only in debug builds).
    #[inline(always)]
    pub(crate) fn alloc_plain(&mut self, shape: &Shape) -> *mut Object {
        debug_assert_eq!(crate::layout::extra_words(shape.class), 0);
        // (`object_header`'s, without its checks.)
        let cap = shape.capacity.get() as u64;
        let header = [
            shape as *const Shape as u64,
            crate::layout::header_word(Class::Plain, crate::object::EXTERNAL, cap),
            0,
            0,
        ];
        debug_assert_eq!(header, object_header(shape));
        self.alloc_object_with(shape, header, 0, 0)
    }

    /// [`Heap::alloc_object_extra`] with `header`, `object_header(shape)`,
    /// and `words`, the class's.
    #[inline(always)]
    fn alloc_object_with(
        &mut self,
        shape: &Shape,
        header: [u64; crate::layout::HEADER_WORDS],
        words: usize,
        extra: usize,
    ) -> *mut Object {
        let cap = shape.capacity.get() as usize;
        let o = self.alloc(object_bytes(words + cap + extra)).cast::<Object>();
        unsafe {
            o.cast::<[u64; crate::layout::HEADER_WORDS]>().write(header);
            let after = o.cast::<u8>().add(HEADER_BYTES).cast::<u64>();
            // (Not `write_bytes`: a call to `memset` for none, a plain
            // object's.)
            if words > 0 {
                after.write(0);
                if words > 1 {
                    after.add(1).write(0);
                }
            }
            let slots = after.add(words).cast::<Value>();
            for i in 0..cap {
                slots.add(i).write(Value::UNDEFINED);
            }
            if extra > 0 {
                #[expect(clippy::disallowed_methods, reason = "into a new cell: young, which the marker skips")]
                std::ptr::write_bytes(slots.add(cap), 0, extra);
            }
        }
        o
    }

    /// Room for `n` values, all `undefined`: the payload of an array cell.
    pub(crate) fn alloc_values(&mut self, n: usize) -> *mut Value {
        self.alloc_values_from(n, 0)
    }

    /// [`Heap::alloc_values`], the values before `from` left for the caller
    /// to write before anything can collect (a growing array's copied
    /// elements: not written twice).
    pub(crate) fn alloc_values_from(&mut self, n: usize, from: usize) -> *mut Value {
        let cap = u32::try_from(n).expect("array too large") as u64;
        let p = self.alloc((8 + 8 * n).next_multiple_of(GRANULE)).cast::<u64>();
        unsafe {
            *p = VALUES | cap << 32;
            let v = p.add(1).cast::<Value>();
            for i in from.min(n)..n {
                v.add(i).write(Value::UNDEFINED);
            }
            v
        }
    }

    /// `n` zero bytes (8-aligned): the payload of a byte buffer cell.
    /// A large cell's blocks are zero already (fresh, released or zeroed:
    /// see `alloc_large`), and left untouched until written, so a buffer
    /// takes memory only for the pages a program uses (Zlib's 128 MiB
    /// Emscripten heap took 128 MiB of RSS).
    pub(crate) fn alloc_bytes(&mut self, n: usize) -> *mut u8 {
        let len = u32::try_from(n).expect("buffer too large") as u64;
        let bytes = (8 + n).next_multiple_of(GRANULE);
        let p = self.alloc(bytes).cast::<u64>();
        unsafe {
            *p = BYTES | len << 32;
            if bytes <= LARGE {
                #[expect(clippy::disallowed_methods, reason = "into a new cell: young, which the marker skips")]
                std::ptr::write_bytes(p.add(1).cast::<u8>(), 0, bytes - 8);
            }
            p.add(1).cast()
        }
    }

    /// Room for an upvalue (`vm::Upvalue`, two words), zero: the payload
    /// of an upvalue cell.
    pub(crate) fn alloc_upvalue(&mut self) -> *mut u8 {
        let p = self.alloc(32).cast::<u64>();
        unsafe {
            *p = UPVALUE;
            #[expect(clippy::disallowed_methods, reason = "into a new cell: young, which the marker skips")]
            std::ptr::write_bytes(p.add(1), 0, 3);
            p.add(1).cast()
        }
    }

    /// Bytes of blocks in use.
    pub fn allocated(&self) -> usize {
        self.used
    }

    /// Blocks: handed out, to allocate in again, free, large.
    pub fn block_counts(&self) -> (usize, usize, usize, usize) {
        let large = self.blocks.iter().filter(|b| !matches!(b, Block::Small | Block::Free)).count();
        (self.top, self.recycle.len(), self.free.len() + self.empty.len(), large)
    }

    /// Walk every cell, checking that each says how big it is and that
    /// the metadata agrees: a first granule `YOUNG` or colored, an old
    /// cell's last granule `END`, nothing else (for tests). With
    /// `CLOISON_HEAP_HIST` set, print the cells by kind and size.
    ///
    /// It reads the metadata with plain loads, outside a collection: the
    /// marker thread, which writes it while it marks or sweeps, is paused
    /// meanwhile, and goes on after if it was running. (Its callers run
    /// once a run has ended, which pauses it too, but a call during a
    /// cycle would race it. Between pauses every colored cell has its
    /// `END`: the marker colors only old cells, which keep theirs, and a
    /// young one gets it as it is traced, in the pause that colors it.)
    pub fn verify(&mut self) -> usize {
        let running = self.pause_marker();
        let cells = self.verify_cells();
        if running {
            self.resume_marker();
        }
        cells
    }

    fn verify_cells(&mut self) -> usize {
        self.end_region();
        let mut cells = 0;
        let mut hist: std::collections::BTreeMap<String, (usize, usize)> = Default::default();
        let hist_on = std::env::var_os("CLOISON_HEAP_HIST").is_some();
        // Small blocks by the share of them old cells fill, in tenths.
        let mut fill = [0usize; 11];
        let mut block = (0, 0);
        for (start, end) in self.block_ranges() {
            let large = end - start == GRANULE;
            if hist_on && !large && start & !(BLOCK - 1) != block.0 {
                if block.0 != 0 {
                    fill[block.1 * 10 / BLOCK] += 1;
                }
                block = (start & !(BLOCK - 1), 0);
            }
            let mut p = start;
            while p < end {
                let m = unsafe { *self.meta(p) };
                if m & (YOUNG | COLOR) == 0 {
                    assert_eq!(m, 0, "stray metadata at {p:#x}");
                    p += GRANULE;
                    continue;
                }
                let n = unsafe { cell_size(p as *const u8) };
                assert!(n >= GRANULE && (large || p + n <= end), "cell at {p:#x} of {n} bytes overruns {end:#x}");
                for g in (p + GRANULE..p + n - GRANULE).step_by(GRANULE) {
                    assert_eq!(unsafe { *self.meta(g) }, 0, "cell at {p:#x} overlaps one at {g:#x}");
                }
                let last = unsafe { *self.meta(p + n - GRANULE) };
                if m & COLOR != 0 {
                    assert!(last & END != 0, "old cell at {p:#x} without its end");
                } else if n > GRANULE {
                    assert_eq!(last, 0, "young cell at {p:#x} overlaps one");
                }
                if hist_on && !large && m & COLOR != 0 {
                    block.1 += n;
                }
                if hist_on {
                    let w = unsafe { *(p as *const u64) };
                    let k = if w & 1 == 0 {
                        format!("{:?}", unsafe { (*(p as *const Object)).class })
                    } else {
                        format!("kind{}", w & KIND)
                    };
                    let e = hist.entry(format!("{k} {n}")).or_default();
                    e.0 += 1;
                    e.1 += n;
                }
                p += n;
                cells += 1;
            }
        }
        if block.0 != 0 {
            fill[block.1 * 10 / BLOCK] += 1;
        }
        if hist_on {
            eprintln!("small blocks by old cells' fill, tenths: {fill:?}");
        }
        if !hist.is_empty() {
            let mut v: Vec<_> = hist.into_iter().collect();
            v.sort_by_key(|e| std::cmp::Reverse(e.1.1));
            for (k, (c, b)) in v.iter().take(25) {
                eprintln!("{k:>20} {c:>10} {:>8} MiB", b >> 20);
            }
        }
        cells
    }
}

/// An old cell at `p` with no `END` in its block (a cell never spans a
/// small block): heap corruption, whatever the next block's metadata
/// would make of it. An abort, not a panic: the marker thread sweeps.
#[cold]
#[inline(never)]
pub(crate) fn no_end(p: usize) -> ! {
    eprintln!("old cell at {p:#x} has no END in its block");
    std::process::abort();
}

/// Bytes of an object with `words` words after its header (its class's
/// `code` and `aux` among them).
#[inline(always)]
pub fn object_bytes(words: usize) -> usize {
    (HEADER_BYTES + 8 * words).next_multiple_of(GRANULE)
}

/// The size of the cell at `p`, from its first words.
///
/// # Safety
/// `p` must be a cell, its header written.
pub unsafe fn cell_size(p: *const u8) -> usize {
    unsafe { size_from(p, *(p as *const u64)) }
}

/// [`cell_size`] of the cell at `p` whose header word the caller read as
/// `w`, which it doesn't read again: the marker thread's (see "The header
/// word" at `layout::Header`). Of an object it reads the class, the
/// in-object capacity, a string's words and a function's code, which a
/// change of shape leaves alone.
///
/// # Safety
/// `p` must be a cell, `w` its header word.
pub unsafe fn cell_size_with(p: *const u8, w: u64) -> usize {
    unsafe { size_from(p, w) }
}

/// [`cell_size_with`]'s body, which [`cell_size`] has its own copy of.
#[inline(always)]
unsafe fn size_from(p: *const u8, w: u64) -> usize {
    unsafe {
        if w & 1 == 0 {
            let o = p as *const Object;
            let mut words = crate::layout::extra_words((*o).class) + Object::inline_cap(o);
            match (*o).class {
                Class::String => words += Object::string_words(o),
                Class::Function => words += (&(*(*o).code.get()).upvalues).len(),
                _ => {}
            }
            return object_bytes(words);
        }
        let n = match w & KIND {
            VALUES | WEAK_VALUES => 8 + 8 * (w >> 32) as usize,
            BYTES => 8 + (w >> 32) as usize,
            UPVALUE => 24,
            _ => panic!("no cell at {p:?}: header word {w:#x}"),
        };
        n.next_multiple_of(GRANULE)
    }
}

const _: () = assert!(BLOCK.is_multiple_of(CARD) && GRANULES_PER_BLOCK == 2048);

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The arithmetic [`barrier_range`] rests on, and the width its
    /// `const` block admits. A card is scanned whole, so marking the first
    /// value's card and the last's covers the values between them exactly
    /// while no third card can fall in the span. The guard is a
    /// compile-time one, which no test can provoke; what this pins is the
    /// boundary it encodes, so that widening it, or changing [`CARD`] or
    /// the size of a [`Value`], has to come past here.
    #[test]
    fn a_records_two_cards_cover_it_up_to_a_cards_worth_of_values() {
        let covered = |n: usize, off: usize| {
            // Cards are a floor division of the address, and a value slot
            // is eight-aligned: so the card of value `k` is the first's or
            // the last's only while the span crosses at most one boundary.
            let card = |a: usize| a / CARD;
            let (first, last) = (card(off), card(off + 8 * (n - 1)));
            (0..n).all(|k| [first, last].contains(&card(off + 8 * k)))
        };
        let widest = RANGE_VALUES;
        assert_eq!(widest, 16, "a card holds sixteen values");
        for n in 1..=widest {
            for off in (0..CARD).step_by(size_of::<Value>()) {
                assert!(covered(n, off), "a record of {n} values at offset {off} is not covered");
            }
        }
        // And the first width that is not, so the bound is known to be a
        // real edge and not merely a number that happens to work: a span
        // of more than two cards' reach leaves one clean in the middle.
        assert!(!covered(widest + 2, CARD - 8), "a record of {} values must not be covered", widest + 2);
    }

    /// MiB limits too large for a `usize` of bytes mean no limit, not a
    /// wrapped one (#144).
    #[test]
    fn heap_limit_does_not_wrap() {
        assert_eq!(limit(0), CHUNK);
        assert_eq!(limit(100), 100 << 20);
        assert_eq!(limit(1 << 44), ROOM);
        assert_eq!(limit(usize::MAX), ROOM);
    }

    /// [`meta_clear`] zeroes the metadata of the granules it is given,
    /// and no byte around them.
    #[test]
    fn meta_clear_zeroes_its_granules() {
        let mut heap = Heap::new();
        let block = heap.alloc_bytes(8) as usize & !(BLOCK - 1);
        for n in [64, 128, GRANULES_PER_BLOCK - 128] {
            for k in 0..GRANULES_PER_BLOCK {
                unsafe { *meta(block + k * GRANULE) = 0xA5 };
            }
            let from = 64;
            unsafe { meta_clear(block + from * GRANULE, n) };
            for k in 0..GRANULES_PER_BLOCK {
                let want = if (from..from + n).contains(&k) { 0 } else { 0xA5 };
                assert_eq!(unsafe { *meta(block + k * GRANULE) }, want, "n {n}, granule {k}");
            }
        }
    }

    /// More heaps alive at once than tests running in parallel on a large
    /// machine, each with a slice of its own and a cell in it.
    #[test]
    fn many_heaps_alive_at_once() {
        let heaps: Vec<Heap> = (0..100)
            .map(|_| {
                let mut heap = Heap::new();
                heap.alloc_bytes(8);
                heap
            })
            .collect();
        let mut bases: Vec<usize> = heaps.iter().map(|h| h.base).collect();
        bases.sort();
        bases.dedup();
        assert_eq!(bases.len(), heaps.len());
    }

    /// Small cells share blocks without crossing their ends, large ones get
    /// blocks of their own; every cell is zeroed, aligned and walkable.
    #[test]
    #[expect(clippy::disallowed_methods, reason = "a test's own memory")]
    fn cells_and_blocks() {
        let mut heap = Heap::new();
        let mut seen = Vec::new();
        for i in 0..20_000 {
            let n = (i % 37 + 1) * 16;
            let p = heap.alloc_bytes(n - 8);
            let s = unsafe { std::slice::from_raw_parts_mut(p, n - 8) };
            assert!(s.iter().all(|&b| b == 0));
            s.fill(0xAB);
            let cell = p as usize - 8;
            assert_eq!(cell % GRANULE, 0);
            assert_eq!(cell / BLOCK, (cell + n - 1) / BLOCK, "a small cell crosses a block");
            seen.push(cell);
        }
        let big = heap.alloc_values(10_000);
        assert_eq!((big as usize - 8) % BLOCK, 0);
        assert_eq!(unsafe { *big.add(9_999) }, Value::UNDEFINED);
        let u = heap.alloc_upvalue();
        assert_eq!(u as usize % GRANULE, 8);
        assert_eq!(heap.verify(), seen.len() + 2);
        assert!(seen.iter().all(|&c| heap.contains(c)));
        assert!(!heap.contains(&heap as *const Heap as usize));
    }

    /// Run `f` in a child process of this test binary (test `name`),
    /// which must abort printing `message`.
    pub(crate) fn aborts(name: &str, message: &str, f: impl FnOnce()) {
        use std::os::unix::process::ExitStatusExt;
        if std::env::var_os("CLOISON_TEST_ABORTS").is_some() {
            f();
            return;
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([name, "--exact", "--nocapture", "--test-threads=1"])
            .env("CLOISON_TEST_ABORTS", "1")
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.signal(), Some(libc::SIGABRT), "{err}");
        assert!(err.contains(message), "{err}");
    }

    /// A heap of a few blocks of small cells, the second's metadata
    /// cleared but for an old cell near its end without its `END`, and an
    /// `END` at the third's first granule: the second block's start.
    #[expect(clippy::disallowed_methods, reason = "a test's own memory")]
    pub(crate) fn block_with_a_cell_without_end(heap: &mut Heap) -> usize {
        let first = heap.alloc_bytes(8) as usize - 8;
        for _ in 0..8000 {
            heap.alloc_bytes(8);
        }
        let start = (first & !(BLOCK - 1)) + BLOCK;
        unsafe {
            assert!(*meta(start + BLOCK) != 0, "no cell in the next block");
            std::ptr::write_bytes(meta(start), 0, GRANULES_PER_BLOCK);
            *meta(start + BLOCK - 4 * GRANULE) = 1;
            *meta(start + BLOCK) |= END;
        }
        start
    }

    /// An old cell whose `END` is missing is heap corruption: allocation
    /// looking for holes past it stops at its block's end, not at the
    /// next block's first `END`.
    #[test]
    fn next_hole_aborts_on_a_cell_without_end() {
        aborts("heap::tests::next_hole_aborts_on_a_cell_without_end", "has no END in its block", || {
            let mut heap = Heap::new();
            let start = block_with_a_cell_without_end(&mut heap);
            heap.cursor = start + BLOCK - 4 * GRANULE;
            heap.cursor_end = start + BLOCK;
            heap.next_hole(GRANULE);
        });
    }
}
