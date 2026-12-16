//! `SharedArrayBuffer` and `Atomics`.
//!
//! A shared buffer (class `SharedArrayBuffer`) is laid out as an
//! `ArrayBuffer` (see `typed`), but its bytes are in a [`Block`] outside
//! the heap, which agents (`agent`) share: each one's buffer on it holds
//! a reference, which the VM drops once the buffer is found dead (see
//! [`State`]). A growable one (flag `RESIZABLE`) has room for its maximum
//! from the start, so its bytes never move; the block holds its length,
//! which each agent's buffer caches (and brings its views up to date to,
//! as a resizable `ArrayBuffer`'s) when it reads it, and after what may
//! make another agent's grow happen before what follows ([`catch_up`]).
//!
//! `Atomics` reads and writes elements with the processor's atomic
//! operations, sequentially consistent. Waiters (`Atomics.wait`, and
//! `Atomics.waitAsync`'s) are in one list for the process, in the order
//! they came, under one lock: the spec's WaiterList critical sections. A
//! VM's async waiters' promises are settled by its event loop
//! ([`Vm::run_event_loop`]), between promise jobs ([`poll`]) and once
//! they have run out.

use crate::brand::Fresh;
use crate::brand::{Args, Scope};
use crate::raw::ObjectPtr;
use std::alloc::Layout;
use std::sync::atomic::{AtomicI8, AtomicI16, AtomicI32, AtomicI64, AtomicU64, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::builtins::{getter, is_class};
use crate::object::{Class, Obj, Object, TypedKind, object_value};
use crate::props::is_object;
use crate::typed::{
    MAX_BYTES, MAX_RESIZABLE, RESIZABLE, integer, is_resizable, kind_of, refresh_views, relative, species_constructor,
    ta_length, to_index,
};
use crate::value::Value;
use crate::vm::{Error, NativeFn, Result, Vm};

fn arg(a: &[Value], i: usize) -> Value {
    a.get(i).copied().unwrap_or(Value::UNDEFINED)
}

fn str_value(vm: &mut Vm, s: &str) -> Value {
    let u: Vec<u16> = s.encode_utf16().collect();
    vm.string_constant(&u)
}

// ---- Blocks ----

/// A shared buffer's header, its bytes after it: the references to it
/// (the agents' buffers on it), its length, and its room (its maximum
/// length, a growable one's).
#[repr(C)]
pub(crate) struct Block {
    refs: AtomicUsize,
    len: AtomicUsize,
    room: usize,
    _pad: usize,
}

const HEADER: usize = size_of::<Block>();
const _: () = assert!(HEADER == 32);

fn layout(room: usize) -> Layout {
    Layout::from_size_align(HEADER + room.max(8).next_multiple_of(8), 16).expect("block layout")
}

/// A new block of `n` zero bytes, with room for `room` (`None` if there
/// is no memory for it), one reference to it.
fn new_block(n: usize, room: usize) -> Option<*mut Block> {
    unsafe {
        let p = std::alloc::alloc_zeroed(layout(room)).cast::<Block>();
        if p.is_null() {
            return None;
        }
        p.write(Block { refs: AtomicUsize::new(1), len: AtomicUsize::new(n), room, _pad: 0 });
        Some(p)
    }
}

fn bytes_of(b: *mut Block) -> *mut u8 {
    unsafe { b.cast::<u8>().add(HEADER) }
}

/// Shared buffer `o`'s block.
pub(crate) fn block_of(o: Obj) -> *mut Block {
    unsafe { o.elems().cast::<u8>().sub(HEADER).cast() }
}

/// A new reference to block `b` (an agent's buffer on it).
pub(crate) fn retain(b: *mut Block) {
    unsafe { (*b).refs.fetch_add(1, SeqCst) };
}

/// Drop a reference to block `b`: the last frees it.
pub(crate) fn release(b: *mut Block) {
    unsafe {
        if (*b).refs.fetch_sub(1, SeqCst) == 1 {
            std::alloc::dealloc(b.cast(), layout((*b).room));
        }
    }
}

/// A VM's part in the shared memory: `SharedArrayBuffer.prototype`, its
/// buffers' blocks (one reference each), a weak set of the buffers (which
/// tells the blocks still referred to: see [`prune`]), and its async
/// waiters, with their promises' resolve functions.
pub(crate) struct State {
    // gc: realm; root roots, root_slots
    pub(crate) prototype: *mut Object,
    // gc: realm; root roots, root_slots
    pub(crate) constructor: *mut Object,
    // gc: root roots, root_slots; pruned prune
    live: *mut Object,
    /// The growable ones among them (a weak set too, null until there is
    /// one): what [`catch_up`] brings up to date.
    // gc: root roots, root_slots; pruned prune
    growing: *mut Object,
    // gc: pruned prune; rust (shared memory blocks, counted: not cells)
    blocks: Vec<*mut Block>,
    // gc: none (a count)
    prune_at: usize,
    /// The collections there had been at the last pruning.
    // gc: none (a count)
    pruned: usize,
    /// The bytes of `blocks`, and how many make for a full collection
    /// (see [`new_shared`]).
    // gc: none (a byte count)
    external: usize,
    // gc: none (a byte count)
    external_at: usize,
    // gc: root roots, root_slots
    waits: Vec<(Arc<Waiter>, Value, Value)>,
    /// The grows in the process (`GROWS`) the buffers' lengths are up to
    /// date to (see [`catch_up`]).
    // gc: none (a count)
    grows: usize,
    /// What wakes this VM's event loop: a notify of one of its async
    /// waiters (its `Waiter::wake`).
    // gc: rust (a condition variable)
    signal: Arc<Condvar>,
}

impl Default for State {
    fn default() -> State {
        State {
            prototype: std::ptr::null_mut(),
            constructor: std::ptr::null_mut(),
            live: std::ptr::null_mut(),
            growing: std::ptr::null_mut(),
            blocks: Vec::new(),
            prune_at: 64,
            pruned: 0,
            external: 0,
            external_at: EXTERNAL_MIN,
            waits: Vec::new(),
            grows: 0,
            signal: Arc::new(Condvar::new()),
        }
    }
}

impl State {
    /// [`State::roots`] as slots (see `gc::Root`).
    pub(crate) fn root_slots(&mut self, f: &mut dyn FnMut(crate::gc::Root)) {
        use crate::gc::Root;
        for o in [&mut self.prototype, &mut self.constructor, &mut self.live, &mut self.growing] {
            f(Root::Object(o));
        }
        for (_, p, resolve) in &mut self.waits {
            f(Root::Value(p));
            f(Root::Value(resolve));
        }
    }

    pub(crate) fn roots(&self) -> Vec<Value> {
        let mut v: Vec<Value> = [self.prototype, self.constructor, self.live, self.growing]
            .into_iter()
            .filter(|o| !o.is_null())
            .map(object_value)
            .collect();
        for (_, p, resolve) in &self.waits {
            v.push(*p);
            v.push(*resolve);
        }
        v
    }

    /// Whether async waiters are pending.
    pub(crate) fn waiting(&self) -> bool {
        !self.waits.is_empty()
    }
}

impl Drop for State {
    fn drop(&mut self) {
        remove_waiters(std::mem::take(&mut self.waits));
        for &b in &self.blocks {
            release(b);
        }
    }
}

/// Remove `waits` from the global waiter list in one linear pass, building the
/// pointer set before acquiring the lock and dropping `waits` after releasing it.
fn remove_waiters(waits: Vec<(Arc<Waiter>, Value, Value)>) {
    if waits.is_empty() {
        return;
    }
    let dead: crate::jit::HashSet<usize> = waits.iter().map(|(w, _, _)| Arc::as_ptr(w) as usize).collect();
    {
        let mut list = waiters();
        list.retain(|x| !dead.contains(&(Arc::as_ptr(x) as usize)));
    }
    drop(waits);
}

/// The least block bytes a VM refers to that make for a full collection.
const EXTERNAL_MIN: usize = 64 << 20;

/// Release the blocks of the VM's buffers found dead (after a collection,
/// or once it has made twice as many as were alive last time). (Only a
/// full collection finds them dead: the weak set is old.)
fn prune(vm: &mut Vm) -> Result<()> {
    let count = vm.heap.gc.count;
    let s = &mut vm.shared;
    if (s.blocks.len() < s.prune_at && s.pruned == count) || s.live.is_null() {
        return Ok(());
    }
    s.pruned = count;
    let values = crate::collections::weak_set_values(unsafe { Obj::from_ptr(s.live) });
    // Each live buffer keeps one reference to its block (the VM holds one
    // per buffer: several on the same block, broadcast again, each hold
    // one), the dead ones' released.
    let mut live: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();
    for &v in &values {
        *live.entry(block_of(Obj::of(v)) as usize).or_default() += 1;
    }
    let mut freed = 0;
    s.blocks.retain(|&b| {
        let keep = live.get_mut(&(b as usize)).is_some_and(|n| {
            let left = *n > 0;
            *n = n.saturating_sub(1);
            left
        });
        if !keep {
            freed += unsafe { (*b).room };
            release(b);
        }
        keep
    });
    s.external -= freed;
    s.external_at = s.external_at.min((2 * s.external).max(EXTERNAL_MIN));
    s.prune_at = 2 * s.blocks.len() + 64;
    // (A fresh set: a weak set keeps its dead entries' slots. The
    // buffers rooted meanwhile: the old set holds them weakly.)
    vm.handle_scope(|vm| {
        vm.handles.extend_from_slice(&values);
        let sc_set = Scope::new(vm);
        let set = crate::collections::new_weak_set(vm)?.root(&sc_set);
        vm.shared.live = set.obj().ptr();
        for &v in &values {
            crate::collections::weak_set_insert(vm, set.obj(), v)?;
        }
        if !vm.shared.growing.is_null() {
            let sc_set = Scope::new(vm);
            let set = crate::collections::new_weak_set(vm)?.root(&sc_set);
            vm.shared.growing = set.obj().ptr();
            for v in values.into_iter().filter(|&v| is_resizable(Obj::of(v))) {
                crate::collections::weak_set_insert(vm, set.obj(), v)?;
            }
        }
        Ok(())
    })
}

/// A shared buffer on block `b` (growable if `growable`), whose reference
/// to it the VM takes over, even if this fails (#225).
#[inline(always)]
pub(crate) fn new_shared(vm: &mut Vm, b: *mut Block, growable: bool) -> Result<Fresh<'_>> {
    new_shared_raw(vm, b, growable).map(Fresh::new)
}

fn new_shared_raw(vm: &mut Vm, b: *mut Block, growable: bool) -> Result<Value> {
    // (Before `b` is among the blocks: no buffer on it is in the set yet.
    // The sets made first too: once `b` is among the blocks, a failure
    // leaves it to the next pruning, which needs `live`.)
    let made = prune(vm).and_then(|()| {
        if vm.shared.live.is_null() {
            vm.shared.live = (crate::collections::new_weak_set(vm)?).peek().ptr();
        }
        if growable && vm.shared.growing.is_null() {
            vm.shared.growing = (crate::collections::new_weak_set(vm)?).peek().ptr();
        }
        Ok(())
    });
    if let Err(e) = made {
        release(b);
        return Err(e);
    }
    let s = &mut vm.shared;
    s.blocks.push(b);
    // A full collection once the blocks have doubled since the last.
    s.external += unsafe { (*b).room };
    if s.external >= s.external_at {
        s.external_at = (2 * s.external).max(EXTERNAL_MIN);
        vm.heap.gc.external_full = true;
        vm.heap.requested.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    let proto = object_value(vm.shared.prototype);
    let sc_o = Scope::new(vm);
    let o = vm.mu().new_object_with(Class::SharedArrayBuffer, proto, 0).root(&sc_o);
    unsafe {
        (*o.obj().ptr()).elems.set(bytes_of(b).cast());
        o.obj().set_elems_len((*b).len.load(SeqCst) as u32);
        if growable {
            o.obj().set_flags(o.obj().flags() | RESIZABLE);
            *Object::aux(o.obj().ptr()) = (*b).room as u32;
            let views = crate::collections::new_weak_set(vm)?;
            (*o.obj().ptr()).code.init(object_value(views.peek().ptr()).to_bits() as *const crate::vm::Code);
        }
    }
    let live = vm.shared.live;
    crate::collections::weak_set_insert(vm, unsafe { Obj::from_ptr(live) }, object_value(o.obj().ptr()))?;
    if growable {
        let growing = vm.shared.growing;
        crate::collections::weak_set_insert(vm, unsafe { Obj::from_ptr(growing) }, object_value(o.obj().ptr()))?;
    }
    Ok(object_value(o.obj().ptr()))
}

/// Shared buffer `o`'s length, as its block has it now (another agent
/// may have grown it): its views brought up to date to it, not the other
/// buffers' (see [`read_length`]).
fn sync_length(o: Obj) -> usize {
    let n = unsafe { (*block_of(o)).len.load(SeqCst) };
    if n != o.elems_len() as usize {
        unsafe { (*o.ptr()).elems_len = n as u32 };
        refresh_views(o);
    }
    n
}

/// Buffer `o`'s length read seq-cst, ArrayBufferByteLength(o, seq-cst):
/// a shared one's as its block has it now, its views brought up to date
/// to it, then the other buffers caught up, as the read may have
/// synchronized with another agent's grow (#155, #219); another's as it
/// is (0 if detached).
pub(crate) fn read_length(vm: &mut Vm, o: Obj) -> usize {
    if !is_shared(o) {
        return o.elems_len() as usize;
    }
    let n = sync_length(o);
    // (After the length: the grows before the one it read are counted.)
    catch_up(vm);
    n
}

// ---- Catching up with other agents' grows ----
//
// A view's length is cached (`elems_len`), read without its block's, so
// each VM brings its growable buffers' lengths up to date (`catch_up`)
// wherever another agent's grow may come to happen before what follows
// (the memory model, clause 29: a seq-cst read synchronizes with the
// seq-cst write it reads; an `Atomics` operation's, a buffer length's
// read by `byteLength`, `grow` or `slice` (25.2.5.1, 25.2.5.3,
// 25.2.5.6) or a view's (`read_length`: a view's constructor, its
// getters and methods, below), a waiter list's critical section, a
// message). It counts the grows (`GROWS`), and skips when the count is
// the one it last recorded.
//
// A view tracking a growable buffer's length (flag `RUNTIME_LENGTH`)
// reads it from the block wherever the spec reads it seq-cst (its
// `length`, `byteLength` and `byteOffset`, ValidateTypedArray, the array
// iterator's `next`: MakeTypedArrayWithBufferWitnessRecord(o, seq-cst),
// 23.2.3, 25.3.4; `typed::ta_length_seq_cst`), so a loop polling it sees
// another agent's grow (#156); compiled code's length reads leave it to
// the runtime. (A fixed-length view's length doesn't change: the buffer
// never shrinks.) Element accesses keep reading the cached length: the
// spec reads it unordered (IsValidIntegerIndex), and a cache is never
// longer than its block.
//
// Invariant: a VM records a count only once every grow it counts has
// its length written before the VM's lengths are read again. So, all
// seq-cst, in this order:
//
//   grow G:    IN_FLIGHT += 1;  GROWS += 1;  length CAS;  IN_FLIGHT -= 1
//   catch-up:  n = GROWS;  (n recorded? done);  f = IN_FLIGHT;
//              every growable buffer's length read;  f == 0? record n
//
// Moving G's `GROWS += 1` after its CAS, or its `IN_FLIGHT += 1` after
// its `GROWS += 1`, or the catch-up's `IN_FLIGHT` read after its length
// reads, or weakening any of these from `SeqCst`, breaks it silently:
// the views then keep stale lengths now and then, no test sure to see it
// (`CLOISON_TEST_GROW_DELAY` widens the windows: tests/cli.rs).
//
// It relies on these sequences (S: the total order of seq-cst operations,
// consistent with happens-before):
//
// - Direct (#155): agent C grows sab1 then sab2; agent A reads sab2's
//   grown length, then catches up. C's increments for both are before
//   A's `GROWS` read in S (each before its CAS, sab1's CAS before sab2's,
//   before A's read of it), so A's `n` counts them.
// - Transitive: A, after seeing sab1's grown length, `Atomics.store`s a
//   flag (or grows sab2) that agent B then reads; G's CAS happens before
//   B's catch-up, so does G's `GROWS += 1`, sequenced before it: B's `n`
//   counts G, though G may not be done (`IN_FLIGHT -= 1` pending) and A
//   may have recorded a count without G (A synced sab1 directly).
// - Either `n` differs from B's recorded count and B reads every length
//   after G's CAS, or it is that count (`GROWS` only goes up: the same
//   increments, G's among them), recorded by an earlier catch-up whose
//   `IN_FLIGHT` read gave 0 after G's `IN_FLIGHT += 1` (before its
//   `GROWS += 1`, which that `n` read): so after G's `IN_FLIGHT -= 1`
//   (every decrement follows its own increment), after G's CAS, and its
//   length reads, after that, read G's length or a longer one.
// - Same-block aliases: an agent sent one buffer twice has two buffer
//   objects on one block; the catch-up reads every buffer's length, so a
//   grow through one reaches the other's views.
//
// (Counting G after its CAS, an agent could see the length, record a
// count without G, and one reading what it then stores see that count,
// skip and keep its stale views. Counting before with no `IN_FLIGHT`, an
// agent could read the count between G's increment and its CAS, record
// it, its lengths read before the CAS.)
//
// Cost: one atomic read when nothing grew; after a grow, every growable
// buffer of the VM read again (about 3 ns each), by each VM that catches
// up; while a grow is in flight, at each catch-up. Under another agent
// growing in a tight loop, an `Atomics` operation or `byteLength` then
// costs about 0.6 µs with 100 growable buffers, 30 µs with 10000. (A log
// of the grown blocks, each VM syncing only its buffers on those, would
// make it the grows' count instead, at the price of a bounded lock-free
// log and a per-VM block-to-buffers map; not worth it while grows are
// rare.)

/// The grows of shared buffers in the process so far, each counted before
/// its length is written (see above).
static GROWS: AtomicUsize = AtomicUsize::new(0);

/// The grows counted in `GROWS` not yet done: their lengths may not be
/// written yet (see above).
static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

/// For the tests: `CLOISON_TEST_GROW_DELAY` microseconds slept by a grow
/// between its count and its length's write, and between that and the
/// end of its bookkeeping: the windows where another agent may see the
/// count of a grow whose length it can't yet, or the length of a grow
/// not yet finished (see `catch_up`).
fn grow_delay() {
    static DELAY: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let us =
        *DELAY.get_or_init(|| std::env::var("CLOISON_TEST_GROW_DELAY").ok().and_then(|s| s.parse().ok()).unwrap_or(0));
    if us > 0 {
        std::thread::sleep(std::time::Duration::from_micros(us));
    }
}

/// The VM's growable buffers' lengths (their views') brought up to date,
/// if one has grown since: after what may make another agent's grows
/// happen before what follows (an `Atomics` operation, a waiter list's
/// critical section, whatever its outcome, a message, a seq-cst read of
/// a buffer's length: 25.2.5.1, 25.2.5.3, 25.2.5.6), as the views' cached
/// lengths are read without the block's. Its order of operations is the
/// invariant's above.
pub(crate) fn catch_up(vm: &mut Vm) {
    let n = GROWS.load(SeqCst);
    if n == vm.shared.grows || vm.shared.growing.is_null() {
        return;
    }
    // (Before the lengths, and `n` recorded only if no grow was in
    // flight: see above.)
    let settled = IN_FLIGHT.load(SeqCst) == 0;
    // (With no allocation, and a buffer's views refreshed only if its
    // length changed: while a grow is in flight, every catch-up comes
    // here.)
    crate::collections::weak_set_each(unsafe { Obj::from_ptr(vm.shared.growing) }, |v| {
        sync_length(Obj::of(v));
    });
    if settled {
        vm.shared.grows = n;
    }
}

pub(crate) fn is_shared(o: Obj) -> bool {
    o.class() == Class::SharedArrayBuffer
}

// ---- SharedArrayBuffer ----

fn this_shared(this: Value, what: &str) -> Result<Obj> {
    if is_class(this, Class::SharedArrayBuffer) {
        Ok(Obj::of(this))
    } else {
        Err(Error::type_error(format!("SharedArrayBuffer.prototype.{what} called on an incompatible receiver")))
    }
}

/// `new SharedArrayBuffer(length, {maxByteLength})`.
fn shared_ctor(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    if !vm.is_construct() {
        return Err(Error::type_error("Constructor SharedArrayBuffer requires 'new'"));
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
        return Err(Error::range_error("SharedArrayBuffer length exceeds its maxByteLength"));
    }
    let c = vm.shared.constructor;
    let proto = vm.take_new_target(unsafe { Obj::from_ptr(c) }, object_value(vm.shared.prototype))?;
    let room = max.unwrap_or(n);
    if n > MAX_BYTES || room > if max.is_some() { MAX_RESIZABLE } else { MAX_BYTES } {
        return Err(Error::range_error("Array buffer allocation failed"));
    }
    let b = new_block(n, room).ok_or_else(|| Error::range_error("Array buffer allocation failed"))?;
    // raw: nothing collects before its last use.
    let o = new_shared(vm, b, max.is_some())?.raw();
    vm.set_prototype_of(Obj::of(o.v()), proto);
    Ok(o.v())
}

/// `get buffer.byteLength`: its length read seq-cst (25.2.5.1), which
/// synchronizes with the grow that wrote it, another agent's maybe: what
/// that agent did before (other buffers' grows too) happens before what
/// follows here (#155).
fn shared_byte_length(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let n = read_length(vm, this_shared(this, "byteLength")?);
    Ok(Value::number(n as f64))
}

fn shared_growable(_: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    Ok(Value::from_bool(is_resizable(this_shared(this, "growable")?)))
}

fn shared_max_byte_length(_: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    let o = this_shared(this, "maxByteLength")?;
    let n = if is_resizable(o) { unsafe { (*block_of(o)).room } } else { sync_length(o) };
    Ok(Value::number(n as f64))
}

/// `buffer.grow(newLength)`: never shorter.
fn shared_grow(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let o = this_shared(this, "grow")?;
    if !is_resizable(o) {
        return Err(Error::type_error("SharedArrayBuffer.prototype.grow: the buffer is not growable"));
    }
    let n = to_index(vm, arg(&a, 0))?;
    let b = block_of(o);
    let room = unsafe { (*b).room };
    // The length's seq-cst read and compare-exchanges (25.2.5.3), whatever
    // the outcome (an error, no grow), synchronize with the grow that
    // wrote what they read: the other buffers caught up after them, as by
    // `byteLength` (#155). (The bound's checked after the read too.)
    let len = unsafe { &(*b).len };
    let mut current = len.load(SeqCst);
    // (Counted, in flight, before its length is written: the invariant
    // above `GROWS`.)
    let mut counted = false;
    loop {
        if n <= current || n > room {
            if counted {
                // (A count of no grow: only catch-ups for nothing.)
                IN_FLIGHT.fetch_sub(1, SeqCst);
            }
            read_length(vm, o);
            if n == current {
                return Ok(Value::UNDEFINED);
            }
            let why = if n > room { "beyond maxByteLength" } else { "a buffer can't shrink" };
            return Err(Error::range_error(format!("SharedArrayBuffer.prototype.grow: {why}")));
        }
        if !counted {
            counted = true;
            IN_FLIGHT.fetch_add(1, SeqCst);
            GROWS.fetch_add(1, SeqCst);
            grow_delay();
        }
        // (Its bytes past its length are zero: it never shrinks.)
        match len.compare_exchange(current, n, SeqCst, SeqCst) {
            Ok(_) => break,
            Err(now) => current = now,
        }
    }
    grow_delay();
    IN_FLIGHT.fetch_sub(1, SeqCst);
    // (The agent's other buffers on this block too, one per broadcast that
    // brought it: `sync_length(o)` refreshes `o`'s views only.)
    catch_up(vm);
    sync_length(o);
    Ok(Value::UNDEFINED)
}

/// `buffer.slice(begin, end)`: a copy of those bytes, in a shared buffer
/// of the species.
fn shared_slice(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let o = this_shared(this, "slice")?;
    // (Its length read seq-cst, 25.2.5.6: as by `byteLength`.)
    let len = read_length(vm, o);
    let first = relative(integer(vm, arg(&a, 0))?, len);
    let end = arg(&a, 1);
    let last = if end.is_undefined() { len } else { relative(integer(vm, end)?, len) };
    let n = last.saturating_sub(first);
    let default = object_value(vm.shared.constructor);
    let sc_c = Scope::new(vm);
    let c = species_constructor(vm, this, default)?.root(&sc_c);
    let out = crate::intrinsics::construct(vm, c.peek(), &[Value::number(n as f64)])?;
    if !is_class(out, Class::SharedArrayBuffer) {
        return Err(Error::type_error("SharedArrayBuffer.prototype.slice: the species made no SharedArrayBuffer"));
    }
    let p = Obj::of(out);
    if p == o {
        return Err(Error::type_error("SharedArrayBuffer.prototype.slice: the species returned the same buffer"));
    }
    // (The new buffer's read seq-cst too.)
    if read_length(vm, p) < n {
        return Err(Error::type_error("SharedArrayBuffer.prototype.slice: the new buffer is too small"));
    }
    unsafe { crate::racy::copy(o.elems().cast::<u8>().add(first), p.elems().cast::<u8>(), n) };
    Ok(out)
}

// ---- Atomics ----

/// ValidateIntegerTypedArray and ValidateAtomicAccess: typed array `ta`
/// (of an integer kind; `waitable`: `Int32Array` or `BigInt64Array`) in
/// bounds (`write`: of a mutable buffer), and `index` converted, an
/// element's index in it.
fn access(vm: &mut Vm, ta: Value, index: Value, waitable: bool, write: bool) -> Result<(Obj, TypedKind, usize)> {
    if !is_class(ta, Class::TypedArray) {
        return Err(Error::type_error("Atomics: the argument is not a typed array"));
    }
    let o = Obj::of(ta);
    let Some(len) = ta_length(o) else {
        return Err(Error::type_error("Atomics: the typed array is detached or out of bounds"));
    };
    if write {
        crate::typed::writable_view(o)?;
    }
    let k = kind_of(o);
    let fits = if waitable {
        matches!(k, TypedKind::I32 | TypedKind::I64)
    } else {
        !matches!(k, TypedKind::U8Clamped | TypedKind::F16 | TypedKind::F32 | TypedKind::F64)
    };
    if !fits {
        return Err(Error::type_error(format!("Atomics: {} is not an integer typed array it works on", k.name())));
    }
    let i = to_index(vm, index)?;
    if i >= len {
        return Err(Error::range_error("Atomics: index out of range"));
    }
    Ok((o, k, i))
}

/// RevalidateAtomicAccess: the conversions may have detached or shrunk
/// the buffer.
fn revalidate(o: Obj, i: usize) -> Result<()> {
    match ta_length(o) {
        None => Err(Error::type_error("Atomics: the typed array is detached or out of bounds")),
        Some(n) if i >= n => Err(Error::range_error("Atomics: index out of range")),
        _ => Ok(()),
    }
}

/// `v` converted for an element of kind `k`: its bits (the low ones the
/// element's), and the value an operation returns of it (an integer, or
/// a BigInt).
fn operand(vm: &mut Vm, k: TypedKind, v: Value) -> Result<(u64, Value)> {
    if k.is_big() {
        let v = crate::typed::to_element(vm, k, v)?;
        return Ok((crate::bigint::to_bits(v.peek()), v.peek()));
    }
    let d = integer(vm, v)?;
    Ok((crate::interp::to_int32(d) as u32 as u64, Value::number(d)))
}

#[derive(Clone, Copy)]
enum Op {
    Load,
    Store,
    Add,
    Sub,
    And,
    Or,
    Xor,
    Exchange,
    /// Its expected value's bits.
    CompareExchange(u64),
}

/// Operation `op` with bits `v` on element `i` of typed array `o`: the
/// element's bits before.
fn apply(o: Obj, k: TypedKind, i: usize, op: Op, v: u64) -> u64 {
    macro_rules! with {
        ($a:ty, $t:ty) => {{
            let a = unsafe { <$a>::from_ptr(o.elems().cast::<$t>().add(i)) };
            let v = v as $t;
            (match op {
                Op::Load => a.load(SeqCst),
                Op::Store => {
                    a.store(v, SeqCst);
                    v
                }
                Op::Add => a.fetch_add(v, SeqCst),
                Op::Sub => a.fetch_sub(v, SeqCst),
                Op::And => a.fetch_and(v, SeqCst),
                Op::Or => a.fetch_or(v, SeqCst),
                Op::Xor => a.fetch_xor(v, SeqCst),
                Op::Exchange => a.swap(v, SeqCst),
                Op::CompareExchange(e) => match a.compare_exchange(e as $t, v, SeqCst, SeqCst) {
                    Ok(x) | Err(x) => x,
                },
            }) as u64
        }};
    }
    match k.size() {
        1 => with!(AtomicI8, i8),
        2 => with!(AtomicI16, i16),
        4 => with!(AtomicI32, i32),
        _ => with!(AtomicI64, i64),
    }
}

/// Bits `bits` of an element of kind `k`, as a value.
fn element(k: TypedKind, bits: u64) -> Value {
    let bytes = bits.to_ne_bytes();
    let at = if cfg!(target_endian = "big") { 8 - k.size() } else { 0 };
    unsafe { k.load(bytes.as_ptr().add(at), 0) }
}

/// AtomicReadModifyWrite.
fn read_modify_write(vm: &mut Vm, a: &[Value], op: Op) -> Result<Value> {
    let (o, k, i) = access(vm, arg(a, 0), arg(a, 1), false, true)?;
    let (v, _) = operand(vm, k, arg(a, 2))?;
    revalidate(o, i)?;
    let r = element(k, apply(o, k, i, op, v));
    catch_up(vm);
    Ok(r)
}

fn atomics_add(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    read_modify_write(vm, &a, Op::Add)
}

fn atomics_sub(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    read_modify_write(vm, &a, Op::Sub)
}

fn atomics_and(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    read_modify_write(vm, &a, Op::And)
}

fn atomics_or(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    read_modify_write(vm, &a, Op::Or)
}

fn atomics_xor(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    read_modify_write(vm, &a, Op::Xor)
}

fn atomics_exchange(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    read_modify_write(vm, &a, Op::Exchange)
}

fn atomics_compare_exchange(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let (o, k, i) = access(vm, arg(&a, 0), arg(&a, 1), false, true)?;
    let (expected, _) = operand(vm, k, arg(&a, 2))?;
    let (replacement, _) = operand(vm, k, arg(&a, 3))?;
    revalidate(o, i)?;
    let r = element(k, apply(o, k, i, Op::CompareExchange(expected), replacement));
    catch_up(vm);
    Ok(r)
}

fn atomics_load(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let (o, k, i) = access(vm, arg(&a, 0), arg(&a, 1), false, false)?;
    revalidate(o, i)?;
    let r = element(k, apply(o, k, i, Op::Load, 0));
    catch_up(vm);
    Ok(r)
}

/// `Atomics.store(ta, index, value)`: the value converted (not wrapped
/// to the element's type).
fn atomics_store(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let (o, k, i) = access(vm, arg(&a, 0), arg(&a, 1), false, true)?;
    let (v, out) = operand(vm, k, arg(&a, 2))?;
    revalidate(o, i)?;
    apply(o, k, i, Op::Store, v);
    catch_up(vm);
    Ok(out)
}

fn atomics_is_lock_free(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let n = integer(vm, arg(&a, 0))?;
    Ok(Value::from_bool(matches!(n as i64, 1 | 2 | 4 | 8) && n.fract() == 0.0))
}

/// `Atomics.pause(n)`: a spin-wait hint (`n` an integral number, if
/// given).
fn atomics_pause(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let n = arg(&a, 0);
    if !n.is_undefined() {
        if !n.is_number() {
            return Err(Error::type_error("Atomics.pause: the argument is not a number"));
        }
        let d = n.to_number();
        if !d.is_finite() || d.trunc() != d {
            return Err(Error::type_error("Atomics.pause: the argument is not an integral number"));
        }
    }
    std::hint::spin_loop();
    Ok(Value::UNDEFINED)
}

// ---- Waiting ----

/// A waiter, on element `index` (a byte index) of a block (a reference
/// to it: freed, another block at its address would match): notified or
/// not (0, else when: the [`NOTIFIES`] count then), and the condition
/// variable to signal (a blocked agent's own, or an async waiter's VM's
/// `State::signal`).
pub(crate) struct Waiter {
    block: usize,
    index: usize,
    notified: AtomicU64,
    deadline: Option<Instant>,
    wake: Arc<Condvar>,
}

impl Waiter {
    fn new(block: *mut Block, index: usize, deadline: Option<Instant>, wake: Arc<Condvar>) -> Arc<Waiter> {
        retain(block);
        Arc::new(Waiter { block: block as usize, index, notified: AtomicU64::new(0), deadline, wake })
    }
}

impl Waiter {
    fn is_notified(&self) -> bool {
        self.notified.load(SeqCst) != 0
    }
}

/// How many waiters were notified in the process, for the order an
/// agent's async waiters settle in (see [`poll`]); counted with
/// [`WAITERS`] locked.
static NOTIFIES: AtomicU64 = AtomicU64::new(0);

impl Drop for Waiter {
    fn drop(&mut self) {
        release(self.block as *mut Block);
    }
}

/// Every waiter in the process, in the order they came.
static WAITERS: Mutex<Vec<Arc<Waiter>>> = Mutex::new(Vec::new());

fn waiters() -> std::sync::MutexGuard<'static, Vec<Arc<Waiter>>> {
    WAITERS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether the agent may block (`Atomics.wait`): test262's
/// `[CanBlockIsTrue]` for the main one, as a shell has it.
pub(crate) fn can_block(vm: &Vm) -> bool {
    vm.can_block
}

/// DoWait: `Atomics.wait` (`!async_`) or `Atomics.waitAsync`.
fn do_wait(vm: &mut Vm, a: &[Value], async_: bool) -> Result<Value> {
    let (o, k, i) = access_shared(vm, arg(a, 0), arg(a, 1))?;
    let v = if k == TypedKind::I64 {
        let v = crate::typed::to_element(vm, k, arg(a, 2))?;
        crate::bigint::to_bits(v.peek())
    } else {
        let d = crate::typed::to_element(vm, k, arg(a, 2))?.peek().to_number();
        crate::interp::to_int32(d) as u32 as u64
    };
    let q = crate::typed::to_element(vm, TypedKind::F64, arg(a, 3))?.peek().to_number();
    let t = if q.is_nan() { f64::INFINITY } else { q.max(0.0) };
    if !async_ && !can_block(vm) {
        return Err(Error::type_error("Atomics.wait: this agent can't block"));
    }
    if !async_ {
        vm.poll_interrupt()?;
    }
    let b = crate::typed::buffer_of(o);
    let block = block_of(b);
    let index = i * k.size() + crate::typed::offset_of(o);
    // (Any finite `t` is a timeout, 25.4.3.14; one past what an `Instant`
    // holds, about 9e21 ms, is none: it would end long after the machine.)
    let deadline = Duration::try_from_secs_f64(t / 1000.0).ok().and_then(|d| Instant::now().checked_add(d));
    let mut list = waiters();
    let w = apply(o, k, i, Op::Load, 0);
    let mask = if k.size() == 8 { u64::MAX } else { u32::MAX as u64 };
    if w & mask != v & mask {
        drop(list);
        catch_up(vm);
        let s = str_value(vm, "not-equal");
        return if async_ { wait_result(vm, false, s).map(Fresh::take) } else { Ok(s) };
    }
    if async_ {
        if t == 0.0 {
            drop(list);
            catch_up(vm);
            let s = str_value(vm, "timed-out");
            return wait_result(vm, false, s).map(Fresh::take);
        }
        let waiter = Waiter::new(block, index, deadline, vm.shared.signal.clone());
        list.push(waiter.clone());
        drop(list);
        let (p, resolve, _) = crate::promise::new_with_resolvers(vm);
        vm.shared.waits.push((waiter, p, resolve));
        return wait_result(vm, true, p).map(Fresh::take);
    }
    struct WaiterGuard(Option<Arc<Waiter>>);
    impl Drop for WaiterGuard {
        fn drop(&mut self) {
            if let Some(w) = self.0.take() {
                waiters().retain(|x| !Arc::ptr_eq(x, &w));
            }
        }
    }
    let waiter = Waiter::new(block, index, deadline, Arc::new(Condvar::new()));
    list.push(waiter.clone());
    let mut guard = WaiterGuard(Some(waiter.clone()));
    loop {
        if waiter.is_notified() {
            guard.0 = None;
            drop(list);
            catch_up(vm);
            return Ok(str_value(vm, "ok"));
        }
        let now = Instant::now();
        match deadline {
            Some(d) if now >= d => {
                list.retain(|x| !Arc::ptr_eq(x, &waiter));
                guard.0 = None;
                drop(list);
                catch_up(vm);
                return Ok(str_value(vm, "timed-out"));
            }
            _ => {
                let slice = Duration::from_millis(10);
                let delay = deadline.map_or(slice, |d| slice.min(d - now));
                list = waiter.wake.wait_timeout(list, delay).unwrap_or_else(|e| e.into_inner()).0;
                // Never invoke host code under the process-wide waiter lock.
                drop(list);
                vm.poll_interrupt()?;
                list = waiters();
            }
        }
    }
}

/// ValidateIntegerTypedArray (waitable), of a shared buffer, and
/// ValidateAtomicAccess.
fn access_shared(vm: &mut Vm, ta: Value, index: Value) -> Result<(Obj, TypedKind, usize)> {
    if is_class(ta, Class::TypedArray) {
        let o = Obj::of(ta);
        if ta_length(o).is_some()
            && matches!(kind_of(o), TypedKind::I32 | TypedKind::I64)
            && !is_shared(crate::typed::buffer_of(o))
        {
            return Err(Error::type_error("Atomics.wait: the typed array's buffer is not shared"));
        }
    }
    access(vm, ta, index, true, false)
}

/// `{async, value}`: what `Atomics.waitAsync` returns.
#[inline(always)]
fn wait_result(vm: &mut Vm, async_: bool, value: Value) -> Result<Fresh<'_>> {
    wait_result_raw(vm, async_, value).map(Fresh::new)
}

fn wait_result_raw(vm: &mut Vm, async_: bool, value: Value) -> Result<Value> {
    let op = object_value(vm.object_prototype);
    let mu = vm.mu();
    let r = mu.new_plain(op);
    let a_async = mu.intern_name("async");
    let a_value = mu.intern_name("value");
    mu.add_property(r, a_async, Value::from_bool(async_));
    mu.add_property(r, a_value, value);
    Ok(r.v())
}

fn atomics_wait(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    do_wait(vm, &a, false)
}

fn atomics_wait_async(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    do_wait(vm, &a, true)
}

/// `Atomics.notify(ta, index, count)`: up to `count` (all) waiters on
/// the element woken, in the order they came; how many.
fn atomics_notify(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let (o, k, i) = access(vm, arg(&a, 0), arg(&a, 1), true, false)?;
    let count = arg(&a, 2);
    let c = if count.is_undefined() { f64::INFINITY } else { integer(vm, count)?.max(0.0) };
    let b = crate::typed::buffer_of(o);
    if !is_shared(b) {
        return Ok(Value::from_i32(0));
    }
    let block = block_of(b) as usize;
    let index = i * k.size() + crate::typed::offset_of(o);
    let mut list = waiters();
    let mut n = 0usize;
    list.retain(|w| {
        if (n as f64) < c && w.block == block && w.index == index {
            n += 1;
            w.notified.store(NOTIFIES.fetch_add(1, SeqCst) + 1, SeqCst);
            w.wake.notify_all();
            false
        } else {
            true
        }
    });
    drop(list);
    catch_up(vm);
    Ok(Value::number(n as f64))
}

/// Whether any of this VM's `Atomics.waitAsync` waiters has been notified
/// or reached its deadline (read-only; O(1) when no async waiters exist).
pub(crate) fn has_ready_waiters(vm: &Vm) -> bool {
    if vm.shared.waits.is_empty() {
        return false;
    }
    let now = Instant::now();
    vm.shared.waits.iter().any(|(w, _, _)| w.is_notified() || w.deadline.is_some_and(|d| now >= d))
}

/// Cancel all outstanding `Atomics.waitAsync` waiters for this VM, removing
/// them from the global waiter list and releasing their retained values.
pub(crate) fn clear_waiters(vm: &mut Vm) {
    remove_waiters(std::mem::take(&mut vm.shared.waits));
}

/// Settle the VM's async waiters notified or timed out: their promises
/// resolved (to `"ok"`, `"timed-out"`), which queues their reactions.
/// Whether any is still waiting.
pub(crate) fn poll(vm: &mut Vm) -> Result<bool> {
    let now = Instant::now();
    let mut done = Vec::new();
    {
        let mut list = waiters();
        vm.shared.waits.retain(|(w, p, resolve)| {
            // (Notified first, in the order `notify` took them; then
            // those timed out, by their deadlines.)
            let (order, outcome) = match w.notified.load(SeqCst) {
                0 if w.deadline.is_some_and(|d| now >= d) => {
                    list.retain(|x| !Arc::ptr_eq(x, w));
                    ((1, 0, w.deadline), "timed-out")
                }
                0 => return true,
                k => ((0, k, None), "ok"),
            };
            done.push((order, *p, *resolve, outcome));
            false
        });
    }
    if !done.is_empty() {
        catch_up(vm);
    }
    done.sort_by_key(|&(order, _, _, _)| order);
    vm.handle_scope(|vm| {
        for &(_, p, resolve, _) in &done {
            vm.handles.push(p);
            vm.handles.push(resolve);
        }
        for (_, _, resolve, outcome) in done {
            let s = str_value(vm, outcome);
            vm.call_b(resolve, Value::UNDEFINED, &[s])?.take();
        }
        Ok(())
    })?;
    Ok(vm.shared.waiting())
}

/// How often an idle VM whose async waiters have no time looks again
/// whether another agent still refers to their blocks (see [`settling`]):
/// one that ends drops its references without waking it.
const RECHECK: Duration = Duration::from_millis(100);

/// Whether one of the VM's async waiters may still settle, its jobs run
/// out: notified, or timing out, or on a block another agent (or a
/// broadcast not taken yet) refers to, which may notify it. The others'
/// blocks only this VM refers to (its buffers and waiters), and it runs
/// no code until one settles: nothing can notify them, and the event
/// loop stops waiting (#152; SpiderMonkey's and V8's shells exit even
/// with timed waiters, JSC's waits, as this did; the spec leaves it to
/// the host). (The references read first: a notify, before another
/// agent's last reference was dropped, seen by the `notified` after.)
pub(crate) fn settling(vm: &Vm) -> bool {
    let s = &vm.shared;
    s.waits.iter().any(|(w, _, _)| {
        let b = w.block as *mut Block;
        let refs = unsafe { (*b).refs.load(SeqCst) };
        let own = s.blocks.iter().filter(|&&x| x == b).count()
            + s.waits.iter().filter(|(x, _, _)| x.block == w.block).count();
        refs > own || w.deadline.is_some() || w.is_notified()
    })
}

/// Block until one of the VM's async waiters is notified or times out
/// (or, those having no time, [`RECHECK`] has passed).
pub(crate) fn idle(vm: &mut Vm) {
    idle_until(vm, || false);
}

/// [`idle`], or until `ready` (read under the waiters' lock, before
/// waiting: what makes it true then [`wake`]s the VM's signal, after).
pub(crate) fn idle_until(vm: &mut Vm, ready: impl Fn() -> bool) {
    let list = waiters();
    if ready() || vm.shared.waits.iter().any(|(w, _, _)| w.is_notified()) {
        return;
    }
    let first = vm.shared.waits.iter().filter_map(|(w, _, _)| w.deadline).min();
    let signal = vm.shared.signal.clone();
    let d = first.unwrap_or_else(|| Instant::now() + RECHECK);
    let now = Instant::now();
    if d > now {
        drop(signal.wait_timeout(list, (d - now).min(Duration::from_millis(10))));
    }
}

/// What wakes the VM idling (see [`idle_until`]), for another thread.
pub(crate) fn signal(vm: &Vm) -> Arc<Condvar> {
    vm.shared.signal.clone()
}

/// Wake the VM `signal` is of, idling: under the waiters' lock, so that
/// one that found nothing ready before waiting is waiting by then.
pub(crate) fn wake(signal: &Condvar) {
    let _list = waiters();
    signal.notify_all();
}

pub(crate) fn install(vm: &mut Vm) {
    let g = vm.global_obj();
    let op = object_value(vm.object_prototype);
    let any = crate::jit::Ty::Any;
    // raw: only calls that don't collect follow (allocation, stores, the VM's fields).
    let sp = vm.mu().new_plain(op).raw_obj();
    vm.shared.prototype = sp.v().ptr();
    let c = vm.define_native(g, "SharedArrayBuffer", shared_ctor, 1, any, true);
    vm.shared.constructor = c.ptr();
    crate::builtins::link_constructor(vm, c, sp.v());
    getter(vm, sp.v(), "byteLength", shared_byte_length);
    getter(vm, sp.v(), "growable", shared_growable);
    getter(vm, sp.v(), "maxByteLength", shared_max_byte_length);
    vm.define_natives(sp.v(), &[("grow", shared_grow as NativeFn, 1), ("slice", shared_slice, 2)]);

    // raw: only calls that don't collect follow (allocation, stores, the VM's fields).
    let atomics = vm.mu().new_plain(op).raw_obj();
    let a_atomics = vm.intern_name("Atomics");
    vm.add_property_with(g, a_atomics, object_value(atomics.v().ptr()), crate::object::DONT_ENUM);
    vm.define_natives(
        atomics.v(),
        &[
            ("add", atomics_add as NativeFn, 3),
            ("and", atomics_and, 3),
            ("compareExchange", atomics_compare_exchange, 4),
            ("exchange", atomics_exchange, 3),
            ("isLockFree", atomics_is_lock_free, 1),
            ("load", atomics_load, 2),
            ("notify", atomics_notify, 3),
            ("or", atomics_or, 3),
            ("pause", atomics_pause, 0),
            ("store", atomics_store, 3),
            ("sub", atomics_sub, 3),
            ("wait", atomics_wait, 4),
            ("waitAsync", atomics_wait_async, 4),
            ("xor", atomics_xor, 3),
        ],
    );
    vm.shared_atomics = atomics.v().ptr();
}

/// `[@@toStringTag]`s (see `typed::install_symbols`).
pub(crate) fn install_symbols(vm: &mut Vm) {
    let sp = vm.shared.prototype;
    crate::symbol::to_string_tag(vm, unsafe { Obj::from_ptr(sp) }, "SharedArrayBuffer");
    let atomics = vm.shared_atomics;
    crate::symbol::to_string_tag(vm, unsafe { Obj::from_ptr(atomics) }, "Atomics");
}
