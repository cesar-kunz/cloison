# Direct calls

How compiled code calls compiled code in cloison: the frame the caller
sets up, the call site that describes the call, how a site is bound to
a compiled version of its callee, and what happens when the callee
exits, throws, or the stacks run out.

## Overview

A call in compiled code takes one of four forms:

- **Inlined**: the callee's body is compiled into the caller, behind a
  guard on the callee. This is the first choice (`Lowering::inline_target`,
  `inline_poly`, `inline_ctor`).
- **Self tail call**: a call of the function compiled, in tail position,
  becomes a jump to its start in the same frame (`Lowering::tail_call`).
- **Direct call**: the caller writes the callee's frame itself and calls
  the callee's compiled entry, without the runtime. This document is
  about this form.
- **Through the runtime**: the `call` stencil calls `cloison_rt_call`,
  which builds a frame and runs the callee compiled or interpreted
  (`interp::call_from_jit`).

A direct call is used for a call, a call without a receiver, a `new`, a
getter or setter that isn't inlined, and `g.apply(x, arguments)` made an
ordinary call in an inlined frame. Where the call's cache saw several
bytecode callees and none is inlined, each gets a direct call behind a
guard on the callee; the last case's site calls any other callee through
the runtime.

The main idea: the caller knows, when it is compiled, the callee's
version and its frame size, so it can place the callee's frame on the VM
stack past its own registers, store `this` and the arguments there, and
call the entry. The call site, a small `repr(C)` record, holds what the
call checks at run time: the entry, the closure expected, how far the
callee's frame reaches. If a check fails, the same site is handed to the
runtime, which makes the call the slow way and may bind the site again.
If the callee's code exits, the runtime finishes the callee's frame in
the interpreter and returns its result to the compiled caller, which goes
on.

A direct call writes almost none of the callee's frame header: the
interpreter's header (code, inline caches, VM, return address, caller)
is written only if the callee leaves its compiled code.

## The calling convention

### Frames

An interpreter frame is a register file on the VM stack with a ten-word
header in front of it (`interp::HEADER`, see `src/interp.rs`'s module
docs):

| slot (words below `regs`) | holds | written by a direct call |
|---|---|---|
| 1 `BUDGET` | back edges left before tiering up | no |
| 2 `OSR_PC` | where the interpreter left to tier up; for compiled code, the address of the code that exited (`layout::EXIT_CODE_OFF`, 16 bytes) | by the callee's exit |
| 3 `OSR_ACC`, 4 `CODE`, 5 `ICS`, 6 `VM`, 7 `RET_PC`, 8 `CALLER` | the interpreter's state | no |
| 9 `FLAGS` | `CONSTRUCT` for a `new` frame, `CAPTURED` | 0 |
| 10 `FUNC` | the function object running (`layout::FUNC_OFF`, 80 bytes) | if the callee reads it |

Then `r0` (`this`), the parameters, and the locals.

A compiled function's frame holds its own registers, those of every frame
inlined into it, and registers past them (accessor windows, forwarded
calls' windows, the scratch register). `Lowered::nregs` counts them all.
A direct call's callee frame goes past all of them
(`Lowering::place_direct_frames`):

```text
caller regs                                     callee regs
|<---- out.nregs (own + inlined + extra) ---->|<- HEADER ->|r0 r1 ... |
                                                ^ FLAGS=0   ^ this, args, undefined
                                                ^ FUNC (if read)
base = out.nregs + HEADER (in registers from the caller's regs)
```

Every direct call of a compiled version uses the same `base`
(`Lowered::direct_base`): the frames never overlap the caller's live
registers, and two direct calls are never live at once. `extent` is the
highest callee register any setup writes, plus one; the caller's
register count becomes `base + extent`. If `base + extent` is past the
256 registers an instruction can name, every direct call of that
lowering goes through the runtime instead, from its original window: its
setup's loads and stores become `Nop`s.

A call through the runtime places its frame differently, just past the
calling (inlined) frame's own registers and extras (`frame_end`), over
registers that hold nothing across a call.

### What the caller writes

`Lowering::direct_setup` turns the call into ordinary instructions, then
the call:

- `this` into the callee's `r0`: the receiver for `Call`; for
  `CallUndefined`, the global object (sloppy callee) or `undefined`
  (strict), only if the callee reads `r0`; nothing for `new`, whose
  `this` the call itself allocates;
- each argument into `r1`, `r2`, …;
- `undefined` into every other register the callee may read before
  writing it (`entry_live`, from the callee's bytecode liveness);
- for a callee that reads its own function from the header
  (`reads_func`: one with upvalues, or a named function expression's
  `LdaCallee`), the function into `FUNC`: `set_frame_func` with the
  closure as a constant, or `set_frame_func_r` from the callee register
  for a site bound by code.

These are register stores like any other, placed by the register
allocator, so an argument already in a slot register is stored straight
from it. The registers written are recorded in the site (`CallSite::sets`).
No more arguments than the callee has parameters are passed directly:
the runtime path would need the extra ones where the fills go.

### What the callee expects

The callee is entered at its compiled entry with:

| | x86-64 | arm64 |
|---|---|---|
| frame (`regs`) | r13 = callee's `r0` | x21 |
| `acc` | r12 = `undefined` | x20 |
| number tag | r14 | x22 |
| exit cell (`ctx`) | r15, the caller's | x23 |
| result | rax | x0 |

`FLAGS` is 0: the frame is never a `new` frame, even for `new`; the
caller (`construct_direct`, `cloison_rt_construct`) makes `new`'s result
from its own `this`. The callee loads the parameters it keeps in slot
registers from its frame at entry, and zeroes, once per collection, the
registers dead at entry (`words_jne`, `clear_m`, `zero_m`), so stale
words don't keep garbage alive. It may use every other register: unlike
a C function, compiled code preserves no slot register. It returns with
`regs` as it found it.

The callee shares the caller's exit cell: an exit in the callee writes
its record there, and the caller sees it after the call.

### Call sites

Each call compiled code makes, direct or not, has a `jit::CallSite`.
Its first fields are the ones machine code reads, mirrored in
`layout::DirectSite` (the stencils' view; `same_layout!` checks the
offsets):

| field | meaning |
|---|---|
| `entry` | the bound callee version's entry; 0: call through the runtime |
| `closure` | the function the callee register must hold, or its `Code` for a site bound by code |
| `f_off` | the callee register's offset in bytes |
| `end_off` | where the callee's frame ends, in bytes from the caller's registers: `8 * (base + callee nregs + HEADER)` |
| `stack_end` | the VM stack's end |
| `native_limit` | address of `Vm::native_limit` |
| `this_shape` | for `new`: the shape `this` is allocated with, which the callee version is bound for |
| `ctor` | for `new`: a `CtorSite`, how to allocate `this` |
| `table` | the dispatch table for other callees, or null |

The rest is the runtime's: the VM, the operands (`op`, `f`, `w`, `argc`,
`frame`), the callee's and caller's `Code`, the bound version
(`target`, or `self_code` for a self call), and the binding state
(`claim`, `pending`, `bound`, `rebind`, `exits`, `retry`, `wait_hot`,
`misses`, `dispatch`, `by_code`, `sets`, `this_object`).

Sites belong to the lowering (`Snapshot::sites`), shared by the versions
compiled from it. A version whose call passes other types than the one
that claimed the site gets a copy of its own (`CallSite::fork`, kept in
`JitCode::forks`).

### Which calls are direct

`Lowering::emit_call` asks `direct_target`. A call is direct when its
cached callee is a bytecode function and:

- it isn't kept interpreted (`Code::interpreted`), except when that is
  only for its exception handlers (`Code::catches_only`, see
  [Exceptions](#exceptions)). Generators, async functions, a mapped
  `arguments`, a prologue that exits, and the bytecodes that need a full
  interpreter frame (`Scan::needs_frame`) keep a function out;
- it is of the calling code's realm: its frame must read its own realm's
  intrinsics, which the runtime swaps in; inlining it is refused for the
  same reason (`inlinable`). Both compare the realms directly rather than
  through `jit::other_realm`, so a native's `realm::NONE` is refused here
  too, which costs nothing (a native is not called this way);
- it doesn't read its arguments through its frame (`arguments`, a
  forwarding `apply`: `frame_args`);
- `this` isn't a possibly `null` or `undefined` value that a sloppy
  callee would see as the global object (`nullable_this`): the runtime
  converts it;
- for `new`, it is a constructor;
- the call passes no more arguments than it has parameters.

A sloppy callee that reads `this` gets a primitive receiver boxed. The
direct call can't box: unless the receiver is known to be an object, a
guard (`guard_this`) exits on a primitive one, and after
`MAX_PROPERTY_EXITS` such exits the call goes through the runtime.

A warm caller (`Tier::Warm`) calls directly only callees that are already
compiled: binding compiles the callee, which warm code shouldn't pay
for. A callee whose registers closures capture, and whose call countdown
hasn't run out, is bound only once it has (`wait_hot`).

### Binding

A site is bound when a caller version is generated, not when it is
lowered. For each direct call, the code generator takes the types of
`this` and the arguments at the call and calls `bind_direct`:

- an unclaimed site is claimed with those types and bound to a version of
  the callee entered with them (`direct_version`, which compiles it if
  needed, via `JitFunction::entry_version`);
- a site claimed with the same types is used as it is;
- a site claimed with other types (by another version of the caller) is
  forked;
- if the callee is being compiled (mutual recursion: its JIT state is
  borrowed), or the native stack is near its end (`stack::low`), or the
  callee is cooling after exits, the site is claimed and left `pending`:
  the first call through the runtime binds it (`bind_pending`).

If none of this works, the call falls back to the `call` stencil.

`CallSite::bind` sets `entry` and `end_off`, keeps the version alive in
`target` (a version replaced while it may be running goes to
`Caches::retired`), and records with `Vm::rely_through` that the caller
relies on what the callee's code took.

A self call (the callee is the function being compiled) is bound to the
version being generated, if its types fit that version's entry
(`self_sites`; the entry is filled in once the code is placed). Otherwise
it gets a forked, pending site, bound at its first call to a version for
its own types.

A function made into more than one closure, or with upvalues, is bound
by code (`binds_by_code`, `CallSite::by_code`): `closure` holds the
`Code`, and the call accepts any closure of it (`call_direct_code`).

`new` gets a `CtorSite` (`Lowering::ctor_site`): the heap's bump
pointers, the header of `this`, the constructor's `prototype` slot and
its objects' in-object capacity, with their values at compile time. As
long as those are unchanged, the stencil allocates `this` itself.

The call's result is predicted from the bound version's returns and
checked right after the call (`check_acc_int`, `check_acc_num`,
`check_acc_shape`): a mismatch exits with `BAD_RESULT`, and the caller is
compiled again without the prediction.

### Unbinding

A site's `entry` goes back to 0, so that calls go through the runtime,
when:

- the callee's code exits (`direct_exit`): the next call through the
  runtime binds it again (`pending`), to the code the callee compiles
  next; after `MAX_DIRECT_EXITS` (4) exits the site stays unbound until
  the callee has compiled again (`retry`);
- a field type the callee's code took generalizes (`unbind_calls`, from
  `Vm::rely_through`'s records): bound again at the next call, without
  waiting for the callee's cooling (`rebind`);
- the callee's code looks idle for `IDLE_UNBIND` full collections
  (`age_functions`; direct calls enter code unseen, so a site still in
  use binds again through the runtime, which counts as a use), or its
  code is retired (`retire_functions`).

A version bound before and replaced may still be running below on the
native stack; it stays in `Caches::retired` until no frame runs it.

### Dispatch for varying callees

A direct call whose callee register holds another bytecode function than
the one bound goes through the runtime. After `DISPATCH_AFTER` (8) such
misses, `rt_call` gives the site a `Dispatch`: sites of their own for
the other callees, bound with the same claimed types, found in a table
of `layout::DISPATCH` (1024) slots by the callee's address (or its code,
for a site bound by code), bits 4 and up (`layout::dispatch_slot`). The
call reads the table in its cold path, before calling through the
runtime. At most `MAX_DISPATCH_SITES` (256) callees get sites.

A callee is dispatched to only if entering it from this site's setup is
right (`CallSite::dispatched`): it is of the calling code's realm (the
realms compared directly, `realm::NONE` included, not through
`jit::other_realm`, so a native's "the caller's realm" is refused here
too), reads
at entry no register the setup didn't write, has the same strictness for
a call without a receiver, and doesn't need a receiver boxed that wasn't
guarded to be an object. A site
bound to one closure doesn't dispatch to a callee that reads its function
from the header, since the setup writes the bound closure there.

### The call itself

A direct call checks, in order:

1. the site has an entry;
2. the callee register holds `closure` (not for `call_direct_nc`, where a
   guard or `proven_callee` proved it; for `call_direct_code`, a function
   whose `Code` is `closure`);
3. the VM stack has room: `regs + end_off <= stack_end`;
4. the native stack has room: `sp >= *native_limit`.

Then it saves what must survive the call, sets `regs` to the callee's
frame, `FLAGS` to 0 and `acc` to `undefined`, and calls the entry. After
it, if the exit cell isn't `NO_EXIT`, the callee exited: the call is
finished by `cloison_direct_exit`. Then `leave_after_call` exits the
caller if the result is 0 (`EMPTY`: an error) or the caller's code epoch
changed during the call.

If check 1 or 3 fails, or 4, the call goes through `cloison_rt_call`
with the same site; if 2 fails, through the dispatch table first.

There are two ways to make the call:

- **`arch::direct_call`** (x86-64 and arm64): for `call_direct` and
  `call_direct_nc` in a VM frame, machine code of its own between
  stencils, followed by the `call_done` stencil (the result and epoch
  checks). Between stencils only the stencil state registers carry
  values, so it saves only the slot registers live after the call
  (`live_slots`: live to compiled code, to the interpreter after an exit
  there, or written back by an exit or a `Return`), plus, on arm64, the
  link register. The hot part is the checks, the frame switch and an
  indirect call; the exit, the runtime call and the dispatch lookup are a
  cold stub that jumps back, linked once placed (`arch::link_raw`).
- **The stencils' call to `cloison_rt_enter`**: `call_direct_code`,
  `construct_direct`, and any direct call outside a VM frame. The
  stencil makes the checks and calls through the region's wrapper for
  `cloison_rt_enter` (`arch::enter_wrapper`), which saves every slot
  register the version uses, as any runtime call's wrapper does, plus
  rbx, rbp, r11 and r13 on x86-64, checks the native stack, sets up the
  callee frame and calls the entry. The naked function
  `cloison_rt_enter` itself does the same for Rust callers
  (`cloison_rt_construct`).

### Exits

An exit in the callee's code writes its spilled registers, its record
and, in `OSR_PC`, the address of the code that ran, then returns to the
caller's call. `cloison_direct_exit` (`direct_exit`):

1. counts the exit against the site and unbinds it (not for an exit
   making a call the native stack had no room for, `Vm::redo_call`, nor
   for a tier-up of warm code, nor for an exception);
2. finds the version that ran from `OSR_PC`: the bound one, the self
   call's code, or a retired one rebound since from inside the call;
3. writes the callee frame's header (`write_frame_header`, no `CALLER`)
   and `FUNC`, materializes the objects the exit described, and runs the
   rest of the callee in the interpreter (`interp::drive`);
4. returns the result to the compiled caller, which goes on after the
   call.

### Exceptions

An exception in a callee without handlers ends its frame: `direct_exit`
closes its upvalues and returns `EMPTY`, the caller exits after the
call, and so on up to the nearest frame the interpreter runs, which
unwinds.

A callee with handlers (a `try`, a `for … of` or array pattern that may
close its iterator: `Code::catches_only`) is called directly too. Its
error exit writes the frame as any exit does, and `direct_exit` unwinds
from where its code left, in the interpreter, its handlers included
(`interp::drive_from`). That exit doesn't count against the site. Such
a callee is never inlined, and a call inside a `try` is never a self tail
call.

### The collector

A direct call has no safepoint of its own. Its callee's frame is in the
VM stack, which the collector scans word by word up to the deepest frame
there may be: past the frame a runtime call that may collect passed it
(`rt_call_at!`, `layout::TAKES_FRAME`; `cloison_rt_call` calls
`Vm::safepoint` with its frame) and the VM stack addresses on the native
stack (`Vm::vm_stack_top`). The slot registers saved around the call are
on the native stack, whose words below the outermost compiled run are
marked as roots and pin what they point to. The header words a direct
call leaves unwritten are scanned as any other VM stack word.

The site keeps the closure it checks alive (`Heap::keep`), and a
dispatch table its closures (`Dispatch::kept`).

### Stack limits

Each compiled callee runs on the native stack, one call deeper than its
caller. A run allows compiled calls `interp::NATIVE_STACK` (1 MiB) of
native stack (`Vm::native_limit`), less on a thread with less stack
left than that: never past `stack::floor_at`, the thread's stack end
plus a reserve (a quarter of the stack, at most 256 KiB), found once
per thread from its attributes. On such a thread natives keep part of
what is left below the limit (half, up to `NATIVE_EXTRA`); on a stack
that isn't the thread's own (a host's coroutine), the floor is unknown
and never reached, as before. Past it, the direct call's check
fails and the call goes to `cloison_rt_call`, which, seeing the stack
low, sets `Vm::redo_call` and returns: the caller exits before the call,
and the interpreter makes it in its own frames. When the VM stack check
(`end_off`) fails, the runtime makes the call, and throws a `RangeError`
if the frame doesn't fit there either.

Binding has its own limit: compiling a callee binds its own direct
callees, which compiles them, so near the thread's stack end
(`stack::low`) `direct_version` leaves the site pending instead.

## Why it is designed so

Calling through the runtime costs a Rust call, a frame header written in
full, arguments copied, and a lookup of the version to run
(`cloison_rt_call`, `vm_run`). The direct call removes each of these:

- **The caller sets up the frame.** The callee's frame is part of the
  caller's register file, so its stores are ordinary register stores and
  the call copies nothing; `undefined` goes only into registers the
  callee reads. The runtime path, when taken, finds the arguments in the
  same window.
- **The site is data, not code.** Entry, closure and frame size are read
  from the site, so a site can be bound after the caller is compiled
  (mutual recursion), unbound when the callee's code goes stale, and
  bound again, without recompiling the caller.
- **One site per caller version and types.** The callee version is chosen
  for the types the caller passes, so the callee's entry checks nothing.
- **No header.** The interpreter's header is needed only by the
  interpreter, written on the exit path only.
- **Exits finish in the interpreter, in place.** A callee exit doesn't
  unwind the caller: the callee's frame is completed and run to its end,
  and the caller continues compiled.

Measured effects, by commit:

- "Give each version its own direct call sites" (2026-10-08): DeltaBlue
  ×1000 387 to 350 ms; versions for other types had called through the
  runtime.
- "Call directly at polymorphic call sites" (2026-10-08): 350 to 333 ms;
  about 460k calls a run had gone through the runtime.
- "Skip the JIT's closure check for a proven callee" (2026-10-08): 348 of
  DeltaBlue's 484 direct call sites use `call_direct_nc`; about −1%.
  Instructions off the call's critical path barely count.
- Before the wrapper went, the call protocol was 21% of DeltaBlue ×1000
  (the enter wrapper 15%, `call_direct` 5%, entry and return 1.5%), and
  about 60 instructions a call besides the body.
- "Drop the toi_rt_enter wrapper on x86-64" (2026-10-09; the wrapper was
  then named `toi_rt_enter`): `arch::direct_call`. fib and mutual
  recursion −18%, DeltaBlue −4.8% (Octane ~46700 to ~48300), hot code
  +6%. The arm64 version, the same day, ran DeltaBlue in 12.2 s under
  qemu against 13.4.
- "Bind self calls to a JIT version for their types" (2026-10-13):
  EarleyBoyer −18% cycles (43M self calls had gone through the runtime).
- "Bind JIT calls to multi-closure code by code" (2026-10-13):
  EarleyBoyer −0.7% instructions.
- "Find a varying direct callee's site in a table" (2026-10-13): gbemu's
  `OPCODE[op](this)` calls through the runtime 8.95M to 0.26M, gbemu
  cycles −17%; peak RSS 99.5 to 108 MB.
- "Lay out direct calls with the call as fall-through" (2026-10-27): the
  runtime arm cold; `call_direct` 41 to 26 instructions on x86-64,
  `call_direct_code` 50 to 27.

## Implementation

### Files

- `src/layout.rs`: `DirectSite`, `CtorSite`, `DISPATCH`,
  `dispatch_slot`, `FUNC_OFF`, `EXIT_CODE_OFF`: what the stencils and
  the JIT share.
- `src/interp.rs`: the frame header (`HEADER`, `FLAGS`, `FUNC`,
  `set_frame_func`, `write_frame_header`), `call_from_jit` (the runtime
  path), `NATIVE_STACK`, `native_stack_low`, `drive`, `drive_from`.
- `src/vm.rs`: `Code::interpreted`, `Code::catches_only`,
  `Code::uses_callee`, `Code::closures_made`, set when a module loads;
  `Vm::native_limit`, `Vm::redo_call`, `Vm::rely_through`.
- `stencils/stencils.rs`: the stencils below.
- `src/jit.rs`: everything else.

### Lowering (`src/jit.rs`, `impl Lowering`)

The call cases of the lowering loop, in order: a self tail call
(`tail_call`, `emit_tail_call`); a call that never ran (bails); inlining
(`inline_targets`, `inline_target`, `inline_ctor`); several cached
callees (`cached_callees`: a guard per case with `next_case`, then
`emit_call(…, guarded = true)`); otherwise `emit_call`.

- `call_site`: a fresh `CallSite`, with `stack_end`, `native_limit` and
  `frame = frame_end(…)`.
- `emit_call`: `direct_target`, the `this` guard (`guard_this`),
  `proven` (`guarded` or `proven_callee`), the `Prop::Call` (site,
  direct, proven, the caller's epoch and its address), then
  `direct_setup` or a plain call.
- `direct_target`: the conditions above; records `root_func` for a
  callee with one closure, the `CtorSite` for `new`, `self_call`,
  `wait_hot`, `by_code`, and keeps the closure alive.
- `direct_setup`: the stores, numbered relative to the callee frame;
  pushes a `DirectSetup`.
- `place_direct_frames`: after lowering, moves every setup's stores and
  window to `base`, sets `CallSite::frame`, `w` and
  `CtorSite::this_off`, or turns the calls back into runtime calls.

### Code generation (`JitCode::compile_region` in `src/jit.rs`)

- Stencil choice (`select_types`): `Prop::Call { direct: true }` selects
  `construct_direct` for `new`, `call_direct_nc` when `proven`, else
  `call_direct`; the result prediction adds its check.
- Binding: before emitting, each direct call's site is bound with the
  call's types (`call_types`, `bind_direct`), forked, or the call
  falls back to `call`. Self sites are collected in `self_sites`, and
  their `entry` set once the code is placed (`JitCode::into_rc` sets
  `self_code`).
- Emission: `call_direct` on a site bound by code becomes
  `call_direct_code`; `set_frame_func` or `set_frame_func_r` comes before
  the call when needed; in a VM frame, `call_direct` and
  `call_direct_nc` become a raw piece from `arch::direct_call` (hot part
  in line, cold part as a stub, linked by `raw_links`) followed by
  `call_done`. `CLOISON_JIT_LOG` names that piece `direct_call`.
- Exits after a call carry `AFTER_CALL` (and `BAD_RESULT` for a failed
  prediction); their spills are those live after the call.
- The wrappers: one per runtime function a version calls, built with
  the slot registers it uses; `cloison_rt_enter`'s is
  `arch::enter_wrapper`.

### Stencils (`stencils/stencils.rs`, "Calls")

| stencil | does |
|---|---|
| `call` | through the runtime: `cloison_rt_call(regs, site)` |
| `call_direct` | the checks, `dispatched` on a closure mismatch, `cloison_rt_enter` through the wrapper, else `cloison_rt_call` |
| `call_direct_nc` | as `call_direct`, without the closure check or dispatch |
| `call_direct_code` | as `call_direct`, comparing the callee's `Code` |
| `construct_direct` | as `call_direct`, allocating `this` from the `CtorSite` (bump, header, zeroed slots, into `r0`), then `cloison_rt_construct_done` unless `done_shape`; `cloison_rt_construct` when it can't allocate |
| `call_done` | after `arch::direct_call`: `leave_after_call` |
| `set_frame_func` | `imm64` (the closure) into the callee's `FUNC` |
| `set_frame_func_r` | the callee register's value into the callee's `FUNC` |
| `lda_callee`, `lda_callee_fr` | read the function from `FUNC` (frame 0) or where an inlining guard wrote it |

`leave_after_call` exits if the result is 0 or the epoch word at
`imm64b` isn't `imm`. `rt_call_enter!` calls the wrapper with the tag and
`ctx` registers as inputs, since the wrapper passes them on to the
callee. `dispatched` is the table lookup, with its own VM stack check.

### Runtime (`src/jit.rs`)

- `cloison_rt_call` / `rt_call`: a safepoint; the dispatch miss count
  and `CallSite::dispatched`; rebinding after `retry`; `bind_pending`;
  then `interp::call_from_jit` makes the call.
- `cloison_rt_enter`: naked asm, x86-64 and arm64; used by
  `rt_construct`.
- `cloison_direct_exit` / `direct_exit`: see [Exits](#exits).
- `cloison_rt_construct` / `rt_construct`: allocates `this`, checks
  `this_shape`, enters; `cloison_rt_construct_done` records `done_shape`.
- `bind_direct`, `direct_version`, `CallSite::{bind, bind_pending, fork,
  dispatched, drop_targets}`, `unbind_calls`, `age_functions`,
  `retire_functions`.
- `live_slots`, `DirectConsts`, `EnterConsts`, `RawCall`.
- `arch::direct_call`, `arch::enter_wrapper`, `arch::link_raw`, per
  architecture (`mod arch` for x86-64 and arm64).

### Observing

- `CLOISON_EXITS=1` counts calls through the runtime per site
  (`rt_call <callee> entry=… pending=… exits=… claim=… bound=…`), keyed
  by the site's bound callee, not the one called, and the exits of
  direct callees.
- `CLOISON_JIT_LOG=1` lists each version's pieces: `call_direct`,
  `call_direct_code`, `construct_direct`, or `direct_call` then
  `call_done`.
- `JitFunction::bound_direct_calls` counts the bound sites of a
  function's current lowering (for tests).

## Possible improvements

- **Bound entries as immediates.** A site bound at compile time and kept
  bound for the code's life (an unbind making the caller recompile
  instead) could call its entry with `call rel32` (JIT code comes from
  one 1 GiB reservation, `EXEC_RESERVE`, so it reaches), with no entry
  test and no loads from the site. Judged worth 1–2% on DeltaBlue, at
  the cost of invalidating callers.
- **Callee-saved slots.** The caller saves every live slot register,
  since the callee preserves none. Saving in the callee's prologue only
  the slots it uses would cut the saves for small callees; it changes
  the stencil ABI and every entry and exit.
- **Arguments in registers.** The caller stores the arguments into the
  callee's frame and the callee loads them back. Passing some in the
  slot registers the callee's version assigns them (known at binding)
  would save a store and a load each; exits would spill them first.
