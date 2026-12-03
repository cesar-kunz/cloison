# GC hazard analysis: checking every path for unrooted cells

Status: 2026-12-01. `scripts/gc-hazards.sh` runs it locally and as CI's
"GC hazards" job. It knows the branded cells ([gc-branding.md](gc-branding.md)),
and the hazards it finds are all fixed or reviewed safe: the baseline of
unreviewed ones is empty.

This page is for someone changing the engine's Rust code: what the
analysis looks for, how it works, what it takes on trust, and what to do
when it fails.

## What it looks for

The collector frees cells nothing refers to, and runs inside any call
that may run JavaScript. Rust locals don't keep cells alive (they only
pin them, see [gc.md](gc.md)). So a *hazard* is a cell held in a Rust
local across a call that may collect, with nothing else rooting it:

```rust
let proto = crate::proxy::get_prototype_of(vm, target)?; // a trap's result
let name = vm.get_atom_b(this, a_name)?;                 // a getter: collects
vm.root_shape(Class::Native, proto, n);                  // `proto` may be freed
```

That one was real: `Function.prototype.bind` on a proxy segfaulted under
`CLOISON_GC_STRESS`, in the default mode.

Branding makes most hazards a compile error, but not all of them. A
`take()` gives a plain `Value` back, and so does a slot read, a module
helper's result or a native's `this`. CI's stress run catches a hazard
only on the paths the scripts happen to run. The analysis looks at every
path, statically.

## How it works

`tools/gc-hazards` is a rustc driver. It compiles the `cloison` library
as usual and also analyses its MIR, the compiler's simplified form of
each function. Every function, method and closure is analysed, in four
parts.

**Which functions may collect.** These are the collector's entry points
(`Vm::collect`, `collect_from`, `collect_full_now`), and any function
that reaches one of them. A call through a function pointer or a `dyn`
counts too, since it may be a native or a callback. So does a call given
a closure that may collect. Each finding names the chain of calls that
collects, such as `get_atom_b → Vm::get → … → call_getter`.

**Where each local's value comes from.** Each local is tracked forward
from its origin:
- *Fresh*: an allocation, or what a call that may collect returns (a
  `Fresh`, taken or not), numbered by call site.
- *As rooted as some parameters*: the callers' arguments are then the
  question.
- *Rooted*, in any of these ways:
  - a constant;
  - read through the `Vm`, or through a `Handle`;
  - pushed to `vm.handles`;
  - rooted in a live `Scope`: `sc.root(v)`, `sc.roots([a, b])`,
    `fresh.root(&sc)`, `gc.root(&sc)`, or a live `root_scope`;
  - given to `Vm::rooted`, while the call runs;
  - stored into rooted memory: the VM stack, or a rooted object's slots.

When a scope ends, what it rooted is fresh again.

**Held by its holder, until the code takes it out.** A value read out of
an object's slot or element (`elem(state, RESOURCES)`, `o.elem(i)`,
`o.field(slot)`) is as rooted as that object: the object holds it. Until
the code stores into that same slot: then nothing holds the copy, and it
is fresh from there on, unless rooted first.

```rust
let resources = elem(state, RESOURCES);
put(state, RESOURCES, empty.v());  // `resources` is held by nothing now
let h = async_helper(vm)?;         // collects: `resources` may be freed
```

That one was real: `dispose_resources_async` crashed under
`CLOISON_GC_FULL=1 CLOISON_GC_STRESS=1`. How the analysis sees it:
- A *read* is a call whose summary says its result is loaded out of an
  argument's cell (through a raw pointer, as the heap's reads are), not
  that argument itself (`Obj::of(v)`, `object_value(o)`); and a call to
  a `holds` annotation's function. Not a call to a `fixed` annotation's
  function: a word the cell is made with and never stored over (a
  generator's state array, a typed array's buffer), held for good.
- A *store* is a call that writes into an argument's cell: through
  `layout::store_word`, `heap::store` or `layout::copy_words`, or a
  function that calls one (`put`, `set_slot`, `Vm::store_field`,
  `Vm::store_element`, `ObjectPtr::clear_elem`), or one that stores a
  value into it as the analysis already tracked. Also:
  - a closure the call is given or calls (`f()`, `with(|| put(o, i,
    v))`, `handle_scope(vm, |sc| ..)`) that writes into a capture's
    cell: a store into that capture, at the call;
  - a call through a function pointer: whatever a function the crate
    makes a pointer of that type writes into (the pointers found as the
    recursion check finds them, below); into every argument, if the
    crate makes none of that type;
  - a call through a `dyn`: into every argument that is a cell.
- The same holder: the same local, through copies, a handle's value and
  calls that return their argument as it is, unless that local is
  assigned more than once (`o = proto` walking up a prototype chain:
  the store is into the new `o`, the read was out of the one before);
  the same place it was copied out of, by fields and derefs (`vm.root`
  read into two locals, a closure's capture read twice); or the same
  origin, if it tells one holder: a call site's result, or as rooted as
  a parameter that is a cell (not `a: Args`, whose values are all as
  rooted as it), and not the read's own result (a holder walked to in a
  loop by that read).
- The same slot: any, unless both functions are annotated `slot` (in
  `annotations.txt`, which argument names the slot, and in which space)
  in the same space, and their slot arguments are constants that differ.
  Other integers prove nothing: `read(o, 0, 10)` and `write(o, 1, 11,
  v)` may both be slot 0, ignoring them or computing it from them. Nor
  does their absence: a call without an integer may read or write a
  fixed slot (`start_async_raw(vm, state, has_error, ..)` stores into
  `state`'s `RESOURCES`, its flag a `bool`), or all of them.
- Rooting the value (a scope, `vm.handles`, a rooted object) before the
  store keeps it rooted: the store takes nothing out then.
- A function's reads are told apart by a bit each, 64 of them (most
  have a few; `iterator::step_raw` some dozens): past the 64th, a read
  is not held at all but fresh from the start, which can only report
  more.

**Which locals are live after a call.** This is computed backward: a
local is live if it, or a reference to it, is used later.

**What it reports.** There are three kinds of hazard:
- `live across`: a fresh local, live after a call that may collect.
- `passed to`: a fresh value given to a parameter that its callee holds
  across a collection.
- `captured by`: a fresh value captured by a closure that may collect.

**Summaries make it interprocedural.** Each function gets a summary:
whether it may collect, which parameters it needs rooted, what it
returns (and whether out of a parameter's cell), what it stores through
each `&mut` parameter, and which parameters' cells it writes into, all
in terms of its parameters. The summaries are iterated to a fixed point
over all 9000 functions, about 17 rounds and 3 to 4 minutes.

**Kinds, for precision.** Some values carry a kind:
- `plain`: a new ordinary object or array, made by `vm.mu().new_plain()`
  and the like. Defining a property on one runs no JS.
- `internal`: an object no JS sees, such as an iterator's hidden state
  array. Reading and writing its elements runs no getter.

A call whose only way to collect is through an exotic receiver doesn't
collect when it is given one of these. Two more refinements:
- What holds no cell is rooted, even when read out of a tuple, such as
  the number in a `(Handle, f64)`.
- A `Result`'s `Ok` part is tracked apart from its error, the thrown
  value that `?` returns. So a thrown value's state doesn't spill into
  the success path.

## What it takes on trust

It is a heuristic, not a proof:
- A value read from an object is taken to be as rooted as that object,
  until the code stores into it (above). Whether the object goes on
  holding it otherwise is not checked:
  - a store into a holder it can't tell is the same: one reached two
    ways (a parameter and a field of another object; an element read
    twice, `a[i]` and `a[j]`), or computed (`Obj::of(v)` past what
    `base` follows);
  - a store it doesn't see: in a closure not made in the function that
    calls or passes it (a parameter, a struct's field), in a generic
    function's own call of its type parameter (seen only where the
    closure is passed), through a `dyn` or a function pointer whose
    arguments come in a tuple (`Fn::call(&f, (o,))`), or by a pointer
    made by a transmute;
  - JavaScript that changes the object meanwhile. A proxy revoked
    mid-operation breaks that assumption, which is how the
    `defineProperty` bug below went unseen at first.
- A call it can't resolve is taken not to collect, unless it goes
  through a pointer.
- "Rooted" means kept alive, not kept up to date. A copy of a value
  that a handle, the VM stack or a rooted object holds counts as rooted,
  but a collection that moves the cell updates only the handle or slot,
  not the copy. That is sound in the default mode, where the native
  stack's words pin the cells they point to, so a cell a Rust local
  holds never moves. Under `CLOISON_GC_NO_NATIVE_ROOTS=drop` they
  neither root nor pin, so nothing moves there either: `drop` turns
  evacuation off, and checks liveness only. So the analysis, and
  `safe.txt`'s "held by" reasons, don't cover precise roots with a
  moving collector: that would need every copy held across a call that
  may collect re-read through its handle, a stricter rule than the one
  checked here, through the whole runtime. It isn't the design: the
  native stack pins a few KiB per collection (at most 0.034 MiB on
  Octane and the web apps, 2026-11-27), not worth that rewrite.

It follows locals, not fields: the tables the `Vm` keeps addresses in
are checked by `scripts/gc-fields.py` instead (gc.md, "Tables that keep
addresses").

What it can't see is stated in `tools/gc-hazards/annotations.txt`, each
directive with its reason:

| Directive | Count | Says |
|---|---|---|
| `no-gc f` | 27 | `f` doesn't collect (realm setup defines builtins on objects no JS has seen) |
| `holds f i` | 4 | `f`'s result is held by argument `i` (a module's namespace, by its record) |
| `fixed f i` | 2 | `f`'s result is a word of argument `i` set when it is made, never stored over (a generator's state array, a typed array's buffer) |
| `plain f` | 9 | `f` returns a new ordinary object or array |
| `exotic-gc f i` | 5 | `f` collects only through argument `i` being exotic (a proxy, an array's `length`) |
| `internal f` | 2 | `f` returns an object no JS sees |
| `internal-gc f i` | 3 | `f` collects only through argument `i` being one JS may see |
| `internal-holds f i` | 2 | `f`'s result from such an internal argument is held by it |
| `no-cell f` | 5 | `f` never returns a cell (the `Value` number constructors) |
| `slot f i space` | 2 | `f`'s integer argument `i` names a slot in `space` (an iterator's state: `iterator::get`, `iterator::set`) |

An annotation naming no function fails the run, since after a rename it
would assert nothing.

## Running it

```sh
rustup component add rustc-dev llvm-tools-preview   # once, on the pinned nightly
scripts/gc-hazards.sh            # check: fails on a hazard not reviewed
scripts/gc-hazards.sh --update   # rewrite the baseline
```

The script builds the driver and runs `cargo check` of the library
through it, about 3 to 4 minutes. The driver links rustc's libraries
dynamically, so the script overrides `.cargo/config.toml`'s static host
flags with `RUSTFLAGS`. `GC_HAZARDS_TARGET` moves its target directory.
`GC_HAZARDS_FEATURES=intl` analyses the library with the `intl` feature,
whose code (src/intl) is not compiled otherwise; CI runs it both ways,
against the same lists (the default run finds none of intl's).

It compares what it finds with two lists, keyed by function, value and
callee (not by line, so unrelated edits don't disturb them):
- `tools/gc-hazards/safe.txt`: hazards reviewed and found safe, where no
  annotation fits, each with its reason. There are 53.
- `tools/gc-hazards/baseline.txt`: hazards found but not handled yet. It
  is empty.

A hazard in neither list fails the run. It also lists the reviewed
hazards that are no longer found, to be dropped from the lists.

For debugging:
- `GC_HAZARDS_DUMP=f,g` prints the state at every assignment and call of
  functions `f` and `g`. Give rustc's path, or the part after the impl's
  `>::`.
- `GC_HAZARDS_TRACE=part` prints the summaries and collection chains of
  the functions whose path contains `part`.

## Recursion with no native stack check

The same run looks for a second kind of bug: Rust recursion that a deep
enough JavaScript value or program drives past the native stack, which
aborts the process (`tools/gc-hazards/src/recursion.rs`). It builds the
crate's call graph: calls, the closures a function makes (not those
it hands to a thread's spawning, which run on a stack of their own),
the function items it passes as values (`iter.map(depth)`,
`opt.and_then(f)`: the callee may call them), and calls through a
function pointer, which go to every function made a pointer of that
type, whatever its safety or ABI, in a function, a constant, a static
or a promoted constant (a native's `NativeFn` goes to every native:
`define_natives` takes them in promoted slices). An edge is checked
when every path to it in its function goes through the branch where a
check said the stack is not low: a probe (`stack::low`,
`native_stack_low`) said false, or a check returning a `Result` was
`Ok` (`interp::check_native_stack()?`, and the functions that check on
every normal return: the calls into JS, a proxy's trap lookup, the
parser's `deep`). A check's result ignored checks nothing (nor its
error recursed on), and a test checks only if the local it tests holds
the check's result on every path to it (a path that skips the check
and sets the local otherwise checks nothing). The cycles left, the
strongly connected components of the unchecked edges with a call that
keeps its frame (tail calls only, `become`, as the interpreter's
handlers dispatch, don't grow the stack), must each be in
`tools/gc-hazards/recursion.txt` with why it is bounded (it runs once,
a depth counter, the parser's checked nesting,
`codegen::check_depth`). A component is keyed by its functions and a
fingerprint of its unchecked edges, so a new call within a reviewed
component, maybe a new and unbounded cycle, fails the run too. In the
edges, a function's closures in the component are told apart by their
rank among its closures there (`f::{closure~0}`, `f::{closure~1}`),
not by their numbers, which shift when a closure is added before them. A new
one is printed with one of its shortest cycles (and its edges, for a
component reviewed with others): check the stack on it, or add it with
its reason. The script first runs the analysis on its fixtures,
`tools/gc-hazards/fixtures/recursion.rs`.

It doesn't see calls through `dyn`, trait methods called from generic
code, drop glue, or a function pointer made by a transmute; and it
takes a check's `Result` tested through a reference (`is_ok()`) as
untested (a cycle found, to restructure or review). Its first run, 2026-11-30, found seven real ones
(a compile of direct callees, an async generator's queue, `instanceof`
of bound functions, class heritages and long chains in the front end,
a constructor's shapes, module graphs loaded in parts), now fixed, and
64 bounded ones, reviewed in the list.

## When it fails

Each line names the place, the function, the value and the call:

```
src/builtins.rs:1364:21  builtins::function_bind  live across `proto: value::Value` → `brand::<impl vm::Vm>::get_atom_b`  get_atom_b → Vm::get → … → call_getter
```

Then:
1. **Real?** Ask whether anything but this local refers to the value
   while the call runs: JS may have dropped every other reference by
   then. If nothing does, root it in a `Scope`, and write a script that
   crashes or differs without the fix, under
   `CLOISON_GC_NO_NATIVE_ROOTS=drop CLOISON_GC_STRESS=1`.
2. **Safe for a reason the analysis could learn?** An annotation is
   better: one line covers every caller. Examples: a new function that
   returns a new plain object, or a helper that only reads an internal
   array.
3. **Safe for this call only?** Add a `safe.txt` line: the key, a tab,
   `# `, then the reason, checked against the code.
4. **Only a precision gap?** Prefer making the code plain to the
   analysis. For example, write `vm.mu().new_plain(p).root(&sc)` instead
   of wrapping it in `Mu::make`.

## What it has found

- **First run, 2026-11-23:** 1909 hazards. Refining the analysis brought
  that to 253, and all 253 were triaged:
  - about 50 were real and are rooted, each with a crash script. Among
    them, proxies' `get` and `set` held their receiver across a trap's
    getter, which segfaulted in the default mode, even without stress;
  - the rest became annotations and `safe.txt` reasons.
- **Port to the branded cells, 2026-11-25:** this taught it the branded
  forms (scopes, handles, `Fresh`, `Mu`) and the two refinements above.
  The reviewed list went from 141 entries to 46. It also found two
  use-after-frees, both live on master in the default mode, both now
  rooted with a script each:
  - `Function.prototype.bind`'s proxy prototype, the example above;
  - a proxy with no `defineProperty` trap forwarding to its target after
    being revoked, either by the trap lookup's getter or by the define's
    own `length` conversion. The target was then held only by Rust.

- **Review of `safe.txt`, 2026-11-26:** all 46 entries checked again
  against the code, each claim attacked from JavaScript (proxies from
  constructors and species, revocable proxies, `Array.prototype` index
  accessors, re-entrant async generators, `super()` returning a proxy)
  under `drop` and stress: all safe, no new bug. It found the limit on
  moving cells above.
- **Values taken out of their holder, 2026-11-30:** the rule
  above. It reports the `dispose_resources_async` bug of 2026-11-27 when
  put back, and nothing else on master: of the 108 stores it matches to
  an earlier read (in 35 functions), every value taken out is rooted
  first or not held across a collection. The run takes about a sixth
  longer (200 s of CPU before, 230 to 260 s after): most of its time is
  in joining the states, and each local's grew by two words.
- **Stores out of sight, 2026-12-01:** a review showed the rule missed
  stores in a callee given no integer (the bug above one level up:
  `start_async_raw(vm, state, has_error, ..)` stores into `state`, and
  rooting what it read out of `state` first hid that it writes into
  `state` at all), in a closure called or passed, through a function
  pointer, and into a holder read twice through a field. It sees them
  now (above; each case in `tools/gc-hazards/fixtures/holders.rs`).
  On master that found no use after free: of the 17 new reports, 14
  went with the precision that came with it (a walk up a prototype
  chain in one local, a slice parameter's values taken for one holder,
  the `fixed` annotations of a generator's state and a typed array's
  buffer), and 3 are shapes held across a call that may change their
  object's, reviewed in `safe.txt` (one only compared by address, two
  never used on the paths that run JS). The fixed point takes 17 rounds
  instead of 13.

To check that it still finds what it should, plant a hazard (a value
taken out of a `Fresh` and held across another `get_atom_b`) and run the
script: the analysis flags a plain fresh value, one used after its scope
ended, and one taken out of an `Ok`. And put back the old
`dispose_resources_async_raw` (before "Root the resources an async
disposal takes", 2026-11-27: `resources` read, then `put` over, then
`async_helper`, unrooted): it flags `resources`. So does reading
`elem(state, RESOURCES)` before `dispose_resources_async_raw`'s call of
`start_async` and using it after `async_helper`, which the rule missed
before 2026-12-01.
