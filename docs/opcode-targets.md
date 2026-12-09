# Opcode targets: stencils against handwritten code

A target is the code a person would write for a stencil's hot path, under
the same contract as the stencil: the same value encoding, registers,
frame, guards, exits and runtime calls. Each target is a comment next to
its stencil in `stencils/stencils.rs`, and `scripts/stencil-targets.py`
compares it with the code the JIT copies. This document explains how the
targets are set and checked, gives the status by area, and keeps the
reasoning behind the targets and the gaps left. It covers x86-64;
`docs/arm64-targets.md` is the arm64 counterpart.

## Conventions

Registers (see the table at the top of `stencils/stencils.rs`):

| | x86-64 | arm64 |
|---|---|---|
| `acc` (int32: low 32 bits, high bits 0 or the tag; otherwise boxed) | r12 | x20 |
| `regs` / `tag` / `ctx` | r13 / r14 / r15 | x21 / x22 / x23 |
| slots `u<k>`/`g<k>` (raw int32, zero-extended / boxed) | rdi rsi rdx rcx r8 r9 | x24–x28, x0–x6 |
| `facc`, `f<k>` (unboxed doubles) | xmm0, xmm1–7 | d0, d1–7 |
| scratch | rax r10 r11 rbx, xmm8–15 | x8–x17, d16–d31 |

The keyed stores and `tset_*` take their key in r11 (x15 on arm64),
zero-extended, set by a `key_*` piece just before them.

Values: null = 0x2, undefined = 0xA, false = 0x6, true = 0x7. Every
value that is neither a cell nor a number is below 0x20.

Object layout used below: the shape at byte 0, the class byte at 8, an
array's or typed array's length at 12, out-of-line properties at 16,
elements at 24, in-object slots from 32. A shape's prototype is at 0x20.
The frame's function is at `[regs - 80]` (`FUNC_OFF`).

In the listings, `a` is a slot holding a register operand (esi / w25), `L`
a jump target, `exit` a side exit (whose stub may undo an in-place
result). Stencils are plain Rust by default. Inline asm is used where LLVM
can't reach the target and the gap costs speed.

## Setting and checking targets

A target is a comment just above or next to the stencil:

    // target <arch> <key>: <n> [now <m>] [fallthrough <k>] <ideal code or note>

- `<arch>` is `x86_64` or `aarch64`.
- `<key>` is a glob over stencil keys: the stencil's name with each slot
  written as `build.rs`'s templates write it (`_g{}`, `_u{}`, `_f{}`).
  Several globs are separated by commas, and one starting with `!`
  excludes (`shl_smi_i_*,!shr_smi_i_0`).
- `<n>` is the target, in instructions.
- `now <m>` records a known gap: the stencil is `<m>` instructions.
- `fallthrough <k>`: the target is for another path than the one LLVM
  laid out as the fall-through (often a number store, or the runtime
  call), which is `<k>` instructions. The note names the path the target
  is for.

What is counted: the instructions from the stencil's start, as the JIT
copies it (after `build.rs`'s rewrites), to its first unconditional jump,
leaving that jump out when it goes to `cloison_continue` (the JIT drops
it when the next piece follows). What follows that jump is cold: exits
moved off the fall-through, slow paths. A loop is counted once.

The script reports each annotation as:

| status | meaning | `--check` |
|---|---|---|
| `ok` | at or below the target | passes |
| `gap` | over the target, at or below its `now` | passes |
| `over` | over its `now`, or over a target with no `now` | fails |
| `path` | a `fallthrough` target whose fall-through count is unchanged | passes |
| `changed` | a `fallthrough` target whose fall-through count moved | fails |
| `stale` | the key matches no stencil | fails |

A stencil reported `ok` while its comment still says `now <m>` has closed
its gap: drop the `now`.

Usage:

    cargo build --release                                  # x86-64 stencils
    cargo check --release --target aarch64-unknown-linux-musl  # arm64 stencils
    python3 scripts/stencil-targets.py [--arch x86_64|aarch64] [--check] [--all]
    python3 scripts/stencil-targets.py --counts run1.txt ...   # rank families by CLOISON_COUNT output
    python3 scripts/stencil-targets.py --show 'get_own_g{}'    # count of the hot path and the whole stencil
    python3 scripts/stencil-targets.py --disasm 'set_own_nc_g{}'

`--disasm` shows the code as the JIT copies it. `scripts/stencils-asm.sh
[aarch64]` disassembles the raw object instead, with its relocations but
before `build.rs`'s rewrites (stub folding, final-branch swaps, the
`-mc-relax-all` variant), so its counts can differ. The check is not in
CI: run it after changing a stencil, `build.rs` or the toolchain.

How a target is judged: write the ideal sequence by hand first, on both
architectures, for the hot cases, under the stencil's contract. A
different design that would do better (another value encoding, a new
relocation) is noted apart, not counted in the target. Then tune the Rust
(or write asm) to reach it. If LLVM won't and the cost is small, record
the gap with `now`.

Toolchain changes: `scripts/stencil-snapshot.sh [aarch64]` records every
stencil's code under `$STENCIL_SNAPSHOTS/llvm-<version>-nightly-<date>/`;
`--compare` and `--diff NAME` show what a new LLVM changed. The toolchain
is pinned (`rust-toolchain.toml`, nightly 2026-10-06, LLVM 23.1.3): take a
snapshot on both sides of a bump, and run the check on both.

## Status

On master as of 2026-12-04 ("Call getters at load sites given up on"),
`--check` passes on both architectures:

| | stencils (keys) | families | with a target | annotations | ok | gap | path |
|---|---:|---:|---:|---:|---:|---:|---:|
| x86-64 | 1952 (1329) | 571 | 320 | 392 | 280 | 83 | 29 |
| arm64 | 1715 (1444) | 631 | 253 | 321 | 208 | 93 | 20 |

x86-64 annotations by area:

| area | ok | gap | path |
|---|---:|---:|---:|
| Arithmetic and bitwise | 56 | 19 | 0 |
| Compares and branches | 25 | 14 | 9 |
| Moves, spills, conversions, `key_*` | 43 | 2 | 0 |
| Named access (own, out-of-line, prototype, transitions, megamorphic) | 30 | 13 | 5 |
| Keyed access (arrays, runtime paths) | 15 | 12 | 12 |
| Typed arrays (`tget`, `tset`) | 79 | 11 | 0 |
| Arrays: `push`, `pop`, `length` | 11 | 6 | 0 |
| Allocation (`create_object`, `create_array`, `super_constructor`) | 8 | 2 | 0 |
| Upvalues and globals | 4 | 1 | 3 |
| Calls and frames | 9 | 4 | 0 |

Most gaps are one or two instructions. The families with no target were
each under 0.05% of the executed compiled code (`CLOISON_COUNT`, averaged
over Octane) when every hot stencil was judged on 2026-10-26. Some
families added since have targets (`super_constructor`, `lda_callee`,
`get_named_rt_j_*`); the others have not been judged. Families with an arm64 target and no
x86-64 one, and the reverse, are listed by the script.

17 x86-64 annotations (`get_own`, `get_oop`, `get_proto`, `get_length`,
`get_keyed`, `get_keyed_i_sh`, `check_shape`, `check_acc_shape`,
`guard_cell`) and one on arm64 (`exit`) are `ok` with a `now` left over:
their gap closed with the cell test's `lea` (below).

## Targets by area

The sections are named as the stencils' comments cite them ("group 1",
"group 2", "group 3", "strings", "switch").

### Group 1: arithmetic, comparisons, strict equality

All at target on x86-64 unless noted.

**`SubSmi k`** (`acc - k`) is compiled as `AddSmi -k` (k ≠ INT32_MIN), so
every `AddSmi` fusion applies:

    x86-64:  add r12d, -k ; jo exit          (in place; the stub undoes it)
    arm64:   subs w20, w20, #k ; b.vs exit

**`Sub r`** (`r - acc`), both int32: `mov eax, esi; sub eax, r12d; jo exit;
mov r12d, eax` (`sub_ii`, 4). `x = x - y` on two int32 slots runs in
place: `sub esi, edi; jo exit` (`subr_ii_u{}_u{}`, `sub_into_u{}`).

**`MulSmi k`**, int32 acc: `imul eax, r12d, k; jo exit; mov r12d, eax`
(`mul_smi_pos_i`, 3). k < 0 adds `test eax, eax; jz exit` (0 · k is -0);
k = 0 is `test r12d, r12d; js exit; xor r12d, r12d`.

**`Mul r`**, both int32: the product, and on a zero product a sign check
out of line (`0 · -n` is -0):

    mov eax, r12d ; imul eax, esi ; jo exit ; test eax, eax ; jz zero ; mov r12d, eax
    zero: mov r10d, r12d ; or r10d, esi ; js exit ; xor r12d, r12d

**`Div r`, `DivSmi k`**: always a double:
`cvtsi2sd xmm0, esi; cvtsi2sd xmm8, r12d; divsd xmm0, xmm8` (`div_ii`, with
the `xorps` that breaks `cvtsi2sd`'s false dependency: 5).

**Shifts by a constant**, int32 acc, in place, the count in the stencil's
name: `shl r12d, k` / `sar` / `shr` (1). `>>> 0` of a negative int32 is
above 2^31: `test r12d, r12d; js exit` (`shr_smi_i_0`).

**Comparisons.** For int32 operands every relation reduces to `<` or its
negation, with the operands in either order, so the compare-and-branch
stencils are `jlt`/`jge` (`acc < r`), `tlt_jt`/`tlt_jf` (`r < acc`), and
their forms against a constant (`jlt_smi_i`, `jge_smi_i`; `<=` and `>` are
`< k + 1`): `cmp r12d, esi; jl L` (2). Doubles use `ucomisd` with the
unordered-safe condition (`a > b` as `ucomisd a, b; ja`, never `jb`, which
is true on NaN). As a value:

    xor eax, eax ; cmp esi, r12d ; setg al ; lea r12, [rax + 6]      (4)

LLVM emits `or 6; mov` for the `lea` (`test_lt_ii` & co., one over).

Against a double kept unboxed, `acc` typed nothing (`jlt_f{}`,
`tlt_j?_f{}`, 7; `teq_j?_f{}`, 9 and 10 with `jne; jnp` for NaN): the
number tests (`test r14, r12; je rt; cmp r12, r14; jae int`), the int32
converted (`xorps; cvtsi2sd`) or the double unboxed (`lea; movq`), then
`ucomisd; jcc L`; the runtime call in the `__slow` helper. `add_f{}`
(9) the same, with `addsd` and the sum boxed (`movq; sub r12, r14`).

**`TestStrictEqual r`**: int32 both, `cmp esi, r12d; je L` (`teq_j?_ii`).
Non-doubles: one 64-bit compare of the boxed bits. Doubles: `ucomisd`
(NaN ≠ NaN, +0 = -0).

**`TestUndefined` / `TestNull`**: `cmp r12, 10; je L` (`tund_j?`,
`tnull_j?`, 2). Nothing when the type says acc is an object or a number.

**`TestNullish`** (`acc == null`): `lea rax, [r12 - 2]; test rax, -9; jz L`
((x − 2) & ~8 is 0 only for 2 and 10). LLVM builds the `lea` as `mov; add`
(`tnsh_j?`, one over).

### Group 2: arrays' length, allocation

| stencil | target | status |
|---|---|---|
| `get_length_nc_<loc>` (the receiver known to be an array) | `mov r12d, [rsi+12]` | ok |
| `get_length_<loc>` | cell test (2), class test, load | ok (11) |
| `create_array` (`[]`) | inline bump allocation | ok (15) |
| `create_array_n` | bump, then a countdown fill loop (asm) | 45 against 42 |
| `create_object_<n>` (n ≤ 8) | bump (`lea; cmp; ja`), shape, header, slots zeroed 16 bytes a store | ok (15–19) |
| `create_object` (n > 8) | the same with a loop | 33 against 28 |
| `super_constructor` | below | ok (7) |

The cell test is `lea rax, [r14+2]; test rsi, rax; jne exit` (2026-10-27,
`is_cell_g`). A few stencils (`tget_*_chk` among them) still build the
mask as `mov rax, r14; or rax, 2` (3). The write barrier tests the value
otherwise (below).

`super_constructor` is `super(…)`'s parent constructor, read before its
arguments run (ECMA-262 13.3.7.1, GetSuperConstructor): the prototype of
the class in `acc`. A class is a bytecode function, an ordinary object, so
its shape holds its prototype. Anything else exits, and the interpreter
throws or reads another object's.

    x86-64:  lea rax, [r14+2] ; test rax, r12 ; jne exit
             cmp byte [r12+8], 2 ; jne exit
             mov rax, [r12] ; mov r12, [rax+0x20]                    (7)
    arm64:   cell test (3) ; ldrb w8, [x20, #8] ; cmp w8, #2 ; b.ne exit
             ldr x8, [x20] ; ldr x20, [x8, #0x20]                    (8)

### Strings

| stencil | target | status |
|---|---|---|
| `lda_constant` (a non-double constant) | `movabs r12, imm64` | ok |
| `lda_constant_f` (a double) | `movabs rax, imm64; movq xmm0, rax` | ok |
| `tid_j?_<loc>` (`==`/`===` of two non-string objects) | `cmp rsi, r12; je L` (2) | 4: LLVM copies the slot into `acc` after the compare (`jne; mov r12, rsi; jmp L`) |
| `"v" + i` | inline concatenation | the generic `add`, through the runtime |

### Generic equality, booleans

`teq_j?_<loc>` and `test_eq_<loc>` (`==`) decide equal bits, nullish and two
non-string cells inline. The target is the int32 case first (6); LLVM lays
out equal bits as the fall-through (12–14), so they are `path`. Two objects
take 30 (`loose_eq_fast` in plain branches). `tseq_j?_m` and `test_seq_m`
(`===`) are the same: the target is the unequal path by hand (17, 14), the
fall-through equal bits (9, 10).

The boolean branches use `asm goto` (`jump_if_bits`): `jtrue` and
`jfalse` are `cmp r12, 7; je L` (2), `jtofalse` and `jtotrue` 4. Their
`__slow` helpers are 6–7 against 4: a `push rax` that belongs to the call
path.

### Named access

| stencil | target | status |
|---|---|---|
| `guard_cell`, `check_shape` | cell test (2), `movabs rax, S; cmp [rsi], rax; jne exit` | ok |
| `get_own_nc`, `get_own` | `mov r12, [rsi+off]`; with the guard, 7 | ok |
| `get_oop`, `get_proto` | the guard, then one or two loads (8) | ok |
| `set_own`, `set_tr` (guard, store, barrier) | 24, 26 | 26–29: the barrier's layout |
| `set_own_nc`, `set_tr_nc`, `set_oop_nc`, `set_tro_nc` | 17–26 | gap or `path`: the barrier's layout |
| `get_named_rt` (megamorphic: a probe of the shape's table) | 23 | 25 (`_m` 28: a `push rbp`) |
| `get_named_rt_j` (the same, at a site given up on, calling getters) | 23 | 28: `get_named_rt`'s and a `push rbp` and a copy for the getter's probe (`_m` 30); a getter's hit 37 |
| `set_named_rt` | 42 for an any-value field | `path` (25); `_m` 54 |
| `set_named_rt_i` | 27 (no barrier for an int) | 28 |
| `test_instanceof_m` | 21 | 27 for a plain function (30 for a function of the cache's third entry): the function's entry picked by its offset; spills for the walk on a miss |

A polymorphic access is a chain of shape compares on one receiver, each
`movabs rax, S; cmp [rsi], rax; je B` after one cell test; the bodies are
`_nc` accesses. Consecutive accesses on one receiver repeat the dispatch
unless the shapes extend one another.

### The write barrier

Every store of a value that may be a cell into a heap object runs the
barrier after the store (`barrier_asm` on x86-64, one asm block with
fixed scratch registers):

    mov [rdi+off], r12
    test r12, r14 ; jnz done            ; a number
    cmp r12, 0x20 ; jb done             ; not a cell
    movabs rbx, meta ; shr rax, 4
    cmp byte [rbx+rax], 0x80 ; je done  ; a young host
    ...                                 ; the value's YOUNG | COLOR | EVAC (0x8b) against the host's
    shr r10, 7 ; mov byte [rbx+r10], 1  ; the card mark

The target puts the card mark out of line (16 for an old host). LLVM lays
it out in the fall-through, so the count follows it: `set_own_nc` 21
against 17, `set_tr_nc` 23 against 19. In the `_m` forms, the oop stores,
`sta_upvalue` and `sta_global`, LLVM made the number store the
fall-through (6–13), so those targets are `path`.

### Keyed access

The key is in r11 from `key_u<k>` (`mov r11d, esi`, 1), `key_g<k>` (`cmp
rsi, r14; jb exit; mov r11d, esi`, 3) or `key_m` (4). One stencil per
receiver location, not per key slot.

| stencil | target | status |
|---|---|---|
| `set_keyed_nc_n` (array of a known shape, numbers) | `test r14, r12; je exit`, bounds, store (6) | ok |
| `set_keyed_nc_ia` (an int32 value into int, number or any elements) | `cmp [rdi+12], r11d; jbe; or r12, r14; mov r10, [rdi+24]; mov [r10+r11*8], r12` (5) | one over: a `mov eax, r12d` before boxing |
| `set_keyed_nc_i` (an int32 value, the elements' type checked) | 8 | one over, the same |
| `set_keyed_nc` (an `Ext` receiver: the type dispatch) | 22, the barrier in place | `path` (the code-2 case falls through) |
| `set_keyed`, `set_keyed_ap` (append) | 31, 37 | `path` (21, 22) |
| `set_keyed_rt` (any receiver: the interpreter's own-element path inline, the runtime in `__slow`) | 29 | `path` (18) |
| `set_keyed_rt_i` | 15 | 17: the key loaded and checked from memory |
| `get_keyed`, `get_keyed_sh` | 16 | ok; `_sh` one over |
| `get_keyed_i_nc`, `_i_np`, `_i_sh` (an int32 key, the array known) | 8–14 | ok |
| `get_keyed_i` | 14 | `path`: the rarer classes laid out inline and jumped over (20 counted, 15 run) |
| `get_keyed_rt` | 16 | 17; its `__slow` 10 against 8 (`push`/`pop` around the call) |

### Typed arrays

`o` in rsi, `i` in acc or r11, the kind known from the receiver's shape:

    load u16:   cmp [rsi+12], r12d ; jbe exit ; mov rax, [rsi+24] ; mov r10d, r12d ; movzx r12d, word [rax+r10*2]
    store b16:  cmp [rsi+12], r11d ; jbe exit ; mov rax, [rsi+24] ; mov [rax+r11*2], r12w
    kind check (`_chk`): cell test ; mov eax, [rsi+8] ; and eax, 0xff00ff ; cmp eax, 7 | kind<<16 ; jne exit

(`mov r10d, r12d` in the load: acc's high half may be the tag.) A typed
array held in a constant global folds to a constant of known kind, so its
accesses drop `_chk`.

| stencil | status |
|---|---|
| `tget_<w>_<loc>` | ok (5; `tget_f32` 8), but `tget_i8`/`i16` one over (`movsx rax; mov r12d, eax`) |
| `tget_<w>_chk_<loc>` | one over: the kind's immediate held in a register (`mov r10d, imm; cmp eax, r10d`), and the cell test is still the 3-instruction form |
| `tset_<case>_<loc>` | one over: the key zero-extended again (`mov r10d, r11d`) |
| `tset_<case>_chk_<loc>` | two over, as above |
| `tset_<b>_a_<loc>` (a value typed nothing; b8, b16, b32) | the double laid out first: bounds (3), the number tests (`cmp r12, r14; jae int; test r14, r12; je exit`), the double unboxed, `cvttsd2si` with an overflow test, the store: one over (17 against 16; the int32's store out of line) |
| `tset_c8_a_<loc>`, `tset_c8_f_<loc>` | ok (14, 8): `cvtsd2si` rounds half to even (`frintn` on arm64), `cmp r10, 256; jae out`, out of range 255 or 0 by the sign out of line |
| `tset_f32_a_<loc>`, `tset_f64_a_<loc>` | ok (12, 11) |
| `check_acc_key` (a key typed nothing) | ok (2): `cmp r12, r14; jb slow`, a double naming an index made an int32 in `__slow` |

`get_keyed_rt` and `set_keyed_rt` read and write typed arrays of any
compiled kind in their `__slow` helpers before the runtime call
(`typed_load_any`, `typed_store_any`): class, int32 key, bounds and
buffer (10), then the kind read from the header and branched on by
ranges (a `match` would be a jump table).

### Group 3: bitwise on registers, `~x`, `-x`, ToNumber, upvalues

**Bitwise on two registers**, int32 both: `and r12d, esi` (or, xor: ok).
Shifts by a register need the count in cl, and rcx is slot 3:

    target:  shl r12d, cl                       (the count already in rcx), or `shlx r12d, esi, r12d` with BMI2
    emitted: mov rax, rcx ; mov rcx, r12 ; mov r12d, esi ; shl r12d, cl ; mov rcx, rax      (5)

`>>>` adds `test; js exit` (8 against 4). `shlx` needs BMI2: a
`-Ctarget-cpu` or a stencil set chosen at run time. On arm64 they are one
instruction (`lsl w20, w25, w20`).

**`~x`**: `not r12d` (`bit_not_i`, 1). **`-x`**, int32: `test r12d,
0x7fffffff; jz exit; neg r12d` (0 gives -0, INT32_MIN gives 2^31: both
exit; `neg_i`, 3). Double: `movabs rax, 1<<63; movq xmm8, rax; xorpd xmm0,
xmm8` (`neg_f`, 3). All ok.

**ToNumber** (`x++`'s old value): nothing when acc is known a number;
otherwise `test r12, r14; jz exit` (`check_acc_num`, 2, ok).

**Upvalues.** The frame's function is in the header; its cells follow its
in-object slots, the same number for every function object with
upvalues; a cell points to the variable:

    lda_upvalue k:   mov rax, [r13-80] ; mov rax, [rax + off] ; mov rax, [rax] ; mov r12, [rax]   (4, ok)
    _c (one closure: the cell a constant):  movabs rax, cell ; mov rax, [rax] ; mov r12, [rax]      (3, ok)
    lda_callee:      mov r12, [r13-80]                                                              (1, ok)
    lda_callee_fr:   mov r12, [r13+imm32]      (an inlined frame's function, written by its guard)  (1, ok)

`lda_upvalue_far` (an offset past the immediate's range) is 6 against 5:
LLVM zero-extends the offset twice. `sta_upvalue` is `path` (the open
upvalue falls through, 10). `set_frame_func` (no x86-64 target) stores
the function with `mov r10d, off; movsxd r10, r10d; mov [r13+r10], rax`
where `mov [r13+off], rax` would do: the offset can be negative.
`set_frame_func_r` is 5 against 3 for the same reason. Both run once per
call to a function with upvalues.

### `switch`

A case on an int32 is `cmp r12d, k; je L` (`jseq_smi_i`, ok). A dense
`switch` is a chain of them; the target would be a jump table (`cmp eax,
n; ja default; jmp [table + rax*8]`), which needs a table of patched
addresses in JIT memory. Not done.

### `for … in`

`for_in_keys` builds a fresh array of strings through the runtime each
time; V8 keeps an enumeration cache per shape. The loop then reads the
keys' array with the generic stencils. Not done.

### Calls

| stencil | target | status |
|---|---|---|
| `callee_jne` (polymorphic inlined call) | `movabs rax, F; cmp rdi, rax; jne next` | ok (3) |
| `call` | 13: the call, the result's test, `cmp dword [epoch], imm32; jne exit` | 14: the epoch's immediate through a register |
| `call_done` | 5 | 6, the same |
| `call_direct_code` | 26: the direct call as the fall-through | 27, the same |
| `call_leaf` (a leaf native, `Insn::native` 13) | `push rax; movabs r11, f; mov rax, r12; lea rsp; call; lea rsp; test rax, rax; je exit; mov r12, rax; pop rax` (`push`/`pop` align the call; 0 for a cell argument) | ok (10) |
| `math_max_ff_m`, `math_min_ff_m` (two doubles) | the double: `mov rax, [r13+k]; cmp rax, r14; jae int; add rax, r14; movq xmm8, rax; ucomisd xmm0, xmm8; jp nan; jne ne; and r10, rax; movq xmm0, r10` (`or` for `min`: ±0 by the bits), the unequal (`cmova`) and NaN out of line | ok (12) |

### Arrays: `push` and `pop`

| stencil | target | status |
|---|---|---|
| `array_push_i_nc` (int32 value) | capacity, store, length; `or r12, r14` boxes (13) | 14: boxes through `mov r10d, r12d` |
| `array_push_nc` (any value) | 38, with the barrier's cell test as plain tests | 42; `_m` 45, the receiver loaded again |
| `array_pop_nc` | 13, `sub eax, 1; jb empty` | 14: `test; je; dec` |

### Arithmetic in place

`add_ii` and `inc_i` are 4 against 2: the target adds into `acc` in place
with an undo stub (`add r12d, esi; jo exit`), as `add_smi_i` does; the
emitted code adds into `eax` and moves it back. `addi_g` (5 against 3) is
the same on a boxed slot. `Add r; Star r` on an int32 slot already runs in
place (`add_into_u{}`, 2). `add_smi_wrap_i` (2 against 1) keeps the
immediate out of the `add`; `add_smi_iif` (6 against 4) needs a
sign-extended imm32 relocation (`R_X86_64_32S`), which `HoleImm` doesn't
take. The generic `_m` forms (`mul_m`, `bit_and_m`, `bit_xor_m`,
`sub_smi`, `shr_smi`) keep or rebuild a box they already had, or keep a
sign test inline: one to five over.

## Gaps left, by cause

1. **Layout of stores with the barrier** (`set_own`, `set_tr`, the `_nc`
   and oop stores, `sta_upvalue`, `sta_global`, `set_keyed*`): the card
   mark or the number store falls through. The barrier is asm; its
   placement is LLVM's. 2–7 per store.
2. **Copies after a compare**: LLVM's GVN replaces a register by the value
   it was just compared with, adding a `mov` before the jump (`tid_j?`,
   `jlt_m`, `tlt_jf_m`). The boolean branches avoid it with `asm goto`.
3. **`or 6; mov` for `lea r12, [rax+6]`** in the boolean results
   (`test_*_ii`, `test_eq_*`): one each.
4. **In-place int32 arithmetic on `acc`** with an undo stub (`add_ii`,
   `inc_i`, `addi_g`): two each.
5. **Shifts by a register** (rcx is a slot; no BMI2): four.
6. **Immediates and displacements** LLVM keeps in a register: the typed
   arrays' kind, the call epoch, `set_frame_func`'s offset, `add_smi_iif`'s
   sign-extended immediate. One or two each.
7. **Runtime-call helpers** (`__slow`) that `push`/`pop` where `lea rsp,
   [rsp-136]` would do: two each.
8. **Megamorphic accesses**: `get_named_rt_m` and `set_named_rt_m` load the
   receiver from memory and need a `push rbp` (4 and 11 over).

Beyond the stencils, not done:

- a jump table for dense `switch`;
- an enumeration cache for `for … in`;
- a `Bool` type in the JIT's `Ty`: most `jtofalse` would become `jfalse`;
- BMI2 stencils, chosen at run time;
- immediates, offsets and condition codes as template fields. Templates
  exist for slot registers on x86-64 since 2026-10-28: `build.rs`
  (`x86_fields`) decodes each family's register fields and the JIT patches
  them, one template per REX class (rdi rsi rdx rcx; r8 r9). Immediates are
  still separate stencils (the shift counts, for one).

## Notes on `build.rs`'s rewrites

What the JIT copies differs from the raw object:

- `fold_x86_stubs` aims long branches at an exit's target directly and
  drops the stub, so the final `jmp cloison_continue` can be trimmed. It
  never folds a stub the instruction before it can fall into.
- The stencils are compiled a second time with every branch long
  (`-Cllvm-args=-mc-relax-all`), and a stencil takes that code where it
  ends in `jmp cloison_continue` and is no longer: short `jcc`s to a stub
  can then be folded too.
- `swap_x86_final_branch` turns `jcc ok; jmp exit; ok:` into `j!cc exit`.

## History

The targets were set in passes, each in its commit: "Add
docs/opcode-targets.md" and "Judge every hot stencil against handwritten
code" (2026-10-26) gathered the opcode groups of 2026-10-07 to 2026-10-14
and judged the 155 hottest families with no target on both architectures.
The fixes that followed on 2026-10-27 and 2026-10-28 (the barrier in asm,
the bump test, `jump_if_bits`, `is_cell_g`, the runtime arms marked cold,
the megamorphic accesses' `__slow` helpers) are in the commit messages of
those days. "Read super()'s parent before its arguments" (2026-11-30)
added `super_constructor`, "Compile LdaCallee" (2026-12-03) `lda_callee`,
"Call getters at load sites given up on" (2026-12-04) `get_named_rt_j_*`,
and "Judge again arm64 store targets after EVAC" (2026-12-03) raised the
arm64 stores' known gaps by one: `YOUNG | COLOR | EVAC` (0x8b) is no
logical immediate.
