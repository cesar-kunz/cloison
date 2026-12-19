# cloison in depth

The long companion of [the README](../README.md): how the engine works and why,
what it supports, how it is tested and built, and where it falls short.
Benchmark reports are in [docs/bench/](bench/).

The name: in cloisonné enamel, *cloisons* are thin metal walls that
make fixed cells, which are then filled with enamel. The JIT's stencils
are the same idea, fixed machine code with holes filled in for each
instruction.

## How it works

- **Values** are NaN-boxed into 64 bits with JavaScriptCore's encoding
  (`src/value.rs`): pointers as is, int32s under a tag, doubles offset by
  2^49.
- **The interpreter** (`src/interp.rs`) is a tail-calling dispatcher: all
  state lives in `preserve_none` arguments, so in registers, and each
  handler ends in `become` to the next. A second handler table encodes
  "the accumulator is an int32" so hot arithmetic skips type checks.
  Comparison-and-jump pairs, `Star r; Ldar s`, a statement's `r++`,
  `GetNamed` chains and 21 more hot pairs (`PAIRS` in `src/bytecode.rs`)
  are quickened into superinstructions.
- **Objects** (`src/object.rs`, `src/vm.rs`) have shapes in transition
  trees, in-object slots, inline caches that record field types and
  element kinds, and a global prototype epoch that invalidates cached
  prototype-chain loads. Closures use Lua-style upvalues.
- **Arrays** keep their elements dense until too few are present for the
  room they take (`src/far.rs`): then the dense prefix stays and the rest,
  with the length, moves to a hash table, so `a = []; a[2 ** 31] = 1`
  peaks at 4.5 MB of RSS, as an empty script does, and indices up to
  2^32 − 2 work; array methods skip what isn't there. The trade-off
  between speed and memory (how sparse, how much waste) was chosen by a
  sweep over nine workloads (`bench/sparse/`) and can be set at run time
  or when building (`CLOISON_ARRAY_DENSE_MIN`,
  `CLOISON_ARRAY_DENSE_BACK`, `CLOISON_ARRAY_WASTE`,
  `CLOISON_ARRAY_PREALLOC`, or `--array-density`).
- **The JIT** (`src/jit.rs`, `stencils/stencils.rs`, `build.rs`) is
  copy-and-patch: `build.rs` compiles the stencils into an ELF object,
  extracts each one's machine code and relocations, and the JIT copies
  one stencil per bytecode instruction and patches the holes. On top of
  that:
  - forward type inference over `I32 < F64 < Any`, with int32 arithmetic
    that side-exits on overflow and widens, sums read only through
    ToInt32 that wrap instead, and `r += x` on an int32 slot in place;
  - VM registers kept in machine registers for a whole region, as
    unboxed int32s or doubles (6 GPR slots on x86-64, 12 on arm64, 7 FP
    slots on both);
  - fused stencils for common sequences (`i += k; if (i < n)` is four
    instructions), and immediates folded into instructions through
    `asm goto`;
  - tiering from the interpreter by on-stack replacement at loop back
    edges, with a version cache keyed by the live values' types;
  - inline caches, polymorphic calls, inlining with a budget, scalar
    replacement of inlined constructors, direct calls between compiled
    functions, guards and constant loads hoisted out of loops, field
    loads reused across joins, and jumps on a known boolean threaded
    past its test;
  - a function's compilations are capped by its size (`max_compiles`),
    not counting those that repeat an earlier one's code after its
    epochs moved (`note_repeat`), with a few more, further and further
    apart, for one still hot once out of them (`regrant`), and so are
    the type-keyed versions of an entry before it compiles for any
    types (`max_versions`: 4 under 400 instructions, 2 under 1,600,
    then 1);
  - register fields are patched while copying, so a stencil's per-slot
    variants are one template (on x86-64, one per REX class): x86-64's
    3,969 stencils (174 KB of code) are 1,656 table entries (84 KB),
    each template checked byte for byte against LLVM's own compile of
    every variant it stands for.

- **Numbers print and compute as in V8.** `Math`'s transcendental
  functions (`src/math.rs`) are a port of fdlibm, which V8 ships, rather
  than the platform's `libm`, whose last bits differ between systems
  (Apple's `tan(1)` against glibc's): `sin`, `cos`, `tan`, `asin`,
  `acos`, `atan`, `atan2`, `exp` and `log` are bit for bit Node's
  on x86-64, checked on 57,000 inputs over every reduction path, and so
  are `cbrt`, `cosh`, `sinh`, `tanh`, `acosh`, `asinh`, `atanh`,
  `expm1`, `log1p`, `log2` and `log10` (FreeBSD's `cbrt` and `log2`,
  V8's `cosh` and `sinh`), on 57,000 inputs each. Node's
  arm64 builds let the C++ compiler fuse multiply-adds in the same code,
  so about 0.5% of their results differ by one ulp; the tests' expected
  values come from x86-64. `pow` is the exception: fdlibm's has the last
  bit wrong on one input in ten (`Math.pow(2, -0.5)` isn't
  `Math.SQRT1_2`) and V8 has left it for the platform's, so cloison's is
  a port of Arm Optimized Routines' instead, which glibc and musl use
  too; it differs from today's V8 on Linux by one ulp on about one
  input in a thousand. Number to string picks the closest of the
  shortest round-tripping digit strings, ties to even, as ECMA-262 says
  and Rust's own formatting doesn't; checked on 22,000 doubles against
  Node.

## Design choices

- **Bytecode is the only IR.** The JIT compiles straight from the
  interpreter's bytecode, with types inferred over it; there is no SSA or
  sea-of-nodes graph to build, keep consistent or debug.
- **LLVM writes the machine code, ahead of time.** Copy-and-patch
  stencils are Rust compiled by LLVM at build time, so the JIT gets an
  optimizing backend's instruction selection without carrying one.
- **The interpreter is a tier worth having.** Tail-calling handlers with
  state in registers and an int32 handler table keep it near V8's
  Ignition, so code the JIT skips still runs well.
- **Speculate cheaply, exit freely.** Compiled code assumes the types
  and shapes it saw and side-exits to the interpreter when wrong, into
  the VM frames it keeps up to date (an inlined call's frame and a
  scalar-replaced object are materialized at the exit); tier-up is by
  on-stack replacement at loop back edges.
- **Features land in the interpreter first.** Compiled code exits to
  the interpreter at an instruction the JIT doesn't know (generators'
  and async functions' loops tier up, and leave at each `yield` and
  `await`), so new language features (classes, destructuring,
  generators, async functions) cost the JIT nothing and can't slow hot
  ES5 code.
- **A mostly non-moving collector.** Conservative native roots let
  runtime Rust hold raw pointers without handles everywhere; a nursery,
  card marking and concurrent old-generation marking are built on top,
  and only the cells nothing pins move out of fragmented blocks
  (`docs/gc.md`).
- **Bit-for-bit V8 numerics.** fdlibm `Math` and shortest round-trip
  number printing make results match Node exactly (but for `pow`, see
  above), which makes differential testing against Node possible.
- **Measured, not assumed.** Every change is checked against Octane and
  the microbenchmarks, and its commit message records what it measured;
  code size (`bench/sizes.tsv`), Octane's memory (`bench/octane-memory.tsv`)
  and its code sizes (`bench/octane-sizes.tsv`) are tracked per commit.
- **Small and self-contained.** One Rust crate whose only runtime
  dependency is `libc` (ICU4X too with the optional `intl` feature;
  `build.rs` reads the stencils with `object` and decodes them with
  `iced-x86`); one static binary, no data files.

## Standards support

test262 at b0d6185, every test under `built-ins`, `language` and
`annexB` (not `intl402` or `staging`), run as its `INTERPRETING.md`
says: in both strict and sloppy mode unless flagged, negative tests in
their phase, async tests to completion, module tests as modules (the
harness a script run first: `cloison --prelude harness.js --module test.js`).
A test counts toward the latest edition of its features; an
untagged test counts as ES5 (`scripts/test262-editions.py`):

| edition | passed | tests | ratio |
|---|---:|---:|---:|
| ES5 (untagged) | 17,083 | 17,084 | 99.9% |
| ES2015 | 9,197 | 9,197 | 100.0% |
| ES2016 | 101 | 101 | 100.0% |
| ES2017 | 741 | 741 | 100.0% |
| ES2018 | 4,735 | 4,825 | 98.1% |
| ES2019 | 161 | 161 | 100.0% |
| ES2020 | 2,020 | 2,020 | 100.0% |
| ES2021 | 633 | 633 | 100.0% |
| ES2022 | 5,476 | 5,476 | 100.0% |
| ES2023 | 284 | 284 | 100.0% |
| ES2024 | 843 | 843 | 100.0% |
| ES2025 | 1,016 | 1,016 | 100.0% |
| ES2026 | 753 | 753 | 100.0% |
| Stage 3 proposals | 5,681 | 5,681 | 100.0% |
| **all** | **48,724** | **48,815** | **99.8%** |

ES2018's 90 failures are property escapes' tests of code points
Unicode 18 assigns: cloison's tables are Unicode 18's, this test262's
Unicode 17's (with tables made from Unicode 17, `built-ins/RegExp` all
passes). The ES5 one, `block-decl-func-skip-arguments.js`, predates the
spec: SpiderMonkey, JavaScriptCore and V8 fail it too.

Where the main engines don't follow the spec, cloison follows it, unless
the spec costs much and no engine does it: then it behaves like them, with
an option for test262: `--strict-global-check` and `--tail-calls`, which
the test262 scripts pass, as `--is-html-dda` (test262's `$262.IsHTMLDDA`,
`document.all`'s Annex B semantics). See
[engines-vs-spec.md](engines-vs-spec.md).

The `Atomics` tests that need several agents run them as test262's
`$262.agent` has them: each agent a thread with a VM of its own, sharing
`SharedArrayBuffer`s' memory with the main one (`CanBlockIsFalse` tests
run with `cloison --no-block`).

Temporal has the ISO 8601 calendar alone (as without ECMA-402), and
takes named time zones from the system's database (`TZDIR`, else
`/usr/share/zoneinfo`).

`Intl` (ECMA-402) is an optional feature, `cargo build --features intl`:
`Intl.Collator` and `Intl.Segmenter` so far, on ICU4X, its locale data
(English) a file read at runtime (`CLOISON_INTL_DATA`). See
[docs/intl.md](intl.md). `String.prototype.normalize` has all four forms
without it, from tables generated from Unicode 18
(`scripts/unicode-norm.py`).

Realms (`ShadowRealm`, `$262.createRealm`) share the one heap: each
has its own global object and intrinsics, which a call of another
realm's function swaps in for the call (`src/realm.rs`). Until a second
realm is made every realm test holds, the only realm being the current
one. After it, the interpreter's frame entries compare the callee's realm
with the current one, and a tail call into another realm is refused one
step earlier. Compiled code is entered in its own realm alone, and calls
or inlines functions of that realm alone, which is decided where it is
compiled and again for a call site bound afterwards. A call into another
realm runs its frame there, interpreted or compiled, with the realms
swapped around it.

Beyond the failures explained above, none is known in test262's main
suite: the early errors, Unicode's identifier tables and private names
in a direct `eval` that were missing are all in.

## Embedding

The crate is a library too (`cloison::vm`). A run returns a `Local`, the
value as the host may hold it: valid until the VM's next run or next
operation that may run JavaScript, and refused (a panic) after that, or
by another VM. A value kept longer is a `Global`, a root the collector
keeps and updates.

```rust
use cloison::vm::{Global, Vm, display};

let mut vm = Vm::new();
let o = vm.run(&cloison::js::compile("({k: 'v'.repeat(3)})").unwrap()).unwrap();
let o = Global::new(&vm, o);
vm.run(&cloison::js::compile("for (var i = 0; i < 1e6; i++) var x = {i: [i]};").unwrap()).unwrap();
let k = vm.intern("k");
assert_eq!(display(o.local().get(&mut vm, k).unwrap(), &vm), "vvv");
```

The operations are `Local`'s (`get`, `set`, `get_keyed`, `call_other`,
`to_number`, `string_units`, ...); see its documentation for the rule
and what enforces it. `get` and `set` take an `Atom`, a name, and a name
that spells a canonical array index (`"0"`, not `"01"`, `"-1"`, `" 1"`,
`"1e1"` or `"4294967295"`) reaches the element that `get_keyed` and
`set_keyed` reach with the same key: the two doors answer alike on an
array, a typed array, a string object, a proxy and a plain object with
an integer-named property.

For several values used together across runs and operations, a handle
scope (`cloison::handles`) roots each one it hands out until the scope
ends. A `ScopedLocal<'s>` carries the scope's lifetime, `'s`, so the
compiler rejects one that leaves its scope or reaches another scope:

```rust
let make = cloison::js::compile("({answer: 41})").unwrap();
let churn = cloison::js::compile("for (var i = 0; i < 1e5; i++) var x = {i: [i]};").unwrap();
let n = vm.with_handles(|s| {
    let object = s.run(&make).map_err(|e| s.owned_error(e))?;
    let key = s.string("answer").map_err(|e| s.owned_error(e))?;
    s.run(&churn).map_err(|e| s.owned_error(e))?;
    let answer = s.get_keyed(object, key).map_err(|e| s.owned_error(e))?;
    s.to_number(answer).map_err(|e| s.owned_error(e))
});
```

Which to use:

- a `Local` for a value used at once: no root, one compare per use;
- a scope for the values of a sequence of operations: one slot each,
  kept until the scope ends, so a loop opens a scope per round
  (`s.scope(|inner, up| ...)`, `up.lift(v)` for the outer values);
- a `Global` to keep a value past the scope (`s.persist(v)`,
  `s.local(&g)`).

A thrown value is a `ScopedLocal` too (`e.thrown()`). A function of the
host's is registered with `s.host_function(name, nparams, f)`, where `f`
is a `cx::HostFn`: it is called with a context and its call
(`HostCall`'s receiver, arguments and callee, as `Local`s of the frame),
opens its own scopes on that context, and may call back into JavaScript,
which may call it again.

A host that binds things of its own to JavaScript puts them on its
objects. `s.host_object(data)` makes an object carrying one payload of
the host's -- a plain object to JavaScript, of `Object.prototype` until
the host gives it one of its own (`s.set_prototype(o, proto)`) to carry
its methods -- and `s.host_data::<T>(o)` reads the payload back. A host
function may carry one too (`s.host_function_with(name, nparams, f,
data)`), which is how a callback, a bare `fn` with no environment of its
own, finds its state: through the function it was called as
(`call.callee()`), so one callback may stand behind many functions that
differ only in their data.

```rust
use std::rc::Rc;

struct Node { tag: String }

vm.with_handles(|s| {
    let node = s.host_object(Rc::new(Node { tag: "div".into() }));
    assert_eq!(s.host_data::<Node>(node).unwrap().tag, "div");
});
```

The payload is handed over, and handed back, as an `Rc`, never as a
borrow: nothing borrowed from the VM leaves a scope's method, and a
reference into the payload would be one across whatever JavaScript the
host runs next. What the host wants to change in it, it puts in a `Cell`
or a `RefCell`, as in anything else an `Rc` holds.

Embedders with many host object kinds can register immutable per-VM
classes with `s.register_class(cx::HostClassSpec { ... })` (`cx::HostClass`)
and instantiate them with `s.new_host_object(&cls, data)` or
`s.new_host_object_with_proto(&cls, data, proto)` (or install a class as
a new realm's global object with `s.create_realm_with_host_global(&cls, data)`).
A `HostClass` bundles a class identity checked in O(1) via
`s.host_class_is(o, &cls)` / `s.host_data_of_class::<T>(o, &cls)` (and
`FinalizeHandle::host_class_is` in finalizers), traced slot count,
finalizer, prototype policy (`cx::ProtoPolicy`), optional Rust-side
ECMAScript exotic internal-method traps (`cx::HostTraps`:
`get_own_property`, `define_own_property`, `delete`, `own_keys`, `has`,
`get`, `set`, `get_prototype`, `set_prototype`, `is_extensible`,
`prevent_extensions`, `is_array`, `call`, `construct`), lazy-property `resolve` / `enumerate`
hooks, and trap ordering (`cx::TrapOrder::TrapsFirst` or
`cx::TrapOrder::PrototypeFirst`). Exotic behaviour is tracked per shape
(`Shape::exotic`) rather than through the global JavaScript `Proxy`
flags, so creating exotic host objects or lazy-resolve globals leaves
inline caches, megamorphic caches, and compiled code on plain objects,
arrays, and ordinary host objects untouched.

A host object may also register an owner-thread finalizer with
`s.host_object_with_finalizer(data, slots, finalize)` (`cx::HostFinalizer`),
which runs once when a full collection finds the wrapper dead (after
weak references are cleared and before storage is reused) and on
`Vm::drop` for any still live. Unlike the payload's `Drop`, the
finalizer runs when the JavaScript wrapper dies even if the host still
holds an `Rc` clone of the payload, and receives a `cx::FinalizeCx` and
`cx::FinalizeHandle` that let it inspect the dead payload and inspect or
clear host slots on live `Global`s of the same VM without allocating,
resurrecting the dead cell, or running JavaScript. Without a finalizer
hook, the engine simply drops its `Rc` to the payload at the same point,
running `Drop` if no other clone exists. A host function's data lives as
long as the function's code, which outlives the function object by two
collections (and longer where the JIT or another object holds that
code), so the same no-allocation / no-script rule applies to its `Drop`.

Because a host object's cell is small even when its Rust payload owns
megabytes of off-heap buffers, the host can report those bytes so they
pace full collections: `s.add_host_external_bytes(o, bytes)`,
`s.remove_host_external_bytes(o, bytes)`, and
`s.set_host_external_bytes(o, bytes)` (with `s.host_external_bytes(o)`
to read them back) attach off-heap memory directly to a host object and
credit it back automatically when that object is collected. For
unattached off-heap memory, `s.adjust_external_bytes(delta)` /
`vm.adjust_external_bytes(delta)` adjusts a VM-wide counter (clamped at
zero), and `s.external_bytes()` / `vm.external_bytes()` reports the
current live total. Crossing the threshold triggers a full collection
even when no JavaScript is allocating, and `s.collect_garbage()` /
`vm.collect_garbage()` triggers one explicitly. The host is responsible
for supplying honest counts: inaccurate reporting can distort collection
pacing in either direction (underreporting delays collection, and
overreporting live memory raises the geometric threshold for subsequent
garbage), though it cannot compromise memory safety. Operations that may
collect (`add_host_external_bytes`, `set_host_external_bytes`,
`adjust_external_bytes`, `collect_garbage`) invalidate unrooted `Local`s.

An embedder can interrupt or stop a running script from another thread
through `vm.interrupt_handle()` (`vm::InterruptHandle`, which is
`Send + Sync + Clone`, holds only an atomic word, and is harmless to use
after the `Vm` is dropped). `handle.request(vm::interrupt::INTERRUPT)`
asks the owner thread to run the callback installed with
`vm.set_interrupt_callback` (return `true` to continue, `false` to
terminate; without a callback, a soft interrupt terminates too;
`vm.clear_interrupt_callback` removes it). `handle.terminate()` (or
`vm::interrupt::TERMINATE`) requests uncatchable termination.
`handle.clear()` / `vm.clear_interrupt()` clears any pending request
bits that have not yet been observed by the VM thread (non-executing
host operations such as `s.object()`, `s.string()`, and plain property
reads do not poll pending interrupt bits). Both the interpreter (at
loop back-edge budgets and tail calls) and compiled code (at calls and
call-free loop back edges), as well as JavaScript/job execution entries,
blocking waits (`Atomics.wait`, `$262.agent.sleep`,
`$262.agent.broadcast`, and async-waiter idling, which wake every 10 ms
to poll), and promise job draining, poll
the interrupt word. Native loops with no JavaScript back edge (such as
regular-expression backtracking or large built-ins) are not interruptible
mid-operation. Termination unwinds both interpreted and compiled frames
without entering outer `catch` handlers, cannot be swallowed across
native-call boundaries, does not convert into a rejected promise, leaves
no pending JavaScript exception (`Error::is_terminated()` /
`ScopedError::is_terminated()`, `thrown()` is `None`), stops pending
promise jobs, and still runs `finally` and `Symbol.dispose` cleanups
(where normal `try`/`catch` and built-in calls inside cleanup code work,
while control flow such as `return`, `break`, `continue`, `yield`,
`await`, or uncaught throws out of cleanup cannot cancel termination,
and a second `terminate()` request stops cleanup itself).
`vm.terminated()` stays true by default for subsequent JavaScript
execution and host operations, while teardown operations
(`collect_garbage`, `with_handles` host-data/slot inspection, dropping
`Global`s, and `Vm::drop` finalization) remain usable; an embedder that
wishes to reuse a terminated VM between runs can opt in with
`vm.clear_termination()` (or `s.clear_termination()`), which fails if
the VM is poisoned or if JavaScript or job execution is still active.

What a payload must not hold is a `Global` of a function that captures
the payload's own object: the slot roots the function, the function
captures the object, and the object keeps the payload, so the three keep
each other for good. Such a reference goes in a slot of the object
instead. `s.host_object_with_slots(data, n)` gives an object `n` slots
of its own for values of JavaScript's, read and written with
`s.host_slot(o, i)` and `s.set_host_slot(o, i, v)` and counted by
`s.host_slots(o)`; JavaScript sees no property for them. They are the
host's second kind of reference into the heap: a `Global` is a root,
kept whatever else reaches it, which is what a reference the host itself
owns should be, while a slot is traced from the object holding it, kept
while that object is reachable and dying with it. So the listener closing
over the very node whose wrapper holds it — the commonest shape a
binding layer has — is collected when it is in a slot, and kept for good
when it is a `Global` in the payload.

```rust
vm.with_handles(|s| {
    let node = s.host_object_with_slots(Rc::new(Node { tag: "div".into() }), 1);
    let listener = s.run(&cloison::js::compile("(function () { return 1 })").unwrap()).unwrap();
    s.set_host_slot(node, 0, listener);
});
```

Under the scopes is the raw context (`cloison::cx`), for a host the VM
calls back into: a `RawCx` is the VM behind an `UnsafeCell`, held as
`&RawCx` and never as `&mut`, so a callback reached while an operation
is already running can open its own scope (`cx.scope(|s| ...)`) and
reenter. `Vm::enter_raw` is the way in from an owned VM, and
`Vm::with_handles` is that plus a scope. The contract is that no
`&mut Vm` is live across a call into the VM: a reference is derived for
one operation and dropped. A context is handed down, never fetched from
the VM running on the thread, so this layer adds no second root to the
one the engine's own frames hold -- it does not make every reference to
a running VM descend from the context the host was handed, since the
engine's own root is in play as soon as a callback runs JavaScript (see
`src/cx.rs` for what that root is and where it is tracked). And nothing
borrowed from the VM leaves a scope's method, which is why a scope's
`string_units` copies where `Local`'s borrows.

The engine's own rooting types, its natives' (`Fresh`, `Scope`,
`Handle`: [gc-branding.md](gc-branding.md)), aren't the host's: they
take raw values, which only the engine's code can vouch for (a cell of
this VM, still alive), so they are private to the crate.

### Host-controlled jobs

`Vm::set_job_policy(JobPolicy::HostControlled)` leaves promise reactions and
host jobs queued after scripts, calls and module evaluation; `job_policy` reads
the current policy. The default, `JobPolicy::Automatic`, retains standalone
checkpoints. Changing policy does not itself execute jobs.

`enqueue_host_job` appends a callable, invoked with no arguments, to the same
FIFO queue as promise jobs. `jobs_pending` inspects that queue and any ready
`Atomics.waitAsync` waiters (notified or timed out). `dequeue_job` transfers
one job into a `JobToken` without executing it (polling any ready
`Atomics.waitAsync` waiters into the queue first), returning `None` when empty,
poisoned, or while JavaScript or another checkpoint is running; the token owns
movable persistent roots and may survive intervening runs and collections.
Dropping a token abandons the job, so any promise waiting on it never settles.
`run_job` runs exactly that job in its recorded realm (`GetFunctionRealm` of
the handler, `then`, or host callback, falling back to the enqueue realm); jobs
it adds stay queued. If execution is refused before running the job (another
VM's token, a poisoned VM, or a call during JavaScript or another checkpoint),
`RunJobError::Refused` returns the unconsumed token alongside the error; if the
job runs and throws, `RunJobError::Failed` carries the error and consumes the
token. `run_next_job` returns `Ok(false)` for an empty queue, `Ok(true)` for
success, or an error from execution. `checkpoint` runs until the queue and any
ready `Atomics.waitAsync` waiters are drained or a job fails, without waiting
for external events. The remaining jobs survive a failure. These operations are
also available on `HandleScope`, with scoped exceptions.

A host holding the engine's jobs and its own in one order has to ask a queued
job what it is, which five further operations answer.
`JobToken::is_engine_job` distinguishes a promise reaction or a
`PromiseResolveThenableJob` from a job the host enqueued. `job_promise` names
the object the job will settle -- a reaction's or a thenable job's capability
promise, and `None` for a host job or for an `await`'s reaction, which resumes
a coroutine and settles nothing; it is any object, not necessarily a promise,
because a `Symbol.species` constructor may return an ordinary one. `job_realm`
and `job_global` report where the job will run, which is its callable's realm
and not the realm that enqueued it. `job_incumbent_global` reports what
`set_job_host` was asked for when the job's callback was made: a `JobHost`
answers `incumbent_global` with a `Global` it already holds, and is asked where
`then` or `await` creates a reaction and where any other job is queued, so a
reaction carries the incumbent of the `then` that made it rather than of
whatever later resolved the promise. The hook is handed no `Vm` and may not run
JavaScript or allocate; a `Local` it makes with `Global::local` dies when it
returns, as one made in any other callback does. The two queries that read a
token's words answer `None` on a poisoned VM, whose references a failed
collection may have left half updated.

Explicit checkpoints and `dequeue_job` are guarded while JavaScript or another
checkpoint is running; `jobs_pending` and `enqueue_host_job` remain usable
inside callbacks (returning `false` / an error on a poisoned VM). Tokens are
thread-bound and cannot be cloned. Outstanding tokens are not included in
`jobs_pending`; the host owns their scheduling and cancellation. A token may be
dropped after its VM. Host-controlled module evaluation can return while
top-level await is still pending; this scheduling API does not provide the
asynchronous module-completion interface.

## Testing

The differential tests run each program in four engine configurations
(the interpreter alone, and tiered up after 1, 2 and 1,000 loop back
edges) and the results must agree: the JavaScript tests (the scripts of
`tests/scripts/`, each with its expected result in a leading comment, and
`tests/js.rs` for those that use the embedding API; both verify the heap
after each run), the bytecode ones
(`tests/objects.rs`), the programs of `bench/micro/` and of
`tests/octane/`, which carry Node's value as the reference
(`tests/interp.rs` tests the interpreter alone). Several tests are
mutation checks that fail when a specific conversion or undo piece is
removed.

GitHub Actions runs, for every pull request and push to master
(`.github/workflows/ci.yml`), the tests on x86-64 (also with `gc-check`,
and with debug assertions), the scripts with Rust's native roots
dropped and a collection at every safepoint, the GC hazard analysis,
`cargo fmt --check`, the unsafe, `take` and `// gc:` field checks, and
`cargo clippy --all-targets -- -D warnings` (also with `intl`); and
nightly the tests on arm64 and with the `intl` feature, the scripts with
every collection moving and in every tier, and test262 against the
failures known (`nightly.yml`, also run by hand from the Actions tab).

```sh
cargo test --release
node bench/run.mjs --engine target/release/cloison        # every micro against `expect`
cargo test --release --target aarch64-unknown-linux-musl   # arm64 under qemu-aarch64
scripts/tsan.sh                                            # under ThreadSanitizer
```

Scripts that test and check, in `scripts/`:

- `test262-editions.py [FILTER]`: runs test262 (a checkout in
  `test262/`) and writes the table above (`editions.tsv`) and the
  failures (`fails-all.txt`) in the current directory; `--intl402` and
  `--staging` add those folders (`--only` runs them alone), `--cloison
  PATH` runs another build, `FILTER` keeps the paths that contain it.
- `test262-check.py KNOWN FAILS`: compares a run's failures with those
  known (`tests/test262-known-fails.txt`, which names the test262
  commit), and fails on a new one; `--update` rewrites `KNOWN`.
- `tsan.sh`: runs tests (the unit tests, `tests/heaps.rs` and
  `tests/js.rs` and `tests/scripts/` by default, or cargo test's
  arguments) under ThreadSanitizer on x86-64 Linux, with `-Zbuild-std`
  (`rustup component add rust-src`). It finds races between the mutator,
  the concurrent marker and agents in the Rust code, not in compiled code
  or asm, which TSan doesn't see (the JIT is off but where a test sets
  the tier, as the JavaScript tests do). `CYCLES=1` adds
  `CLOISON_GC_CYCLES`. Such a build moves the heap's reservation and side
  tables below 2 TiB, out of TSan's shadow memory, with room for 128
  heaps of 8 GiB (`cloison_tsan` in `build.rs`); `scripts/tsan.supp`
  lists the reports known benign, each with why.
- `evacuation-stress.py [SCRIPT…]`: runs `tests/scripts/` through the
  CLI, compiled and interpreted, with every collection full and moving
  and one at every safepoint (nightly); `--bin`, `--jobs`, `--limit`
  (seconds, 120).
- `tier-diff.py [PATH…]`: runs `tests/scripts/`, `tests/octane/` and
  `bench/micro/` (or the paths given) in every tier, each a process, and
  reports where outputs differ (nightly); `--test262[=FILTER]` runs
  test262's script tests too; `--bin`, `--jobs`, `--limit` (seconds, 60).
- `gc-hazards.sh`: the GC hazard analysis (CI; see
  [gc-hazards.md](gc-hazards.md)); `--update` rewrites its baseline,
  `GC_HAZARDS_FEATURES` sets cargo features, `GC_HAZARDS_TARGET` the
  target directory.
- `unsafe-count.py`: lines with `unsafe` per file against
  `scripts/unsafe-baseline.txt` (CI); `--update` writes the counts.
- `safe-api.py`: every safe function code outside the crate can call
  (through a public path, or a type a public field or signature names)
  that has an `unsafe` block or takes a raw pointer is in
  `scripts/safe-api-baseline.txt` with why it is sound for any input
  (CI; from rustdoc's JSON); `--update` adds the new ones, reason TODO.
- `brand-takes.py`: every raw value taken out of a branded result and
  bound to a name has its `// take:` reason (CI; see
  [gc-branding.md](gc-branding.md)).
- `gc-fields.py`: every `Vm` field that keeps an address says how it
  stays valid, on a `// gc:` line (CI; see [gc.md](gc.md)); `--list`
  prints them.

### What the build checks

Some rules are checked by compiling, so there is nothing to run and no
way to forget: a violation fails the build on every machine. The
stencils' checks run for whichever target is being built, so a rule only
one target's code can break is checked when that target is built:
x86-64 on every pull request, arm64 nightly.

Of the stencils, as `build.rs` compiles them:

- **Their machine code**, decoded and checked by `build/verify.rs`
  (`iced-x86` on x86-64, a small decoder of the forms LLVM emits on
  arm64) for what the JIT assumes when it copies and patches it: the code
  decodes exactly to its end -- on x86-64, where a byte string may fail
  to decode at all; on arm64 every 32-bit word is some instruction, so
  there only the length is in question; each relocation patches one
  instruction's field; local branches land on an instruction; no
  PC-relative reference without a relocation, because the JIT copies code
  and not data; no call
  through a register, so a stencil reaches Rust only through a
  `cloison_rt_*` symbol (the regexp stencils, which call no runtime
  function, are exempt by name); and an exit leaves before the stencil has
  changed anything, with the stores that may precede one named in
  `STORES_BEFORE_EXIT`, by stencil and offset or, for the `array_push`
  family, by a pattern over the name.
- **The words the concurrent marker follows.** A store that can be shown
  to write an object's `shape`, `props`, `elems` or `code`
  (`MARKER_WORDS`) writes it with one naturally-aligned 64-bit store,
  never in pieces nor as part of a wider one: the marker reads such a
  word once and follows it, so half of an old value and half of a new
  one is a pointer to nothing. (Those four are what it follows as
  pointers. It reads the class byte and the in-object capacity beside
  them too, which never change once a cell is allocated.) Two families
  fill the header of a cell they have just bump-allocated, before
  anything names it, and say so in `PARTIAL_MARKER_WORDS`.
  `src/layout.rs` asserts the four offsets the check assumes, so moving
  a field without moving the check fails too.

  What it can be shown of is worth stating plainly, because the
  exclusions are not a corner. The check decodes each store's width and
  its displacement from a base register, and follows what that register
  holds -- `add`, `sub` and `lea` of a constant, forwards over the
  stencil's flow to a fixed point -- so that a pointer held as
  `cell + 40` is seen at 40 rather than at 0. It says nothing about
  three kinds: a store at a computed index, which addresses elements,
  slots, string units or the heap's side tables rather than a header
  word; a store through a register that never holds a cell (the native
  stack, `regs`, `ctx`); and a narrow store through a register two paths
  disagree about, which is what a pointer walked along a loop is. Nor is
  "can be shown" a proof in the strong sense: a register the analysis
  does not follow is read as holding the cell itself, so what is shown of
  a narrow store is that the displacement its instruction carries misses
  the four words.

  What that leaves, measured, each store counted once and in the order
  `StoreAt::torn_word` asks the questions -- indexed, then stack-relative,
  then whole and aligned, then whether the base was followed at all:

  | | x86-64 | arm64 |
  | --- | --- | --- |
  | indexed, so excluded | 1555 | 2445 |
  | stack-relative, so excluded | 1363 | 1004 |
  | whole aligned 64-bit, so sound | 629 | 1361 |
  | base not followed, left alone | 0 | 26 |
  | narrow, judged and cleared | 119 | 299 |
  | reported | 0 | 0 |

  The whole aligned ones are the positive result: break one into halves
  and the build fails (154 violations when `set_shape`'s store is made
  two 32-bit ones). The indexed exclusion is the largest by far, and it
  is an assumption -- that an indexed address is an element, a slot or a
  side table and never a header word -- not a proof. The order matters to
  the figures: a stack-relative store that is also whole and aligned
  counts here as stack-relative, so these numbers are not comparable with
  ones taken in another order. What the analysis follows is
  every way a stencil derives a pointer from another by a constant:
  `lea`, `add` and `sub` of an immediate, a full-width register copy
  (`mov r64, r64`, and on arm64 `mov xD, xS`, which is `orr xD, xzr,
  xS`), and arm64's pre- and post-indexed writeback, which leaves
  `base + imm` in the base. The following carries its weight: turn it off
  on arm64 and the build fails with 26 reports, two in each of
  `add_g0__slow` through `add_g11__slow` and `add_m__slow` -- the inlined
  `concat_short`, which walks a cell to an offset past the header. The
  copies and the writebacks cost no report today; they are followed so
  that a register allocator's choice cannot quietly turn one of those 26
  into a miss.

  What happens where the decoder does not know is the other half, and it
  is what keeps the list above from having to be complete. A register
  stands for itself at displacement 0 only where an instruction gives it
  a *fresh* value: one loaded from memory other than the native stack, a
  constant, or a callee's return. That is the premise the whole check
  rests on -- such a register may hold a cell's own address, and then a
  store's displacement from it is the header offset -- and what makes it
  a premise and not a guess is that none of those ways carries in a
  pointer the stencil had walked to. A `Value` out of the register file
  or a cell's slot is a cell's own address or no pointer at all.

  The two other answers hold no value, and a narrow store through either
  is counted rather than judged. One is a register computed from another
  by something the list above does not follow -- `add x1, x0, x2`, an
  `orr`, a 32-bit form that zeroes the upper half, an address `lea` with
  an index, or a value reloaded off the stack pointer, which is where a
  stencil spills the interior pointers it walks to. Any of those may
  point into the middle of a cell, so a displacement from it says
  nothing about which word a store writes. The other, on arm64 only, is
  a register the decoder cannot vouch for: the low five bits of an
  instruction outside the two data-processing groups and the loads and
  stores, which are `Rd` in those and an FP register, an immediate or a
  register being read in the others.

  So a mistake has to be of a particular kind to matter: claiming a
  fresh value for a register that still holds what the stencil walked it
  to, or missing a write and leaving a stale value. Recording one write
  too many, or no answer where the decoder is unsure, costs a store off
  the judged list and nothing else. x86-64 does not escape the question:
  iced-x86 reports which registers an instruction writes, not what value
  they are given, so the same three answers are read off the mnemonic
  there -- a load that is not off `rsp` and a `mov` of an immediate give
  a fresh value, and everything else that is not followed gives none.

  That the arm64 decoder reads destinations right is measured, not
  assumed: `scripts/arm64-decoder-audit.py` dumps what it claims for
  every instruction of every stencil (the build writes the dump when
  `CLOISON_DECODER_DUMP` is set) and diffs it against llvm-mc. Over
  116,374 instructions, 5,871 distinct encodings, the two agree exactly:
  no register written that the decoder misses, and none called a fresh
  value that the instruction does not write. The diff found one bug on
  its first run -- a store was taken to write the register it stores
  from, which claimed a fresh value in 625 places, among them every `stp
  x29, x30, [sp, #-16]!` -- and it sizes what giving up costs: 6,296
  instructions, all scalar
  floating-point, where the decoder cannot say whether the destination is
  an FP register or a general one and so vouches for neither. None of
  those 6,296 changes a verdict today, and reclaiming them would mean
  decoding the FP group, which is what the unknown state exists to avoid.

  Those counted stores are the check's reach, so `build.rs` pins them,
  per stencil and not as one total: two in each of `add_g0__slow`
  through `add_g11__slow` and `add_m__slow` on arm64, none on x86-64. A
  change fails the build naming the stencil that moved, and counting
  them per stencil is what keeps one store entering the set and another
  leaving it from cancelling out. Keeping the figure in the build rather
  than in this file is the point -- the table above is hand-copied and
  the pin is not.

  Two more families are exempt by name in `PARTIAL_MARKER_WORDS`: the 19
  stores on x86-64 where `create_object` and `create_array` fill a header
  with one 16-byte `movups`, which is sound only because the cell was
  just bump-allocated and nothing names it yet. The slots and elements
  past the header, which the marker follows just as it does these, are
  not covered at all; neither are the JIT's own emitted stores, nor the
  arm64 store forms the decoder doesn't cover (the exclusive and ordered
  stores, and vector-structure stores): only the stencils are decoded,
  and only the forms listed in `Insn::store_at`.
- **How wide a 64-bit hole is read.** A stencil declares what the value
  may be by the hole it uses: `imm64_u32` for one that fits in 32 bits,
  `imm64`/`imm64b` for one that fits in 48, which is what an address
  does, and `imm64_full`/`imm64b_full` for one that may need all 64. On
  arm64 the declaration is also what the code does -- a `movz` and one,
  two or three `movk`s -- so the check counts the parts the code takes
  and compares them with the width declared; on x86-64 every width is
  one `movabs` reading all 64 bits, so there the declaration constrains
  the value alone. Either way the check rejects one immediate read at
  two widths, which is what hid the 2026-12-05 bug: a 32-bit read
  through the 48-bit hole's own symbol left nothing to compare it
  against. The JIT then asserts a patched value fits the width declared,
  which is what catches a value too wide for a narrow hole -- the
  build-time half proves the declaration and the code agree, and cannot
  know what a value will be. Before this, the width was visible only in
  the machine code and the assertion was arm64-only, so a value cut to
  48 bits was a bug no x86-64 build could see ("Read iterator
  descriptors in full on arm64", 2026-12-05).
- **Each runtime call's contract with its callee**, as two `const`
  assertions in the call's own macro, so the caller and the callee are
  checked against one declaration:
  - the frame: a function that may collect takes the running frame's
    registers as its third argument, is in `layout::TAKES_FRAME`, and is
    called through `rt_call_at!`, which holds `regs` in its register --
    if and only if, both ways. Given no frame, the collector may scan the
    VM stack short of live compiled frames.
  - the result: a function that may answer `RT_REDO` instead of a value
    (a conversion needed a `valueOf` or `toString` written in
    JavaScript, so the interpreter redoes the instruction) is in
    `layout::RETURNS_REDO` and is called through `rt_call_redo!`, which
    branches on the sentinel; every other call is through `rt_call!`,
    which doesn't. The wrapper end is checked where it answers the
    sentinel itself, through `unwinding_redo!`, which asserts the
    function is listed. Where `converting` answers it for the wrapper
    the check doesn't reach, and that is a hole: a function not in the
    list reaching `converting` would hand `u64::MAX` to a caller that
    reads it as a value. Today every `converting` call sits inside a
    listed wrapper by inspection, not by a check.

A debug build checks two things more, which cost nothing in a release
build -- so `cargo test --release`, this project's usual test command,
does not run them, and what covers them in CI is the separate
debug-assertions job:

- **The front end's bytecode.** `asm::verify` proves a module safe for
  the interpreter to run, and the embedding API runs it on anything
  handed in from outside (`asm::Checked`); `js::compile`'s own output is
  trusted to be right by construction. `asm::verify_generated` makes the
  same structural checks over that output, on every function loaded and
  on every stub as it is compiled (`Vm::load_functions`), including the
  instructions `verify` refuses to see at all -- a generator's,
  `PushLiteral`, `Intrinsic`, `IteratorOpen`, the hole. The interpreter
  indexes registers and upvalues without a check, so a capture-layout
  bug in the front end would otherwise read out of bounds instead of
  failing cleanly.
- **The interpreter's own indices**, as `debug_assert!`s in
  `interp::reg` and the upvalue instructions: they catch an operand
  damaged after the load, by quickening or a rewrite, which the check
  above cannot see.

What this leaves is dataflow. Both checks prove a register, upvalue,
constant or cache-slot operand indexes inside its table; neither proves
that a register read is defined on every path that reaches it. (An
`Intrinsic`'s id is not among them: nothing checks it, and
`INTRINSICS[id]` panics on a bad one rather than reading out of
bounds.)

### Undefined behaviour and data races

Three surfaces carry the engine's concurrency, and each is verified
differently:

- **The embedding API.** A `Vm` and its values stay on the thread that
  made them, and nothing but auto traits enforces it: there is no
  `unsafe impl Send` or `Sync` in `src/`, and `compile_fail,E0277`
  doctests (`src/vm.rs`, the "Threads" doc) prove `Vm` and `Value` are
  neither, and that a `Local`, a `Global`, an `Error` and a scoped local
  are not `Send`. This half is checked by the compiler, on every build.
- **The mutator against the marker thread.** The contract is
  `layout::Header`'s: a word the marker reads — an object's `shape`,
  `props`, `elems` or `code` — is written with one naturally-aligned
  64-bit atomic store, never split or merged, because the marker loads
  such a word once and follows it. The ordering differs by word. The
  `shape` is the one with a fence on each side: a shape is published by
  the `fence(Release)` in `Vm::add_shape`, which comes after the shape's
  initialization and before any store of its address, and the marker
  reads the word with a single Acquire load in `drain_to_in` and passes
  it down without reading it again, so the shape it follows is the one
  it acquired. The other three are Relaxed both ways, Release where the
  marker follows the word into what was written before it (`code`: a
  function's `Code`, a `Regex`; a flat string's `elems`); Relaxed is
  enough there because the marker never follows a pointer to a young
  cell, so every cell it traces was initialized before a pause handed
  the marking over under a mutex. `layout::Racy` and `layout::Published`
  make the rule a type: `get` for the mutator or a pause, `load` for
  another thread, `acquire`/`publish` where an ordering is needed, `init`
  for a young cell. Where no type reaches, compiled code's stores to
  those four words are checked as the stencils compile ("What the build
  checks" above); the slots and elements through `*mut Value` and the
  metadata follow the rules by hand (see [gc.md](gc.md), "What the
  compiler checks of the concurrent marking").
- **Agents.** Each has its own VM and heap on its own thread. All that
  JavaScript can reach across them is a `SharedArrayBuffer`'s block, the
  one waiter list for the process that `Atomics.wait`, `waitAsync` and
  `notify` share (`shared::WAITERS`)
  and the agent's mailbox (`agent.rs`). Below that, any two VMs in one
  process share process-wide state whatever they run:
  `heap::space().free`, the slices no heap has; `jit::EXEC_RANGE`, where
  executable pages were last placed; and `gc::CODE_EPOCH`.

The review process, when the question is whether a word may be read or
written concurrently:

1. **Read the contract, then every access against it.** For each word
   the marker reads, which accessor the reader uses and whether the
   writer can be concurrent at all. A plain `get()` on a path the marker
   runs is a defect even where no writer races it today, because the
   types exist to keep the next writer from being added silently.
2. **Check the locking before believing a race.** For a suspected race
   between two sites, whether both hold the same lock, and for two locks,
   in which order; a report whose two stacks both hold one mutex is a
   property of the tool, not of the code.
3. **Run ThreadSanitizer at several scales, with controls** — one test,
   a few tests on few threads, one target, the whole suite — and compare.
   A report that doesn't reproduce in a short run says nothing: TSan
   recycles thread slots, and this engine churns a marker thread per VM
   plus a helper pool per pause, so a long run can report races between
   two accesses that provably hold one lock.
4. **Bound the engine's own churn as a second control**:
   `CLOISON_GC_THREADS=1` leaves a pause no helper threads (the marker
   thread stays), and `CLOISON_GC_STW=1` drops the marker thread too,
   which separates a real ordering gap from the tool's bookkeeping.
5. **Fault injection where the window is too narrow to hit.** The GC's
   check modes are the oracles (`CLOISON_GC_VERIFY`,
   `CLOISON_GC_CHECK_BARRIER`), and `CLOISON_GC_STW` the differential: a
   concurrent marking that disagrees with a stop-the-world one is a bug
   whichever way it falls.

As of 2026-12-09 the static half of this holds and the dynamic half does
not: `scripts/tsan.sh` exits before it reaches `tests/heaps.rs`,
`tests/js.rs` or `tests/scripts/` (a test-only regexp matcher recurses
once per input unit and overflows its thread's stack under TSan's frames,
which `RUST_MIN_STACK` works around), its own `CLOISON_NO_JIT=1` fails
the tests that make a `Vm` of their own and assert that something was
compiled, and a whole-suite run reports thousands of races that are not
real. Until those are fixed, treat a TSan report from a long run as
unverified until it reproduces in a single-test process.

### Measuring

The scripts are in `scripts/` unless a path says otherwise. `octane.sh`
clones Octane into `$OCTANE`, which it and the scripts built on it need,
and writes the benchmarks' runs to `target/octane/`.

Benchmarks:

- `octane.sh [BENCH…]`: runs Octane, deterministically, and says whether
  each benchmark runs to the end; `SCORE=1` for scores, next to V8's.
- `octane-tiers.sh [BENCH…]`: scores Octane in cloison's interpreter and
  JIT and in each of V8's tiers; `V8=1`
  measures V8 again.
- `tiers.sh`: times every micro in cloison and in V8 capped at each
  tier; `--v8` measures V8 again.
- `vs-v8.sh`: times every micro against Node; `--cloison` measures
  cloison alone.
- `perf.sh --ab [REV]`: compares two builds (the working tree against
  `REV`, `HEAD` by default); `--record`, `--backfill` and `--history`
  keep a per-host history.
- `quiet.sh CMD`: runs a command pinned to the idlest core.
- `gc-bench.sh [BENCH…]`: times Octane's deterministic runs with their
  peak RSS.
- `gc-micro.sh [FILE…]`: runs the collector's microbenchmarks in
  `bench/gc/`, which reproduce what it still does badly.
- `bench/sparse/sweep.sh` and `bench/sparse/pareto.py`: choose the
  sparse-array settings (`bench/sparse/README.md`).

Sizes and memory:

- `sizes.sh`: the runtime's, the stencils' and the generated code's
  sizes; `--record` appends them to `bench/sizes.tsv`.
- `octane-sizes.sh [BENCH…]`: per Octane benchmark, the bytecode, the
  machine code and the compile time cloison spends, against V8,
  JavaScriptCore, SpiderMonkey and QuickJS (installed with `jsvu`,
  measured once per version: `bench/octane-sizes-engines.tsv`), with each
  engine's runtime size; `--record` appends cloison's to
  `bench/octane-sizes.tsv`.
- `octane-memory.sh [BENCH…]`: per Octane benchmark, the peak and mean
  RSS of cloison and of those engines (`bench/octane-memory-engines.tsv`),
  and cloison's collections: pauses, the heap's peak against the most
  found live; `--record` appends cloison's to `bench/octane-memory.tsv`.

Generated code and stencils:

- `stencil-listing.py [--target TRIPLE]`: lists every stencil as the JIT
  emits it, with instruction counts (`docs/arm64-targets.md` holds them
  against handwritten arm64 code).
- `stencil-targets.py`: counts each hot stencil family's instructions
  against the handwritten target in its `// target` comment (`--check`
  fails on a change; `--arch`, `--counts`).
- `jit-asm.sh PROGRAM CODEGEN [aarch64]`: disassembles the code the JIT
  generates for a `dispatch_bench` program.
- `stencils-asm.sh [aarch64]`: disassembles the stencils.
- `dispatch-asm.sh [aarch64]`: disassembles the interpreter's handlers.
- `vs-maglev.sh`: compares the machine code with Maglev's, function by
  function (`--asm` for one function, `--pieces` per stencil).
- `jit-profile.sh LISTING`: profiles compiled code per stencil piece.

Comparisons with the jsvu engines, with and without their JITs, in
`scripts/compare/` (results in `bench/compare/`):

- `startup.py`: an empty script's time, instructions and memory.
- `octane.py`: scores, and the fixed work's instructions, CPU time and
  peak RSS.
- `gcgen.py`: generations and pauses from each collector's trace.
- `m3.py`: bytes per object of each kind, from the RSS `probe.py`
  samples after full collections.
- `compile.py`: loading, JIT compile time, deoptimizations.
- `probes.py`: memory given back, limits, realms.
- `webapps.py`: real web apps' bundles (in `$WEBAPPS`): time, peak RSS
  and whether they did the reference's work.
- `report.py`: the tables, ratios and ranks.
- `chart.py`: the README's chart, from `octane.tsv` and `startup.tsv`.

### Environment flags

A flag that is only switched on is read when set, whatever its value.

Tiers and the JIT:

- `CLOISON_NO_JIT`: the interpreter alone (regexps interpreted too).
- `CLOISON_NO_RX_JIT`: regexps interpreted.
- `CLOISON_WARM`: compile warm first, then hot.
- `CLOISON_TIER=<back edges>`: loop back edges before compiling (1,000).
- `CLOISON_NO_QUICKEN`: bytecode not quickened (no superinstructions).
- `CLOISON_EXTRA_REALM`: one more realm made before the run and then left
  alone, so an ordinary script takes the paths a VM with several realms
  does (compilation per realm, the call entries' realm check, the
  megamorphic tables' keys). `tests/scripts.rs` reads it too. A script that
  counts the globals or the heap's cells may differ under it.

What the JIT spends, its budget (also read when building, as the
default):

- `CLOISON_JIT_COMPILES`: a function's compilations (32).
- `CLOISON_JIT_COMPILE_SIZE`: instructions past which it gets fewer, and
  its entries fewer versions (400).
- `CLOISON_JIT_VERSIONS`: versions an entry keeps before compiling for
  any types (4).
- `CLOISON_JIT_RESERVE_CALLS`: calls a spent function's start waits for
  its last compilation (1,000).
- `CLOISON_JIT_REGRANTS`: compilations more for a function out of them
  still hot (8).
- `CLOISON_JIT_REGRANT_CALLS`: the refused calls the first waits for
  (10,000; a loop's refused entry counts 10, an exit 1); each next waits
  twice as long.

Code aging:

- `CLOISON_JIT_IDLE_UNBIND`, `CLOISON_JIT_IDLE_RETIRE`: full collections
  a function's compiled code is idle before the calls bound to it are
  unbound, then before it is retired (2 each; `CLOISON_JIT_IDLE_UNBIND=0`
  turns aging off; see [gc.md](gc.md)).

Measuring (reports go to standard error):

- `CLOISON_TIME`: the run's time, in ms.
- `CLOISON_JIT_TIME`: the JIT's lowering and compile time, and counts.
- `CLOISON_SIZES`: functions, bytecode, machine code and compile time
  over the run; the collections: pauses, heap peak, live peak; and what
  the JIT keeps, by kind.
- `CLOISON_EXITS`: exits, entries and runtime calls by count; an exit's
  kind in brackets: `[runtime]` where a site given up on left through the
  runtime, `[bail]` at an instruction not compiled, `[prop]`, `[guard]`,
  `[check]`, `[call]`, `[result]`, `[hoisted]`.
- `CLOISON_COUNT`: each stencil's executions in hot code (x86-64).
- `CLOISON_PERF_MAP`: names JIT code for `perf` (`fn`: each piece after
  its function too).
- `CLOISON_CODE_SHIFT=<bytes>`: starts every piece that much later (0 to
  63), to see what alignment alone does.

Debugging the JIT:

- `CLOISON_JIT_LOG`: each compilation's stencils and sizes (`pieces`:
  bytes per stencil too).
- `CLOISON_JIT_DUMP=<file>`: writes the last compilation's hot code (`%n`
  in the name: the compilation's number); `CLOISON_JIT_DUMP_FN=<name>`
  (or `name:line:col`) for one function.
- `CLOISON_KEYED`: keyed loads' shapes as compiled.
- `CLOISON_SEGV`: a backtrace on a crash.

The collector, reports:

- `CLOISON_GC_STATS`: each collection.
- `CLOISON_GC_FRAG`: blocks by occupancy and what could not move, after
  stop-the-world full collections.
- `CLOISON_GC_ROOTS`: what each kind of root reaches.
- `CLOISON_HEAP_HIST`: cells by kind and size.

The collector, settings:

- `CLOISON_GC_NURSERY=<MiB>`: a fixed nursery; else 8 to 32, grown on
  minor collections' share of the time.
- `CLOISON_HEAP_LIMIT=<MiB>`: past it the shell exits with code 5 (see
  docs/gc.md).
- `CLOISON_GC_GROWTH`: the share of its live size the heap grows by
  before a full collection, a percentage (50).
- `CLOISON_GC_MIN_HOLE=<bytes>`: smaller holes wait for the next
  collection (256).
- `CLOISON_GC_THREADS`: threads a pause scans cards and traces with (the
  cores, up to 8; 1 for none).
- `CLOISON_GC_STW`: full collections stop the world, no marker thread.
- `CLOISON_GC_EVACUATE`: `fragmented` (the default) moves cells out of
  fragmented blocks, `0` or `off` none, `1` or `all` the moving stress
  mode; another value is refused. The policy's knobs, defaults in
  brackets (see `gc::Policy`):
  - `CLOISON_GC_EVACUATE_RATIO`: small blocks in use past this many
    times the bytes live in them [2];
  - `CLOISON_GC_EVACUATE_MIN_MIB`: the candidates give back at least
    this [32]...
  - `CLOISON_GC_EVACUATE_FULL_SHARE`, `CLOISON_GC_EVACUATE_SHARE`: ...and
    this percent of the small blocks in use, after a stop-the-world full
    collection, or at a cycle's start [10, 10];
  - `CLOISON_GC_EVACUATE_FULL`: a block is a candidate under this
    percent full [50];
  - `CLOISON_GC_EVACUATE_MIB`: bytes a collection moves at most [32];
  - `CLOISON_GC_EVACUATE_GAIN_MIB`: what the final pause's move must
    give back at least, or the next cycles choose none [8];
  - `CLOISON_GC_EVACUATE_INTERVAL_MS`: a cycle chooses candidates only
    this long after the last started [500; 0: always];
  - `CLOISON_GC_EVACUATE_SPACING`: ...and this many times as long after
    the last evacuation as it took [0: always];
  - `CLOISON_GC_EVACUATE_FRESH`: copies may take fresh blocks [1; 0: only
    those the heap has].
- `CLOISON_GC_STRONG_KEPT`: full markings hold what compiled code refers
  to strongly, not weakly (see [gc.md](gc.md)).

The collector, testing:

- `CLOISON_GC_STRESS`: collect at every safepoint.
- `CLOISON_GC_FULL`: every collection full.
- `CLOISON_GC_CYCLES`: major cycles back to back.
- `CLOISON_GC_VERIFY=<KiB>`: collect that often (256 if not a number),
  checking references and poisoning what is freed; the shell checks the
  heap at the end too.
- `CLOISON_GC_NO_NATIVE_ROOTS`: what Rust frames' native stack words do
  (another value is refused):
  - `pin`, the default: Rust frames older than any compiled code running
    pin what their native stack words point to but don't keep it;
  - `off` (or `0`): keeps it;
  - `drop`: neither, a checker of Rust's roots under
    `CLOISON_GC_STRESS`, with evacuation off whatever
    `CLOISON_GC_EVACUATE` says, as a rooted cell's Rust copies aren't
    updated;
  - `report`: names the frames whose words kept a cell, on Linux.
- `CLOISON_GC_SLOTS`: check that slots reach every marked cell and none
  refers to a moved one, nor an address the JIT or a kept cell's owner
  holds, compiled code's immediates among them on x86-64.
- `CLOISON_GC_CHECK_BARRIER`: find missed barriers.
- `CLOISON_GC_ATOMS_POISON`: a freed atom's index isn't used again, and
  reading its name panics.

Objects, and the rest:

- `CLOISON_DICTIONARY_AT`: properties from which a keyed store's new key
  makes a plain object a dictionary (128; 0 never).
- `CLOISON_INTL_DATA`: the `intl` feature's locale data file (default
  `data/intl/icu4x.postcard`).

Arrays' density, also read when building (see `docs/sparse-arrays.md`);
a share is a fraction (`1/16`) or a decimal, bytes take `k`, `m`, `g` or
`inf`:

- `CLOISON_ARRAY_DENSE_MIN`: an array stays or goes dense only while its
  elements are at least this share of its length (1/16).
- `CLOISON_ARRAY_DENSE_BACK`: a far array goes dense again once its
  elements are this share of its length (1/8, at least
  `CLOISON_ARRAY_DENSE_MIN`).
- `CLOISON_ARRAY_WASTE`: an array whose holes take at most these bytes
  stays dense, however sparse (8k).
- `CLOISON_ARRAY_PREALLOC`: the same for a length set with no element,
  `new Array(n)` or `a.length = n` (16m).

## Building

Nightly Rust (`rust-toolchain.toml`). The JIT needs three unstable
features: `explicit_tail_calls`, `rust_preserve_none_cc` and
`asm_goto_with_outputs`.

- **Linux**, x86-64 and arm64, is the reference. Host builds are static
  and not position-independent (`.cargo/config.toml`), which is where the
  startup time comes from. arm64 builds cross-compile to musl and run
  under `qemu-aarch64`.
- **macOS on Apple silicon** builds and runs natively. The stencils come
  out byte for byte the same as Linux's: `build.rs` reads Mach-O, the
  holes that ELF expresses as `movz`/`movk` relocations (which Mach-O
  lacks) are written as magic immediates that `build.rs` turns back into
  those relocations, and the stencils compile for the `generic` CPU as on
  Linux (the Darwin default schedules for the host's). The one stencil
  that differs, `construct_direct`, swaps two independent instructions
  before a runtime call, because Darwin reserves x18 and LLVM allocates
  from one register fewer. Pages are 16 KiB there. Intel Macs are not
  supported (x86-64 Mach-O has no 32-bit absolute relocation for the
  immediate holes).

Because `build.rs` extracts stencils from LLVM's machine code and then
rewrites branches in it, the stencil pipeline depends on LLVM's codegen
choices, so `rust-toolchain.toml` pins the nightly, and a bump is a
deliberate change. The build checks every stencil's code for what the
JIT relies on (`build/verify.rs`: it decodes, its relocations are
branches' or operands' fields, its local branches stay inside, it
references no data, an exit comes before any store) and fails otherwise.
To see what a toolchain or a target makes of them:

- `scripts/stencil-snapshot.sh [aarch64]`: snapshots this toolchain's
  stencils into `$STENCIL_SNAPSHOTS` (required); `--compare [A B]` lists
  the stencils whose code changed between two snapshots (the newest two
  by default), `--diff NAME [A B]` shows one stencil's code in both.
- `scripts/stencils-asm.sh [aarch64]`: disassembles them, with their
  relocations.
- the generated `stencils.rs` (in the build directory's
  `build/cloison/*/out/`, e.g. `target/release/build/cloison/*/out/`)
  can be diffed between targets.

## Where it falls short

- **The collector's pauses grow with the nursery's survivors**, though
  pauses trace and scan cards on several threads, and the heap's blocks
  stay fragmented where cells die at random faster than evacuation runs:
  Splay's cycles come too close together to evacuate at all
  (`docs/gc.md`, plan step 7). Objects are 2 to 4 times V8's bytes
  ([docs/bench/memory.md](bench/memory.md)).
- **Language gaps.** Strict mode, `let`/`const`, classes, arrows,
  templates, destructuring, spread, symbols, iterators, generators,
  async functions and generators, `Reflect`, `Proxy`, BigInt, class
  fields, iterator helpers, `using` declarations and modules (top-level
  `await`, `import()`, JSON modules) and arrays of any length up to
  2^32 − 1, sparse ones too, are in, and decorators (the stage 3
  proposal, with auto-accessors and metadata; `src/decorators.rs`), as
  are Unicode's identifier tables. Proper tail calls run only with
  `--tail-calls`, as V8 and SpiderMonkey have none
  ([engines-vs-spec.md](engines-vs-spec.md)).
  See [Standards support](#standards-support) for test262 by edition;
  Octane and the microbenchmarks are also checked against Node.
- **Nightly only**, and Linux is the reference; macOS runs on Apple silicon only.
- **Safety.** Many `unsafe` blocks, a raw-pointer object model, and no
  heap sandbox (deferred by design, `docs/sandbox.md`). It is fuzzed
  differentially (against V8, JavaScriptCore, SpiderMonkey and QuickJS,
  across its own tiers and collector settings), each bug fixed with a
  regression test.
- **Large programs recompile as their feedback changes**, and a function
  that has used up its compilations (and the one more it gets 10,000
  calls later) runs interpreted from then on, however hot it gets.
  Loading a script (parsing it and compiling to bytecode) is several
  times slower than in V8 or JavaScriptCore.

## Layout

```text
src/js/          lexer, parser, AST, bytecode generation
src/bytecode.rs  the instruction set;  src/asm.rs  its text form
src/interp.rs    the interpreter;  src/vm.rs  runtime, builtins' host
src/object.rs    objects, shapes;  src/props.rs  properties;  src/builtins.rs  the builtins
src/array.rs     Array's methods;  src/far.rs  sparse arrays' far store and density
src/heap.rs      the heap;  src/gc.rs  the collector
src/jit.rs       the JIT;  stencils/stencils.rs  its stencils;  build.rs  extraction
src/regexp.rs    regular expressions;  src/math.rs  Math's transcendental functions (fdlibm; pow apart)
src/promise.rs   Promise;  src/generator.rs  generators;  src/module.rs  modules
src/iterator.rs  iterator helpers;  src/collections.rs  Map, Set, weak ones;  src/dispose.rs  `using`
src/typed.rs     ArrayBuffer, typed arrays;  src/shared.rs  SharedArrayBuffer, Atomics
src/proxy.rs, src/reflect.rs, src/bigint.rs, src/date.rs, src/temporal/  as named
src/intl/        `Intl` (the `intl` feature: ICU4X);  data/intl/  its locale data
src/realm.rs     realms;  src/shadow.rs  ShadowRealm;  src/agent.rs  test262's agents
tests/           differential tests;  tests/octane/  feature scripts per benchmark
bench/micro/     one pattern per file;  bench/bytecode/  handwritten bytecode
bench/gc/        the collector's microbenchmarks;  bench/sparse/  sparse-array workloads, sweep
bench/compare/   against other engines (scripts/compare/)
docs/            designs (the design log is the commit messages)
```
