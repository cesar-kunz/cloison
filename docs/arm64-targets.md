# arm64 code: stencils, targets and gaps

How cloison's JIT code looks on arm64: how a stencil becomes arm64 code,
the registers and conventions the code keeps, how the JIT patches and
links it, and what the main families of stencils emit against the code a
person would write. `docs/opcode-targets.md` is the x86-64 counterpart,
and holds the reasoning behind most targets. Every sequence below is
taken from the stencil table of an `aarch64-unknown-linux-musl` build
(`scripts/stencil-targets.py` and `aarch64-linux-gnu-objdump`, see
[Checking](#checking)); holes show as zero immediates and offsets.

## From Rust to arm64 code

`build.rs` compiles `stencils/stencils.rs` on its own for the target
(`-Copt-level=3`, `-Crelocation-model=static`, `-Ccode-model=small`; on
macOS also `-Ctarget-cpu=generic`, so the bytes match Linux's). For every
`cloison_stencil_*` function it takes the machine code and relocations,
then rewrites them:

- `fold_arm64_stubs`: LLVM puts a conditional tail call as `b.cc stub`
  and `stub: b helper` at the end, after the hot path's `b
  cloison_continue`. The branches are aimed at the helper directly and
  the stub goes, so the final `b` can be trimmed.
- `retarget_arm64_jumps`: a local branch to a `b <symbol>` is aimed at the
  symbol, with a relocation of its own.
- `invert_arm64_branch_over_jump`: `b.cond L; b sym; L:` becomes
  `b.!cond sym`.
- `widen_arm64_tbz`: `tbz`/`tbnz` reach only 32 KiB, and their targets lie
  in the cold part after all the hot code. Each becomes `tst Rt, #(1 <<
  b); b.eq`/`b.ne`, which reach 1 MiB.
- On macOS, `macho_holes`: Mach-O has no relocation for a `movz`/`movk`
  immediate, so a stencil writes each hole part as a magic immediate
  (`0xB0<hole><part>`), which `build.rs` turns into the ELF relocation and
  zeroes.

`build/verify.rs` then checks every stencil (it decodes to its end, each
relocation patches one instruction, no PC-relative reference without a
relocation, no store before an exit), and a violation fails the build.
Last, `compact_arm64` folds each family of slot variants (`ldar_g0` …
`ldar_g11`) into one template plus the positions of its register fields:
an arm64 register is a 5-bit field at bit 0, 5, 10 or 16, so the JIT
writes the slot register in while it copies (`arch::patch_reg`).

The JIT copies one stencil per bytecode instruction, with conversions on
edges, register loads at entry and spills before exits. A stencil whose
last instruction is `b cloison_continue` falls into the next piece with
that `b` dropped. The counts below leave it out.

## Registers

The machine state is the stencils' arguments, so it stays in fixed
registers through the whole compiled code (`extern
"rust-preserve-none"`, which passes 23 integer arguments on arm64):

| role | register | contents |
|---|---|---|
| `acc` | x20 | the accumulator; an int32 in the low 32 bits, the high bits 0 or the tag |
| `regs` | x21 | the VM register file of the running frame |
| `tag` | x22 | `NUMBER_TAG` |
| `ctx` | x23 | the exit record (the exiting instruction's bytecode offset) |
| GPR slots `g0`–`g11` | x24–x28, x0–x6 | VM registers cached boxed (`_g<k>`) or as raw int32 (`_u<k>`) |
| `facc` | d0 | the accumulator when it is an unboxed double |
| FP slots `f0`–`f6` | d1–d7 | VM registers cached as unboxed doubles |
| keyed store's key | x15 | the key of `o[k] = acc` (`key_*`) |
| scratch | x8–x17, d16–d31 | |

x18 is never used: it is a temporary on Linux (C code may clobber it) and
reserved on macOS. x29 and x30 are the frame pointer and the link
register, saved by whatever calls.

## Holes

Operands are holes: the address of an `extern` static, which the JIT
patches with the operand's value through the relocation.

- **32-bit immediate** (`imm()`): `movz w8, #lo; movk w8, #hi, lsl
  #16` (`MOVW_UABS_G0_NC`, `G1_NC`). A `_k16` variant, which the JIT picks
  when the value fits 16 bits, is the `movz` alone.
- **Address** (`imm64()`, `imm64b()`): `movz` and two `movk`, 48 bits.
  Every value such a hole holds is a user-space address or a small
  constant; the JIT asserts the top 16 bits are zero when patching.
- **Any 64 bits** (`imm64_full()`): a fourth `movk` (`MOVW_UABS_G3`), for
  a `Value` (`lda_constant`), the word `guard_word` expects and
  `mod_smi`'s multiplier.
- **Slot offset** (`ldst_imm!`): the access itself, `ldr x20, [x24,
  #off]`, with the offset in the instruction's `imm12`. The relocation is
  `LDST64_ABS_LO12_NC`, whose field the JIT fills with the whole offset
  (not an address's low 12 bits), scaled by 8: below 32 KiB, which the
  JIT checks.
- **Register in memory** (`cloison_hole_reg`): the same `imm12` field, the
  VM register's index times 8: `ldr x20, [x21, #off]`.

The JIT applies `ABS64`, the four `MOVW_UABS_G*`, `ADR_PREL_PG_HI21`,
`ADD_ABS_LO12_NC`, the five `LDST*_ABS_LO12_NC`, `CONDBR19`, `TSTBR14`,
`JUMP26` and `CALL26` (`arch::patch` in `src/jit.rs`). A pc-relative
field that can't reach its target isn't patched: `patch` says so, and
the compilation is dropped.

## Calls to the runtime

A stencil calls the runtime with `rt_call!` (or `rt_call_at!` for a
function that may collect), an inline `asm!` `bl` to a wrapper:

- the two arguments in x8 and x9, the result in x8;
- the slot registers x0–x6 and v0–v7 are in/out operands, so LLVM keeps
  nothing else in them; x24–x28 are callee-saved under the C ABI anyway;
- the wrapper may clobber x7, x9–x17, x18 (Linux) and v16–v31, and `bl`
  x30;
- `rt_call_at!` holds `regs` in x21 at the call, which the wrapper passes
  as the C function's third argument (`layout::TAKES_FRAME`).

The JIT emits one wrapper per runtime function a region calls, in JIT
memory, so the `CALL26` stays inside it (`arch::runtime_wrapper`). It
saves only the slot registers the region uses, moves x8 and x9 to x0 and
x1 (and x21 to x2), loads the C function's address from a literal after
its code and calls it:

```text
stp   x29, x30, [sp, #-16]!
mov   x29, sp
sub   sp, sp, #frame          ; when the region has slots to save
str   x0, [sp]                ; … each saved slot register
mov   x0, x8
mov   x1, x9
mov   x2, x21                 ; a function taking the frame
ldr   x16, lit
blr   x16
mov   x8, x0
ldr   x0, [sp]                ; … restores
add   sp, sp, #frame
ldp   x29, x30, [sp], #16
ret
lit:  .quad target
```

The stencil side, `for_in_keys` (10 instructions to its `b`):

```text
stp   x29, x30, [sp, #-16]!
mov   x29, sp
movz  x8, #a0 ; movk x8, #a1, lsl #16 ; movk x8, #a2, lsl #32   ; the VM
mov   x9, x20
bl    wrapper                 ; CALL26
cbz   x8, 1f
mov   x20, x8
ldp   x29, x30, [sp], #16
b     continue
1: ldp x29, x30, [sp], #16
b     exit
```

## Direct calls and entry

A call to compiled code doesn't go through the runtime. `arch::direct_call`
in `src/jit.rs` assembles it by hand: the callee is `preserve_none` and
keeps only x29 and x30, so the piece saves the link register and the slot
registers live after the call on the native stack. Its hot path:

```text
stp   x29, x30, [sp, #-16]!
sub   sp, sp, #area ; str …   ; live slot registers
movz/movk x9, site            ; 4 instructions
ldr   x10, [x9]               ; the entry
cbz   x10, slow
ldr   x16, [x21, #f] ; ldr x17, [x9, #closure] ; cmp x16, x17 ; b.ne dispatch
ldr   x16, [x9, #end_off] ; add x16, x16, x21
ldr   x17, [x9, #stack_end] ; cmp x16, x17 ; b.hi slow        ; VM stack
ldr   x16, [x9, #limit] ; ldr x16, [x16]
mov   x17, sp ; cmp x17, x16 ; b.lo slow                      ; native stack
add   x21, x21, #frame
stur  xzr, [x21, #-flags]
mov   x20, #undefined
blr   x10
sub   x21, x21, #frame
ldr   w16, [x23] ; cmn w16, #1 ; b.ne exit                     ; the callee exited
mov   x20, x0
ldr …  ; add sp, sp, #area ; ldp x29, x30, [sp], #16
```

The closure check, when the site has one, compares the callee register
(in the frame) with the site's closure. On a mismatch, `dispatch` looks
the closure up in the site's table
(`ubfx x17, x16, #4, #10; ldr x9, [x10, x17, lsl #3]`) and calls the
site found the same way.
`call_done` then checks the result and the code epoch (9 instructions).
`arch::enter_wrapper` is the call into compiled code from a runtime call
(`cloison_rt_enter`): it also saves the C ABI's callee-saved registers the
callee may use (x19, x21, x24–x28, d8–d15).

## Branch reach and veneer islands

| branch | reach | in cloison |
|---|---|---|
| `b`, `bl` | ±128 MiB | `arch::MAX_CODE`: a compilation's largest code |
| `b.cond`, `cbz`, `cbnz` | ±1 MiB | `arch::SHORT_REACH` |
| `tbz`, `tbnz` | ±32 KiB | none left: `build.rs` widens them |

The hot code's conditional branches go to exits, edge stubs and `__slow`
helpers in the cold part, after all of the hot code, so in a function
larger than 1 MiB they don't reach. Such code gets islands of veneers
between its pieces (`Islands` in `src/jit.rs`, from 2026-12-03, "Reach far
targets through veneer islands"):

- the code is laid out first without islands;
- an island may stand at the start of a piece every eighth of the reach;
- a short branch a quarter of the reach or more from its target goes to a
  veneer instead, a `b` to the target, in the first island after it, one
  veneer per target there;
- an island starts with a `b` over itself, for the code falling into it,
  and is padded to 16 bytes;
- positions then move past the islands before them, so code within the
  reach has none and keeps its layout.

Within the reach this keeps every short branch in range, and
`arch::patch` checks each one anyway. Code larger than 128 MiB, or where a
branch still doesn't reach, isn't compiled: the function runs in the
interpreter (`JitFunction::too_large`; 2026-12-03, "Leave code past
branch reach to the interpreter"). The regular expression JIT
(`src/jit/rx.rs`) uses the same islands for its branches to its failure
piece. Both came in as PR #376, "Keep arm64 code past branch reach
compiled". On x86-64 every branch is `rel32`, so there are no islands.

## Executable memory

Code is carved from a reserved range (`ExecMem`): pages are mapped
read-write, the code is written and patched, the instruction cache is
made coherent (`dc cvau` per data line, `dsb ish`, `ic ivau` per
instruction line, `dsb ish; isb`, line sizes from `CTR_EL0`;
`sys_icache_invalidate` on macOS), then the pages become read-execute
(`mprotect`). No page is writable and executable at once. Freed code's
pages go back to the system but their addresses stay reserved, never
reused for other code. The stencils have no BTI landing pads or pointer
authentication, and the JIT maps its pages without `PROT_BTI`.

## Stencils against their targets

A target is the instruction count of the hot path a person would write,
next to the stencil in `stencils/stencils.rs` as `// target aarch64 <key>:
<n> [now <m>] …` (see [Checking](#checking)). Below, `x24` stands for any
GPR slot, `exit` for the instruction's exit stub, `L` for a jump target.

### Registers and moves

| stencil | count | target | code |
|---|---:|---:|---|
| `ldar_m`, `star_m` | 1 | 1 | `ldr x20, [x21, #off]` / `str` |
| `star_m_i` | 2 | 2 | `orr x20, x22, x20; str x20, [x21, #off]` |
| `enter_g` | 1 | 1 | `ldr x24, [x21, #off]` |
| `spill_u` | 2 | 2 | `orr x8, x24, x22; str` |
| `lda_constant` | 4 | 4 | `movz x20` and three `movk`: a `Value` is 64 bits |

### Guards and property loads

The cell test is `orr; tst; b.ne`: `NOT_CELL_MASK` (the tag plus bit 1)
is no logical immediate, so it is built from x22. A shape is an address,
three instructions. `check_shape_g` (9):

```text
orr   x8, x22, #0x2
tst   x24, x8
b.ne  exit
ldr   x8, [x24]
movz  x9, #s0 ; movk x9, #s1, lsl #16 ; movk x9, #s2, lsl #32
cmp   x8, x9
b.ne  exit
```

`get_own_g` (10) is the same guard and `ldr x20, [x24, #off]`.

| stencil | count | target | notes |
|---|---:|---:|---|
| `guard_cell_g` | 3 | 3 | `orr; tst; b.ne` |
| `check_shape_g` | 9 | 9 | |
| `get_own_g` | 10 | 10 | |
| `get_own_nc_g` | 1 | 1 | `ldr x20, [x24, #off]`, no guard |
| `get_oop_nc_g` | 2 | 2 | `ldr x8, [x24, #16]; ldr x20, [x8, #off]` |
| `get_proto_g` | 13 | 13 | the guard, the slot's address (3), `ldr` |
| `shape_guard_g` | 6 | 6 | |
| `family_guard_g` | 7 | 7 | |
| `guard_word` | 10 | 10 | address (3), `ldr`, word (4: any 64 bits), `cmp`, `b.ne` |
| `check_callee_g` | 5 | 5 | callee (3), `cmp`, `b.ne` |
| `lda_global` | 10 | 10 | global object (3), `ldr` shape, shape (3), `cmp`, `b.ne`, `ldr x20, [x8, #off]` |
| `lda_upvalue` | 4 | 4 | `ldur x8, [x21, #-80]; ldr x9, [x8, #off]; ldr; ldr` |

### Stores and the write barrier

A store that may write a cell runs the barrier (`barrier_rust` in
`stencils/stencils.rs`; x86-64 has it in asm). `set_own_nc_g`, the store
with no guard (22):

```text
str   x20, [x24, #off]
mov   w8, #0x20                ; NOT_CELL
tst   x22, x20
ccmp  x20, x8, #0, eq
b.lo  continue                 ; a number, or not a cell
lsr   x9, x24, #4
mov   x8, #0x80000000000       ; the side table (SIDE, 1 << 43)
ldrb  w10, [x9, x8]
cmp   w10, #0x80
b.eq  continue                 ; a young host
lsr   x10, x20, #4
and   x9, x9, #0xfffffff80000000   ; the slice's first granule
mov   w11, #0x8b               ; YOUNG | COLOR | EVAC
ldrb  w10, [x10, x8]
ldrb  w8, [x9, x8]
and   w9, w10, w11
cmp   w9, w8
b.eq  continue                 ; the value has the heap's color
lsr   x8, x24, #7              ; the card
mov   x9, #0x80000000000
mov   w10, #1
strb  w10, [x8, x9]
```

`set_own_g` (27) is the guard (9), the `str` and the barrier, with the
card mark moved to the cold part.

| stencil | count | target | notes |
|---|---:|---:|---|
| `set_own_n_nc_g` | 1 | 1 | a number: `str x20, [x24, #off]`, no barrier |
| `set_own_nc_g` | 22 | 16 | the barrier |
| `set_own_g` | 27 | 25 | the guard (9), `str`, the barrier |
| `set_tr_g` | 31 | 29 | the guard, the new shape (3), `str` it, `str` the value, the barrier |
| `set_keyed_nc_i_g` | 10 | 9 | an int32 in an int32 array: `mov w8, w20; orr x8, x22, x8` where `orr` alone does |
| `sta_global` | 27 | 25 | |
| `sta_upvalue` | 29 | 22 | |

### Arithmetic with overflow

int32 arithmetic side-exits on overflow with `b.vs` (`smull` and a
sign-extension compare for a product).

| stencil | count | target | code |
|---|---:|---:|---|
| `add_ii_u` | 3 | 2 | `adds w8, w20, w24; b.vs exit; mov x20, x8`; the target is in place, `adds w20, w20, w24`, with an undo stub |
| `addi_u_k16` | 3 | 2 | `movz w8, #k; adds w24, w24, w8; b.vs exit`; the target has `k` in the `adds`' `imm12` |
| `addi_u` | 4 | 4 | `movz; movk; adds w24, w24, w8; b.vs exit` |
| `mul_into_u_u` | 5 | 5 | `smull x8, w24, w25; cmp x8, w8, sxtw; b.ne exit; cbz w8, slow; mov w24, w8` |
| `andi_u_k16` | 2 | 1 | `and w24, w24, #k` for a logical immediate |

### Calls

`call`, through the runtime (18 to its `b`):

```text
stp   x29, x30, [sp, #-16]!
mov   x29, sp
movz/movk x9, site            ; 3
mov   x8, x21
bl    wrapper                 ; cloison_rt_call
cbz   x8, exit                ; an error
movz/movk x9, epoch address   ; 3
ldr   w9, [x9]
movz w10, #e0 ; movk w10, #e1, lsl #16
cmp   w9, w10
b.ne  exit                    ; the callee changed what the code assumes
mov   x20, x8
ldp   x29, x30, [sp], #16
```

| stencil | count | target | notes |
|---|---:|---:|---|
| `call` | 18 | 17 | an epoch in 16 bits (`_k16`) saves one |
| `call_done` | 9 | 8 | `cbz x20, exit`, the epoch check as in `call` |
| `return` | 2 | 2 | `mov x0, x20; ret` |
| `exit` | 4 | 4 | `movz w8; movk w8; str w8, [x23]; b` to the exit tail |

### Loops, iteration and arrays

A counted loop's tail is fused (`incjlt_u_k16`, 5):

```text
adds  w24, w24, #1
b.vs  exit
movz  w8, #n
cmp   w24, w8
b.lt  L
```

`scripts/jit-asm.sh const smi aarch64` shows it in place: `dispatch_bench`'s
loop `s += 3` while `i < n`, with `s` and `i` unboxed in x24 and x25, is
seven instructions, the `b.vs` going to exit stubs in the cold part:

```text
c8: movz  w8, #3
    adds  w24, w24, w8        ; s += 3 (addi_u_k16)
    b.vs  exit
    adds  w25, w25, #1        ; i++, and the loop's test (incjlt_u_k16)
    b.vs  exit
    movz  w8, #10
    cmp   w25, w8
    b.lt  c8
```

A warm loop header counts the function's heat down (`tier_count`, 7):
the counter's address (3), `ldr; subs #1; str; b.mi exit`. `for … in`
asks the runtime for its keys (`for_in_keys`, above).

`get_keyed_i_nc_g`, `o[i]` on an array known to hold its elements (7):

```text
ldr   w8, [x24, #12]          ; length
cmp   w8, w20
b.ls  exit
ldr   x8, [x24, #24]          ; elements
ldr   x8, [x8, w20, uxtw #3]
cbz   x8, exit                ; a hole
mov   x20, x8
```

The load lands in x8 and moves after the hole check: an exit needs `acc`,
the key, intact.

| stencil | count | target | notes |
|---|---:|---:|---|
| `jump` | 1 | 1 | `b L` |
| `incjlt_u_k16` | 5 | 4 | `n` in the `cmp`'s `imm12` |
| `jlt_smi_i_k16` | 3 | 2 | `cmp w20, #k; b.lt L` |
| `tier_count` | 7 | | no target yet |
| `get_length_nc_g` | 1 | 1 | `ldr w20, [x24, #12]` |
| `get_keyed_i_nc_g` | 7 | 7 | |
| `array_push_i_nc_g` | 15 | 14 | the capacity checks, `mov w10, w20; add w20, w9, #1; orr x10, x22, x10; str x10, [x8, x9, lsl #3]; str w20, [x24, #12]` |
| `array_pop_nc_g` | 14 | 12 | the flags test is `ldrh; movz w9, #0xf4ff; and; cmp`: 0xf4ff isn't a logical immediate |

## Known gaps

`scripts/stencil-targets.py --arch aarch64` reports 93 stencil keys with
a known gap (`now <m>`), none over it. What they come from:

1. **Immediates outside `imm12`.** `jlt_smi_i_k16`, `addi_u_k16`,
   `incjlt_u_k16`, `teq_smi_j*_i_k16`, `test_eq_smi_i_k16`,
   `bit_and_smi_i_k16`, `andi_u_k16`: the constant goes through a `movz`
   into a scratch register where the instruction's own immediate would
   do. The assembler relocates `#:lo12:` on `add` and loads only, not on
   `adds`, `cmp` or `and`, so it would take a magic immediate that
   `build.rs` turns into a relocation, as the macOS holes are, and `_k12`
   variants. One instruction each.
2. **The write barrier.** Its common path is 17 instructions after the
   store. The color mask `YOUNG | COLOR | EVAC`, 0x8b (bits 0, 1, 3 and
   7), is no arm64 logical immediate, so a `mov w11, #0x8b` builds it for
   the `and`; the side table's base is built again for the card mark.
   Every store of a value that may be a cell pays it: `set_own*`,
   `set_tr*`, `set_oop_nc`, `set_tro_nc`, `sta_global*`, `sta_upvalue`.
   Their annotations record that instruction in the known gap.
3. **Not in place.** `add_ii`, `sub_ii`, `inc_i`, `add_smi_wrap_i_k16`:
   LLVM computes into w8 and moves it to the result after the overflow
   check; the target writes in place and undoes the operation in the exit
   stub, as `addi_u` does.
4. **Boxing an int32 `acc`.** `star_g_i`, `set_keyed_nc_i`,
   `array_push_i_nc`: `mov w8, w20; orr x8, x22, x8`, where `acc`'s
   invariant (high bits 0 or the tag) makes `orr x8, x22, x20` enough.
5. **Frames around runtime calls.** `add_f`, `test_eq_f`, `teq_*_f`: the
   stencil sets up `x29` (`stp; mov x29, sp`) where saving x30 alone
   would do.
6. **The code epoch.** `call`, `call_done`, `call_direct_code`: the epoch
   takes `movz; movk`, where a `_k16` variant would take one.
7. **Masks.** `array_pop_nc` (0xf4ff), `jrel_m`/`test_rel_m`: a constant
   built by `movz` for want of a logical immediate.
8. **Widened `tbz`.** `get_length_g`, `get_length_na_g`: a bit test that
   would be one `tbnz` is `tst; b.ne` so that it reaches the cold part.
9. **Addresses as `movz`/`movk`.** Every shape, site and address is three
   instructions. A literal after the piece (`ldr x9, lit`) would take one,
   but puts a load on the guard's critical path: not measured.

The rest of the 93 (`create_object`, `test_instanceof_m`, the keyed and
named runtime paths, `tget_f32`, `mod_smi_i_s*`) are LLVM's scheduling and
register choices, a few instructions each; their annotations say what
the ideal code is. 378 of 628 stencil families have no arm64 target yet.

## Checking

- `scripts/stencil-targets.py --arch aarch64` reads the newest generated
  table (`target/aarch64-unknown-linux-musl/release/build/cloison/*/out/stencils.rs`,
  or a native arm64 build's) and checks every `// target aarch64`
  annotation: ok, gap, over, under, `path` (a `fallthrough`), stale. It
  says when the table is older than `stencils/stencils.rs`. `--show
  'get_own_g{}'` gives one key's count, `--disasm 'get_own_g{}'` its code
  (decoded with `objdump -m aarch64`, so an objdump that knows arm64);
  `--check` exits 1 on a stencil over its target beyond a known gap, and
  `--counts` ranks the families with no target by what a run executes.
- Build the table: `cargo build --release --lib --target
  aarch64-unknown-linux-musl`, or `cargo check --release` for the same
  target (`build.rs` runs either way). `.cargo/config.toml` links with
  `rust-lld` and runs the binaries under `qemu-aarch64`, so `cargo test
  --release --target aarch64-unknown-linux-musl` runs the tests,
  including `jit::tests::islands_keep_short_branches_in_reach` and
  `code_with_islands_runs_compiled`.
- `scripts/stencils-asm.sh aarch64` disassembles the raw object
  (`stencils.o`) with its relocations, before `build.rs`'s rewrites
  (stubs not folded yet, `tbz` not widened).
- `scripts/stencil-listing.py --target aarch64-unknown-linux-musl
  [prefix …]` lists the stencils after the rewrites, with holes and
  template fields marked (it needs capstone's `cstool`).
- `scripts/jit-asm.sh <program> <codegen> aarch64` runs a
  `dispatch_bench` program under qemu with `CLOISON_JIT_DUMP` and
  disassembles the code the JIT laid out for it.
- `STENCIL_SNAPSHOTS=<dir> scripts/stencil-snapshot.sh aarch64` records
  every stencil's code, to compare across a toolchain bump.
