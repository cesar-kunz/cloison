# The garbage collector

Status: 2026-11-11. Steps 1 to 7 of the plan below are implemented in
`src/heap.rs` and `src/gc.rs` (step 8 is later work): minor collections;
major ones marked and swept by a second thread between two short
pauses (`CLOISON_GC_STW` keeps the stop-the-world full collection); and,
since 2026-11-03, evacuation of fragmented blocks in a cycle's final
pause, the cells nothing pins moved and every reference to them updated
(step 7).
This revision replaces the first one (a parallel copying
nursery with precise roots), whose two premises implementation showed
false: see "Why not a copying nursery". Supersedes the collector parts of
`docs/object-model.md` (its escape analysis and compact layouts stand).

## Decision

A **mostly non-moving generational mark-region collector with
conservative native roots, concurrent on the old generation**, which
moves cells only to empty fragmented blocks:

- one reservation of address space in 32 KiB blocks; cells up to 8 KiB
  are bump-allocated through *holes* (runs of free 16-byte granules) and
  never cross a block, larger cells get blocks of their own;
- one metadata byte per granule beside the heap: allocation writes
  "young" at a cell's first granule, marking replaces it with the mark
  color and writes "end" at its last granule; so liveness, age, cell
  starts and free space are all read from the side table (Whippet's
  `nofl` space, [Wingo 2024][nofl]);
- generations by sticky marks: a minor collection marks the young cells
  reachable from the roots and from dirty cards, survivors become old
  where they are, and the rest of the nursery's memory is holes again;
- roots: the VM stack and the native stack scanned conservatively, every
  word checked against the metadata, plus the VM's own references;
- one write barrier, a card mark of the stored-to address when the store
  makes an old cell refer to a young one (two metadata loads decide it),
  which is the minor collection's remembered set and, widened to every
  store of an unmarked cell while marking runs, concurrent marking's
  record of mutated cells (the HotSpot CMS arrangement);
- major collections marked by a collector thread while the mutator runs,
  with two short pauses, and swept concurrently from the metadata;
- pacing from measurement;
- evacuation, Immix's: when the small blocks hold over twice the bytes
  live in them, a cycle's final pause moves the movable cells of the
  sparsest blocks (up to 32 MiB), pinning what a conservative word, a
  Rust structure or compiled code refers to.

Collections run only at safepoints: allocation never collects, so Rust
runtime code may hold values in locals across allocations. Across a call
that may collect (into JS, or a safepoint), a value in a Rust local
keeps its address because the native stack scan finds the word and pins
its cell: it does not move, so the copy stays its address (the design).
What keeps it alive is a root: in Rust frames older than any compiled
code running, a word only pins (Roots, 2). A value anywhere the scan
doesn't see, a Rust heap container (`Vec`, `HashMap`), is neither: it
goes in a handle (which a moving collection updates: read it back
through the handle after the call), or the holder keeps every cell still
meanwhile (`Vm::unmovable`, `with_args_on_stack`).

## Why not a copying nursery

The first revision of this document chose V8's design: a semi-space
nursery copied by a parallel Scavenger, precise roots read from VM frames
and safepoint maps, and an old space that moved only in pauses. Two of
its premises do not hold in cloison, which implementation showed:

1. **Roots in compiled frames are not precise.** Stencils are machine
   code that LLVM compiled; across a runtime call, LLVM keeps live values
   in callee-saved registers (`rbx`, `rbp` on x86-64), and on arm64 the
   GPR slot registers x24–x28 are callee-saved under the C ABI, so the
   runtime-call wrapper does not push them: they pass through Rust frames
   that save them wherever their prologues put them. A collection reached
   from a runtime call can find those words only by scanning the native
   stack, and cannot tell a boxed value from an integer that looks like
   one, so it cannot rewrite them: what they point to must not move.
2. **Compiled code embeds heap addresses everywhere.** Inlining guards
   compare the callee register with a function object, prototype loads
   read an absolute slot address, the global object and folded constants
   are immediates, inlined frames read upvalue cells by address, call and
   constructor sites cache closures and prototypes. Under a moving
   nursery none of these may be young, so a function allocated since the
   last collection could not be inlined; in a short run that is every
   function, and the microbenchmarks are short runs.

A third cost tipped it: Rust runtime code holds values, raw object
pointers and slices of string units across allocations everywhere
(`string_units` returns a slice into the heap), and a moving collector
needs each one in a handle.

So the nursery doesn't move cells, and the old generation moves only
those whose every reference it can update. Evacuation (above, and
`Vm::evacuate`) copies old cells out of fragmented blocks in a cycle's
final pause and pins the rest: what a native stack word points to, what
compiled code embeds (`Root::Pinned`) or compares by address
(`jit::shape_words`), what the VM's tables and the collections key by
address (`Vm::address_keyed_cells`, `collections::address_keys`), byte
buffers, large cells; and nothing moves while Rust code holds copies of
values a collection can't find (`Vm::unmovable`). So compiled code keeps
embedding what it likes (the collector keeps those cells alive and
still), conservative roots cost a metadata check per word, and Rust code
needs a handle, or `unmovable`, only for a value held across a call
that may collect somewhere other than its own stack frame. What is given
up is compaction of the nursery: survivors
stay where they were allocated, interleaved with the holes that dead
cells leave, and allocation bumps through holes rather than one free
range. V8 measured its non-moving young generation as a loss against
the Scavenger; Whippet measured `nofl` with sticky marks as competitive
for Guile, whose roots are conservative like cloison's. The plan measures it
at each step.

Moving came back later in a narrower form (step 7): not the nursery, but
the cells of fragmented old blocks, and only those nothing pins. What a
conservative word, compiled code or a Rust structure refers to stays,
which is under 0.5% of the live bytes measured (Octane, the web apps);
Rust code that holds raw values across a safepoint copies them onto the
VM stack first, where they are exact slots a move updates.

## Numbers the design is for

Octane's deterministic runs on cloison before the collector (2026-10-10,
Apple silicon, `target/release/cloison`; with no collector the heap's size is the
allocation volume; peak RSS undercounts it on macOS, which compresses
memory that is never touched again):

| benchmark | allocated | time | rate |
|---|---:|---:|---:|
| EarleyBoyer | 17.3 GB | 28.7 s | 600 MB/s |
| RayTrace | 13.6 GB | 10.8 s | 1.3 GB/s |
| Splay | 4.9 GB | 2.4 s | 2.0 GB/s |
| RegExp | 2.5 GB | 18.6 s | 135 MB/s |
| DeltaBlue | 1.8 GB | 1.2 s | 1.5 GB/s |
| pdfjs | 1.4 GB | 2.4 s | 590 MB/s |
| Crypto | 769 MB | 5.6 s | 140 MB/s |
| TypeScript | 393 MB | 4.1 s | 95 MB/s |
| Box2D | 183 MB | 1.7 s | |
| GBEmu | 166 MB | 1.3 s | |
| code-load | 123 MB | 2.7 s | |
| Richards | 40 MB | 1.6 s | |
| NavierStokes | 10 MB | 7.1 s | |

(The volumes are the heap's own count; the first revision of this table
took peak RSS for them, which macOS's memory compression held to a
quarter of EarleyBoyer's and a tenth of RayTrace's.)

The heap of step 1 rounds cells to 16 bytes and gives arrays a header
word: DeltaBlue allocates 12% more, Splay 9%, code-load 28%.

Two shapes of workload: DeltaBlue, Richards, RayTrace and Splay allocate
small objects at hundreds of MB/s with most dying young (Splay's tree
nodes are the exception that generational collectors are tested on), while
pdfjs, TypeScript and code-load build large structures that live until the
end. The minor collection pays for the first group; the old generation's
headroom policy and the concurrent marker decide the second.

Header cost: a DeltaBlue `Variable` has 7 fields, 56 bytes of slots after
a 32-byte header (48 until plan 23: the capacities now in the cells of
`props` and `elems`, `code` only in the classes using it). JSC's header is 8 bytes, Java's 12 (8 with
[JEP 519][lilliput], measured at 22% less heap). The header is the largest
memory lever after the collector itself; see "Later".

## What others do

### Lua

A single `marked` byte per object carries colour, age and finalization
state; the heap is a linked list. The collector is incremental tri-colour
mark-sweep with two write barriers: a *forward* barrier marks the stored
value (used for metatables and closed upvalues, which are small and
stable), a *back* barrier turns the black *table* grey again and puts it on
`grayagain`, to be traversed once more in the atomic phase, so a loop
filling a table costs one re-traversal, not a mark per store. Stacks are
never barriered: they are kept grey and rescanned at the end. Open
upvalues are grey and barrier-free; closing one is the only point that
checks. The 5.4 generational mode reuses the back barrier as its remembered
set ("touched" objects), needs two cycles before an object is old (5.2's
one-cycle version promoted everything), falls back to a full collection
when a minor one reclaims too little, and stayed off by default because
"programs which build large data structures won't benefit". 5.5 (2025)
makes its majors incremental and paces on bytes marked instead of bytes
allocated, which its authors called "mystifying" as a clock.
([lgc.c][lgc], [Ierusalimschy 2018][lua-ws18])

Taken: collect only where the stack is consistent, no barrier on frames,
the open-upvalue rule, an interning table that is never a root, the
nursery as one grey object rescanned at the end. Not taken: the
header-linked list (every sweep is O(objects)), bytes allocated as the
pacer, and single-threadedness.

### JavaScriptCore

Non-moving mark-sweep in 16 KB `MarkedBlock`s of one cell size each
(16-byte atoms, sizes 16…80 then ×1.4), mark bits in a per-block bitmap
cleared for free by a version number, allocation by *bump'n'pop* over
intervals of free cells that the sweep builds lazily, large cells
malloc'ed. Generational by sticky mark bits. Riptide marks concurrently
with parallel markers and an object-granular *retreating wavefront*
barrier: `store; if (cell.state <= threshold) slow`, where the slow path
turns the object grey again and pushes it on the mutator's mark stack; the
threshold is a VM variable, so the barrier is a byte compare that does
nothing when no collection is running, and during marking the slow path
pays a store-load fence. Marking runs through "constraints" solved to a
fixpoint (weak maps, inline caches, code blocks holding structures weakly
and jettisoned when one dies); the world stops only to take roots and to
converge, with a space-time scheduler that stops the mutator if the
collector falls behind. Roots are a conservative scan of every thread's
stack. The header is 8 bytes: a 32-bit `StructureID` and 32 bits of type,
flags and cell state. Riptide's numbers: Splay's worst pauses from over
10 ms to under 3 ms, typical pauses at or under 1 ms, about 5% overhead
during a collection and none outside one. ([Riptide][riptide],
[Understanding GC in JSC][jsc-2022], `heap/MarkedBlock.h`,
`heap/Collector.cpp`)

Taken: non-moving cells with side mark state, generations by sticky
marks, conservative scanning of the machine stack (for the same reason
JSC has it: compiled code and C++, here Rust, hold raw pointers), bump
allocation over free intervals (JSC's intervals are Immix's holes),
concurrent lazy sweeping, the two-pause concurrent cycle, code holding
heap constants, the collector pacing against mutator progress. Not
taken: size-classed blocks (a block of one size class can be held by
one live cell), the object-granular barrier (a card mark is cheaper on
the store, and the minor collection pays instead), IsoSubspaces.

### V8

Semi-space Scavenger for the young generation (256 KB pages, promotion on
the second survival through a per-page *age mark*, parallel copying with
CAS on the forwarding word), mark-compact old space with incremental and
concurrent marking, parallel evacuation of the most fragmented pages, lazy
and concurrent sweeping. The write barrier tests a page flag on the host
("pointers from here are interesting") and on the value ("pointers to
here"); the remembered set is a lazily allocated bitmap of slots per page,
not a card table, so the scavenger visits exactly the recorded slots and
drops the dead ones. During marking the same flags route stores to a
Dijkstra insertion barrier that greys the value; objects allocated during
marking are allocated black. Every heap pointer folded into machine code
has a `RelocInfo` entry patched when the target moves. Allocation-site
pretenuring records a memento behind each literal and tenures sites that
survive. Pacing: the next limit from measured collector speed against
mutator speed; marking steps scheduled from the expected marking time
against the allocation rate. What V8 reverted: the non-moving young
generation, sticky mark bits, the dedicated map space, conservative stack
scanning for JS (unshipped after a decade). ([Trash talk][orinoco],
[concurrent marking][v8-cm], [pre-tenuring][v8-pretenure],
[Wingo 2025][v8-2025])

Taken: the barrier's elision rules (numbers, initializing stores with no
safepoint in between), black allocation during marking, the shape of the
pacer (measured speeds, not constants). Not taken, after trying to fit
it (see "Why not a copying nursery"): the Scavenger, which needs every
pointer to a young object to be found and rewritten, and `RelocInfo`'s
patching of code. V8 found its non-moving young generation slower than
the Scavenger; V8 can move because it controls every frame layout its
compilers produce, which a copy-and-patch JIT built from LLVM's output
does not.

### Recent work (2023–2026)

- **Mark-region heaps.** Immix ([Blackburn and McKinley 2008][immix])
  divides the heap into 32 KB blocks of 128-byte lines, bump-allocates
  into runs of free lines, marks lines as it marks objects, and sweeps
  by reading line marks; it reclaims at line granularity without moving,
  and *opportunistically* evacuates the most fragmented blocks into holes
  when free space allows, so copying is bounded by the memory at hand.
  It is the heap under MMTk's production collectors (CRuby, Julia),
  Whippet's `nofl` space and LXR ([OOPSLA 2025][lxr]: 11% faster than
  G1 on a Google service by pairing concurrent marking with copying only
  in pauses). This design's old space is Immix with the evacuation
  decided from the sweep's measurements and executed in the final pause.
- **Pinning instead of conservatism everywhere.** CRuby and Julia
  (ISMM 2025) moved to MMTk's Immix with conservative *stack* roots whose
  targets are pinned in place while everything else moves; 70–99% of the
  heap stays movable ([Ruby][ruby-mmtk], [Julia][julia-mmtk]). Whippet's
  `nofl` space does the same for Guile with one metadata byte per 16-byte
  granule and a field-logging barrier measured at 1.05–1.5× over card
  marking ([Wingo 2024][nofl]). cloison's heap is `nofl`'s: the granule
  metadata byte, conservative roots checked against it, holes found from
  it, generations by sticky marks, with a card-marking barrier.
- **Copying nurseries' failure mode.** A long live list built in one go
  survives its first minor collection whole and is copied again at the
  second ([Wingo 2025][nursery-fail]); the remedy is to promote in place
  when evacuation would copy most of a page. A non-moving young
  generation promotes everything in place.
- **Headers.** JEP 450/519 shrink Java's header to 8 bytes: 22% less heap,
  8% less CPU on SPECjbb ([lilliput]). JSC has been at 8 bytes since 2013.
- **Dynamic heapification** (PLDI 2024, [paper][heapify]): objects
  allocated on the stack optimistically and moved to the heap with
  reference fixing when the speculation fails. This is the published form
  of `object-model.md`'s externalization; its baseline (0.16% of objects
  stack-allocated by the JIT's escape analysis) is the number cloison's
  bytecode-level virtual objects should beat.
- **Pacing.** CPython shipped an incremental collector in 3.14 and
  reverted it in 3.14.5 after production heaps grew up to 5× for a pause
  bound of 1.3 ms ([discussion][cpython-revert]). Go's Green Tea marker
  (default in 1.26) cut marking CPU 10–40% by scanning objects page by
  page rather than in discovery order ([Go blog][greentea]); the marker
  below keeps one mark stack and prefetches through a ring instead
  (step 6, *Prefetching*).
- **Value encoding.** Float self-tagging (OOPSLA 2025, [paper][self-tag])
  reports 2.4–3.6× on float-heavy code against boxing. Out of scope here;
  the collector assumes nothing about numbers beyond "a cell is a pointer
  or an offset with the top bits clear".

## Design

### Threads

- **The mutator**: the one JS thread. It allocates, runs the barrier, and
  runs every stop-the-world phase itself at a safepoint (JSC's "conn":
  only the mutator reads frames, the native stack and Rust structures).
- **A collector thread** (one: more were not warranted, step 6; pauses
  use several) marks and sweeps the old generation while the mutator
  runs. It reads cells and writes the metadata, the mark queues and the
  block lists; of the Rust data cells point to it reads only a shape's
  `mark`, `proto` and `parent` (in a marking that collects shapes), a
  function's `Code::upvalues` length and `mark`, a `Regex`'s `mark` and
  a host object's `cx::HostData::mark`, storing the `mark`s (atomics). It never reads a `Vm` field or an
  inline cache. What it reads while the mutator writes is accessed
  atomically on both sides (Relaxed: the plain instructions on x86-64
  and arm64), as "The header word" and "The other words" at
  `layout::Header` lay down, with the two invariants that make that
  enough: the marker never follows a pointer to a young
  cell, and nothing it may reach is freed but in a pause or once
  marking ended.

### The heap

All heaps of a process share one reservation of address space (16 TiB,
inaccessible until committed, so up to 512 heaps alive at once); each
takes a 32 GiB slice of it
(`CLOISON_HEAP_LIMIT`, in MiB, lowers what it may use), committed 8 MiB at a
time. Sharing makes the metadata's and the cards' biases process
constants, so the barrier needs no heap at hand. A slice is 32 KiB
blocks:

- **Small blocks** hold cells of up to 8 KiB. A cell is a run of 16-byte
  granules and never crosses a block's end. The mutator allocates by
  bumping `ptr` against `end`, a hole of the current block; when the
  hole is full it takes the next hole of the block, then a block a
  collection left free granules in, then a free block, then a block
  never used. Holes under 256 bytes are left for later: each would send
  compiled code's inline allocation to the runtime after a few cells.
- **Large cells** get a run of whole blocks, reused once free.
- **Metadata**, beside the heap, one byte per granule
  (`SIDE + addr / 16`): at a cell's first granule `YOUNG` (allocated
  since the last collection) or the color it was last marked with (an
  old cell), and `END` at an old cell's last granule; 0 elsewhere. A
  conservative word is a cell exactly when its granule's byte is `YOUNG`
  or a color; a hole is a run of granules no live cell covers, found
  from the bytes alone.
- **Cards**, beside the heap, one byte per 128 bytes, set by the barrier.

Memory is not zeroed when a hole is taken: each cell's maker writes all
a collection reads (an object's header and slots, `Value::EMPTY` in the
`create_object` stencils; an array's values), and zeroes what must
start zero (a byte buffer). Blocks a full
collection leaves empty are given back to the system (`madvise`), but
for as many as the heap will grow by before the next cycle.

Outside the heap, the front end's memory (the source text, tokens, the
syntax tree, the module before it is loaded) is `malloc`'s, and is
freed before the script starts: the shell drops the text and gives the
module away (`Vm::run_owned`: `Vm::run` loads a copy, the caller
keeping its own through the run), and after
the load of a module of 1,000 functions or more glibc's allocator is
asked to return the pages it holds free (`vm::release_freed`,
`malloc_trim`: it kept them, between what the load left allocated).
musl's returns what it frees unasked. Peak RSS, stop-the-world
collections, the medians of 3 runs: siyuan 476 MB, 442 without the copy,
391 trimmed too (471 and 365 interpreted); TypeScript 1,307, 1,261 and
1,256; sheetjs, whose peak comes long after, about 1,390 and 1,360. Under
the concurrent collector siyuan's is 512 and 463 (519 and 417
interpreted), the others' inside their noise. An empty script starts as
before (6.48 M instructions for 6.50, 2.0 ms), and the call itself takes
4 ms after sheetjs's load (12 MB of source) and mathjax's, 12 to 18 ms
after TypeScript's, Excalidraw's and siyuan's, 25 ms after Univer's
(24 MB).

### Cells

Every cell says how big it is from its first words (`heap::cell_size`):

| kind | first word | size from | references |
|---|---|---|---|
| object | its shape's address (8-aligned) | `inline_cap` (header bytes 10–11) and its class's words after the header (`layout::extra_words`: `code`, `aux`), plus a flat string's units words (in `code`) or a function's upvalue count | inline slots; `props` and `elems` (arrays' payloads); a function's upvalues; a typed array's `code` (its buffer), a cons string's `props` and `code` (its halves) and a slice's `props` (its parent: its `elems` points into the parent's units, in a large cell, and is not followed) |
| array of values | `VALUES \| capacity << 32` | its header | its values |
| byte buffer | `BYTES \| length << 32` | its header | none |
| upvalue | `UPVALUE` | fixed, 32 bytes | `closed` |

A pointer to an array or an upvalue points past its header word, at the
payload, so compiled code indexes `props` and `elems` as before. Two
pointers are interior: a flat string's `elems` points at its own units,
and a closed upvalue's `at` at its own `closed`; a typed array's `elems`
points into its buffer's bytes. None of them is ever followed as a
reference: the collector reaches the buffer through `code`.

### Generations

Young cells are those whose first granule says `YOUNG`. A **minor
collection** marks every young cell reachable from the roots, from the
young cells already marked, and from old cells on dirty cards, giving
each the current color and its `END` byte: it is old from then on, where
it is. The young cells left unmarked are garbage; their `YOUNG` bytes are
cleared, and their granules are holes. Nothing is copied and no pointer
is rewritten.

Promotion is immediate: a cell that survives one minor collection is
old. Premature promotion costs old-generation marking, which the
concurrent marker does on another core; an age bit (a second young byte
value, surviving one more minor collection) is the fallback if
measurement says the old generation fills with cells that die soon after.

### Roots

1. **The VM stack**, from its base to the end of the deepest frame
   there may be: each word that is a cell by the metadata. A frame's
   registers are `Value`s; header slots hold Rust addresses (not in the
   heap) or the running closure (a root). The end is a frame's span (the
   most registers a frame has, its inlined frames' included) past the
   deepest of the running frame's registers, which every safepoint is
   given (compiled code's runtime calls that may collect get them from
   their wrapper, `jit::takes_frame`), compiled code's OSR frame and a
   native's free top. A native stack word pointing into the VM stack
   within a span of those (a callee's frame being set up) moves it on;
   one further is stale, left by an earlier, deeper call. Taken for the
   top, a word 16 bytes short of the stack's end once had collections
   scan all 2 MiB of it, and keep what the dead frames there held. Only
   with no frame known, between runs, does every such word count.
2. **The native stack and registers** (spilled at the collection's
   entry), from the collection's frame to the base recorded when the VM
   started running: each word that points into a cell, its first granule
   found by walking the metadata back. This covers values compiled code
   keeps in callee-saved registers, the slot registers a runtime-call
   wrapper pushes, and the Rust frames compiled code calls. Rust frames
   older than any compiled code running (above the outermost
   `jit::RunMark`, which Rust entering compiled code leaves) only pin
   what their words point to: it stays where it is, but lives only if
   something else keeps it. A Rust local holding a cell across a
   safepoint roots it in `Vm::handles` (`Vm::rooted`), and the
   interpreter keeps `acc` on the VM stack around its slow handlers
   (`with_top_acc`). Stale words there, what earlier calls left in a
   frame's slots, then keep nothing alive: they had kept 69 MB of
   TypeScript's (Octane) 137 MB peak live set. `CLOISON_GC_NO_NATIVE_ROOTS`
   picks how those words count: `pin` (the default), `off` (roots, as
   compiled code's), `drop` (neither roots nor pins: with
   `CLOISON_GC_STRESS`, a local not rooted makes its script crash or
   differ, which CI runs the scripts under; it checks that Rust keeps
   cells alive, not that its copies follow a cell evacuation moves,
   which only pinning makes safe, see gc-hazards.md's "What it takes
   on trust"), `report` (pins, and the
   frames whose words kept a cell printed as `NNR` lines). The scripts
   find the locals their paths reach; `scripts/gc-hazards.sh` looks on
   every path, statically: a rustc driver (tools/gc-hazards) that follows
   each Rust local holding a cell, from where it came (an allocation, a
   call's result, a parameter) to where it is rooted (a `Scope`'s
   handle, `Vm::rooted`, `root_scope`, `vm.handles`, a store into the VM
   stack or a rooted object), and reports the ones live across a call that may collect,
   passed to a callee that holds them across one, or captured by a
   closure that may collect. What it can't see (realm setup runs no JS,
   say) is in its `annotations.txt`; the hazards not fixed yet, in its
   `baseline.txt`, and CI fails on a new one ([gc-hazards.md](gc-hazards.md)).
3. **The VM's own references**: the global object and the builtins'
   prototypes and functions, `single_chars`, `Code::constants`, open
   upvalues, a pending error's value, the handle stack (the string
   constants are a weak table: "Tables that keep addresses").
   Conservative scanning retains what stale words point to, and the VM
   stack had stale words where compiled code never writes: an inlined
   frame's registers, and registers the code keeps in machine registers,
   hold what an earlier frame at that depth left. On Splay one such word,
   in compiled `SplayRun`'s inlined area, held a node removed long before,
   which pointed at nodes removed after it: the live set grew from 1.3 to
   5.3 million cells and the heap to 1.4 GB. Compiled code now zeroes the
   registers dead at its entry, once per collection (a two-load check at
   entry jumps to a cold stub when the collection count changed: zeroing
   at every entry cost Richards 55%). Splay's live set stays at 1.3
   million cells and its heap at 640 MB.
4. **References from Rust structures**: inline caches' holders
   (prototypes, cached callees), shapes' prototypes, call and
   constructor sites, cells compiled code embeds, and `Symbol.for`'s
   registry (the agent's, every realm's; its symbols never die). The
   cells compiled code embeds are counted by owner (`gc::KeptCells`: a
   lowering's, for the constants, callees and prototypes its call sites
   check; a compiled version's, for its relocations' immediates that are
   cells; a call site's dispatch, for its closures): roots while the
   owner lives, which Rust's ownership already ties to anything that can
   still run the code (a version on a stack holds its `Rc`, a direct
   call bound to it holds one, an exit's snapshot one); a full marking
   holds them weakly ("Compiled code's cells"). They were kept for good,
   every cell compiled code ever embedded: the web apps' echarts kept
   170 MiB of 633 live only through versions long dropped, pdfjs 115 of
   360, sass 10.6 of 95. A function's code the JIT took is freed once no
   full marking finds it live and no live compiled code refers to it,
   its compiled code with it (`Vm::condemn_codes`,
   `jit::mark_referenced_codes`; it was kept for good until 2026-11-03).
   A major collection enumerates them. A minor collection cannot afford
   to (there are hundreds of thousands of inline-cache ways in
   TypeScript), so the store of a young cell into one is logged
   (`Heap::note`, `Heap::note_slot`) and the log is a root of the next
   minor collection, after which the cell is old.

### Safepoints

A collection runs only at a safepoint: allocation sets the heap's
`requested` flag when the nursery's budget is used, and never collects.
Safepoints are the entries of the runtime functions that interpreter
handlers and compiled code call to allocate or to call (creating
objects, arrays and closures, `new`, calls into natives and through the
runtime, the allocation slow paths of the stencils), and the tier-up
exit of a loop. At those points every value is in a VM frame, a register
or a native stack word, all of which the collection scans. A native that
keeps values in a `Vec` across `call_function` (`sort`, `map`, `filter`,
`replace` with a function) holds them in a handle scope.

### The write barrier

Every store of a value into a cell, and of an array or upvalue pointer
into an object, runs the barrier (`heap::barrier`, and `barrier` in the
stencils):

```text
if v is a cell && meta(v) & (YOUNG | COLOR | EVAC) != color(host)
              && meta(host) != YOUNG:
    card(address stored to) = 1
```

with `meta(a) = SIDE + (a >> 4)` and `card(a) = SIDE + (a >> 7)`: the
shared reservation is placed (at 16 TiB) so both side tables hang off
one constant, `SIDE` = 8 TiB, which arm64 builds in one `movz` and
indexes with a shifted register; no operand is patched in. (macOS grants
addresses asked for only from 8 TiB up, which rules out a zero `SIDE`.)
`color(host)` is the heap's current color, kept in its slice's first
granule (see "The major collection"): outside a cycle the test is
`meta(v) == YOUNG`.
A number store leaves at the first test, and the stencils whose value is
known to be an int32 or a double have variants without the barrier
(`set_own_n`, `set_keyed_nc_n`, …); booleans, `null` and `undefined`,
which the JIT's types don't distinguish from cells, take the two tests.

A few stores go in as a whole record of a fixed width, rather than one
value at a time: the words of a queued job, or of a promise's reaction
(`vm::push_words`, for two arrays no script and no compiled code can
reach). Those run `heap::barrier_range` instead, which asks nothing about
the values and marks, when the host is old, the card of the first and the
card of the last:

```text
if meta(host) != YOUNG:
    card(address of the first value) = 1
    card(address of the last value) = 1
```

A card is scanned whole and the values are eight-aligned, so for a record
no wider than a card (sixteen values, checked where the width is a type
parameter) those two cards are the same or adjacent and no card between
them is missed. It marks more than `barrier` would -- for a number, for a
cell already marked -- which costs the next minor collection the scan of a
card and is the sound direction: the rule the collection relies on is that
every store of a cell it has yet to mark into an old cell leaves that
slot's card dirty, and marking a card that needed nothing breaks nothing.

The barrier's first layout cost as much as its instructions: LLVM merges
a stencil's tail calls into one `b cloison_continue` that every early exit
branched to, so a store of an old value took two branches. `build.rs`
now aims every branch to an inner `b <symbol>` at the symbol itself,
after which the stencil's exits are single branches to the next piece
(it also shortened a few stencils that had nothing to do with the
collector). On Richards, which allocates 40 MB and stores pointers
constantly, the barrier cost 27% at first and 13% now; the
microbenchmarks are 6% slower than without a collector, geomean, the
store-heavy ones up to 30% (most of it storing booleans and `null`). The first version marked the card unconditionally (two
instructions, no host or value needed) and it cost more than it saved:
every initializing store dirtied a card, and as young cells are
interleaved with old ones in reused blocks, nearly every card was dirty
at every minor collection, whose card scan then traced most old cells:
7.2 of RayTrace's 22 seconds. With the condition, RayTrace's 4,000
minor collections spend 0.9 seconds in all, and NavierStokes, which only
stores numbers, is back to its time without a collector.

Compiled code marks an object's own card for a store to any of its
in-object slots (no offset to add), Rust code the slot's; so a minor
collection scans the old cells' words on dirty cards and the whole of
an object that starts on one. It finds old cells from the metadata
alone (only their first granule has a color), eight granules at a time.
Every young cell reached is old afterwards, so every card is clean after
a minor collection.

The barrier is also what found the one store site the audit missed: with
`CLOISON_GC_CHECK_BARRIER`, each minor collection traces every old cell (what
a marking would follow, not the padding past an odd number of slots,
which no maker writes) for a reference to a young cell it left unmarked,
and the `set_keyed!` family of stencils, which writes `$v`, was one.

### The major collection

Concurrent, with two short pauses, the marker thread doing the rest
(`gc::Marker`):

1. **Start pause**: advance the current color, so every old cell is
   unmarked, and run a minor collection that *shades* as it goes: every
   old cell its roots, its survivors and its dirty cards refer to is
   marked and handed to the marker instead of traced. The Rust
   structures' references are shaded too, but for the cells compiled
   code and the inline caches refer to, which the final pause decides
   (see "Compiled code's cells"). Survivors are marked with the
   new color, so they count as marked for the cycle.
2. **Concurrent mark**: the marker pops cells, marks their unmarked old
   referents (a byte store of the color; the `END` byte when it traces
   one) and pushes them; young referents are left for the final pause.
   The mutator's barrier compares a stored value's metadata with the
   heap's current color, kept in the metadata byte of the first granule
   of the heap's slice (a block of no cells): outside a cycle that is
   "the value is young"; during one it also catches an old cell not
   marked yet, so the store's card is dirty whichever kind it was. Minor
   collections meanwhile pause the marker, shade the old cells their
   survivors and dirty cards refer to (the cards are cleaned after, so
   what they recorded goes to the marker), and resume it. When it runs
   out of work it sets the heap's request flag.
3. **Final pause**: mark everything not marked yet, from the roots, the
   Rust structures, the dirty cards (old cells stored into since they
   were traced) and the marker's leftover work, young cells included.
   On Splay it takes 2.5 ms; marking in one pause took 30 ms there. If
   the heap outgrows twice its trigger before the marker is done, the
   final pause runs anyway and the mutator finishes the marking.
   When the cycle's start chose evacuation candidates, the final pause
   then moves their unpinned cells and updates the slots recorded into
   them (plan step 7).
4. **Concurrent sweep**: the marker thread sweeps the small blocks from
   their metadata (the dead cells' bytes cleared, live bytes counted)
   and hands them back: blocks with room to allocation, empty ones to the
   free blocks, their memory to the system. Allocation meanwhile takes
   free and new blocks and the swept ones as they come, and sweeps a few
   blocks itself rather than take a new one while the sweeper is behind
   (JSC's sweep-to-allocate). While sweeping, a dead old cell still has
   the old color, so minor collections trace only old cells of the
   current one. The next cycle finishes the sweep first. Large cells are
   swept in the final pause, and so are the young cells it left
   unmarked, as a minor collection frees them: left `YOUNG` for the
   sweeper, a stale word a minor collection found meanwhile kept one as
   a live young cell, with what it referred to swept from under it
   (EarleyBoyer did so six times with a 1 MiB nursery).

`CLOISON_GC_STW` marks and sweeps full collections in one pause instead;
`CLOISON_GC_CYCLES` runs cycles back to back, and with `CLOISON_GC_VERIFY` each
final pause also walks every root again in one pass and panics on a
reachable cell the concurrent marking left unmarked.

Correctness of concurrent marking rests on four facts: nothing moves
while the marker runs (evacuation moves cells in the final pause, the
marker stopped);
every word of a cell is a valid value or a header at every instant (the
mutator stores whole words, each an atomic store the marker loads
atomically, `layout::Word`, and moves an old array's values a word at a
time, `layout::copy_words`, never with `memmove`, whose pieces may be
smaller; growth writes the new array before the pointer to it, the
pointer's store dirtying the card); an array's
capacity is in the array, so a marker never pairs an old pointer with a
new capacity, nor a cell's size with words of another state (a cons
string made flat drops its halves before it publishes its units' buffer
in `elems`, with Release, which the marker reads first, with Acquire:
the right half's address read as a length would put `END` in another
cell; the marker aborts on an `END` past the cell's block); and every
store of a cell not marked with the current color into an old cell
dirties its card, which the final pause rescans.
The barrier is on stores only (incremental update, as V8's), not on
the references a store overwrites: a cell still reachable once one is
gone is reached another way, through the roots or a dirty card in the
final pause, or a cell not traced yet. So the marker may miss the halves
`flatten` drops while it traces the string; it reads them atomically,
and each is then a half, null, or the atom later cached in `code`,
tagged so that it reads as no cell (`object::ATOM_TAG`; untagged, a
slot recorded into an evacuation candidate while it held the right
half could be rewritten as that address's cell moved).
The marker reads cells and `Code::upvalues` (immutable once loaded, and
never written through a `&mut Code` while it may read it) and writes
only old cells' metadata. Outside pauses the mutator writes metadata
where no old cell is: the `YOUNG` byte of a cell it allocates, and the
blocks it takes to allocate in, cleared (`Heap::clear_meta`); while the
marker sweeps, the blocks the mutator sweeps itself (`help_sweep`),
which the sweeper doesn't. Both sides access the metadata atomically
(`layout::meta_load`/`meta_store`, and `meta_word`/`meta_clear` in asm
for eight bytes at a time). The plain accesses left are made with the
marker thread paused: in a collection (`Vm::collect_from` pauses it
first and resumes it last, its helper threads joined before the next
step, writing bytes of their own cells) and in `Heap::verify`. It
reads each cell's header word once, with Acquire, and works from that
value: the mutator may give an old object a new shape
meanwhile, published by `Vm::add_shape`'s Release fence (the contract
is "The header word" at `layout::Header`).

### What the compiler checks of the concurrent marking

Of the rules above:
- **The header's words** the marker reads, an object's `shape`, `props`,
  `elems` and `code`, have types with no plain store
  (`layout::Racy`, `layout::Published`): a store is atomic, Relaxed, or
  Release where the marker follows the word into what was written
  before (`code`: a function's `Code`, a `Regex`; a flat string's
  `elems`). A plain store is only for a new cell's (`Published::init`,
  `unsafe`), and a Relaxed one of `code` only where the marker doesn't
  follow it (`Published::set_relaxed`, `unsafe`: a number, a value).
- **Bulk copies and fills** (`ptr::copy`, `copy_nonoverlapping`,
  `write_bytes`, `slice::from_raw_parts_mut`) are clippy's
  `disallowed_methods`: where the marker may read, `layout::copy_words`
  and `Heap::move_values`/`fill_values`; elsewhere each says why it
  can't race, as `#[expect(clippy::disallowed_methods, reason = …)]`.
- **What the GC's threads get** has no `unsafe impl Send` or `Sync`:
  the marker asks for the final pause through the heap's `requested`, an
  `Arc<AtomicBool>` (not its address, which moves with the VM), and the
  threads scanning cards in a pause get a `Cards` view of the heap's
  blocks, `Sync` by its fields.
- **The stencils' stores** to those four words are checked as they
  compile, where no type reaches: `build/verify.rs` decodes every store
  and fails the build on one it can show writes part of such a word
  rather than all of it, on both targets, and `layout.rs` asserts the
  offsets it assumes (see [README-long.md](README-long.md), "What the
  build checks", for what it can and cannot show — a store at a computed
  index is the large exclusion). The JIT's own emitted stores are not
  checked at all: only the stencils are decoded.

Not checked: the slots and elements written through `*mut Value`
(`heap::store`, `layout::store_word`) and the metadata, which follow the
same rules by hand.

### Pacing

- **Nursery size**: the bytes allocated between minor collections. Its
  cost is the roots and the survivors marked; a larger nursery gives
  cells more time to die but leaves the cache, and takes memory a small
  program never needs. It starts at 8 MiB and doubles, up to 32 MiB,
  whenever minor collections took over 2% of the time across the last
  four (see step 6, *Adaptive nursery*).
- **Old-generation headroom**: the next major cycle starts when the old
  generation has grown by half its live size after the last cycle (64 MiB
  at least; `CLOISON_GC_GROWTH` sets the percentage, 50), counted two
  ways, whichever comes first: blocks in use since the sweep, and bytes
  minor collections promoted (allocation into recycled holes adds no
  blocks). Not yet: a CPU-share target.
- **Near the heap's limit** (`CLOISON_HEAP_LIMIT`, `Vm::set_heap_limit`):
  past three quarters of it in blocks, every collection is a full
  stop-the-world one, and the next is requested before half the room
  left is taken (`Heap::near_limit`); evacuation takes no fresh block the
  limit hasn't room for. Builtins that know how big what they make will
  be (`toReversed`, `with`, `Array.from`, `repeat`, `join`, `split`'s
  captures) throw a RangeError if it can't fit in the limit
  (`Vm::check_array_room`). Any other allocation past the limit panics
  with "out of memory" (`heap::OUT_OF_MEMORY`): an allocation can't fail
  at most of its sites, so it isn't a JS exception. An embedder's
  `catch_unwind` gets the VM back as between runs (poisoned if a
  collection reached the limit); the shell prints the message and exits
  with code 5.
- **When marking starts**: earlier by what the last cycle grew the heap
  by while marking, so the heap peaks about where a stop-the-world
  collection would have let it.

`CLOISON_GC_STATS` prints each collection: kind, pause, bytes allocated
since the last, marked, freed, and the heap's size; and, for one that
works on shapes, each shape phase's milliseconds and counts (`shapes:`):
the condemned shapes dropped, the field cells left unused freed, the live
shapes found, the constructor tracking swept, the shapes not found live
made zombies, the zombies nothing holds condemned.

### Weak references, finalization

`WeakMap` and `WeakSet` keep their entries in a buffer tagged
`WEAK_VALUES`, whose tracing (a card scan's too) stops at its header: its
keys and values are reached only by the ephemeron pass every collection
runs once its marking is drained (`Vm::ephemerons`). Over the weak
collections still live (`Vm::weak_tables`, not roots), it marks the
value of each entry whose key is live and drains again, until no new
value is marked, then clears the entries whose keys are not live. A
minor collection counts old cells live, so it clears young keys' entries
only; entries stored while the marker runs are no different (the
barrier's card marks don't make them strong). A `WeakRef` is such a
collection of its target alone, which stays alive until the current job
ends (`Vm::kept_alive`, a root); a `FinalizationRegistry` one of its
unregister tokens, whose cleanup callback is never called (as the spec
allows). Rust-side resources reachable from cells
(`Regex` boxes) are freed after a full marking, in its final pause
(`Vm::prune_regexps`), once no live `RegExp` uses them, none was used
during the marking and no frame holds one.

The host's data is freed the same way, and an object the host made
(`Class::Host`, `Vm::host_object`, `Vm::host_object_with_slots`,
`HandleScope::host_object_with_finalizer`) names a box of
`Vm::host_data`, which the marking follows and marks
(`gc::mark_host_data`, where a `RegExp`'s pattern is marked).
`Vm::prune_host_data` takes out the boxes the marking did not reach, in
the same pause, and `collect_from` hands them to `Vm::finalize_host_data`
at its end — after weak references are cleared, after evacuation and
sweep start, while the marker/sweeper thread is still paused, and before
the mutator can allocate again. Any remaining live host objects run the
same pass on `Vm::drop` (after unbinding JIT versions, pausing the
marker thread, and checking `Vm::poisoned()` so neither an aborted
collection nor a marker-thread panic runs finalizers on a damaged heap).

`Vm::finalize_host_data` raises `Gc::in_finalize` across both the hooks
and the payload drops, runs each box's optional `cx::HostFinalizer` once
on the VM's owner thread (keeping all dead boxes owned until every hook
returns), and then drops the boxes so each payload's `Drop` runs if the
host holds no clone of its own. The hook runs when the JavaScript
wrapper dies even if the host still keeps an `Rc` clone of the payload.
Running at the end of `collect_from` also avoids tripping
`CLOISON_GC_SLOTS`' root-slot check when a hook or payload `Drop`
releases a `Global` (dropped where boxes are taken out, 200 such
payloads tripped the check).

While `Gc::in_finalize` is non-zero, `Heap::alloc` panics in debug and
`gc-check` builds, and `Vm::collect_from`, `HandleScope::on`, and
`Vm::host_enter` panic unconditionally. A hook receives a
`cx::FinalizeCx` (not a `RawCx`, so it cannot open a scope or run
JavaScript) and a `cx::FinalizeHandle` (holding only the dead box's
payload, never the dead cell's address, so the cell cannot be
resurrected). Through `FinalizeCx`, a hook may read host data or clear a host slot on a live
`Global` of the same VM without allocating.

Off-heap memory held behind host payloads paces full collections in the
same way as `SharedArrayBuffer` blocks (`src/shared.rs`): each
`cx::HostData` carries `external_bytes: Cell<usize>`, updated by
`HandleScope::add_host_external_bytes`, `remove_host_external_bytes`, and
`set_host_external_bytes` (with VM-wide unattached adjustments via
`Vm::adjust_external_bytes` / `HandleScope::adjust_external_bytes`).
`Gc::host_external_at` starts at `FULL_MIN` (64 MiB), doubles when
crossed (triggering a full collection immediately via
`Vm::collect_full_for_host`, whether inside a run or between runs, so
large dead payloads are reclaimed even with no JavaScript allocations),
and lowers back toward `max(2 * live, FULL_MIN)` as dead boxes are
pruned in `Vm::prune_host_data` or bytes are removed. The host is
responsible for the reported counts: the numbers only pace collections
and cannot affect memory safety. `Vm::collect_garbage` /
`HandleScope::collect_garbage` exposes an explicit full collection on
demand.

The stacks' words are not consulted, where the patterns' are for one a
builtin holds across user code that may replace the object's. Nothing
holds one of these boxes that way: a host object's `code` word is
written once and never replaced, so an object that is live names its box
and marks it, and the only pointer the engine takes into a box
(`Vm::host_data_of`) its one caller clones out of at once.

A reference the host keeps into the heap is of one of two kinds, and
only one of them can be part of a cycle and still die.

A `Global` is a root: its slot is marked whatever else reaches what it
names, which is right for a reference the host itself owns — a table of
its own, what a task holds across a checkpoint. A slot of a host
object's (`Vm::host_object_with_slots`) is traced from that object
instead, as any reference between objects is: the slots are a buffer of
values the object's `aux` word names, which `trace_with` traces where it
traces a promise's state, so what a slot names is kept while the object
is reachable and dies with it. The buffer is written into that word once,
when the object is made, and never replaced, so the marker thread needs
no discipline of its own for it; a store into a slot is an ordinary slot
store (`heap::store`), with the shading and card barriers any cell's slot
takes; and nothing has to be released when the slots die, the buffer
being a cell swept as any other.

What the second kind collects is the cycle that leaves the heap and
comes back: a function capturing the very object whose payload or slot holds
it, which is what a listener closing over its own node looks like. With
a `Global` for the listener the pair is kept for good — the slot roots
the listener, its upvalue reaches the object, the object keeps its box,
the box keeps the `Global`, and each collector sees a live edge where
neither sees the cycle. With the listener in a slot of that object the
marking reaches it only through the object, so a pair nothing outside
names is dead as a whole and dies as a whole. That is the distinction
the engines a host comes from draw too: V8's traced references against
its handles, SpiderMonkey's reserved slots against its roots, the slots
being where Servo's bindings keep a reflector's references into
JavaScript.

A finalizer hook and a payload's `Drop` both run at the end of a
collection under `Gc::in_finalize`, so they may release resources, drop
`Global`s, and clear host slots on live `Global`s through `FinalizeCx`,
but may not allocate in the GC heap, resurrect the dead cell, or run
JavaScript. A host function's data is not in these boxes: it lives in
the function's own `Code`, so it is dropped when that code is freed, two
collections after the function died (`condemn_codes` condemns it, the
next `Collection::Start` or `Collection::Full` frees it) and inside a
pause just the same, under the same rule.

Nothing else needs a finalizer.

### Interaction with the JIT

- **Inline allocation** keeps its bump of `Heap::ptr` against `end`, and
  writes the new cell's metadata byte (at `SIDE + addr / 16`, a
  constant). The slow path is a runtime call, so a safepoint.
- **Stores** get the card mark as part of the stencil, elided by type.
- **Embedded cells** are recorded per compiled version and lowering, and
  are roots of a minor collection while those live (see Roots, 4). A
  full marking holds them weakly and retires the code whose cells died:
  see "Compiled code's cells" below.

### Compiled code's cells

Compiled code embeds cells: the closures its direct calls are bound to,
constants it folded, the holders its inline caches check. As roots for as
long as the code lived (Roots, 4), they kept whole dead object graphs
alive: most of the live heap of the TypeScript and echarts apps at their
peak, each of the TypeScript checker's compiled functions holding the
program it was compiled against.

A full marking that isn't racing a compilation holds them weakly
(`Vm::weak_kept`; a minor collection keeps them strong, as does
`CLOISON_GC_STRONG_KEPT=1`). It traces the real roots first, then looks
at each function's kept cells:

- **A function no frame runs**, with a kept cell nothing else reached,
  has its compiled code *retired*: its versions, lowerings and call sites
  are dropped, the sites bound to it unbound, and it runs in the
  interpreter until it is hot again. A stale inline-cache holder alone
  doesn't retire it: the way is cleared and the code stays, as code
  embeds no cell from a cache that it doesn't also keep.
- **A function a frame runs** is held by version: only the versions the
  stacks point into (found by the conservative scan of return addresses)
  stay, with what they and their snapshots keep. Its caches are weak like
  any other's, and the function is retired with the running versions
  parked until the frames leave them.

**The start pause leaves them unshaded**, so that the concurrent marker
doesn't make live what only compiled code refers to; the final pause
decides, once everything else is marked. One that the program takes out
of compiled code or a cache meanwhile is found there like any other cell
stored while the marker runs: stored into an old cell, the barrier
dirties its card (the cell is old and unmarked), which a minor
collection of the cycle or the final pause scans; stored into a young
cell, it is traced with that cell, by a minor collection (which shades
it) or by the final pause, which marks the young cells too; left in a
register or on a stack, the final pause's roots have it. A young cell
compiled code or a cache takes is logged as before (what Rust
structures took since the last collection is a root of the next,
whichever kind), and is old after it: no collection frees a cell a
structure refers to but the final pause, in `weak_kept`.

A retired function would compile again at its next entry with its call
caches just cleared, bail there and compile once more. It is cooled for
100 calls instead, so the caches fill first, and its bail and compilation
counts are put back, so that closures made anew and retired at each full
collection (pdf.js's decoders, one set per image) don't use up their
compilations and end in the interpreter.

What a call site binds to decides what it keeps. A site that binds by
code (a guard on the closure's code, not its identity) keeps no closure;
a polymorphic site whose cached closures share one code has one case
guarded by the code, where it had one case and one kept closure per
closure seen.

**Idle code.** With its cells weak, code nothing calls holds no dead
cells, but its own memory stays. At each weak full marking a function is
*used* if a frame runs it, or if the runtime entered it or bound a call
site to it since the last one. Direct calls enter it unseen, so after 2
idle collections the sites bound to it are unbound: a caller still using
it binds again through the runtime, which counts as a use. After 2 more
it is retired. One found in use after an unbinding waits twice as long
the next time, up to 16 collections (`CLOISON_JIT_IDLE_UNBIND=0` turns
this off). The cache of decoded bytecode the compiler keeps ages the
same way, in two generations, once it holds 65,536 instructions.

**At rest**, a function's tables (registers live at each exit and entry,
the exits' index, the properties its instructions were specialized for)
are stored packed and unpacked while it compiles; they were nearly half
of the JIT's bytes.

On the TypeScript app, whose sessions each build a new program, the
peak RSS went from 4.4 GB to 1.3–1.9 GB at the
same run time, and the JIT's own memory at exit from 207 MB to 120 MB;
echarts' peak from 1.04 GB to 0.63 GB, TiddlyWiki's from 1.29 to 0.85,
Sass's from 0.70 to 0.51.

### Tables that keep addresses

The `Vm` and the structures it holds keep cells, shapes, codes and inline
caches by address in a few hundred fields and tables. The hazard analysis
follows locals, not fields ([gc-hazards.md](gc-hazards.md)), and a table the
collector doesn't know of works until the cell it names dies or moves. Five
S1 bugs of November were one (the 2026-11-30 survey): `typeof`'s names
and the typed `length` holders, updated by no evacuation; the key cache's
keys and the intrinsics `Math.sqrt` and `RegExp.prototype.exec`, never
marked; `Symbol.for`'s registry. `Vm::megamorphic` kept freed
code's caches.

So each field whose type can hold such an address says how it stays
valid, on a `// gc:` line above it, and `scripts/gc-fields.py` (CI) checks
that every function it names exists and mentions the field (as a field,
`.name`): a field added without one, or a function changed to leave one
out, fails. Which types can is not guessed (a type alias, a structure
wrapping a `Value`, an `AtomicUsize` or a tuple of `usize` went through
a list of address-holding types): every field needs a line but those
whose type is made only of plain types (numbers too small for an address,
`bool`, `String`, std's containers of them), so a `usize`, an `Atom`
(which `prune_atoms` frees) or a type of the crate's is asked about. Its
kinds:

| Kind | Means | Checked |
|---|---|---|
| `root F, G` | a root: marked, and updated when cells move | `F` a marking function, `G` a moving one |
| `realm` | an intrinsic of the current realm | in `realm_fields!`, which marks and updates it |
| `moved F` | a copy of a value something else roots | `F` updates it when cells move |
| `pinned F` | what it names doesn't move | `F` pins it in an evacuation |
| `kept F` | what it names stays allocated (a shape, a code) | `F` keeps it |
| `cleared F`, `pruned F` | forgotten when cells move or its targets die | `F` drops it, or its dead entries |
| `compared`, `transient`, `rust`, `fixed`, `none` | only compared; set and read with nothing collecting between; no cell's address; what never dies; no address at all (a count, a mode) | a reason, in parentheses |

`scripts/gc-fields.py --list` prints them all. The structures checked are
`Vm`, `Code`, `jit::Caches`, `module::Modules`, the shared memory's,
agent's, Temporal's and Intl's states, `Heap` and `gc::Gc`. By kind, on
2026-11-30:

- **Roots** (`named_roots` and `named_root_slots`, `mark_roots` and
  `each_root_slot`): the VM stack and `pending_args`, `handles`,
  `globals`, `kept_alive`, `eval_envs`, `open_upvalues`, `error` and a
  conversion's pending error (`conv_error`, a root since this audit:
  only the conversions' stopping at the first that throws kept it), the
  key cache, `mapped_args`, `single_chars`, `job_queue`, the modules',
  shared memory's, agent's, Temporal's and the other realms' cells,
  tagged templates' arrays (pinned, and pruned once their codes are
  freed and nothing else holds them), symbols (pinned, pruned by
  `prune_symbols`), `Symbol.for`'s registry; a live code's constants and
  inline caches' holders (weak in a full marking: `weak_kept` clears a
  way whose holder died); the collector's logs of what Rust structures
  took, and the cells compiled code keeps (`KeptCells`: pinned).
- **Realm intrinsics** (`realm_fields!`): the global object, the
  builtins' prototypes and functions the runtime and compiled code
  compare callees with, the shapes made from them (kept by
  `fixed_shapes`).
- **Weak tables**, not roots, updated when cells move and pruned after a
  full marking: the string constants (`strings`, `atom_strings`, and
  `typeof`'s copies, `type_names`), `keyed_strings`, `collections`,
  `weak_tables`. A young cell one takes is logged (`Heap::note`), so the
  next minor collection keeps it.
- **Keyed by a cell's address, which pins it**: the shape trees' roots
  (by prototype), `regexp_literals` (by their constants), constructor
  tracking (`ctor_protos`, `Code::ctor_proto`), `relied_slots`.
  `Code::ctor_proto` and `relied_slots` aren't pruned: a dead cell's
  address only skews a heuristic or bumps the prototype epoch.
- **Caches dropped when cells move** (`forget_lookups`, `evacuate_from`):
  `lookups`, `megas` (their holders' slots), `typed_lengths`, the far
  keys'; at each collection's start, `short_strings` and `split_cache`.
- **Keyed by shape**: shapes die as zombies, freed once nothing compares
  with them (`free_zombies` holds what the lookup and megamorphic tables,
  inline caches, constructor tracking and `jit::shape_words` name);
  `interp_megas` and `typed_lengths` are cleared when shapes die,
  `wide_transitions`, `roots` and `mega_stores` pruned.
- **Keyed by code** (codes never move; freed by `condemn_codes`, which
  prunes): `jitted`, `field_deps`, `relied_cells`, `through_deps`,
  `megamorphic` (`forget_megamorphic`, also as a script's caches are
  released), the JIT's per-function analyses (`Caches::forget`), nested
  codes in `Code::closures` (nulled), `eval_cache`'s (kept alive by
  `age_eval_cache` while cached).
- **Transient**: the call being made (`callee`, `new_target`,
  `native_new_target`, `derived_construct`: their callers hold them;
  updated when cells move), `intrinsic_code`, `host_error` (cleared as
  each run or operation begins).
- **Rust memory**: the field cells, `regexps`' boxes (pruned by
  `prune_regexps`), the VM stack's bounds, where the VM was.

What the JIT keeps per function (`JitFunction`: its lowering's
instructions and properties, versions, snapshots, call sites) isn't
annotated yet; `jit::shape_words` lists what of it is compared or read
by address, which evacuation pins and `free_zombies` keeps, and what it
embeds in code is kept by owner. The audit found one miss there: a
lowering's inlined function's upvalue cell (`Prop::Upvalue`), read by
address by the versions compiled from it but pinned only by those
already made. A version compiled after the cell moved read its old copy
(fixed 2026-11-30, as `Prop::Proto`'s slot was on 2026-11-06).

### What `object-model.md` keeps

Its object layout, shapes, inline caches and the JIT's scalar
replacement; virtual objects at the bytecode level and compact layouts
are there as designs not built. The externalization
barrier, the external bit, the transitive walk and the two-heap invariant
go.

## Plan

Each step lands with its tests and a measurement against the previous
one: `scripts/gc-bench.sh` (time and peak RSS of Octane's deterministic
runs) and the microbenchmarks.

1. **Heap layout, no collection** (done). The reservation, blocks,
   metadata and cards, hole and large allocation, self-describing cells
   (`inline_cap` in the header, arrays' and buffers' header words,
   upvalue cells), the stencils writing the metadata byte;
   `CLOISON_GC_VERIFY` walks the heap and the test suite does after every
   run. Measured: +1.8% geomean on the microbenchmarks, +5 to 19% on the
   allocation-heavy ones (more memory per object, all of it fresh pages).
2. **Roots and marking** (done). The conservative scans, the VM's
   references, the log of cells Rust structures take, the handle scopes,
   safepoints. Validated with full stop-the-world collections that poison
   what they free without reusing it: all of Octane ran correctly through
   3,019 of them.
3. **The minor collection** (done). The barrier in the runtime, the
   interpreter and the stencils; card scanning; freeing dead young cells
   by clearing their metadata eight bytes at a time; holes and their
   reuse in recycled blocks; `CLOISON_GC_STRESS` (collect at every safepoint)
   and `CLOISON_GC_CHECK_BARRIER` (find an old cell referring to a freed young
   one). The nursery is 32 MiB (`CLOISON_GC_NURSERY`): at 4 MiB, RayTrace took
   18.3 s instead of 10.8 s, nearly all of it in compiled code's inline
   allocation falling to the runtime for the next small hole between
   survivors; at 32 MiB it runs at its speed without a collector.
4. **The full collection, stop-the-world** (done). Colors, sweeping,
   freeing empty blocks to the system, a trigger at the blocks in use
   after the last full collection plus the live size (64 MiB at least;
   half the live size since 2026-11-14, see step 6's *Growth*).
   Octane after steps 2 to 4 against no collector (Apple silicon, seconds and peak
   RSS):

   | benchmark | before | after |
   |---|---:|---:|
   | Richards | 1.58 s, 47 MB | 2.01 s, 41 MB |
   | DeltaBlue | 1.15 s, 1.2 GB | 1.12 s, 68 MB |
   | Crypto | 5.64 s, 784 MB | 5.64 s, 49 MB |
   | RayTrace | 10.77 s, 1.6 GB | 10.56 s, 58 MB |
   | EarleyBoyer | 28.7 s, 4.4 GB | 33.6 s, 191 MB |
   | RegExp | 18.6 s, 2.5 GB | 18.7 s, 77 MB |
   | Splay | 2.41 s, 4.9 GB | 5.43 s, 1.4 GB |
   | NavierStokes | 7.11 s, 10 MB | 7.17 s, 11 MB |
   | pdfjs | 2.39 s, 1.6 GB | 2.64 s, 324 MB |
   | GBEmu | 1.32 s, 189 MB | 1.39 s, 114 MB |
   | code-load | 2.71 s, 569 MB | 2.78 s, 513 MB |
   | Box2D | 1.69 s, 228 MB | 1.78 s, 121 MB |
   | TypeScript | 4.07 s, 534 MB | 4.51 s, 439 MB |

   (The "before" RSS undercounts: see "Numbers".) Splay spends 1.7 s
   collecting: its minor collections each mark about 220,000 survivors
   (4 ms), and its full collections mark 1.3 million cells (33 ms). Richards,
   which allocates 40 MB in all, is the barrier's cost: on arm64 each one
   builds two 48-bit table biases (six instructions) before its two loads.
5. **Concurrent marking and sweeping** (done). One marker thread, the
   two pauses of "The major collection", minor collections during marking
   shading their survivors, cards dirtied during marking rescanned in the
   final pause (no mod-union table or precleaning: the final pause stayed
   short without them), sweeping by the marker thread with the mutator
   sweeping the blocks it needs first. The barrier compares against one
   color byte per slice instead of building table biases. Pauses in ms
   (largest; `CLOISON_GC_STW` for the stop-the-world column):

   | benchmark | full (STW) | start | final | minor |
   |---|---:|---:|---:|---:|
   | Splay | 63.8 | 7.0 | 6.7 | 9.0 |
   | TypeScript | 49.9 | 15.9 | 1.1 | 16.2 |
   | EarleyBoyer | | 1.8 | 0.2 | 2.7 |
   | pdfjs | | 1.1 | 0.7 | 1.1 |

   Octane (seconds, peak RSS): Richards 1.85 s, 41 MB; DeltaBlue 1.06 s,
   65 MB; Crypto 5.59 s, 49 MB; RayTrace 10.20 s, 57 MB; EarleyBoyer
   29.9 s, 127 MB; RegExp 18.4 s, 76 MB; Splay 4.45 s, 911 MB;
   NavierStokes 7.13 s, 11 MB; pdfjs 2.60 s, 330 MB; GBEmu 1.36 s,
   114 MB; code-load 2.76 s, 513 MB; Box2D 1.73 s, 91 MB; TypeScript
   4.36 s, 469 MB. Splay's peak grows from 636 MB stop-the-world to
   911 MB: what dies while the marker runs floats until the next cycle,
   and allocation continues meanwhile; the headroom policy is step 6's.
   The start pause is a minor collection that also shades old cells the
   young ones refer to, so it costs what a minor collection costs; the
   nursery's survivors (Splay's 220,000 a collection, TypeScript's
   200,000) are the remaining pause, and the age bit of step 6 the remedy.
6. **Tuning** (done): the nursery size, the headroom, more marker threads, an
   age bit, and evacuation of fragmented blocks if measurement shows
   fragmentation costs memory (moving only cells no conservative word
   and no Rust structure refers to).
   - *Pacing* (done): a cycle starts earlier by what the previous one grew
     the heap by while marking (its lead), no less than half the room and
     64 MiB after a sweep. Splay's peak RSS 911-968 MB -> 760-820 MB at
     the same speed; at half of 64 MiB EarleyBoyer's doubled cycles cost
     12%, hence the floor. Splay's live size is 117-130 MiB, yet 372 MiB
     of blocks stay in use after a stop-the-world full collection (495
     MiB concurrent): fragmentation, not pacing, is most of its memory.
     After a stop-the-world full collection Splay's blocks are 31% full
     on average (2,900 of 12,000 under a tenth): the nursery allocates in
     every recycled block's holes and its survivors pin them all.
   - *Growth* (done, 2026-11-14): the room is half of what the last
     cycle found live, not all of it (`gc::GROWTH`, a percentage;
     `CLOISON_GC_GROWTH=100` is the doubling). Up to 64 MiB live the
     64 MiB floor is the room either way, which is most of Octane: its
     geomean is level (29,708 and 29,703, the medians of 5 runs), no
     benchmark over 1.4% away (TypeScript, 3 full collections both
     ways), Splay 18,924 and 18,969 with 14 cycles for 13 and a peak RSS
     of 473 MB for 532. The web apps with large live sets pay cycles for
     memory (the concurrent collector, the medians of 3 runs, at 100 and
     at 50): TypeScript 1,511 MB and 1,347, 30 cycles for 16 and 3% more
     CPU time at the same wall time; sheetjs 1,492 and 1,429 (1,506 and
     1,135 stop-the-world); excalidraw 751 and 643; echarts 509 and 399;
     tiddlywiki 739 and 774, inside its noise (695-1,094), 23 cycles for
     16 and 2% more time; siyuan and mathjax, 8 to 23 cycles either way,
     level. The pauses' total grows with the cycles (TypeScript 3.1 s to
     3.4, tiddlywiki 2.7 to 3.2), the longest don't.
   - *Promotion trigger* (done): allocation into recycled blocks' holes
     adds no blocks, so a trigger on blocks in use let old garbage grow
     well past the room. A cycle also starts once minor collections have
     promoted the room's bytes since the last one. Splay 14 cycles -> 20,
     peak RSS 760-820 MB -> 646-659 MB at the same speed (4.0-4.2 s);
     nothing else changes.
   - *Nursery size* (kept at 32 MiB): at 16 MiB RayTrace 11.5 s and
     EarleyBoyer 31.1 s (pauses halve); at 64 MiB they gain 2-3% while
     TypeScript's largest pause doubles to 31 ms and Splay's peak grows
     to 810 MB.
   - *Adaptive nursery* (done): 32 MiB took memory small programs never
     use (Richards' peak RSS 40 MB, its live data under 1). Fixed sizes
     against 32 MiB, Octane score and peak RSS: at 4 MiB Richards 11 MB,
     Crypto 20 (from 46), RegExp 53 (from 79) and 3% faster, Splay 10%
     faster; but RayTrace -35%, EarleyBoyer -27%, DeltaBlue -9% (and 84
     MB, from 63: more promoted). RayTrace's loss is not its pauses (0.2%
     of its 4 MiB survives) but allocation: the few cells each minor
     collection promotes die soon after, no full collection runs below
     64 MiB, and the dead cells cut the recycled blocks into holes of
     ~700 bytes, 5,700 a nursery, each an `alloc_slow` (12.6% of its
     time). EarleyBoyer's is its pauses (23% of the time at 4 MiB, 8% at
     32). Minor collections' share of the time sorts them: under 2% at 4
     MiB for Richards, Crypto, RegExp, CodeLoad, GBEmu; 6-23% for
     RayTrace, DeltaBlue, PdfJS, EarleyBoyer, Splay. Hence the nursery
     grows on that share. Starting at 4 MiB cost Box2D 1.7% (its short
     run spent at 4 MiB); from 8, Octane +0.2% (RegExp +3.2%,
     RayTrace -0.8%, the garbage its early nurseries promoted); peak RSS
     Richards 40 -> 15 MB, Crypto 46 -> 22, RegExp 79 -> 56, Box2D 70 ->
     57, CodeLoad 185 -> 176. Faster growth (two collections sampled, or
     one) did not win RayTrace back. `CLOISON_GC_NURSERY` fixes the size.
   - *Not done, not warranted by measurement*: more marker threads (the
     marker finishes well inside a cycle: the lead is under a third of the
     room), an age bit (EarleyBoyer, the most promoting benchmark, spends
     2% collecting; Splay's survivors are long-lived and an age bit would
     mark them twice). Evacuation, deferred here for Splay alone, was
     taken up once the web apps showed the same fragmentation at a larger
     scale (their blocks 21-40% full after a full collection): step 7.
   - *Evacuation, measured* (`CLOISON_GC_FRAG`: after each
     stop-the-world full collection, the small blocks by occupancy and
     the bytes in them that could not move). What pins a cell: a native
     stack word pointing into it, an address Rust structures or compiled
     code hold (`kept`, the prototype slots compiled code folded, the
     prototypes constructor tracking knows by address), a collection's key
     hashed by address. All together under 0.1% of the live bytes (Splay
     0.004 MiB of 106; TypeScript 0.13 of 172, mostly `kept`): nearly
     everything could move. Evacuating the movable cells of the blocks
     under half full: Splay's blocks 266 MiB -> 138 (40% full, 48 MiB
     moved), PdfJS 42 -> 16, EarleyBoyer 23 -> 7; TypeScript 246 -> 232,
     CodeLoad 15 -> 12, GBEmu nothing (70-90% full). Not counted: Rust
     code holding a raw cell address none of these record, which an
     evacuation stress mode would have to find.

   Octane after step 6 (seconds, peak RSS): Richards 1.86 s, 41 MB;
   DeltaBlue 1.09 s, 64 MB; Crypto 5.60 s, 49 MB; RayTrace 10.85 s,
   57 MB; EarleyBoyer 29.9 s, 140 MB; RegExp 18.5 s, 77 MB; Splay 4.14 s,
   657 MB; NavierStokes 7.92 s, 11 MB; pdfjs 2.61 s, 330 MB; GBEmu
   1.37 s, 115 MB; code-load 2.75 s, 512 MB; Box2D 1.73 s, 90 MB;
   TypeScript 4.34 s, 486 MB. The collector's share of wall time is under
   3% everywhere but Splay (19%). `bench/micro` runs 6.5% slower
   (geomean) than with no collector: barriers, safepoints and
   once-per-collection register clearing.
   - *Prefetching* (done): marked cells pass through an eight-entry ring
     between the stack and tracing, prefetched on entering it. Splay's
     minor tracing 626 ms -> 450 ms, its collection share 23% -> 19.5%
     (sixteen entries: no better). Splay stays under the 90% target: its
     minor collections mark 220,000 survivors each, the tree's new nodes.
     TypeScript's largest minor pauses are cards (50,000 dirty, 18 MB of
     old objects traced through them): the compiler writes young values
     into that many old objects.
   - *Microbenchmarks* for what remains (`bench/gc/`, timed by
     `scripts/gc-micro.sh`; seconds, peak RSS, live at full collections,
     collecting's share of the time, longest pause):

     | file | s | MB | live MiB | gc | max pause | shows |
     |---|---:|---:|---:|---:|---:|---|
     | survivors.js | 1.0 | 171 | 19 | 13% | 5.4 ms | minor collections trace their whole nursery |
     | cards.js | 3.9 | 779 | 261 | 28% | 26 ms | dirty cards scanned in full, 23-26 ms of each pause |
     | fragmentation.js | 4.3 | 777 | 168 | 24% | 23 ms | random deaths in a non-moving heap: 4.6x live |
     | splay.js | 3.7 | 471 | 172 | 19% | 17 ms | Splay: survivors, 2.7x live, a 12 ms final pause |

     Card scanning dominates the longest pauses in all but splay.js,
     whose final pause retraces about 670,000 cells. (Measured with their
     loops in the interpreter: `%` with a register divisor kept them out
     of the JIT. Compiled, survivors.js takes 0.39 s, 37% collecting;
     cards.js 1.47 s, 21%, its pauses 32 ms with five times the stores per
     nursery; splay.js 2.7 s, 22%; fragmentation.js 3.1 s, 22%.)
   - *Card references prefetched* (done): the references on dirty cards
     pass through a 32-entry ring, their metadata prefetched on entering
     it (old cells' references go all over the heap, each read a cache
     miss). cards.js's longest pause 26 ms -> 16 ms, its collection share
     28% -> 19%; fragmentation.js 24% -> 17%, 23 ms -> 15 ms (16 entries:
     19 ms; 64: no better than 32). Octane unchanged. Not kept: the same
     ring for what traced cells refer to (splay.js 18% -> 21%: a cell's
     references are mostly near it, their metadata in cache already),
     prefetching the dirty cards' own words a few cards ahead (no change),
     skipping
     references into blocks the nursery did not allocate in (the nursery
     fills holes in thousands of recycled blocks, so few are skipped),
     subtracting the sweep's holes from the headroom (fragmentation.js
     777 -> 695 MB, but half of Splay's runs 80 MB higher: cycles start
     only once the holes are used up, so the lead lands in new blocks),
     and 128-byte holes (cards.js 758 -> 576 MB, fragmentation.js 696 ->
     594 MB, but RayTrace and Splay 6-7% slower with no gain on Octane's
     memory).
   - *Card scanning on several threads* (done), with three changes,
     each measured on cards.js's longest pause (33 ms with its loop
     compiled, of which 25 ms scanning cards):
     cards of 128 bytes instead of 512 (a random store dirties a fourth
     as much old memory: 25 ms; 256 bytes: 29 ms); runs of dirty cards
     scanned as one range (the cell reaching into a run looked for once,
     and cells started on one card not traced again from the next); and
     the dirty runs (split to 64 cards) scanned by up to eight threads
     once there are 4,096 dirty cards, each claiming a cell by a
     compare-and-swap of its metadata byte, in minor, start and final
     pauses alike (`CLOISON_GC_THREADS`; the marker is paused then). Taking
     one run at a time from the shared counter did not scale (11.2 ->
     9.4 ms on four threads); 256 runs a take does: the card phase
     18.8 ms on one thread, 12 on two, 9 on four (eight no better on four
     performance cores). cards.js 33 ms -> 16-19 ms, collecting 20% ->
     12.5%; fragmentation.js 20% -> 16%; TypeScript's longest minor
     pause 16.6 -> 14.9 ms, major 16.3 -> 13.7; Splay's minor 10.9 ->
     6.2 ms. Peak RSS +3% on cards.js (the smaller cards' table and the
     threads' stacks). What is left of the card phase is marking: cards.js
     finds 440,000 young survivors through 480,000 references on 320,000
     cards per minor collection.
   - *Large arrays marked in slices* (done): the marker took up to 16 ms
     to stop for a pause when tracing a large array (fragmentation.js's
     table of 1.5 million slots is one cell, traced without a check), and
     the pause waited for it. An array of more than 1,024 values is now
     traced that many at a time, the rest left on the mark stack as a pair
     (the next slot, the cell's address with bit 0 set), and the stop
     check counts work by slots. fragmentation.js's longest pause
     19.8-26.1 ms -> 8.3-10.0 ms over five runs each; nothing else
     changes.
   - *Survivors traced on several threads* (done): a pause (minor, start
     or final) traces on one thread until it has traced 16,384 cells,
     then on up to `CLOISON_GC_THREADS` (`Marking::drain_parallel`): each
     from its own stack, claiming cells as card scanning does, handing
     half its stack to a shared queue whenever that is empty
     (from 16 cells: a tree traced depth first keeps a stack about as
     deep as the tree, so a threshold on the stack's size never fired on
     Splay's), done when all are out of work; an array's slices stay with
     the thread that has them. The switch is by work done: at 2,048 cells
     DeltaBlue's minor collections (2,900 cells) paid for threads,
     1.8% -> 2.7% of its time collecting. splay.js's minor trace phase
     5.99 ms -> 1.99 ms on four threads (8: 1.90); collecting 21% ->
     10.7%; survivors.js 38% -> 27%; Splay 19.6% -> 12.8% (4.23 s ->
     3.80 s), longest pause 10 -> 4.5 ms; TypeScript's longest pauses 15
     -> 8.4 ms; the rest of Octane unchanged.
   - *The log of Rust structures' cells* (done): a cell `Heap::note`
     logs is a cell's first granule, marked as one, not resolved as an
     interior pointer (`keep`'s addresses, which may be, have their own
     log), and the same cell noted twice in a row is logged once
     (prototype caches note their holder at every fill: TypeScript logged
     386,000 cells for 31,000 between two collections). TypeScript's
     roots 27 ms -> 3 ms over its collections, its pauses 91 -> 67 ms in
     all, its longest 11.6 -> 7.8 ms.
   - *Not kept: parked threads for pauses.* Spawning seven threads costs
     170 microseconds a phase; a pool of parked ones made card scanning
     17-28% faster but tracing 10-25% slower, even traced on spawned
     threads after cards scanned on parked ones, whether the parked ones
     kept to the collecting thread's L3 (Linux, `sched_setaffinity`),
     spread over all the host's cores or were left where the
     scheduler put them: pauses in all within 10% either way, by file.
   - *Empty blocks kept; blocks recycled for their room* (done). Every
     block a sweep emptied went back to the system (`madvise`) and was
     faulted in again within the cycle: Splay took 444,000 page faults a
     run, 17% of its cycles in the kernel. Up to the room's bytes of
     empty blocks now stay committed, taken before fresh ones (their
     memory zeroed then; a released block's is zero, only its metadata
     is cleared). And a minor collection recycles a block for the room
     `free_young` left in it, counted while clearing the `YOUNG` bits
     (runs of at least two zero metadata words), not for the bytes
     allocated there: most of Splay's young cells survive, and
     allocation scanned 1.0G granules a run (33M holes too small) to
     find its 32 MiB a cycle, 0.5G (13M) now. Splay 5.05 s -> 4.09 s
     (keeping blocks alone 4.38 s; counting room alone was slower, more
     blocks faulted in), peak RSS 587 -> 685 MB (614 MB keeping only the
     headroom's bytes: 4.40 s); its pauses' free phase 74 -> 92 ms.
     Others within noise, their peak RSS unchanged.

7. **Evacuation** (done, 2026-10-31 to 11-03, #16-#21). In stages, each
   with its check:
   - *Nothing unmovable at a collection*: arguments natives take from
     Rust lists are copied to the VM stack first
     (`interp::with_args_on_stack`); a handle scope or a native holding
     Rust copies of values raises `Vm::unmovable`, and a collection then
     moves nothing (`CLOISON_SIZES` prints `unmovable_fulls`: 0 on Octane
     and the 15 web apps).
   - *Slots, not values*: tracing visits reference slots, and the roots
     are enumerated as updatable slots (`Vm::each_root_slot`,
     `gc::Root`); `CLOISON_GC_SLOTS` checks that the slots reach every
     marked cell, and after an evacuation that none still refers to a
     moved one (`Vm::check_forwarded`).
   - *A moving stress mode*, `CLOISON_GC_EVACUATE=all` (`Vm::evacuate`):
     every movable cell moves at every full collection and the old copy
     is poisoned. Pinned: what the roots pin (native stack words, what
     Rust structures logged, what compiled code embeds), the global
     object and the intrinsics, prototypes compiled code or constructor
     tracking hold by address, what the VM's tables key by address, and
     byte buffers (typed views point into them). Collections hashed by
     address are rehashed rather than pinned (excalidraw's `Map` keys
     alone held 6,240 blocks). The lookup and megamorphic tables are
     emptied. Octane, the test suite and the web apps pass under it.
   - *Candidates and forwarding*: after a sweep, when the small blocks in
     use are over twice the bytes live in them, the sparsest under half
     full are candidates (`Vm::choose_candidates`, from what the sweep
     found, `Heap::swept_free`) if they would give back 32 MiB and a
     tenth of the blocks in use. The next marking records the slots into
     them from cells outside (`Candidates::note`), so a move updates the
     roots, the recorded slots and the moved cells, not the heap
     (TypeScript's update 673 -> 21-57 ms). A moved cell is forwarded in
     place: `FORWARDED` in its metadata, its new address in its second
     word.
   - *In the concurrent final pause* (`Vm::evacuate_from`): the start
     pause sets `EVAC` (0x08) on the candidates' old cells; the barrier's
     mask is `YOUNG | COLOR | EVAC`, an immediate in the stencils too, so
     a store of a candidate's cell into an old one dirties its card; the
     start pause, the minor collections of the cycle, their card scans,
     the marker and the final pause record the slots into the candidates
     they trace. The final pause moves the cells marked `EVAC` and not
     `PINNED` (0x10), up to 32 MiB, on the collector's threads (copies,
     recorded slots and moved cells updated in parallel: TypeScript's
     largest move 245 -> 109 ms). A move that would give back under
     8 MiB is skipped, and the next 1, 2, 4... cycles choose none
     (`Gc::fruitless`: CyberChef's candidates die before the final
     pause).
   - *Policy* (`gc::Policy`, every knob `CLOISON_GC_EVACUATE_*`): 10% of
     the blocks in use to give back, and no candidates within 500 ms of
     the last cycle's start (`gc::too_soon`), as V8's memory reducer
     compacts when allocation slows: Splay's cycles come a fifth of a
     second apart, and evacuating at each took 5% off its peak and added
     22% to its time; the web apps' come seconds apart.
     `CLOISON_GC_EVACUATE=0` turns it off.

   Measured on the web apps, peak RSS against no evacuation (the default
   concurrent collector, one run each, 2026-11-02): snap -24%,
   excalidraw -14%, echarts -14%, tiddlywiki -9%, mathjax -7%,
   TypeScript -5%, sheetjs -1%, the rest within their noise (sass and
   siyuan vary by ±10% run to run); the longest pauses up to 183 ms
   (sheetjs, 114 without). Octane doesn't evacuate (Splay's cycles are
   too close), and its instructions are level (within 0.5%). Evacuation's
   peak saving is bounded by the blocks left after a collection less
   twice the live bytes and the nursery: about 110-390 MiB on the web
   apps, about none on Splay, whose live set fills its blocks.

8. **Later.** The header diet (shape as a 32-bit ID: 16-byte headers,
   most objects in one or two granules fewer; headers are 32 bytes now,
   from 48), evacuating the nursery's survivors. (Ephemerons, also here
   once, came with `WeakMap` and `WeakSet`: "Weak references".)

## Risks

- **A missed root is a use after free.** `CLOISON_GC_STRESS` collects at
  every safepoint and overwrites freed cells, so a missed root crashes on
  first use; the test suite runs under it. The VM's references and the
  Rust structures are the manual part; the conservative scans cover the
  rest by construction.
- **A missed barrier is a use after free too**, found the same way. The
  barrier is one function in Rust and one macro in the stencils.
- **Conservative retention.** A stale native stack word can keep a dead
  cell (and what it reaches) alive for a cycle. Bounded by the stack's
  size; Whippet, JSC and Guile live with it.
- **Fragmentation.** Survivors pin their granules. Holes are granule-
  precise, so the waste is the survivors themselves and holes too small
  for the next allocation; `CLOISON_GC_STATS` reports free granules in
  partly used blocks so the cost is visible, and evacuation (step 7)
  moves the movable cells out of the sparsest blocks.
- **A missed slot is a dangling reference** once a cell moves.
  `CLOISON_GC_EVACUATE=all` moves everything it may at every full
  collection and poisons the old copies, and `CLOISON_GC_SLOTS` checks
  after each move that no slot still refers to a moved cell, and that no
  address held by address (the JIT's lowerings and code, the kept cells'
  owners, the address-keyed tables) is in one, that is, every cell
  that should have been pinned was; Octane, the
  test suite and the web apps run under both.
- **Concurrency bugs** are kept to the marker's reads of cells and
  writes of metadata; the verifier compares a concurrent mark with a
  stop-the-world one.

## Sources

[v8-2025]: https://wingolog.org/archives/2025/11/13/the-last-couple-years-in-v8s-garbage-collector
[v8-cm]: https://v8.dev/blog/concurrent-marking
[riptide]: https://webkit.org/blog/7122/introducing-riptide-webkits-retreating-wavefront-concurrent-garbage-collector/
[jsc-2022]: https://webkit.org/blog/12967/understanding-gc-in-jsc-from-scratch/
[lgc]: https://github.com/lua/lua/blob/master/lgc.c
[lua-ws18]: https://www.lua.org/wshop18/Ierusalimschy.pdf
[orinoco]: https://v8.dev/blog/trash-talk
[v8-pretenure]: https://wingolog.org/archives/2026/01/05/pre-tenuring-in-v8
[lilliput]: https://openjdk.org/jeps/519
[ruby-mmtk]: https://railsatscale.com/2025-09-16-reworking-memory-management-in-cruby/paper.pdf
[julia-mmtk]: https://www.steveblackburn.org/pubs/papers/julia-ismm-2025.pdf
[nofl]: https://wingolog.org/archives/2024/10/03/preliminary-notes-on-a-nofl-field-logging-barrier
[nursery-fail]: https://wingolog.org/archives/2025/01/13/an-annoying-failure-mode-of-copying-nurseries
[heapify]: https://doi.org/10.1145/3656389
[cpython-revert]: https://discuss.python.org/t/reverting-the-incremental-gc-in-python-3-14-and-3-15/107014
[greentea]: https://go.dev/blog/greenteagc
[immix]: https://www.steveblackburn.org/pubs/papers/immix-pldi-2008.pdf
[lxr]: https://www.steveblackburn.org/pubs/papers/prod-oopsla-2025.pdf
[self-tag]: https://arxiv.org/abs/2411.16544

Also read: V8's `src/heap` (`scavenger.cc`, `heap-write-barrier-inl.h`,
`slot-set.h`, `heap-controller.cc`, `concurrent-marking.cc`,
`reloc-info.h`, `pretenuring-handler.cc`), JSC's `heap/MarkedBlock.h`,
`FreeList.h`, `CellState.h`, `ConservativeRoots.cpp`, `Collector.cpp`,
`gc_thread.rs` and `concurrent.rs` of ckronos as a worked example of a
concurrent marker over a non-moving heap and of what its 27k lines paid
for; Lua 5.4.7 and 5.5.1 `lgc.c`; Whippet's FOSDEM 2025 slides; "The
evolution of Lua, continued" §4.4.
