//! The tail-calling dispatcher.
//!
//! Interpreter state lives entirely in arguments, so with `preserve_none` it
//! lives entirely in registers:
//!
//! | arg    | x86-64 | arm64 | meaning                                  |
//! |--------|--------|-------|------------------------------------------|
//! | `pc`   | r12    | x20   | pointer to the current instruction       |
//! | `acc`  | r13    | x21   | the accumulator                          |
//! | `regs` | r14    | x22   | pointer to the register file             |
//! | `tag`  | r15    | x23   | [`NumberTag`], pinned like JSC's `numberTag` register |
//! | `tbl`  | rdi    | x24   | the handler table (`ANY` state)          |
//! | `ti32` | rsi    | x25   | the handler table for the `I32` accumulator state |
//!
//! Two x86-64 constraints shape this list. Both decide whether LLVM can
//! fold the table load into the tail jump (`jmp [tbl + op*8]`). If it
//! can't, every dispatch pays an extra `mov`:
//!
//! - The jump's address registers must be in `GR64_TC` (caller-saved under
//!   the C ABI), which excludes r12–r15. So both tables go in args 5–6
//!   (rdi, rsi).
//! - At most 6 arguments may be in registers (the `X86tcret_6regs` predicate
//!   on `TCRETURNmi64`). So the argument list is full. VM-wide state (heap,
//!   constants, …) will live in a frame header next to `regs`, as in JSC and
//!   V8, not in a 7th argument.
//!
//! On arm64 neither applies: the table only feeds an `ldr`.
//!
//! Dispatch to the next instruction is: load opcode byte, advance `pc`,
//! indirect jump through `tbl`.
//!
//! Value handlers are tiered like JSC's LLInt:
//! 1. An inline int32 fast path in the handler.
//! 2. A `become` to a cold `slow_*` handler with the same signature, for
//!    any mix of int32 and double. It boxes the result as a double without
//!    normalizing integral results back to int32.
//! 3. A plain call to a `generic_*` runtime function for anything else.
//!    That is the only tier that sets up a stack frame.
//!
//! # Accumulator type state (feature `acc-i32`, on by default)
//!
//! What is known about `acc`'s type is encoded in which table we dispatch
//! through, like Ertl's stack caching but caching a type:
//!
//! - `ANY` (`tbl`): `acc` is a boxed [`Value`] of unknown type.
//! - `I32` (`ti32`): `acc` is known to be an int32. Its low 32 bits hold the
//!   value. Its high bits are 0 (a fresh arithmetic result, left unboxed) or
//!   `NUMBER_TAG` (a boxed int that was just checked). Either way, reboxing
//!   is a single `or` with the tag.
//!
//! Handlers that produce an int32 (`add`, `inc`, `lda_smi`, …) or that have
//! just checked one (`jump_if_less`) continue in `I32`. There, `I32`
//! variants skip the accumulator's type check and the reboxing of
//! intermediate results; `acc` is boxed only when stored (`star`) or when
//! leaving the state. Opcodes without an `I32` variant go through
//! [`i32_to_any`], which reboxes and re-dispatches through `ANY`. Both tables
//! sit in their own registers, so neither staying nor switching costs
//! anything.

//!
//! # Frames and calls
//!
//! A frame is a register file with a header in front, on the VM's stack:
//!
//! | slot              | holds                                              |
//! |-------------------|----------------------------------------------------|
//! | `regs[-BUDGET]`   | back edges left before tiering up (an `i64`)       |
//! | `regs[-OSR_PC]`, `regs[-OSR_ACC]` | where and with what the interpreter left to tier up |
//! | `regs[-CODE]`     | the running function's [`Code`] (register count, nested functions) |
//! | `regs[-ICS]`      | its inline caches, kept apart to save a load       |
//! | `regs[-VM]`       | the [`Vm`]                                         |
//! | `regs[-RET_PC]`   | where the caller resumes, or null to return to the host |
//! | `regs[-CALLER]`   | the caller's `regs`                                |
//! | `regs[-FLAGS]`    | [`CONSTRUCT`] for a `new` frame                    |
//!
//! Then `r0` (`this`), the parameters, and locals and temporaries, all
//! `undefined` on entry. VM-wide state lives here rather than in a seventh
//! handler argument, which x86-64 couldn't keep in a register.
//!
//! A call copies `this` and the arguments into a new frame just past the
//! caller's registers and tail-calls the callee's first handler with the
//! new `regs`. `Return` tail-calls the caller's next handler with the
//! caller's `regs`. Neither touches the native stack, so JS recursion
//! depth is bounded by the VM stack, not Rust's.

use crate::bigint::BinOp as BigOp;
use crate::brand::Fresh;
use crate::bytecode::Op;
use crate::jit::VmRun;
use crate::object::{Class, Obj, Object, Shape, as_object, object_value};
use crate::raw::{Live, ObjectPtr};
use crate::value::{NumberTag, Value};
use crate::vm::{Code, Error, IC_WAYS, Ic, LENGTH_LOC, VIA_CALL, Vm, is_string, string_len, string_units};

pub type Handler =
    extern "rust-preserve-none" fn(*const u8, Value, *mut Value, NumberTag, &'static Table, &'static Table) -> Value;

/// Whether int32 results continue in the `I32` accumulator state. Without
/// it, they're boxed and every handler runs in `ANY`, as before. That
/// keeps the effect of the state tables measurable.
const ACC_I32: bool = cfg!(feature = "acc-i32");

#[repr(transparent)]
pub struct Table([Handler; 256]);

/// The int32 in an `I32`-state accumulator.
#[inline(always)]
fn raw_i32(acc: Value) -> i32 {
    acc.to_bits() as u32 as i32
}

/// An int32 as an `I32`-state accumulator, left unboxed.
#[inline(always)]
fn unboxed(i: i32) -> Value {
    Value::from_bits(i as u32 as u64)
}

/// [`note_callee`] where it calls nothing: `f` in a way already, or
/// another closure of its code replacing a young one (a function made per
/// call). False for the rest. (In a handler.)
macro_rules! callee_noted {
    ($regs:expr, $ic:expr, $f:expr) => {{
        let (ic, f): (*mut Ic, Obj) = ($ic, $f);
        // (Its ways, unrolled.)
        const _: () = assert!(IC_WAYS == 4);
        let old = (*ic).holder;
        let p = f.ptr();
        old == p || (*ic.add(1)).holder == p || (*ic.add(2)).holder == p || (*ic.add(3)).holder == p || {
            let fits = Obj::cell(object_value(old)).is_some_and(|o| o.code_or_null() == f.code_or_null())
                && (*frame_vm($regs)).heap.is_young(object_value(old));
            if fits {
                (*ic).holder = p;
            }
            fits
        }
    }};
}

/// Tail-call the handler of the instruction at `$pc + $off` (bytes, signed)
/// through `$via`, one of the two tables.
macro_rules! dispatch {
    ($via:expr, $pc:expr, $off:expr, $acc:expr, $regs:expr, $tag:expr, $tbl:expr, $ti32:expr) => {{
        // Evaluate operands before the barrier, while `pc` is still current.
        let acc: Value = $acc;
        let next: *const u8 = $pc.offset($off as isize);
        pc_barrier!(next);
        let op = *next;
        become ($via.0[op as usize])(next, acc, $regs, $tag, $tbl, $ti32)
    }};
}

/// An empty `asm!` placed just before dispatch. It emits no code; its job is
/// to steer the register allocator. Not being `pure`, it can't be reordered,
/// so a handler's operand reads stay before the pc update. `nomem` keeps it
/// from acting as a compiler memory fence. Without it, the old and new `pc`
/// end up live together and LLVM copies pc around: `lea rax,[r12+N] … mov
/// r12,rax` on x86, `add x8,x20,#N … mov x20,x8` on arm64.
///
/// x86-64: also launder `next` through a register. Otherwise LLVM folds
/// `pc + off` into the opcode load (`movzx ecx,[r12+rcx]`), which keeps the
/// old pc alive again. Result: `add r12,N; movzx eax,[r12]; jmp [rdi+rax*8]`.
#[cfg(target_arch = "x86_64")]
macro_rules! pc_barrier {
    ($next:ident) => {
        let mut $next = $next;
        core::arch::asm!("/* {0} */", inout(reg) $next, options(nomem, nostack, preserves_flags));
    };
}

/// AArch64: no laundering. LLVM must see `pc + N` feeding the load so it can
/// fuse them into a pre-indexed `ldrb w8,[x20,#N]!`. Laundering would split
/// it back into `add` + `ldrb`. Result: `ldrb w8,[x20,#N]!; ldr x0,[x24,x8,lsl
/// #3]; br x0`. There is no memory-indirect branch, so 3 is the floor.
#[cfg(target_arch = "aarch64")]
macro_rules! pc_barrier {
    ($next:ident) => {
        core::arch::asm!("", options(nomem, nostack, preserves_flags));
    };
}

/// One back edge: count down the frame's budget and, when it runs out,
/// leave to tier up at `$target` with `$acc` (boxed).
///
/// x86-64: `sub qword ptr [regs - 8], 1; jle osr`, through `asm goto`. LLVM
/// otherwise loads, decrements, stores and tests (5 instructions).
#[cfg(target_arch = "x86_64")]
macro_rules! back_edge {
    ($regs:ident, $target:expr, $acc:expr) => {
        core::arch::asm!(
            "sub qword ptr [{r} - {off}], 1",
            "jle {osr}",
            r = in(reg) $regs,
            off = const BUDGET * size_of::<Value>(),
            osr = label { return unsafe { osr_exit($regs, $target, $acc) }; },
            options(nostack),
        )
    };
}

/// arm64 has no memory-destination arithmetic: `ldr; subs; str; b.le`.
#[cfg(target_arch = "aarch64")]
macro_rules! back_edge {
    ($regs:ident, $target:expr, $acc:expr) => {
        let budget = $regs.cast::<i64>().sub(BUDGET);
        *budget -= 1;
        if *budget <= 0 {
            return osr_exit($regs, $target, $acc);
        }
    };
}

/// Read an unaligned little-endian `i32` operand at `pc + off`.
#[inline(always)]
unsafe fn imm32(pc: *const u8, off: usize) -> i32 {
    unsafe { i32::from_le(pc.add(off).cast::<i32>().read_unaligned()) }
}

/// Read an unaligned little-endian `u32` index operand (an inline-cache
/// slot, a constant, a nested function) at `pc + off`.
#[inline(always)]
unsafe fn index_at(pc: *const u8, off: usize) -> u32 {
    unsafe { u32::from_le(pc.add(off).cast::<u32>().read_unaligned()) }
}

/// Read a register operand at `pc + off` and return a pointer to that register.
#[inline(always)]
unsafe fn reg(pc: *const u8, off: usize, regs: *mut Value) -> *mut Value {
    unsafe {
        let r = *pc.add(off) as usize;
        // The operand is the front end's, checked when the function was
        // loaded (`asm::verify_generated`); this catches one damaged
        // after that, by quickening or a rewrite. A frame compiled code
        // made has no `Code` (as `op_return` reads it).
        #[cfg(debug_assertions)]
        {
            let code = frame_code(regs);
            if !code.is_null() {
                let nregs = code.live().nregs as usize;
                debug_assert!(r < nregs, "register {r} past the frame's {nregs}");
            }
        }
        regs.add(r)
    }
}

/// Check that upvalue index `k`, the operand of an upvalue instruction,
/// is one of those of the closure the frame runs: the interpreter reads
/// it without a check, so a capture-layout bug in the front end would
/// read or write out of bounds (`asm::verify_generated` checks the
/// operands at load).
///
/// The bound is the closure's code's, not the frame's: a direct eval's
/// code runs in the frame of the function that called it and reads that
/// function's upvalues (`js::compile_direct_eval_source`'s `bound`),
/// which its own code declares none of.
#[cfg(debug_assertions)]
#[inline(always)]
unsafe fn check_upvalue(regs: *mut Value, k: usize) {
    unsafe {
        let f: *const crate::object::Object = header(regs, FUNC);
        if f.is_null() {
            return;
        }
        // `code_or_null` answers for any class with a code word (a
        // `RegExp`'s is a `Regex`), so ask for a function's: only one
        // lands in `FUNC`, which is the invariant this is checking
        // against, not one to assume here.
        let o = Obj::from_ptr(f.cast_mut());
        let code = if o.class() == crate::object::Class::Function { o.code_or_null() } else { return };
        if !code.is_null() {
            let n = code.live().upvalues.len();
            debug_assert!(k < n, "upvalue {k} of a function with {n}");
        }
    }
}

/// Both operands as `f64` if both are numbers (int32 or double).
#[inline(always)]
fn both_numbers(a: Value, b: Value) -> Option<(f64, f64)> {
    Some((a.as_number()?, b.as_number()?))
}

/// Defines handlers with the uniform signature. A body names `pc`, `acc`,
/// `regs` and `tag`, and leaves through the local macros:
///
/// - `next!(any | i32, off, acc)` dispatches to `pc + off` in that state.
/// - `next_int!(off, i)` continues with the int32 `i` as `acc`: unboxed in
///   `I32` with `acc-i32`, otherwise boxed in `ANY`.
/// - `tail!(f, acc)` tail-calls handler `f` on the same instruction.
///
/// (The `$`-variables of the local macros aren't bound by `handlers!`, so
/// they pass through its expansion untouched.)
macro_rules! handlers {
    ($( $(#[$m:meta])* fn $name:ident($pc:ident, $acc:ident, $regs:ident, $tag:ident) $body:block )*) => {$(
        $(#[$m])*
        #[allow(unused_assignments, unused_macros, unused_variables)]
        // `dispatch!` hands `next` to a `nomem` asm block, which never dereferences it.
        #[allow(clippy::pointers_in_nomem_asm_block)]
        #[rustc_align(64)]
        extern "rust-preserve-none" fn $name(
            $pc: *const u8,
            #[allow(unused_mut)] mut $acc: Value,
            $regs: *mut Value,
            $tag: NumberTag,
            tbl: &'static Table,
            ti32: &'static Table,
        ) -> Value {
            macro_rules! next {
                (any, $o:expr, $a:expr) => { dispatch!(tbl, $pc, $o, $a, $regs, $tag, tbl, ti32) };
                (i32, $o:expr, $a:expr) => { dispatch!(ti32, $pc, $o, $a, $regs, $tag, tbl, ti32) };
            }
            macro_rules! next_int {
                ($o:expr, $i:expr) => {
                    if ACC_I32 { next!(i32, $o, unboxed($i)) } else { next!(any, $o, $tag.box_i32($i)) }
                };
            }
            macro_rules! tail {
                ($f:expr, $a:expr) => { become $f($pc, $a, $regs, $tag, tbl, ti32) };
            }
            // Tail-call handler `f` on the instruction `$o` bytes on (the
            // next one of a superinstruction, without a dispatch).
            macro_rules! then {
                ($f:expr, $o:expr, $a:expr) => { become $f($pc.add($o), $a, $regs, $tag, tbl, ti32) };
            }
            // The fast path of a `bytecode::PAIRS` superinstruction whose
            // first instruction is `$o` bytes long and second a `Star r`:
            // `r` written too, and the `Star` skipped.
            macro_rules! star {
                ($o:expr, $v:expr) => {{
                    let v: Value = $v;
                    *reg($pc, $o + 1, $regs) = v;
                    next!(any, $o + Op::Star.size(), v)
                }};
            }
            macro_rules! star_int {
                ($o:expr, $i:expr) => {{
                    let i: i32 = $i;
                    *reg($pc, $o + 1, $regs) = $tag.box_i32(i);
                    next_int!($o + Op::Star.size(), i)
                }};
            }
            // Dispatch to `p` in ANY with register file `r` (calls, returns).
            macro_rules! jump_to {
                ($p:expr, $a:expr, $r:expr) => { dispatch!(tbl, $p, 0, $a, $r, $tag, tbl, ti32) };
            }
            // Unwind from instruction `$p` of frame `$r`.
            #[allow(unused_macros)]
            macro_rules! unwind_from {
                ($p:expr, $r:expr) => { become op_unwind($p, Value::EMPTY, $r, $tag, tbl, ti32) };
            }
            // Enter bytecode function object `fo` in a new frame: in its
            // compiled code, once its call countdown has run out.
            macro_rules! enter {
                ($fo:expr, $this:expr, $args:expr, $argc:expr, $flags:expr, $size:expr) => {{
                    let callee: *const Code = (*crate::raw::ObjectPtr::object_ptr($fo)).code.get();
                    let this: Value = $this;
                    let new = push_frame($regs, $fo, callee, callee.live().ics().as_ptr(), this, $args, $argc, $flags, $pc.add($size));
                    // (Thrown from the call: a `catch` around it catches it.)
                    if new.is_null() {
                        stack_overflow($regs);
                        tail!(op_unwind, Value::EMPTY)
                    }
                    // Sloppy mode: a primitive `this` is boxed (a string, a
                    // symbol or a bigint is a cell).
                    if !callee.live().strict {
                        *new = sloppy_this(frame_vm($regs), this, callee.live().realm);
                    }
                    let left = callee.live().calls_left.get() - 1;
                    callee.live().calls_left.set(left);
                    // (Another realm's callee runs there, which
                    // `enter_compiled` swaps in: see `realm`.)
                    if left < 0 || callee.live().realm != (*frame_vm($regs)).realm {
                        let e = enter_compiled(new);
                        match e.kind {
                            ENTER_RETURNED => next!(any, $size, e.acc),
                            ENTER_RESUME => jump_to!(e.pc, e.acc, e.regs),
                            ENTER_ERROR => tail!(op_unwind, Value::EMPTY),
                            ENTER_UNWIND => become op_unwind(e.pc.sub(1), Value::EMPTY, e.regs, $tag, tbl, ti32),
                            _ => {}
                        }
                    }
                    jump_to!(callee.live().bytecode.as_ptr(), Value::UNDEFINED, new)
                }};
            }
            // `enter!` for the instructions that call most, `Call`,
            // `CallUndefined` and `Construct` (callee in `r1`), calling
            // nothing: a first call (its caches to make) runs the
            // instruction again after `first_entry`; a full stack, a
            // primitive `this` to box or a countdown run out go on in
            // `call_overflow` or `enter_slow`. What runs before it runs
            // again on a first call, so it must not allocate; with
            // `$first`, a first call goes on in that handler instead, `this`
            // in `acc` (see `first_construct`).
            macro_rules! enter_fast {
                ($fo:expr, $this:expr, $args:expr, $argc:expr, $flags:expr, $size:expr) => {
                    enter_fast!($fo, $this, $args, $argc, $flags, $size, first_entry)
                };
                ($fo:expr, $this:expr, $args:expr, $argc:expr, $flags:expr, $size:expr, $first:ident) => {{
                    let this: Value = $this;
                    let callee: *const Code = (*crate::raw::ObjectPtr::object_ptr($fo)).code.get();
                    let Some(ics) = callee.live().ics_if_made() else {
                        tail!($first, this)
                    };
                    let new = push_frame($regs, $fo, callee, ics, this, $args, $argc, $flags, $pc.add($size));
                    if new.is_null() {
                        tail!(call_overflow, Value::EMPTY)
                    }
                    let left = callee.live().calls_left.get() - 1;
                    callee.live().calls_left.set(left);
                    if left < 0
                        || !(callee.live().strict || crate::props::is_object(this))
                        // (Another realm's: entered there, see `realm`.)
                        || callee.live().realm != (*frame_vm($regs)).realm
                    {
                        become enter_slow($pc, Value::UNDEFINED, new, $tag, tbl, ti32)
                    }
                    jump_to!(callee.live().bytecode.as_ptr(), Value::UNDEFINED, new)
                }};
            }
            // `$e`, a conversion that may call a bytecode `valueOf` or
            // `toString` (see `to_primitive_hint`): again where those can
            // be called, if it needed that; what one threw unwinds.
            #[allow(unused_macros)]
            macro_rules! conv {
                ($e:expr) => {{
                    let vm = frame_vm($regs);
                    // (No VM: bytecode run by itself, which has no objects.)
                    if vm.is_null() {
                        $e
                    } else {
                    (*vm).conv_redo = false;
                    // (Redone if a conversion asks: what it runs, run
                    // again, only reads. See `Vm::conv_replays`.)
                    let outer = std::mem::replace(&mut (*vm).conv_replays, (*vm).native_top.is_null());
                    let mut v = $e;
                    (*vm).conv_replays = outer;
                    if (*vm).conv_redo {
                        (*vm).conv_redo = false;
                        (*vm).drop_conv_error();
                        v = with_top_acc($regs, $acc, |_, _| $e);
                    }
                    if (*vm).conv_thrown {
                        (*vm).error = Some((*vm).take_conv_error());
                        tail!(op_unwind, Value::EMPTY)
                    }
                    v
                    }
                }};
            }
            // `conv!($e)` only where one of the values `$v` is a cell (else
            // nothing can call anything: numbers, `undefined`, booleans).
            #[allow(unused_macros)]
            macro_rules! conv_if {
                (($a:expr), $e:expr) => {
                    if $a.is_cell() { conv!($e) } else { $e }
                };
                (($a:expr, $b:expr), $e:expr) => {
                    if $a.is_cell() || $b.is_cell() { conv!($e) } else { $e }
                };
            }
            // Continue after this instruction with `r`, or end the run on an error.
            macro_rules! next_or_throw {
                ($o:expr, $r:expr) => {
                    match $r {
                        Ok(v) => next!(any, $o, v),
                        Err(e) => {
                            (*frame_vm($regs)).error = Some(e);
                            tail!(op_unwind, Value::EMPTY)
                        }
                    }
                };
            }
            #[allow(unused_unsafe)]
            unsafe { $body }
        }
    )*};
}

handlers! {
    // ---- ANY state: `acc` is a boxed Value of unknown type ----

    fn op_nop(pc, acc, regs, tag) {
        next!(any, Op::Nop.size(), acc)
    }

    // Also the I32 entry: the result is an int32 whatever the state.
    fn op_lda_smi(pc, acc, regs, tag) {
        next_int!(Op::LdaSmi.size(), imm32(pc, 1))
    }

    // Also the I32 entry: the loaded value's type is unknown.
    fn op_ldar(pc, acc, regs, tag) {
        acc = *reg(pc, 1, regs);
        next!(any, Op::Ldar.size(), acc)
    }

    fn op_star(pc, acc, regs, tag) {
        *reg(pc, 1, regs) = acc;
        next!(any, Op::Star.size(), acc)
    }

    // `Star r; Ldar s`: the `Ldar`'s handler (also its I32 entry) called
    // directly.
    fn op_star_ldar(pc, acc, regs, tag) {
        *reg(pc, 1, regs) = acc;
        then!(op_ldar, Op::Star.size(), acc)
    }

    fn op_star_ldar_inc_star(pc, acc, regs, tag) {
        *reg(pc, 1, regs) = acc;
        then!(op_ldar_inc_star, Op::Star.size(), acc)
    }

    fn op_star_ldar_dec_star(pc, acc, regs, tag) {
        *reg(pc, 1, regs) = acc;
        then!(op_ldar_dec_star, Op::Star.size(), acc)
    }


    fn op_add(pc, acc, regs, tag) {
        let rhs = *reg(pc, 1, regs);
        if tag.both_int32(acc, rhs)
            && let Some(sum) = acc.as_i32_unchecked().checked_add(rhs.as_i32_unchecked())
        {
            next_int!(Op::Add.size(), sum)
        }
        if let Some((a, b)) = both_numbers(acc, rhs) {
            next!(any, Op::Add.size(), Value::from_f64_arith(a + b))
        }
        tail!(slow_add, acc)
    }

    fn op_add_smi(pc, acc, regs, tag) {
        if tag.is_int32(acc)
            && let Some(sum) = acc.as_i32_unchecked().checked_add(imm32(pc, 1))
        {
            next_int!(Op::AddSmi.size(), sum)
        }
        tail!(slow_add_smi, acc)
    }

    fn op_inc(pc, acc, regs, tag) {
        if tag.is_int32(acc)
            && let Some(n) = acc.as_i32_unchecked().checked_add(1)
        {
            next_int!(Op::Inc.size(), n)
        }
        tail!(slow_inc, acc)
    }

    // `Ldar r; Inc; Star r` (or `Dec`) as `r += 1` in place: an int32
    // stays one, the rest is the `Ldar`'s, whose dispatch goes on to the
    // `Inc` and `Star` still after it. Also the I32 entries, as `Ldar`.
    fn op_ldar_inc_star(pc, acc, regs, tag) {
        let r = reg(pc, 1, regs);
        if tag.is_int32(*r)
            && let Some(n) = (*r).as_i32_unchecked().checked_add(1)
        {
            *r = tag.box_i32(n);
            next_int!(Op::Ldar.size() + Op::Inc.size() + Op::Star.size(), n)
        }
        tail!(op_ldar, acc)
    }

    // `Ldar r; ToNumeric; Star t; Inc; Star r` (and maybe `Ldar t`): an
    // int32 `r` in place, `t` its old value; the rest is the `Ldar`'s, whose
    // dispatch goes on through the sequence. Also the I32 entries.
    fn op_post_inc_star(pc, acc, regs, tag) {
        let r = reg(pc, 1, regs);
        if tag.is_int32(*r)
            && let Some(n) = (*r).as_i32_unchecked().checked_add(1)
        {
            *reg(pc, 4, regs) = *r;
            *r = tag.box_i32(n);
            next_int!(8, n)
        }
        tail!(op_ldar, acc)
    }

    fn op_post_dec_star(pc, acc, regs, tag) {
        let r = reg(pc, 1, regs);
        if tag.is_int32(*r)
            && let Some(n) = (*r).as_i32_unchecked().checked_sub(1)
        {
            *reg(pc, 4, regs) = *r;
            *r = tag.box_i32(n);
            next_int!(8, n)
        }
        tail!(op_ldar, acc)
    }

    fn op_post_inc_ldar(pc, acc, regs, tag) {
        let r = reg(pc, 1, regs);
        let old = *r;
        if tag.is_int32(old)
            && let Some(n) = old.as_i32_unchecked().checked_add(1)
        {
            *reg(pc, 4, regs) = old;
            *r = tag.box_i32(n);
            next_int!(10, old.as_i32_unchecked())
        }
        tail!(op_ldar, acc)
    }

    fn op_post_dec_ldar(pc, acc, regs, tag) {
        let r = reg(pc, 1, regs);
        let old = *r;
        if tag.is_int32(old)
            && let Some(n) = old.as_i32_unchecked().checked_sub(1)
        {
            *reg(pc, 4, regs) = old;
            *r = tag.box_i32(n);
            next_int!(10, old.as_i32_unchecked())
        }
        tail!(op_ldar, acc)
    }

    // As `op_ldar_inc_star`, past the `Ldar r` after it too (`acc` is `r`).
    fn op_ldar_inc_star_ldar(pc, acc, regs, tag) {
        let r = reg(pc, 1, regs);
        if tag.is_int32(*r)
            && let Some(n) = (*r).as_i32_unchecked().checked_add(1)
        {
            *r = tag.box_i32(n);
            next_int!(Op::Ldar.size() * 2 + Op::Inc.size() + Op::Star.size(), n)
        }
        tail!(op_ldar, acc)
    }

    fn op_ldar_dec_star_ldar(pc, acc, regs, tag) {
        let r = reg(pc, 1, regs);
        if tag.is_int32(*r)
            && let Some(n) = (*r).as_i32_unchecked().checked_sub(1)
        {
            *r = tag.box_i32(n);
            next_int!(Op::Ldar.size() * 2 + Op::Dec.size() + Op::Star.size(), n)
        }
        tail!(op_ldar, acc)
    }

    fn op_ldar_dec_star(pc, acc, regs, tag) {
        let r = reg(pc, 1, regs);
        if tag.is_int32(*r)
            && let Some(n) = (*r).as_i32_unchecked().checked_sub(1)
        {
            *r = tag.box_i32(n);
            next_int!(Op::Ldar.size() + Op::Dec.size() + Op::Star.size(), n)
        }
        tail!(op_ldar, acc)
    }

    fn op_dec(pc, acc, regs, tag) {
        if tag.is_int32(acc)
            && let Some(n) = acc.as_i32_unchecked().checked_sub(1)
        {
            next_int!(Op::Dec.size(), n)
        }
        tail!(slow_dec, acc)
    }

    fn op_jump_if_less(pc, acc, regs, tag) {
        let rhs = *reg(pc, 1, regs);
        if !tag.both_int32(acc, rhs) {
            tail!(slow_jump_if_less, acc)
        }
        // Two separate dispatches, not one on a selected pc. A select
        // materializes the fall-through length (`mov eax, 6`) and blocks the
        // pre-indexed load on arm64. `acc` was just checked, so with
        // `acc-i32` we continue in I32 (a boxed int meets its invariant).
        let less = acc.as_i32_unchecked() < rhs.as_i32_unchecked();
        if ACC_I32 {
            if less { next!(i32, imm32(pc, 2), acc) } else { next!(i32, Op::JumpIfLess.size(), acc) }
        } else {
            if less { next!(any, imm32(pc, 2), acc) } else { next!(any, Op::JumpIfLess.size(), acc) }
        }
    }

    fn op_jump_if_less_smi(pc, acc, regs, tag) {
        if !tag.is_int32(acc) {
            tail!(slow_jump_if_less_smi, acc)
        }
        let less = acc.as_i32_unchecked() < imm32(pc, 1);
        if ACC_I32 {
            if less { next!(i32, imm32(pc, 5), acc) } else { next!(i32, Op::JumpIfLessSmi.size(), acc) }
        } else {
            if less { next!(any, imm32(pc, 5), acc) } else { next!(any, Op::JumpIfLessSmi.size(), acc) }
        }
    }

    fn op_jump(pc, acc, regs, tag) {
        next!(any, imm32(pc, 1), acc)
    }

    // Loop forms: the taken back edge counts down the frame's budget and,
    // at zero, leaves the interpreter to tier up (see `run_frame`).

    fn op_jump_loop(pc, acc, regs, tag) {
        let off = imm32(pc, 1);
        back_edge!(regs, pc.offset(off as isize), acc);
        next!(any, off, acc)
    }

    fn op_jump_if_less_loop(pc, acc, regs, tag) {
        let rhs = *reg(pc, 1, regs);
        if !tag.both_int32(acc, rhs) {
            tail!(slow_jump_if_less_loop, acc)
        }
        if acc.as_i32_unchecked() < rhs.as_i32_unchecked() {
            let off = imm32(pc, 2);
            back_edge!(regs, pc.offset(off as isize), acc);
            if ACC_I32 { next!(i32, off, acc) } else { next!(any, off, acc) }
        }
        if ACC_I32 { next!(i32, Op::JumpIfLess.size(), acc) } else { next!(any, Op::JumpIfLess.size(), acc) }
    }

    fn op_jump_if_less_smi_loop(pc, acc, regs, tag) {
        if !tag.is_int32(acc) {
            tail!(slow_jump_if_less_smi_loop, acc)
        }
        if acc.as_i32_unchecked() < imm32(pc, 1) {
            let off = imm32(pc, 5);
            back_edge!(regs, pc.offset(off as isize), acc);
            if ACC_I32 { next!(i32, off, acc) } else { next!(any, off, acc) }
        }
        if ACC_I32 { next!(i32, Op::JumpIfLessSmi.size(), acc) } else { next!(any, Op::JumpIfLessSmi.size(), acc) }
    }

    fn op_return(pc, acc, regs, tag) {
        // The back edges this frame didn't use go back to the function
        // (written only if it used some: most frames run no loop).
        let code: *const Code = header(regs, CODE);
        if !code.is_null() {
            let left = (*regs.sub(BUDGET)).to_bits() as i64;
            if left != code.live().loop_budget.get() {
                code.live().loop_budget.set(left);
            }
        }
        let flags = (*regs.sub(FLAGS)).to_bits();
        if flags != 0 {
            if flags & TERMINATION_CLEANUP != 0 {
                (*frame_vm(regs)).error = Some(Error::termination());
                tail!(op_unwind, Value::EMPTY)
            }
            if flags & CAPTURED != 0 {
                (*frame_vm(regs)).close_upvalues(regs);
            }
            if flags & CONSTRUCT != 0 {
                acc = construct_result(regs, acc);
            }
        }
        let ret: *const u8 = header(regs, RET_PC);
        if ret.is_null() {
            return acc;
        }
        jump_to!(ret, acc, header::<Value>(regs, CALLER))
    }

    #[cold]
    fn op_invalid(pc, acc, regs, tag) {
        let _ = (pc, acc, regs, tag);
        std::process::abort()
    }

    // ---- I32 state: `acc` is an int32 (see the module docs) ----

    /// Fallback for opcodes without an I32 variant: box `acc` and handle the
    /// same instruction in ANY.
    fn i32_to_any(pc, acc, regs, tag) {
        next!(any, 0, tag.rebox(acc))
    }

    fn i32_nop(pc, acc, regs, tag) {
        next!(i32, Op::Nop.size(), acc)
    }

    // Rebox `acc` in place (`or r13, r15`) and stay in I32. A boxed int
    // still meets the I32 invariant. Boxing into a scratch register instead
    // costs an extra `mov` on x86.
    fn i32_star(pc, acc, regs, tag) {
        acc = tag.rebox(acc);
        *reg(pc, 1, regs) = acc;
        next!(i32, Op::Star.size(), acc)
    }

    fn i32_star_ldar(pc, acc, regs, tag) {
        *reg(pc, 1, regs) = tag.rebox(acc);
        then!(op_ldar, Op::Star.size(), acc)
    }

    fn i32_star_ldar_inc_star(pc, acc, regs, tag) {
        *reg(pc, 1, regs) = tag.rebox(acc);
        then!(op_ldar_inc_star, Op::Star.size(), acc)
    }

    fn i32_star_ldar_dec_star(pc, acc, regs, tag) {
        *reg(pc, 1, regs) = tag.rebox(acc);
        then!(op_ldar_dec_star, Op::Star.size(), acc)
    }


    // On overflow, these recover the original `acc` as `wrapped - operand`
    // (cold) instead of keeping it live, so the add can happen in place
    // (`add r13d, eax; jo`), as JSC does.

    fn i32_add(pc, acc, regs, tag) {
        let rhs = *reg(pc, 1, regs);
        if !tag.is_int32(rhs) {
            tail!(slow_add, tag.rebox(acc))
        }
        let (sum, overflow) = raw_i32(acc).overflowing_add(rhs.as_i32_unchecked());
        if overflow {
            let acc = unboxed(sum.wrapping_sub(rhs.as_i32_unchecked()));
            tail!(slow_add, tag.rebox(acc))
        }
        next!(i32, Op::Add.size(), unboxed(sum))
    }

    fn i32_add_smi(pc, acc, regs, tag) {
        let imm = imm32(pc, 1);
        let (sum, overflow) = raw_i32(acc).overflowing_add(imm);
        if overflow {
            tail!(slow_add_smi, tag.rebox(unboxed(sum.wrapping_sub(imm))))
        }
        next!(i32, Op::AddSmi.size(), unboxed(sum))
    }

    fn i32_inc(pc, acc, regs, tag) {
        let (n, overflow) = raw_i32(acc).overflowing_add(1);
        if overflow {
            tail!(slow_inc, tag.rebox(unboxed(n.wrapping_sub(1))))
        }
        next!(i32, Op::Inc.size(), unboxed(n))
    }

    fn i32_dec(pc, acc, regs, tag) {
        let (n, overflow) = raw_i32(acc).overflowing_sub(1);
        if overflow {
            tail!(slow_dec, tag.rebox(unboxed(n.wrapping_add(1))))
        }
        next!(i32, Op::Dec.size(), unboxed(n))
    }

    fn i32_jump_if_less(pc, acc, regs, tag) {
        let rhs = *reg(pc, 1, regs);
        if !tag.is_int32(rhs) {
            tail!(slow_jump_if_less, tag.rebox(acc))
        }
        if raw_i32(acc) < rhs.as_i32_unchecked() {
            next!(i32, imm32(pc, 2), acc)
        } else {
            next!(i32, Op::JumpIfLess.size(), acc)
        }
    }

    fn i32_jump_if_less_smi(pc, acc, regs, tag) {
        if raw_i32(acc) < imm32(pc, 1) {
            next!(i32, imm32(pc, 5), acc)
        } else {
            next!(i32, Op::JumpIfLessSmi.size(), acc)
        }
    }

    fn i32_jump(pc, acc, regs, tag) {
        next!(i32, imm32(pc, 1), acc)
    }

    fn i32_jump_loop(pc, acc, regs, tag) {
        let off = imm32(pc, 1);
        back_edge!(regs, pc.offset(off as isize), tag.rebox(acc));
        next!(i32, off, acc)
    }

    fn i32_jump_if_less_loop(pc, acc, regs, tag) {
        let rhs = *reg(pc, 1, regs);
        if !tag.is_int32(rhs) {
            tail!(slow_jump_if_less_loop, tag.rebox(acc))
        }
        if raw_i32(acc) < rhs.as_i32_unchecked() {
            let off = imm32(pc, 2);
            back_edge!(regs, pc.offset(off as isize), tag.rebox(acc));
            next!(i32, off, acc)
        }
        next!(i32, Op::JumpIfLess.size(), acc)
    }

    fn i32_jump_if_less_smi_loop(pc, acc, regs, tag) {
        if raw_i32(acc) < imm32(pc, 1) {
            let off = imm32(pc, 5);
            back_edge!(regs, pc.offset(off as isize), tag.rebox(acc));
            next!(i32, off, acc)
        }
        next!(i32, Op::JumpIfLessSmi.size(), acc)
    }

    fn i32_return(pc, acc, regs, tag) {
        tail!(op_return, tag.rebox(acc))
    }

    // ---- Slow paths (tier 2), ANY state ----
    // Same signature as the handlers so they can be `become`d. `inline(never)`
    // keeps LLVM from merging them back in.

    #[cold]
    #[inline(never)]
    fn slow_add(pc, acc, regs, tag) {
        let rhs = *reg(pc, 1, regs);
        acc = match both_numbers(acc, rhs) {
            Some((a, b)) => Value::from_f64_arith(a + b),
            None => conv!(generic_add(rhs, acc)),
        };
        next!(any, Op::Add.size(), acc)
    }

    #[cold]
    #[inline(never)]
    fn slow_add_smi(pc, acc, regs, tag) {
        let rhs = Value::from_i32(imm32(pc, 1));
        acc = match acc.as_number() {
            Some(a) => Value::from_f64_arith(a + imm32(pc, 1) as f64),
            None => conv!(generic_add(acc, rhs)),
        };
        next!(any, Op::AddSmi.size(), acc)
    }

    #[cold]
    #[inline(never)]
    fn slow_inc(pc, acc, regs, tag) {
        acc = match acc.as_number() {
            Some(a) => Value::from_f64_arith(a + 1.0),
            None => conv!(generic_inc(acc, 1)),
        };
        next!(any, Op::Inc.size(), acc)
    }

    #[cold]
    #[inline(never)]
    fn slow_dec(pc, acc, regs, tag) {
        acc = match acc.as_number() {
            Some(a) => Value::from_f64_arith(a - 1.0),
            None => conv!(generic_inc(acc, -1)),
        };
        next!(any, Op::Dec.size(), acc)
    }

    // `r OP acc` for `%` and the bitwise operators, or `OP acc` (`-`, `~`,
    // ToNumeric), where an operand is a cell: maybe a BigInt.
    #[cold]
    #[inline(never)]
    fn slow_numeric(pc, acc, regs, tag) {
        // (`plain`: a quickened opcode reaching here decodes as its own.)
        let op = std::mem::transmute::<u8, Op>(*pc).plain();
        let v = match op {
            Op::Negate | Op::BitNot | Op::ToNumeric => conv!(generic_unary(op, acc)),
            _ => conv!(generic_bitwise(op, *reg(pc, 1, regs), acc)),
        };
        next!(any, op.size(), v)
    }

    #[cold]
    #[inline(never)]
    fn slow_jump_if_less(pc, acc, regs, tag) {
        let rhs = *reg(pc, 1, regs);
        let less = match both_numbers(acc, rhs) {
            // False if either is NaN.
            Some((a, b)) => a < b,
            None => conv!(generic_less_than(acc, rhs)),
        };
        if less {
            next!(any, imm32(pc, 2), acc)
        } else {
            next!(any, Op::JumpIfLess.size(), acc)
        }
    }

    #[cold]
    #[inline(never)]
    fn slow_jump_if_less_smi(pc, acc, regs, tag) {
        let rhs = Value::from_i32(imm32(pc, 1));
        let less = match acc.as_number() {
            Some(a) => a < imm32(pc, 1) as f64,
            None => conv!(generic_less_than(acc, rhs)),
        };
        if less {
            next!(any, imm32(pc, 5), acc)
        } else {
            next!(any, Op::JumpIfLessSmi.size(), acc)
        }
    }

    #[cold]
    #[inline(never)]
    fn slow_jump_if_less_loop(pc, acc, regs, tag) {
        let rhs = *reg(pc, 1, regs);
        let less = match both_numbers(acc, rhs) {
            Some((a, b)) => a < b,
            None => conv!(generic_less_than(acc, rhs)),
        };
        if less {
            let off = imm32(pc, 2);
            back_edge!(regs, pc.offset(off as isize), acc);
            next!(any, off, acc)
        }
        next!(any, Op::JumpIfLess.size(), acc)
    }

    #[cold]
    #[inline(never)]
    fn slow_jump_if_less_smi_loop(pc, acc, regs, tag) {
        let rhs = Value::from_i32(imm32(pc, 1));
        let less = match acc.as_number() {
            Some(a) => a < imm32(pc, 1) as f64,
            None => conv!(generic_less_than(acc, rhs)),
        };
        if less {
            let off = imm32(pc, 5);
            back_edge!(regs, pc.offset(off as isize), acc);
            next!(any, off, acc)
        }
        next!(any, Op::JumpIfLessSmi.size(), acc)
    }
}

handlers! {
    // ---- Constants and registers ----
    // The loads ignore `acc`, so they also serve as I32 entries.

    fn op_throw(pc, acc, regs, tag) {
        (*frame_vm(regs)).error = Some(Error::thrown(acc));
        tail!(op_unwind, acc)
    }

    /// The error in `vm.error` was raised at `pc` of frame `regs`: continue
    /// at the innermost handler covering it, in this frame or a caller's
    /// (at its call), with the exception's value in `acc`. A frame entered
    /// from native code (no return pc: the script's, or one compiled code
    /// or a native called) ends the walk: the error goes back to that
    /// caller as `EMPTY`, which unwinds from its own frame.
    #[cold]
    fn op_unwind(pc, acc, regs, tag) {
        let vm = frame_vm(regs);
        let (mut pc, mut regs) = (pc, regs);
        let mut is_term = (*vm).error.as_ref().is_some_and(Error::is_terminated);
        loop {
            let code: *const Code = header(regs, CODE);
            if code.is_null() {
                return Value::EMPTY;
            }
            let base = code.live().bytecode.as_ptr();
            let at = pc.offset_from(base) as u32;
            let flags = (*regs.sub(FLAGS)).to_bits();
            let in_cleanup = flags & TERMINATION_CLEANUP != 0;
            let handlers = &(*code).handlers;
            if !is_term {
                if let Some(&(_, _, h)) = handlers.iter().find(|&&(start, end, _)| start <= at && at < end) {
                    let enclosing = in_cleanup
                        && (*vm)
                            .cleanup_handler(regs)
                            .is_some_and(|ch| handlers.iter().any(|&(s, _, hh)| hh == h && s < ch));
                    if !enclosing {
                        let e = (*vm).error.take().expect("an error to unwind");
                        let v = match e.1 {
                            Some(v) => v,
                            None => crate::builtins::caught(&mut *vm, &e),
                        };
                        jump_to!(base.add((h & !crate::asm::FINALLY) as usize), v, regs)
                    }
                    is_term = true;
                    (*vm).error = Some(Error::termination());
                } else if in_cleanup {
                    is_term = true;
                    (*vm).error = Some(Error::termination());
                }
            }
            if is_term
                && let Some(&(_, _, h)) = handlers
                    .iter()
                    .find(|&&(start, end, h)| start <= at && at < end && h & crate::asm::FINALLY != 0)
            {
                let target = h & !crate::asm::FINALLY;
                (*vm).error = None;
                *regs.sub(FLAGS) = Value::from_bits(flags | TERMINATION_CLEANUP);
                (*vm).set_cleanup_handler(regs, target);
                jump_to!(base.add(target as usize), Value::UNDEFINED, regs)
            }
            if in_cleanup {
                (*vm).pop_cleanup_handler(regs);
            }
            if flags & CAPTURED != 0 {
                (*vm).close_upvalues(regs);
            }
            let ret: *const u8 = header(regs, RET_PC);
            if ret.is_null() {
                return Value::EMPTY;
            }
            // Inside the caller's call instruction.
            (pc, regs) = (ret.sub(1), header::<Value>(regs, CALLER));
        }
    }

    fn op_lda_undefined(pc, acc, regs, tag) {
        next!(any, Op::LdaUndefined.size(), Value::UNDEFINED)
    }

    // The arguments the frame's maker passed: those of the caller's call
    // instruction (one on for `f.call(that, …)`, `list`'s elements for
    // `f.apply(that, list)`), or the runtime's (`Vm::pending_args`).
    fn op_create_arguments(pc, acc, regs, tag) {
        let vm = &mut *frame_vm(regs);
        let mut spread = Vec::new();
        let (args, argc) = frame_args(vm, regs, &mut spread);
        let values = std::slice::from_raw_parts(args, argc);
        let callee: *mut Object = header(regs, FUNC);
        *reg(pc, 1, regs) = crate::builtins::arguments_object_of(vm, values, callee);
        next!(any, Op::CreateArguments.size(), acc)
    }

    // A function's first call (see `asm::LazyFn`): its code compiled into
    // the frame's, and run in this frame, with the registers past the
    // stub's (`this` and the parameters) `undefined`.
    fn op_compile_lazy(pc, acc, regs, tag) {
        let code = frame_code(regs);
        let old = code.live().nregs as usize;
        if let Err(e) = with_top_acc(regs, acc, |vm, _| vm.compile_lazy(code)) {
            (*frame_vm(regs)).error = Some(e);
            tail!(op_unwind, Value::EMPTY)
        }
        let n = code.live().nregs as usize;
        if !fits(regs, n, (*frame_vm(regs)).stack_end) {
            (*frame_vm(regs)).error = Some(Error::range_error("Maximum call stack size exceeded"));
            tail!(op_unwind, Value::EMPTY)
        }
        for i in old..n {
            *regs.add(i) = Value::UNDEFINED;
        }
        set_header(regs, ICS, code.live().ics().as_ptr());
        *regs.sub(BUDGET) = Value::from_bits(code.live().loop_budget.get() as u64);
        jump_to!(code.live().bytecode.as_ptr(), Value::UNDEFINED, regs)
    }

    // `g.apply(x, arguments)` with the frame's arguments: `g` called with
    // them as they are, or (`apply` not the builtin's, or `g` not a
    // bytecode function) the object made, and the call `Call`'s.
    fn op_call_apply_arguments(pc, acc, regs, tag) {
        let vm = frame_vm(regs);
        let w = reg(pc, 2, regs);
        let mut spread = Vec::new();
        let (args, argc) = forwarded_args(&mut *vm, regs, &mut spread);
        if let Some(fo) = unwrap_apply(vm, *reg(pc, 1, regs), *w) {
            // (`enter!` boxes `this` as the callee wants.)
            let that = *w.add(1);
            enter!(fo, that, args, argc, 0, Op::CallApplyArguments.size())
        }
        let values = std::slice::from_raw_parts(args, argc);
        *w.add(2) = crate::builtins::arguments_object(&mut *vm, values);
        tail!(op_call, acc)
    }

    fn op_test_instance_of(pc, acc, regs, tag) {
        // A plain function (`function_shape`: no own `Symbol.hasInstance`,
        // not bound, `prototype` where the shape has it) and no proxy on
        // the instance's chain (none but the instance itself until one is
        // made a prototype, `Vm::proxy_protos`): the prototype walk alone.
        let vm = frame_vm(regs);
        let v = *reg(pc, 1, regs);
        if is_cell(tag, acc)
            && crate::object::Obj::from_ptr(as_object(acc)).shape() == (*vm).function_shape
            && (!(*vm).proxies_exist
                || !(*vm).proxy_protos
                    && !(crate::props::is_object(v) && crate::proxy::is_proxy(&*vm, Obj::from_ptr(as_object(v)))))
            && !(crate::props::is_object(v)
                && Obj::from_ptr(as_object(v)).shape().live().exotic.get()
                    & (crate::object::SHAPE_HOST_DYN_PROTO | crate::object::SHAPE_EXOTIC_PROTO)
                    != 0)
        {
            let p = *Object::slot(as_object(acc), (*vm).function_prototype_loc);
            if crate::props::is_object(p) {
                let mut r = false;
                if crate::props::is_object(v) {
                    let mut o = as_object(v);
                    loop {
                        let proto = crate::object::Obj::from_ptr(o).shape().live().proto;
                        if !proto.is_cell() {
                            break;
                        }
                        if proto == p {
                            r = true;
                            break;
                        }
                        o = as_object(proto);
                    }
                }
                next!(any, Op::TestInstanceOf.size(), Value::from_bool(r))
            }
        }
        // (Where a `prototype` getter can be called.)
        let r = with_top_acc(regs, acc, |vm, a| vm.instance_of(*reg(pc, 1, regs), a.get()));
        next_or_throw!(Op::TestInstanceOf.size(), r.map(Value::from_bool))
    }

    fn op_test_in(pc, acc, regs, tag) {
        let r = with_top_acc(regs, acc, |vm, a| {
            let r = vm.has_property(a.get(), *reg(pc, 1, regs));
            if vm.conv_thrown { Err(vm.take_conv_error()) } else { r }
        });
        next_or_throw!(Op::TestIn.size(), r.map(Value::from_bool))
    }

    fn op_for_in_has(pc, acc, regs, tag) {
        let k = *reg(pc, 1, regs);
        if let Some(r) = crate::intrinsics::for_in_has_fast(&*frame_vm(regs), acc, k) {
            next!(any, Op::ForInHas.size(), Value::from_bool(r))
        }
        let r = with_top_acc(regs, acc, |vm, a| crate::intrinsics::for_in_has(vm, a.get(), *reg(pc, 1, regs)));
        next_or_throw!(Op::ForInHas.size(), r.map(Value::from_bool))
    }

    fn op_delete_property(pc, acc, regs, tag) {
        let r = with_top_acc(regs, acc, |vm, a| {
            let r = vm.delete_property(*reg(pc, 1, regs), a.get());
            if vm.conv_thrown { Err(vm.take_conv_error()) } else { r }
        });
        next_or_throw!(Op::DeleteProperty.size(), r.map(Value::from_bool))
    }

    fn op_init_global(pc, acc, regs, tag) {
        let vm = &mut *frame_vm(regs);
        let (_, name) = (*frame_code(regs)).ic(index_at(pc, 1));
        vm.init_global_lexical(name, acc);
        next!(any, Op::InitGlobal.size(), acc)
    }

    fn op_create_global_function_binding(pc, acc, regs, tag) {
        let (_, name) = (*frame_code(regs)).ic(index_at(pc, 1));
        let configurable = *pc.add(5) != 0;
        let r = with_top_acc(regs, acc, |vm, a| {
            let g = vm.global_obj();
            if crate::host_exotic::is_exotic(vm, g) {
                // ECMA-262 §9.1.1.4.18 CreateGlobalFunctionBinding(N, V, D):
                // DefinePropertyOrThrow with the actual closure V, then Set(g, N, V, false).
                let sc = crate::brand::Scope::new(vm);
                let vh = sc.root(a.get());
                let existing = crate::proxy::get_own_property(vm, g, crate::vm::Key::Name(name))?;
                let desc = if existing.is_none() || existing.as_ref().is_some_and(|d| d.configurable == Some(true)) {
                    crate::props::Desc::data(vh.v(), true, true, configurable)
                } else {
                    crate::props::Desc { value: Some(vh.v()), ..Default::default() }
                };
                let rd = crate::brand::Fresh::new(desc).root(&sc);
                let g = vm.global_obj();
                if !vm.define_own_property(g, crate::vm::Key::Name(name), &rd.desc())? {
                    return Err(Error::type_error(format!(
                        "Cannot declare global function '{}'",
                        vm.atom_name(name)
                    )));
                }
                let gv = object_value(vm.global);
                let _ = crate::proxy::generic_set(vm, gv, crate::vm::Key::Name(name), vh.v(), gv)?;
                return Ok(vh.v());
            }
            let (code, ic) = (&*frame_code(regs), index_at(pc, 1));
            let res = vm.set_global_miss(code, ic, a.get()).map(|()| a.get());
            vm.store_failed = false;
            res
        });
        next_or_throw!(Op::CreateGlobalFunctionBinding.size(), r)
    }

    fn op_create_global_var_binding(pc, acc, regs, tag) {
        let (_, name) = (*frame_code(regs)).ic(index_at(pc, 1));
        let configurable = *pc.add(5) != 0;
        let vm = &mut *frame_vm(regs);
        // (CreateGlobalVarBinding, ES2026 §9.1.1.4.17: nothing if blocked by a
        // lexical binding, already an own property, or non-extensible.)
        if vm.global_lexical_slot(name).is_some()
            || (!crate::host_exotic::is_exotic(vm, vm.global_obj())
                && (vm.global_has_own(name) || vm.annex_b_undefinable(name)))
        {
            next!(any, Op::CreateGlobalVarBinding.size(), acc)
        }
        let r = with_top_acc(regs, acc, |vm, a| {
            let g = vm.global_obj();
            if crate::host_exotic::is_exotic(vm, g) {
                vm.create_exotic_global_var_binding(name, configurable)?;
                return Ok(a.get());
            }
            let (code, ic) = (&*frame_code(regs), index_at(pc, 1));
            let v = vm.get_global_typeof_miss(code, ic)?;
            // (`v`, maybe a getter's or a trap's only, held across the
            // store's traps: rooted.)
            let r = vm.rooted(&[v], |vm| vm.set_global_miss(code, ic, v)).map(|()| a.get());
            // (Not a failed store's TypeError in strict code: an inherited
            // read-only property's, past a proxy.)
            vm.store_failed = false;
            r
        });
        next_or_throw!(Op::CreateGlobalVarBinding.size(), r)
    }

    fn op_delete_global(pc, acc, regs, tag) {
        let vm = &mut *frame_vm(regs);
        let name = crate::js::lex::units_to_string(string_units(acc).unwrap_or(&[]));
        let a = vm.intern_name(&name);
        if crate::host_exotic::chain_has_exotic(vm, vm.global_obj()) {
            let r = with_top_acc(regs, acc, |vm, _| vm.delete_global_exotic(a));
            next_or_throw!(Op::DeleteGlobal.size(), r.map(Value::from_bool))
        }
        let r = vm.delete_global(a);
        next!(any, Op::DeleteGlobal.size(), Value::from_bool(r))
    }

    fn op_lda_callee(pc, acc, regs, tag) {
        let f: *mut Object = header(regs, FUNC);
        next!(any, Op::LdaCallee.size(), object_value(f))
    }

    fn op_define_accessor(pc, acc, regs, tag) {
        let vm = &mut *frame_vm(regs);
        let o = as_object(*reg(pc, 1, regs));
        let k = index_at(pc, 2) as usize;
        let name = (&(*frame_code(regs)).constants)[k];
        // (An index key's accessor goes where elements with attributes
        // do: see `props`.)
        let key = vm.property_key(name);
        let (g, s) = if *pc.add(6) == 0 { (Some(acc), None) } else { (None, Some(acc)) };
        let d = crate::props::Desc {
            get: g,
            set: s,
            enumerable: Some(true),
            configurable: Some(true),
            ..Default::default()
        };
        let r = vm.define_own_property(Obj::from_ptr(o), key, &d).map(|_| acc);
        next_or_throw!(Op::DefineAccessor.size(), r)
    }

    fn op_intrinsic(pc, acc, regs, tag) {
        let (id, first, n) = (*pc.add(1) as usize, *pc.add(2) as usize, *pc.add(3) as usize);
        // (Its arguments where they are, in the frame's registers: a copy
        // taken before `with_top_acc`'s safepoint, or before the intrinsic calls
        // into JS, is one no collection updates when it moves cells.)
        let args = std::slice::from_raw_parts(regs.add(first), n);
        let f = crate::intrinsics::INTRINSICS[id].1;
        // `a ** b` of numbers: no conversion, nothing to call.
        if f as usize == crate::intrinsics::exp as *const () as usize
            && let (Some(a), Some(b)) = (args[0].as_number(), args[1].as_number())
        {
            next!(any, Op::Intrinsic.size(), Value::number(crate::math::pow(a, b)))
        }
        // An array pattern's elision: a builtin's state stepped in its
        // registers, as `IteratorNext` does (one call, not two), but
        // `undefined` for the value (see `intrinsics::pattern_skip`).
        if f as usize == crate::intrinsics::pattern_skip as *const () as usize {
            let res = with_top_acc(regs, acc, |vm, _| {
                let s = *regs.add(first);
                let r = if s.is_undefined() || crate::symbol::is_open_state(s) {
                    crate::symbol::iterator_next(vm, regs.add(first))
                        .map(|v| if v == Value::HOLE { v } else { Value::UNDEFINED })
                } else {
                    f(vm, args)
                };
                if vm.conv_thrown { Err(vm.take_conv_error()) } else { r }
            });
            next_or_throw!(Op::Intrinsic.size(), res)
        }
        (*frame_vm(regs)).intrinsic_code = frame_code(regs);
        // (What a conversion or a string past the longest left pending,
        // thrown as a native's caller throws it: see `call_function_on`. As
        // a native, it holds the atoms it takes, a key list across a
        // getter's call: see `Vm::held_atoms`.)
        let r = with_top_acc(regs, acc, |vm, _| {
            let r = vm.run_native(|vm| f(vm, args));
            if vm.conv_thrown { Err(vm.take_conv_error()) } else { r }
        });
        next_or_throw!(Op::Intrinsic.size(), r)
    }

    fn op_iterator_open(pc, acc, regs, tag) {
        let r = *pc.add(1) as usize;
        // (The iterable read from its register inside: see `op_intrinsic`.)
        // (What a conversion left pending, thrown: see `op_intrinsic`.)
        let res = with_top_acc(regs, acc, |vm, _| {
            let r = crate::symbol::iterator_open(vm, regs.add(r));
            if vm.conv_thrown { Err(vm.take_conv_error()) } else { r }
        });
        next_or_throw!(Op::IteratorOpen.size(), res.map(|()| Value::UNDEFINED))
    }

    fn op_iterator_next(pc, acc, regs, tag) {
        let r = *pc.add(1) as usize;
        let res = with_top_acc(regs, acc, |vm, _| {
            let r = crate::symbol::iterator_next(vm, regs.add(r));
            if vm.conv_thrown { Err(vm.take_conv_error()) } else { r }
        });
        next_or_throw!(Op::IteratorNext.size(), res)
    }

    fn op_create_rest(pc, acc, regs, tag) {
        let k = *pc.add(1) as usize;
        // (The arguments found after `with_top_acc`'s safepoint: copies taken
        // before it are ones no collection moving cells updates.)
        let r = with_top_acc(regs, acc, |vm, _| {
            let mut spread = Vec::new();
            let (args, argc) = frame_args(vm, regs, &mut spread);
            let values: &[Value] = if argc > k { std::slice::from_raw_parts(args.add(k), argc - k) } else { &[] };
            crate::array::new_array_of(vm, values).map(Fresh::take)
        });
        next_or_throw!(Op::CreateRest.size(), r)
    }

    fn op_lda_hole(pc, acc, regs, tag) {
        next!(any, Op::LdaHole.size(), Value::HOLE)
    }

    fn op_check_hole(pc, acc, regs, tag) {
        if acc == Value::HOLE {
            let name = (&(*frame_code(regs)).constants)[index_at(pc, 1) as usize];
            let n = String::from_utf16_lossy(string_units(name).unwrap_or(&[]));
            (*frame_vm(regs)).error = Some(Error::reference_error(format!("Cannot access '{n}' before initialization")));
            tail!(op_unwind, Value::EMPTY)
        }
        next!(any, Op::CheckHole.size(), acc)
    }

    fn op_lda_new_target(pc, acc, regs, tag) {
        let vm = frame_vm(regs);
        let pending = (*vm).new_target;
        let v = if pending != Value::EMPTY {
            (*vm).new_target = Value::EMPTY;
            pending
        } else if (*regs.sub(FLAGS)).to_bits() & CONSTRUCT != 0 {
            object_value(header::<Object>(regs, FUNC))
        } else {
            Value::UNDEFINED
        };
        next!(any, Op::LdaNewTarget.size(), v)
    }

    fn op_super_constructor(pc, acc, regs, tag) {
        if !crate::props::is_object(acc) {
            (*frame_vm(regs)).error = Some(Error::type_error("'super' keyword unexpected here"));
            tail!(op_unwind, Value::EMPTY)
        }
        next!(any, Op::SuperConstructor.size(), Obj::of(acc).shape().live().proto)
    }

    fn op_initial_yield(pc, acc, regs, tag) {
        let f: *mut Object = header(regs, FUNC);
        match with_top_acc(regs, acc, |vm, _| crate::generator::create(vm, Obj::from_ptr(f)).map(Fresh::take)) {
            Ok(g) => {
                *reg(pc, 1, regs) = g;
                let code = frame_code(regs);
                let at = pc.add(Op::InitialYield.size()).offset_from(code.live().bytecode.as_ptr()) as usize;
                crate::generator::suspend(&mut *frame_vm(regs), g, regs, code, at, false);
                tail!(op_return, g)
            }
            Err(e) => {
                (*frame_vm(regs)).error = Some(e);
                tail!(op_unwind, Value::EMPTY)
            }
        }
    }

    fn op_async_start(pc, acc, regs, tag) {
        let f: *mut Object = header(regs, FUNC);
        let r = with_top_acc(regs, acc, |vm, _| {
            // take: stored in the frame's register at once.
            let g = crate::generator::create(vm, Obj::from_ptr(f)).map(Fresh::take)?;
            *reg(pc, 1, regs) = g;
            let code = frame_code(regs);
            let at = pc.add(Op::AsyncStart.size()).offset_from(code.live().bytecode.as_ptr()) as usize;
            crate::generator::suspend(vm, g, regs, code, at, false);
            crate::generator::async_start(vm, g).map(Fresh::take)
        });
        match r {
            Ok(p) => tail!(op_return, p),
            Err(e) => {
                (*frame_vm(regs)).error = Some(e);
                tail!(op_unwind, Value::EMPTY)
            }
        }
    }

    fn op_yield(pc, acc, regs, tag) {
        if (*regs.sub(FLAGS)).to_bits() & TERMINATION_CLEANUP != 0 {
            (*frame_vm(regs)).error = Some(Error::termination());
            tail!(op_unwind, Value::EMPTY)
        }
        let g = *reg(pc, 1, regs);
        let code = frame_code(regs);
        let at = pc.add(Op::Yield.size()).offset_from(code.live().bytecode.as_ptr()) as usize;
        crate::generator::suspend(&mut *frame_vm(regs), g, regs, code, at, true);
        tail!(op_return, acc)
    }

    fn op_create_mapped_arguments(pc, acc, regs, tag) {
        let vm = &mut *frame_vm(regs);
        let mut spread = Vec::new();
        let (args, argc) = frame_args(vm, regs, &mut spread);
        let values = std::slice::from_raw_parts(args, argc);
        let callee: *mut Object = header(regs, FUNC);
        let n = argc.min((*frame_code(regs)).nparams as usize);
        let o = if n > 0 {
            crate::builtins::mapped_arguments_object(vm, values, Obj::from_ptr(callee))
        } else {
            crate::builtins::arguments_object_of(vm, values, callee)
        };
        if n > 0 {
            let escapes = (*frame_code(regs)).arguments_escape;
            vm.mapped_args.push(crate::vm::MappedArgs { o: as_object(o), regs, mapped: vec![true; n], escapes, scope: (std::ptr::null_mut(), Vec::new()) });
            // (Compiled code reads none of its elements in place.)
            (*as_object(o)).flags |= crate::object::MAPPED;
            // (Released where the frame ends: see `Vm::close_upvalues`.)
            *regs.sub(FLAGS) = Value::from_bits((*regs.sub(FLAGS)).to_bits() | CAPTURED);
        }
        *reg(pc, 1, regs) = o;
        next!(any, Op::CreateMappedArguments.size(), acc)
    }

    fn op_close_upvalue(pc, acc, regs, tag) {
        (*frame_vm(regs)).close_upvalue(reg(pc, 1, regs));
        next!(any, Op::CloseUpvalue.size(), acc)
    }

    fn op_create_regexp(pc, acc, regs, tag) {
        let vm = &mut *frame_vm(regs);
        let k = |at: usize| (&(*frame_code(regs)).constants)[index_at(pc, at) as usize];
        // take: the accumulator's at once.
        let r = crate::builtins::regexp_literal(vm, k(1), k(5)).map(Fresh::take);
        next_or_throw!(Op::CreateRegExp.size(), r)
    }

    fn op_lda_null(pc, acc, regs, tag) {
        next!(any, Op::LdaNull.size(), Value::NULL)
    }

    fn op_lda_true(pc, acc, regs, tag) {
        next!(any, Op::LdaTrue.size(), Value::TRUE)
    }

    fn op_lda_false(pc, acc, regs, tag) {
        next!(any, Op::LdaFalse.size(), Value::FALSE)
    }

    fn op_mov(pc, acc, regs, tag) {
        *reg(pc, 2, regs) = *reg(pc, 1, regs);
        next!(any, Op::Mov.size(), acc)
    }

    fn i32_mov(pc, acc, regs, tag) {
        *reg(pc, 2, regs) = *reg(pc, 1, regs);
        next!(i32, Op::Mov.size(), acc)
    }

    // ---- Arithmetic ----

    // Non-negative dividends only: a negative one with a zero remainder
    // gives -0, a double.
    fn op_mod_smi(pc, acc, regs, tag) {
        let d = imm32(pc, 1);
        if tag.is_int32(acc) && d > 0 && acc.as_i32_unchecked() >= 0 {
            next_int!(Op::ModSmi.size(), acc.as_i32_unchecked() % d)
        }
        tail!(slow_mod_smi, acc)
    }

    fn i32_mod_smi(pc, acc, regs, tag) {
        let d = imm32(pc, 1);
        if d > 0 && raw_i32(acc) >= 0 {
            next!(i32, Op::ModSmi.size(), unboxed(raw_i32(acc) % d))
        }
        tail!(slow_mod_smi, tag.rebox(acc))
    }

    fn op_bit_and_smi(pc, acc, regs, tag) {
        if tag.is_int32(acc) {
            next_int!(Op::BitAndSmi.size(), acc.as_i32_unchecked() & imm32(pc, 1))
        }
        tail!(slow_bit_and_smi, acc)
    }

    fn i32_bit_and_smi(pc, acc, regs, tag) {
        next!(i32, Op::BitAndSmi.size(), unboxed(raw_i32(acc) & imm32(pc, 1)))
    }

    fn op_bit_or_smi(pc, acc, regs, tag) {
        if tag.is_int32(acc) {
            next_int!(Op::BitOrSmi.size(), acc.as_i32_unchecked() | imm32(pc, 1))
        }
        tail!(slow_bit_or_smi, acc)
    }

    fn i32_bit_or_smi(pc, acc, regs, tag) {
        next!(i32, Op::BitOrSmi.size(), unboxed(raw_i32(acc) | imm32(pc, 1)))
    }

    // ---- Comparisons: the result is a boolean, in ANY ----

    fn op_test_less_than(pc, acc, regs, tag) {
        let lhs = *reg(pc, 1, regs);
        if tag.both_int32(lhs, acc) {
            let r = lhs.as_i32_unchecked() < acc.as_i32_unchecked();
            next!(any, Op::TestLessThan.size(), Value::from_bool(r))
        }
        tail!(slow_test_less_than, acc)
    }

    fn i32_test_less_than(pc, acc, regs, tag) {
        let lhs = *reg(pc, 1, regs);
        if tag.is_int32(lhs) {
            let r = lhs.as_i32_unchecked() < raw_i32(acc);
            next!(any, Op::TestLessThan.size(), Value::from_bool(r))
        }
        tail!(slow_test_less_than, tag.rebox(acc))
    }

    fn op_test_equal(pc, acc, regs, tag) {
        let lhs = *reg(pc, 1, regs);
        if tag.both_int32(lhs, acc) {
            let r = lhs.as_i32_unchecked() == acc.as_i32_unchecked();
            next!(any, Op::TestEqual.size(), Value::from_bool(r))
        }
        // The same value, unless it's a double (NaN != NaN): the same object,
        // null, undefined or boolean.
        if lhs == acc && !tag.is_double(acc) {
            next!(any, Op::TestEqual.size(), Value::TRUE)
        }
        tail!(slow_test_equal, acc)
    }

    fn op_test_equal_smi(pc, acc, regs, tag) {
        if tag.is_int32(acc) {
            let r = acc.as_i32_unchecked() == imm32(pc, 1);
            next!(any, Op::TestEqualSmi.size(), Value::from_bool(r))
        }
        tail!(slow_test_equal_smi, acc)
    }

    fn i32_test_equal_smi(pc, acc, regs, tag) {
        let r = raw_i32(acc) == imm32(pc, 1);
        next!(any, Op::TestEqualSmi.size(), Value::from_bool(r))
    }

    // ---- Conditional jumps ----

    fn op_jump_if_true(pc, acc, regs, tag) {
        if acc == Value::TRUE {
            next!(any, imm32(pc, 1), acc)
        }
        next!(any, Op::JumpIfTrue.size(), acc)
    }

    fn op_jump_if_false(pc, acc, regs, tag) {
        if acc == Value::FALSE {
            next!(any, imm32(pc, 1), acc)
        }
        next!(any, Op::JumpIfFalse.size(), acc)
    }

    fn op_jump_if_to_boolean_true(pc, acc, regs, tag) {
        if acc == Value::TRUE {
            next!(any, imm32(pc, 1), acc)
        }
        if acc == Value::FALSE {
            next!(any, Op::JumpIfToBooleanTrue.size(), acc)
        }
        tail!(slow_jump_if_to_boolean_true, acc)
    }

    fn i32_jump_if_to_boolean_true(pc, acc, regs, tag) {
        if raw_i32(acc) != 0 {
            next!(i32, imm32(pc, 1), acc)
        }
        next!(i32, Op::JumpIfToBooleanTrue.size(), acc)
    }

    fn op_jump_if_to_boolean_false(pc, acc, regs, tag) {
        if acc == Value::FALSE {
            next!(any, imm32(pc, 1), acc)
        }
        if acc == Value::TRUE {
            next!(any, Op::JumpIfToBooleanFalse.size(), acc)
        }
        tail!(slow_jump_if_to_boolean_false, acc)
    }

    fn i32_jump_if_to_boolean_false(pc, acc, regs, tag) {
        if raw_i32(acc) == 0 {
            next!(i32, imm32(pc, 1), acc)
        }
        next!(i32, Op::JumpIfToBooleanFalse.size(), acc)
    }

    // ---- Properties ----
    // The hit path: check the receiver is a cell, compare its shape with
    // the cache's, load or store at the cached location. Loads ignore
    // `acc`, so they also serve as I32 entries.

    fn op_lda_global(pc, acc, regs, tag) {
        let g = (*frame_vm(regs)).global;
        let ic = ic_at(regs, pc, 1);
        if (*g).shape.get() == (*ic).shape && (*ic).holder.is_null() {
            next!(any, Op::LdaGlobal.size(), *Object::slot(g, (*ic).loc))
        }
        tail!(slow_lda_global, acc)
    }

    fn op_lda_global_inside_typeof(pc, acc, regs, tag) {
        let g = (*frame_vm(regs)).global;
        let ic = ic_at(regs, pc, 1);
        if (*g).shape.get() == (*ic).shape && (*ic).holder.is_null() {
            next!(any, Op::LdaGlobalInsideTypeof.size(), *Object::slot(g, (*ic).loc))
        }
        let l = (*frame_vm(regs)).global_lexicals;
        if (*l).shape.get() == (*ic).shape {
            next!(any, Op::LdaGlobalInsideTypeof.size(), *Object::slot(l, (*ic).loc))
        }
        let r = with_top_acc(regs, acc, |vm, _| vm.get_global_typeof_miss(&*frame_code(regs), index_at(pc, 1)));
        next_or_throw!(Op::LdaGlobalInsideTypeof.size(), r)
    }

    fn op_lda_upvalue(pc, acc, regs, tag) {
        let f: *const crate::object::Object = header(regs, FUNC);
        #[cfg(debug_assertions)]
        check_upvalue(regs, index_at(pc, 1) as usize);
        let u = *Vm::upvalues(Obj::from_ptr(f.cast_mut())).add(index_at(pc, 1) as usize);
        next!(any, Op::LdaUpvalue.size(), *(*u).at)
    }

    fn op_sta_upvalue(pc, acc, regs, tag) {
        let f: *const crate::object::Object = header(regs, FUNC);
        #[cfg(debug_assertions)]
        check_upvalue(regs, index_at(pc, 1) as usize);
        let u = *Vm::upvalues(Obj::from_ptr(f.cast_mut())).add(index_at(pc, 1) as usize);
        crate::layout::store_word((*u).at, acc);
        // (A closed upvalue's variable is its own `closed`, in the heap.)
        if (*u).at == &raw mut (*u).closed {
            crate::heap::barrier(u.cast::<u8>().sub(8), (*u).at, acc);
        }
        next!(any, Op::StaUpvalue.size(), acc)
    }

    // `r OP acc` for `%` and the bitwise operators, on any operands (the
    // generic forms: the `…Smi` ones take a constant).
    fn op_mod(pc, acc, regs, tag) {
        let (a, b) = (*reg(pc, 1, regs), acc);
        if tag.both_int32(a, b) && b.as_i32_unchecked() > 0 && a.as_i32_unchecked() >= 0 {
            next!(any, Op::Mod.size(), Value::from_i32(a.as_i32_unchecked() % b.as_i32_unchecked()))
        }
        tail!(slow_mod, acc)
    }

    #[inline(never)]
    fn slow_mod(pc, acc, regs, tag) {
        let a = *reg(pc, 1, regs);
        if a.is_cell() || acc.is_cell() {
            tail!(slow_numeric, acc)
        }
        let (n, d) = (to_number(a), to_number(acc));
        next!(any, Op::Mod.size(), whole_remainder(n, d).unwrap_or_else(|| Value::from_f64_arith(n % d)))
    }

    fn op_bit_and(pc, acc, regs, tag) {
        let a = *reg(pc, 1, regs);
        if tag.both_int32(a, acc) {
            let (l, r) = (a.as_i32_unchecked(), acc.as_i32_unchecked());
            next_int!(Op::BitAnd.size(), l & r)
        }
        if a.is_cell() || acc.is_cell() {
            tail!(slow_numeric, acc)
        }
        let (l, r) = (int32_of(a), int32_of(acc));
        next_int!(Op::BitAnd.size(), l & r)
    }

    fn op_bit_or(pc, acc, regs, tag) {
        let a = *reg(pc, 1, regs);
        if tag.both_int32(a, acc) {
            let (l, r) = (a.as_i32_unchecked(), acc.as_i32_unchecked());
            next_int!(Op::BitOr.size(), l | r)
        }
        if a.is_cell() || acc.is_cell() {
            tail!(slow_numeric, acc)
        }
        let (l, r) = (int32_of(a), int32_of(acc));
        next_int!(Op::BitOr.size(), l | r)
    }

    fn op_bit_xor(pc, acc, regs, tag) {
        let a = *reg(pc, 1, regs);
        if tag.both_int32(a, acc) {
            let (l, r) = (a.as_i32_unchecked(), acc.as_i32_unchecked());
            next_int!(Op::BitXor.size(), l ^ r)
        }
        if a.is_cell() || acc.is_cell() {
            tail!(slow_numeric, acc)
        }
        let (l, r) = (int32_of(a), int32_of(acc));
        next_int!(Op::BitXor.size(), l ^ r)
    }

    fn op_shift_left(pc, acc, regs, tag) {
        let a = *reg(pc, 1, regs);
        if tag.both_int32(a, acc) {
            let (l, r) = (a.as_i32_unchecked(), acc.as_i32_unchecked());
            next_int!(Op::ShiftLeft.size(), l.wrapping_shl(r as u32))
        }
        if a.is_cell() || acc.is_cell() {
            tail!(slow_numeric, acc)
        }
        let (l, r) = (int32_of(a), int32_of(acc));
        next_int!(Op::ShiftLeft.size(), l.wrapping_shl(r as u32))
    }

    fn op_shift_right(pc, acc, regs, tag) {
        let a = *reg(pc, 1, regs);
        if tag.both_int32(a, acc) {
            let (l, r) = (a.as_i32_unchecked(), acc.as_i32_unchecked());
            next_int!(Op::ShiftRight.size(), l.wrapping_shr(r as u32))
        }
        if a.is_cell() || acc.is_cell() {
            tail!(slow_numeric, acc)
        }
        let (l, r) = (int32_of(a), int32_of(acc));
        next_int!(Op::ShiftRight.size(), l.wrapping_shr(r as u32))
    }

    fn op_shift_right_logical(pc, acc, regs, tag) {
        let a = *reg(pc, 1, regs);
        if a.is_cell() || acc.is_cell() {
            tail!(slow_numeric, acc)
        }
        let (l, n) = (int32_of(a), int32_of(acc) as u32 & 31);
        let r = (l as u32) >> n;
        if let Ok(r) = i32::try_from(r) {
            next_int!(Op::ShiftRightLogical.size(), r)
        }
        next!(any, Op::ShiftRightLogical.size(), Value::from_f64(r as f64))
    }

    fn op_to_number(pc, acc, regs, tag) {
        if acc.is_number() {
            next!(any, Op::ToNumber.size(), acc)
        }
        next!(any, Op::ToNumber.size(), Value::number(conv_if!((acc), to_number(acc))))
    }

    fn op_negate(pc, acc, regs, tag) {
        // (-0 is a double: `-x` of int32 0 isn't 0.)
        if tag.is_int32(acc) && acc.as_i32_unchecked() != 0 && acc.as_i32_unchecked() != i32::MIN {
            next_int!(Op::Negate.size(), -acc.as_i32_unchecked())
        }
        if acc.is_cell() {
            tail!(slow_numeric, acc)
        }
        next!(any, Op::Negate.size(), Value::from_f64(-to_number(acc)))
    }

    fn op_bit_not(pc, acc, regs, tag) {
        if acc.is_cell() {
            tail!(slow_numeric, acc)
        }
        next_int!(Op::BitNot.size(), !int32_of(acc))
    }

    fn op_to_numeric(pc, acc, regs, tag) {
        if !acc.is_cell() {
            next!(any, Op::ToNumeric.size(), Value::number(to_number(acc)))
        }
        tail!(slow_numeric, acc)
    }

    fn op_type_of(pc, acc, regs, tag) {
        let v = (*frame_vm(regs)).type_of_own(acc);
        next!(any, Op::TypeOf.size(), v)
    }

    fn op_sta_global(pc, acc, regs, tag) {
        let g = (*frame_vm(regs)).global;
        let ic = ic_at(regs, pc, 1);
        if (*g).shape.get() == (*ic).shape && fits_field(tag, (*ic).holder as u64, acc) {
            let at = Object::slot(g, (*ic).loc);
            let v = as_named(tag, (*ic).holder as u64, acc);
            crate::heap::store(g.cast(), at, v);
            next!(any, Op::StaGlobal.size(), acc)
        }
        tail!(slow_sta_global, acc)
    }

    fn op_resolve_global(pc, acc, regs, tag) {
        let vm = &mut *frame_vm(regs);
        let g = vm.global_obj();
        let ex = g.shape().live().exotic.get();
        if !crate::proxy::chain_has_proxy(vm, g) {
            if ex & crate::object::SHAPE_EXOTIC_MOP == 0 {
                next!(any, Op::ResolveGlobal.size(), Value::UNDEFINED)
            }
            if ex
                & (crate::object::SHAPE_HOST_TRAPS_FIRST
                    | crate::object::SHAPE_HOST_DYN_PROTO
                    | crate::object::SHAPE_EXOTIC_PROTO
                    | crate::object::SHAPE_HOST_DEFINE)
                == 0
            {
                let (_, name) = (*frame_code(regs)).ic(index_at(pc, 1));
                if g.shape().live().lookup(name).is_some() && vm.global_lexical_slot(name).is_none() {
                    next!(any, Op::ResolveGlobal.size(), Value::UNDEFINED)
                }
            }
        }
        let r = with_top_acc(regs, acc, |vm, _| vm.resolve_global_exotic(&*frame_code(regs), index_at(pc, 1)));
        next_or_throw!(Op::ResolveGlobal.size(), r)
    }

    fn op_sta_global_resolved(pc, acc, regs, tag) {
        let g = (*frame_vm(regs)).global;
        let ic = ic_at(regs, pc, 2);
        if (*g).shape.get() == (*ic).shape && fits_field(tag, (*ic).holder as u64, acc) {
            let at = Object::slot(g, (*ic).loc);
            let v = as_named(tag, (*ic).holder as u64, acc);
            crate::heap::store(g.cast(), at, v);
            next!(any, Op::StaGlobalResolved.size(), acc)
        }
        tail!(slow_sta_global_resolved, acc)
    }

    fn op_sta_global_assign(pc, acc, regs, tag) {
        let g = (*frame_vm(regs)).global;
        let ic = ic_at(regs, pc, 1);
        if (*g).shape.get() == (*ic).shape && fits_field(tag, (*ic).holder as u64, acc) {
            let at = Object::slot(g, (*ic).loc);
            let v = as_named(tag, (*ic).holder as u64, acc);
            crate::heap::store(g.cast(), at, v);
            next!(any, Op::StaGlobalAssign.size(), acc)
        }
        tail!(slow_sta_global_assign, acc)
    }

    fn op_get_named(pc, acc, regs, tag) {
        let obj = *reg(pc, 1, regs);
        if is_cell(tag, obj) {
            let o = as_object(obj);
            let ic = ic_at(regs, pc, 2);
            if (*o).shape.get() == (*ic).shape {
                let holder = (*ic).holder;
                if holder.is_null() {
                    next!(any, Op::GetNamed.size(), *Object::slot(o, (*ic).loc))
                }
                // A prototype's property: valid while no prototype changed shape.
                if (*ic).epoch == (*frame_vm(regs)).proto_epoch {
                    next!(any, Op::GetNamed.size(), *Object::slot(holder, (*ic).loc))
                }
            }
            tail!(poly_get_named, acc)
        }
        tail!(slow_get_named, acc)
    }

    // `GetNamed o, n; Star r`: way 0's hit writes `r` and skips the `Star`;
    // anything else goes on as the `GetNamed` past its way-0 test, whose
    // dispatch reaches the `Star`. Loads ignore `acc`: also the I32 entries.
    fn op_get_named_star(pc, acc, regs, tag) {
        let obj = *reg(pc, 1, regs);
        if is_cell(tag, obj) {
            let o = as_object(obj);
            let ic = ic_at(regs, pc, 2);
            if (*o).shape.get() == (*ic).shape {
                let holder = (*ic).holder;
                if holder.is_null() {
                    let v = *Object::slot(o, (*ic).loc);
                    *reg(pc, Op::GetNamed.size() + 1, regs) = v;
                    next!(any, Op::GetNamed.size() + Op::Star.size(), v)
                }
                if (*ic).epoch == (*frame_vm(regs)).proto_epoch {
                    let v = *Object::slot(holder, (*ic).loc);
                    *reg(pc, Op::GetNamed.size() + 1, regs) = v;
                    next!(any, Op::GetNamed.size() + Op::Star.size(), v)
                }
            }
            tail!(poly_get_named, acc)
        }
        tail!(slow_get_named, acc)
    }

    // `a.b.c`: as `op_get_named_star`, then the next `GetNamed` directly.
    fn op_get_named_star_get_named(pc, acc, regs, tag) {
        let obj = *reg(pc, 1, regs);
        if is_cell(tag, obj) {
            let o = as_object(obj);
            let ic = ic_at(regs, pc, 2);
            if (*o).shape.get() == (*ic).shape {
                let holder = (*ic).holder;
                if holder.is_null() {
                    let v = *Object::slot(o, (*ic).loc);
                    *reg(pc, Op::GetNamed.size() + 1, regs) = v;
                    then!(op_get_named, Op::GetNamed.size() + Op::Star.size(), v)
                }
                if (*ic).epoch == (*frame_vm(regs)).proto_epoch {
                    let v = *Object::slot(holder, (*ic).loc);
                    *reg(pc, Op::GetNamed.size() + 1, regs) = v;
                    then!(op_get_named, Op::GetNamed.size() + Op::Star.size(), v)
                }
            }
            tail!(poly_get_named, acc)
        }
        tail!(slow_get_named, acc)
    }

    fn op_star_get_named(pc, acc, regs, tag) {
        *reg(pc, 1, regs) = acc;
        then!(op_get_named, Op::Star.size(), acc)
    }

    fn op_star_get_named_star(pc, acc, regs, tag) {
        *reg(pc, 1, regs) = acc;
        then!(op_get_named_star, Op::Star.size(), acc)
    }

    fn i32_star_get_named(pc, acc, regs, tag) {
        let acc = tag.rebox(acc);
        *reg(pc, 1, regs) = acc;
        then!(op_get_named, Op::Star.size(), acc)
    }

    fn i32_star_get_named_star(pc, acc, regs, tag) {
        let acc = tag.rebox(acc);
        *reg(pc, 1, regs) = acc;
        then!(op_get_named_star, Op::Star.size(), acc)
    }

    // Way 0 missed: `length`, or the other ways (the receiver is a cell).
    // The ways stay in place: moving a hit to way 0 (64 bytes swapped) cost
    // a site alternating between shapes more than it saved one whose
    // receivers changed shape for good.
    #[inline(never)]
    fn poly_get_named(pc, acc, regs, tag) {
        let o = crate::object::Obj::from_ptr(as_object(*reg(pc, 1, regs)));
        let ic = ic_at(regs, pc, 2);
        // An array's or a string's `length` (cached without a shape).
        if (*ic).loc == LENGTH_LOC && matches!(o.class(), Class::Array | Class::String) && o.flags() & crate::far::FAR == 0 {
            next!(any, Op::GetNamed.size(), Value::from_i32(o.elems_len() as i32))
        }
        for k in 1..IC_WAYS {
            let w = ic.add(k);
            if (*o.ptr()).shape.get() == (*w).shape {
                let holder = (*w).holder;
                if holder.is_null() {
                    next!(any, Op::GetNamed.size(), *Object::slot(o.ptr(), (*w).loc))
                }
                if (*w).epoch == (*frame_vm(regs)).proto_epoch {
                    next!(any, Op::GetNamed.size(), *Object::slot(holder, (*w).loc))
                }
                break;
            }
        }
        // Megamorphic: see `mega_get_named` (out of line, for the hit
        // paths above to stay as they were).
        if !(*ic.add(IC_WAYS - 1)).shape.is_null() {
            tail!(mega_get_named, acc)
        }
        tail!(slow_get_named, acc)
    }

    // A load whose four ways are taken, at a site `Vm::get_named_miss`
    // found megamorphic: an own data property the receiver's shape was
    // last found with (`Vm::interp_megas`). Left as a miss would leave it,
    // for the JIT, which reads the cache: way 0 the receiver's shape, the
    // miss counted (`Code::ic_misses`).
    #[inline(never)]
    fn mega_get_named(pc, acc, regs, tag) {
        let o = crate::object::Obj::from_ptr(as_object(*reg(pc, 1, regs)));
        let ic = ic_at(regs, pc, 2);
        let vm = &mut *frame_vm(regs);
        let code = &*frame_code(regs);
        let name = *(&code.ic_names).get_unchecked(index_at(pc, 2) as usize);
        let sh = o.shape();
        let e = *(&vm.interp_megas).get_unchecked(crate::vm::interp_mega_index(sh, name.0));
        if e.shape == sh && e.name == name.0 && vm.megamorphic.contains(&(ic as usize)) {
            code.ic_misses.set(code.ic_misses.get().wrapping_add(1));
            *ic = Ic { shape: sh, holder: std::ptr::null_mut(), new_shape: std::ptr::null(), loc: e.loc, epoch: vm.proto_epoch };
            next!(any, Op::GetNamed.size(), *Object::slot(o.ptr(), e.loc))
        }
        tail!(slow_get_named, acc)
    }

    // The externalization barrier will go here (step 3 of the object-model
    // plan); every object is external for now.
    fn op_set_named(pc, acc, regs, tag) {
        let obj = *reg(pc, 1, regs);
        if is_cell(tag, obj) {
            let o = as_object(obj);
            let ic = ic_at(regs, pc, 2);
            if (*o).shape.get() == (*ic).shape && fits_field(tag, (*ic).holder as u64, acc) {
                let new = (*ic).new_shape;
                if !new.is_null() {
                    // (See `Ic::epoch`.)
                    if (*ic).epoch != (*frame_vm(regs)).proto_epoch || !has_room(crate::object::Obj::from_ptr(o), (*ic).loc) {
                        tail!(slow_set_named, acc)
                    }
                    crate::object::set_shape_unchecked(o, new);
                }
                let at = Object::slot(o, (*ic).loc);
                let v = as_named(tag, (*ic).holder as u64, acc);
                crate::heap::store(o.cast(), at, v);
                next!(any, Op::SetNamed.size(), acc)
            }
            tail!(poly_set_named, acc)
        }
        tail!(slow_set_named, acc)
    }

    // Way 0 missed: the other ways (the receiver is a cell, `acc` boxed),
    // as for loads.
    #[inline(never)]
    fn poly_set_named(pc, acc, regs, tag) {
        let o = as_object(*reg(pc, 1, regs));
        let ic = ic_at(regs, pc, 2);
        for k in 1..IC_WAYS {
            let w = ic.add(k);
            if (*o).shape.get() == (*w).shape {
                if fits_field(tag, (*w).holder as u64, acc) {
                    let new = (*w).new_shape;
                    if !new.is_null() {
                        if (*w).epoch != (*frame_vm(regs)).proto_epoch || !has_room(crate::object::Obj::from_ptr(o), (*w).loc) {
                            break;
                        }
                        crate::object::set_shape_unchecked(o, new);
                    }
                    let at = Object::slot(o, (*w).loc);
                    let v = as_named(tag, (*w).holder as u64, acc);
                    crate::heap::store(o.cast(), at, v);
                    next!(any, Op::SetNamed.size(), acc)
                }
                break;
            }
        }
        tail!(slow_set_named, acc)
    }

    // `acc` is an int32: it fits any field type up to a number (encoded 0,
    // 1, 2), so the check is one compare. Also saves `i32_to_any`'s second
    // dispatch. Into a `Num` field it goes as a double (`as_named`).
    fn i32_set_named(pc, acc, regs, tag) {
        let obj = *reg(pc, 1, regs);
        let acc = tag.rebox(acc);
        if is_cell(tag, obj) {
            let o = as_object(obj);
            let ic = ic_at(regs, pc, 2);
            if (*o).shape.get() == (*ic).shape && ((*ic).holder as u64) <= 2 {
                let new = (*ic).new_shape;
                if !new.is_null() {
                    // (See `Ic::epoch`.)
                    if (*ic).epoch != (*frame_vm(regs)).proto_epoch || !has_room(crate::object::Obj::from_ptr(o), (*ic).loc) {
                        tail!(slow_set_named, acc)
                    }
                    crate::object::set_shape_unchecked(o, new);
                }
                crate::layout::store_word(Object::slot(o, (*ic).loc), as_named(tag, (*ic).holder as u64, acc));
                next!(any, Op::SetNamed.size(), acc)
            }
            tail!(poly_set_named, acc)
        }
        tail!(slow_set_named, acc)
    }

    // The receiver's shape must be the cached one: the JIT reads the cache
    // for the elements' type. A miss records the new shape.
    fn op_get_keyed(pc, acc, regs, tag) {
        let obj = *reg(pc, 1, regs);
        if is_cell(tag, obj) && tag.is_int32(acc) {
            let o = crate::object::Obj::from_ptr(as_object(obj));
            let i = acc.as_i32_unchecked() as u32;
            if elems_hit(o.shape(), (*ic_at(regs, pc, 2)).shape) && i < o.elems_len() {
                let v = *o.elems().add(i as usize);
                if v != Value::EMPTY {
                    next!(any, Op::GetKeyed.size(), v)
                }
            }
        }
        tail!(typed_get_keyed, acc)
    }

    fn i32_get_keyed(pc, acc, regs, tag) {
        let obj = *reg(pc, 1, regs);
        if is_cell(tag, obj) {
            let o = crate::object::Obj::from_ptr(as_object(obj));
            let i = raw_i32(acc) as u32;
            if elems_hit(o.shape(), (*ic_at(regs, pc, 2)).shape) && i < o.elems_len() {
                let v = *o.elems().add(i as usize);
                if v != Value::EMPTY {
                    next!(any, Op::GetKeyed.size(), v)
                }
            }
        }
        tail!(typed_get_keyed, tag.rebox(acc))
    }

    fn op_set_keyed(pc, acc, regs, tag) {
        let obj = *reg(pc, 1, regs);
        let key = *reg(pc, 2, regs);
        if is_cell(tag, obj) && tag.is_int32(key) {
            let o = crate::object::Obj::from_ptr(as_object(obj));
            let i = key.as_i32_unchecked() as u32;
            if i < o.elems_len()
                && fits_field(tag, o.shape().live().elems_code.get(), acc)
                && (*o.elems().add(i as usize) != Value::EMPTY || !(*frame_vm(regs)).indices_protected)
            {
                let at = o.elems().add(i as usize);
                crate::heap::store(o.elems().cast::<u8>().sub(8), at, acc);
                next!(any, Op::SetKeyed.size(), acc)
            }
        }
        tail!(typed_set_keyed, acc)
    }

    // ---- Allocation (ignore `acc`: also I32 entries) ----

    fn op_create_closure(pc, acc, regs, tag) {
        let f = create_closure(regs, index_at(pc, 1));
        next!(any, Op::CreateClosure.size(), f)
    }

    fn op_create_array(pc, acc, regs, tag) {
        let a = new_array(regs);
        let n = *pc.add(1) as usize;
        if n > 0 {
            (*frame_vm(regs)).reserve_elems(Obj::from_ptr(as_object(a)), n);
        }
        next!(any, Op::CreateArray.size(), a)
    }

    fn op_push_literal(pc, acc, regs, tag) {
        let a = *reg(pc, 1, regs);
        // Room reserved by `CreateArray`, plain elements, and a value of
        // their type: stored in place, no call.
        let o = crate::object::Obj::from_ptr(as_object(a));
        let len = o.elems_len();
        if len < Object::elems_cap(o.ptr().cast_const()) && o.flags() & !(crate::object::EXTERNAL | crate::object::PROTOTYPE) == 0 {
            let s = o.shape().live();
            if s.elems.join(crate::object::FieldType::of(acc)) == s.elems {
                let at = o.elems().add(len as usize);
                crate::heap::store(o.elems().cast::<u8>().sub(8), at, acc);
                o.set_elems_len(len + 1);
                next!(any, Op::PushLiteral.size(), Value::from_i32(len as i32 + 1))
            }
        }
        let n = crate::vm::array_push(&mut *frame_vm(regs), a, &[acc]).expect("an array literal");
        next!(any, Op::PushLiteral.size(), n)
    }

    // Ignores `acc`: also the I32 entry.
    fn op_create_object(pc, acc, regs, tag) {
        // The site's shape made already and no collection asked for: no
        // call into the VM to allocate it.
        let vm = frame_vm(regs);
        let s = (*ic_at(regs, pc, 2)).shape;
        if !s.is_null() && !(*s).is_zombie() && !(*vm).heap.requested.load(std::sync::atomic::Ordering::Relaxed) {
            crate::object::mark_shape(s);
            next!(any, Op::CreateObject.size(), object_value((*vm).heap.alloc_plain(&*s)))
        }
        let o = create_object(regs, index_at(pc, 2), *pc.add(1) as u32);
        next!(any, Op::CreateObject.size(), o)
    }

    fn op_for_in_keys(pc, acc, regs, tag) {
        // (A proxy's traps may run.)
        let keys = with_top_acc(regs, acc, |vm, a| vm.for_in_key_array(a.get()));
        if (*frame_vm(regs)).conv_failed() {
            let e = (*frame_vm(regs)).take_conv_error();
            next_or_throw!(Op::ForInKeys.size(), Err::<Value, _>(e))
        }
        next!(any, Op::ForInKeys.size(), keys)
    }

    // Ignores `acc`: also the I32 entry.
    fn op_lda_constant(pc, acc, regs, tag) {
        let code = &*frame_code(regs);
        let c = *code.constants.get_unchecked(index_at(pc, 1) as usize);
        next!(any, Op::LdaConstant.size(), c)
    }

    // ---- Calls (ignore `acc`: also I32 entries) ----
    // A call records its callee in the call's inline cache (`holder`), which
    // the JIT inlines from (natives in the slow paths).

    fn op_call(pc, acc, regs, tag) {
        let f = *reg(pc, 1, regs);
        if is_cell(tag, f) && crate::object::Obj::from_ptr(as_object(f)).class() == Class::Function {
            // (The bridge after the class test: `Obj::of` wouldn't fold behind it.)
            let fo = crate::object::Obj::from_ptr(as_object(f));
            if !callee_noted!(regs, ic_at(regs, pc, 4), fo) {
                tail!(note_again, Value::UNDEFINED)
            }
            let w = reg(pc, 2, regs);
            enter_fast!(fo, *w, w.add(1), *pc.add(3) as usize, 0, Op::Call.size())
        }
        tail!(slow_call, acc)
    }

    fn op_call_undefined(pc, acc, regs, tag) {
        let f = *reg(pc, 1, regs);
        if is_cell(tag, f) && crate::object::Obj::from_ptr(as_object(f)).class() == Class::Function {
            // (The bridge after the class test: `Obj::of` wouldn't fold behind it.)
            let fo = crate::object::Obj::from_ptr(as_object(f));
            if !callee_noted!(regs, ic_at(regs, pc, 4), fo) {
                tail!(note_again, Value::UNDEFINED)
            }
            let args = reg(pc, 2, regs);
            // Sloppy mode: `this` is the global object; strict: `undefined`.
            let code = crate::object::Obj::from_ptr(as_object(f)).code();
            let this =
                if (*code).strict { Value::UNDEFINED } else { sloppy_global(frame_vm(regs), (*code).realm) };
            enter_fast!(fo, this, args, *pc.add(3) as usize, 0, Op::CallUndefined.size())
        }
        tail!(slow_call_undefined, acc)
    }

    fn op_construct(pc, acc, regs, tag) {
        let f = *reg(pc, 1, regs);
        if is_cell(tag, f) && crate::object::Obj::from_ptr(as_object(f)).class() == Class::Function && (*crate::object::Obj::from_ptr(as_object(f)).code()).constructor() {
            // (The bridge after the class test: `Obj::of` wouldn't fold behind it.)
            let fo = crate::object::Obj::from_ptr(as_object(f));
            // (Noted for compiled callers, which call it directly.)
            if !callee_noted!(regs, ic_at(regs, pc, 4), fo) {
                tail!(note_again, Value::UNDEFINED)
            }
            let this = if (*crate::object::Obj::from_ptr(as_object(f)).code()).kind == 3 {
                // (A derived class's `this` is its base's, from `super()`.)
                Value::HOLE
            } else {
                construct_this(regs, fo)
            };
            let args = reg(pc, 2, regs);
            enter_fast!(fo, this, args, *pc.add(3) as usize, CONSTRUCT, Op::Construct.size(), first_construct)
        }
        tail!(slow_construct, acc)
    }

    // A call in tail position (ECMA-262 15.10.1, with tail calls on: see
    // `js::set_tail_calls`): PrepareForTailCall (15.10.3), the callee run
    // in this frame, which it returns from to this frame's caller, so that
    // tail recursion runs in constant space. A callee whose frame can't
    // take this one's place (see `tail_callee`) is called as `Call` calls
    // it, and the `Return` after returns its result.
    fn op_tail_call(pc, acc, regs, tag) {
        if let Some(fo) = tail_callee(tag, regs, *reg(pc, 1, regs), *pc.add(3) as usize) {
            if !callee_noted!(regs, ic_at(regs, pc, 4), fo) {
                tail!(note_again, Value::UNDEFINED)
            }
            let w = reg(pc, 2, regs);
            if !reuse_frame(regs, fo, *w, w.add(1), *pc.add(3) as usize) {
                tail!(call_overflow, Value::EMPTY)
            }
            tail!(tail_enter, Value::UNDEFINED)
        }
        tail!(op_call, acc)
    }

    fn op_tail_call_undefined(pc, acc, regs, tag) {
        if let Some(fo) = tail_callee(tag, regs, *reg(pc, 1, regs), *pc.add(3) as usize) {
            if !callee_noted!(regs, ic_at(regs, pc, 4), fo) {
                tail!(note_again, Value::UNDEFINED)
            }
            // Sloppy mode: `this` is the global object; strict: `undefined`.
            let this =
                if (*fo.code()).strict { Value::UNDEFINED } else { sloppy_global(frame_vm(regs), (*fo.code()).realm) };
            if !reuse_frame(regs, fo, this, reg(pc, 2, regs), *pc.add(3) as usize) {
                tail!(call_overflow, Value::EMPTY)
            }
            tail!(tail_enter, Value::UNDEFINED)
        }
        tail!(op_call_undefined, acc)
    }

    /// The frame `regs` a tail call reused (`reuse_frame`), entered: as
    /// `enter_fast!` and `enter_slow` enter a new one, but its caller may be
    /// native code (no return pc), its own caller's.
    fn tail_enter(pc, acc, regs, tag) {
        let callee: *const Code = header(regs, CODE);
        // Proper tail recursion can reuse this frame forever. Unwind in the
        // caller: `callee` has not started executing yet.
        let vm = frame_vm(regs);
        if let Err(e) = (*vm).poll_interrupt() {
            (*vm).error = Some(e);
            let caller: *mut Value = header(regs, CALLER);
            let ret: *const u8 = header(regs, RET_PC);
            if ret.is_null() {
                return Value::EMPTY;
            }
            unwind_from!(ret.sub(1), caller)
        }
        let left = callee.live().calls_left.get() - 1;
        callee.live().calls_left.set(left);
        if !callee.live().strict {
            *regs = sloppy_this(frame_vm(regs), *regs, callee.live().realm);
        }
        if left < 0 {
            let caller: *mut Value = header(regs, CALLER);
            let ret: *const u8 = header(regs, RET_PC);
            let e = enter_compiled(regs);
            match e.kind {
                ENTER_RETURNED if ret.is_null() => return e.acc,
                ENTER_RETURNED => jump_to!(ret, e.acc, caller),
                ENTER_RESUME => jump_to!(e.pc, e.acc, e.regs),
                // (Inside the caller's call instruction, as `op_unwind`
                // goes on in callers.)
                ENTER_ERROR if ret.is_null() => return Value::EMPTY,
                ENTER_ERROR => unwind_from!(ret.sub(1), caller),
                ENTER_UNWIND => unwind_from!(e.pc.sub(1), e.regs),
                _ => {}
            }
        }
        jump_to!(callee.live().bytecode.as_ptr(), Value::UNDEFINED, regs)
    }

    // ---- Slow paths ----

    #[cold]
    #[inline(never)]
    fn slow_mod_smi(pc, acc, regs, tag) {
        if acc.is_cell() {
            tail!(convert_mod_smi, acc)
        }
        next!(any, Op::ModSmi.size(), remainder(to_number(acc), imm32(pc, 1) as f64))
    }

    #[cold]
    #[inline(never)]
    fn convert_mod_smi(pc, acc, regs, tag) {
        next!(any, Op::ModSmi.size(), remainder(conv!(to_number(acc)), imm32(pc, 1) as f64))
    }

    #[cold]
    #[inline(never)]
    fn slow_bit_and_smi(pc, acc, regs, tag) {
        if tag.is_double(acc) {
            next_int!(Op::BitAndSmi.size(), to_int32(acc.as_f64_unchecked()) & imm32(pc, 1))
        }
        tail!(convert_bit_and_smi, acc)
    }

    #[cold]
    #[inline(never)]
    fn convert_bit_and_smi(pc, acc, regs, tag) {
        next_int!(Op::BitAndSmi.size(), to_int32(conv_if!((acc), to_number(acc))) & imm32(pc, 1))
    }

    #[cold]
    #[inline(never)]
    fn slow_bit_or_smi(pc, acc, regs, tag) {
        if tag.is_double(acc) {
            next_int!(Op::BitOrSmi.size(), to_int32(acc.as_f64_unchecked()) | imm32(pc, 1))
        }
        tail!(convert_bit_or_smi, acc)
    }

    #[cold]
    #[inline(never)]
    fn convert_bit_or_smi(pc, acc, regs, tag) {
        next_int!(Op::BitOrSmi.size(), to_int32(conv_if!((acc), to_number(acc))) | imm32(pc, 1))
    }

    #[cold]
    #[inline(never)]
    fn slow_test_less_than(pc, acc, regs, tag) {
        let lhs = *reg(pc, 1, regs);
        let r = match both_numbers(lhs, acc) {
            Some((a, b)) => a < b,
            None => conv!(generic_less_than(lhs, acc)),
        };
        next!(any, Op::TestLessThan.size(), Value::from_bool(r))
    }

    #[cold]
    #[inline(never)]
    fn slow_test_equal(pc, acc, regs, tag) {
        let r = conv!(loose_equals(*reg(pc, 1, regs), acc)).map(Value::from_bool);
        next_or_throw!(Op::TestEqual.size(), r)
    }

    #[cold]
    #[inline(never)]
    fn slow_test_equal_smi(pc, acc, regs, tag) {
        let r = conv!(loose_equals(acc, Value::from_i32(imm32(pc, 1)))).map(Value::from_bool);
        next_or_throw!(Op::TestEqualSmi.size(), r)
    }

    #[cold]
    #[inline(never)]
    fn slow_jump_if_to_boolean_true(pc, acc, regs, tag) {
        if to_boolean(acc) {
            next!(any, imm32(pc, 1), acc)
        }
        next!(any, Op::JumpIfToBooleanTrue.size(), acc)
    }

    #[cold]
    #[inline(never)]
    fn slow_jump_if_to_boolean_false(pc, acc, regs, tag) {
        if !to_boolean(acc) {
            next!(any, imm32(pc, 1), acc)
        }
        next!(any, Op::JumpIfToBooleanFalse.size(), acc)
    }

    #[cold]
    #[inline(never)]
    fn slow_lda_global(pc, acc, regs, tag) {
        // (The global scope's block-scoped binding, cached: see
        // `Vm::get_global_lexical`.)
        let l = (*frame_vm(regs)).global_lexicals;
        let ic = ic_at(regs, pc, 1);
        if (*l).shape.get() == (*ic).shape {
            next!(any, Op::LdaGlobal.size(), *Object::slot(l, (*ic).loc))
        }
        let r = with_top_acc(regs, acc, |vm, _| vm.get_global_miss(&*frame_code(regs), index_at(pc, 1)));
        next_or_throw!(Op::LdaGlobal.size(), r)
    }

    #[cold]
    #[inline(never)]
    fn slow_sta_global(pc, acc, regs, tag) {
        let l = (*frame_vm(regs)).global_lexicals;
        let ic = ic_at(regs, pc, 1);
        if (*l).shape.get() == (*ic).shape && fits_field(tag, (*ic).holder as u64, acc) {
            let at = Object::slot(l, (*ic).loc);
            let v = as_named(tag, (*ic).holder as u64, acc);
            crate::heap::store(l.cast(), at, v);
            next!(any, Op::StaGlobal.size(), acc)
        }
        let r = with_top_acc(regs, acc, |vm, a| {
            vm.store_failed = false;
            let code = &*frame_code(regs);
            let r = vm.set_global_miss(code, index_at(pc, 1), a.get());
            strict_store_check(vm, code, r, |vm| vm.atom_name(code.ic(index_at(pc, 1)).1).to_string()).map(|()| a.get())
        });
        next_or_throw!(Op::StaGlobal.size(), r)
    }

    #[cold]
    #[inline(never)]
    fn slow_sta_global_resolved(pc, acc, regs, tag) {
        let l = (*frame_vm(regs)).global_lexicals;
        let ic = ic_at(regs, pc, 2);
        if (*l).shape.get() == (*ic).shape && fits_field(tag, (*ic).holder as u64, acc) {
            let at = Object::slot(l, (*ic).loc);
            let v = as_named(tag, (*ic).holder as u64, acc);
            crate::heap::store(l.cast(), at, v);
            next!(any, Op::StaGlobalResolved.size(), acc)
        }
        let resolved = *reg(pc, 1, regs);
        let r = with_top_acc(regs, acc, |vm, a| {
            vm.store_failed = false;
            let code = &*frame_code(regs);
            let r = vm.set_global_resolved_miss(code, index_at(pc, 2), a.get(), resolved);
            strict_store_check(vm, code, r, |vm| vm.atom_name(code.ic(index_at(pc, 2)).1).to_string()).map(|()| a.get())
        });
        next_or_throw!(Op::StaGlobalResolved.size(), r)
    }

    #[cold]
    #[inline(never)]
    fn slow_sta_global_assign(pc, acc, regs, tag) {
        let l = (*frame_vm(regs)).global_lexicals;
        let ic = ic_at(regs, pc, 1);
        if (*l).shape.get() == (*ic).shape && fits_field(tag, (*ic).holder as u64, acc) {
            let at = Object::slot(l, (*ic).loc);
            let v = as_named(tag, (*ic).holder as u64, acc);
            crate::heap::store(l.cast(), at, v);
            next!(any, Op::StaGlobalAssign.size(), acc)
        }
        let r = with_top_acc(regs, acc, |vm, a| {
            vm.store_failed = false;
            let code = &*frame_code(regs);
            let r = vm.set_global_assign_miss(code, index_at(pc, 1), a.get());
            strict_store_check(vm, code, r, |vm| vm.atom_name(code.ic(index_at(pc, 1)).1).to_string()).map(|()| a.get())
        });
        next_or_throw!(Op::StaGlobalAssign.size(), r)
    }

    #[cold]
    #[inline(never)]
    fn slow_get_named(pc, acc, regs, tag) {
        let obj = *reg(pc, 1, regs);
        // (A typed array's `length`: see `typed_get_named`.)
        if is_cell(tag, obj) && crate::object::Obj::from_ptr(as_object(obj)).class() == Class::TypedArray {
            tail!(typed_get_named, acc)
        }
        let r = with_top_acc(regs, acc, |vm, _| vm.get_named_miss(&*frame_code(regs), index_at(pc, 2), *reg(pc, 1, regs)));
        next_or_throw!(Op::GetNamed.size(), r)
    }

    // `slow_get_named` of a typed array: its `length` where its shape is
    // known to reach the builtin getter (`Vm::known_typed_length`; not one
    // whose length the runtime reads, `RUNTIME_LENGTH`) with no call, where
    // the cache already says what the JIT needs (arrays' `LENGTH_LOC`, or
    // the getter noted: see `Vm::named_miss_slotless`); else the miss.
    #[cold]
    #[inline(never)]
    fn typed_get_named(pc, acc, regs, tag) {
        let obj = *reg(pc, 1, regs);
        let o = crate::object::Obj::from_ptr(as_object(obj));
        let vm = &*frame_vm(regs);
        let code = &*frame_code(regs);
        let ic = ic_at(regs, pc, 2);
        if *(&code.ic_names).get_unchecked(index_at(pc, 2) as usize) == vm.a_length
            && o.flags() & crate::object::RUNTIME_LENGTH == 0
            && let Some(h) = vm.known_typed_length(o)
            && ((*ic).loc == LENGTH_LOC || (*ic).loc == crate::vm::ACCESSOR_LOC && (*ic).holder == h.ptr())
        {
            code.ic_misses.set(code.ic_misses.get().wrapping_add(1));
            let n = crate::typed::ta_length(o).unwrap_or(0);
            next!(any, Op::GetNamed.size(), Value::from_i32(n as i32))
        }
        let r = with_top_acc(regs, acc, |vm, _| vm.get_named_miss(code, index_at(pc, 2), *reg(pc, 1, regs)));
        next_or_throw!(Op::GetNamed.size(), r)
    }

    #[cold]
    #[inline(never)]
    fn slow_set_named(pc, acc, regs, tag) {
        let r = with_top_acc(regs, acc, |vm, a| {
            vm.store_failed = false;
            let code = &*frame_code(regs);
            let r = vm.set_named_miss(code, index_at(pc, 2), *reg(pc, 1, regs), a.get());
            strict_store_check(vm, code, r, |vm| vm.atom_name(code.ic(index_at(pc, 2)).1).to_string()).map(|()| a.get())
        });
        next_or_throw!(Op::SetNamed.size(), r)
    }

    // A typed array's element, once the cache has its kind (see
    // `Vm::get_keyed_miss`), met several, or holds an array's shape, which
    // `note_bytes` keeps (but a BigInt kind's, whose loads allocate): read
    // directly. Not cold, unlike `slow_get_keyed`: the keyed loads' misses
    // come here first.
    #[inline(never)]
    fn typed_get_keyed(pc, acc, regs, tag) {
        let obj = *reg(pc, 1, regs);
        if is_cell(tag, obj) && tag.is_int32(acc) {
            let o = crate::object::Obj::from_ptr(as_object(obj));
            let i = acc.as_i32_unchecked() as u32;
            let ic = ic_at(regs, pc, 2);
            if o.class() == Class::TypedArray && i < o.elems_len() {
                let kind = crate::object::TypedKind::from_u8(o.kind());
                let noted = if (*ic).loc == crate::vm::BYTES_LOC {
                    (*ic).epoch == o.kind() as u32 + 1 || (*ic).epoch == u32::MAX && !kind.is_big()
                } else {
                    !(*ic).shape.is_null() && !kind.is_big()
                };
                if noted
                    && (!(*frame_vm(regs)).views_detached || !crate::typed::is_detached(crate::typed::buffer_of(o)))
                {
                    next!(any, Op::GetKeyed.size(), kind.load(o.elems().cast(), i as usize))
                }
            }
        }
        tail!(slow_get_keyed, acc)
    }

    #[cold]
    #[inline(never)]
    fn slow_get_keyed(pc, acc, regs, tag) {
        let r = with_top_acc(regs, acc, |vm, a| {
            // An object key converted once, and kept for the `SetKeyed`
            // storing back to it if any (a compound assignment's, an
            // increment's: see `Vm::key_cache`). (The key and the object
            // read where they are kept after each call that may collect.)
            let obj = *reg(pc, 1, regs);
            let key = if crate::props::is_object(a.get()) && !obj.is_undefined() && !obj.is_null() {
                let k = crate::intrinsics::to_property_key(vm, a.get())?;
                let kv = vm.key_value(k);
                let code = &*frame_code(regs);
                let at = pc.offset_from(code.bytecode.as_ptr()) as u32;
                if let Some(&(_, set)) = code.compound_keys.iter().find(|&&(get, _)| get == at) {
                    if vm.key_cache.len() >= crate::vm::KEY_CACHE {
                        vm.key_cache.remove(0);
                    }
                    vm.key_cache.push((a.get(), kv, regs, set));
                }
                kv
            } else {
                a.get()
            };
            // (`key`, a conversion's maybe Rust's alone, held across the
            // getters and traps: rooted.)
            let _rooted = vm.root_scope(&[key]);
            let r = vm.get_keyed_miss(&*frame_code(regs), index_at(pc, 2), *reg(pc, 1, regs), key);
            // (A key's conversion may have thrown.)
            if vm.conv_thrown { Err(vm.take_conv_error()) } else { r }
        });
        next_or_throw!(Op::GetKeyed.size(), r)
    }

    // A number into a typed array's element: stored directly, its kind
    // noted for the JIT. Not cold, unlike `slow_set_keyed`: the keyed
    // stores' misses come here first.
    #[inline(never)]
    fn typed_set_keyed(pc, acc, regs, tag) {
        let (obj, key) = (*reg(pc, 1, regs), *reg(pc, 2, regs));
        if is_cell(tag, obj) && tag.is_int32(key) && acc.is_number() {
            let o = crate::object::Obj::from_ptr(as_object(obj));
            let i = key.as_i32_unchecked() as u32;
            if o.class() == Class::TypedArray
                && i < o.elems_len()
                && (!(*frame_vm(regs)).views_detached
                    || !crate::typed::is_detached(crate::typed::buffer_of(o)) && !crate::typed::is_immutable_view(o))
                && !crate::object::TypedKind::from_u8(o.kind()).is_big()
            {
                crate::vm::note_bytes(ic_at(regs, pc, 3), o);
                let kind = crate::object::TypedKind::from_u8(o.kind());
                if tag.is_int32(acc) {
                    kind.store_i32(o.elems().cast(), i as usize, acc.as_i32_unchecked());
                } else {
                    kind.store(o.elems().cast(), i as usize, acc.to_number());
                }
                next!(any, Op::SetKeyed.size(), acc)
            }
        }
        tail!(slow_set_keyed, acc)
    }

    #[cold]
    #[inline(never)]
    fn slow_set_keyed(pc, acc, regs, tag) {
        let (obj, key) = (*reg(pc, 1, regs), *reg(pc, 2, regs));
        if is_cell(tag, obj) && tag.is_int32(key) && acc.is_number() {
            let o = Obj::of(obj);
            let i = key.as_i32_unchecked() as u32;
            // An append, noted for the JIT (unless the site met bytes).
            let ic = ic_at(regs, pc, 3);
            if o.class() == Class::Array && i == o.elems_len() && (*ic).loc == 0 {
                (*ic).loc = crate::vm::APPEND_LOC;
            }
        }
        let r = with_top_acc(regs, acc, |vm, a| {
            let mut key = *reg(pc, 2, regs);
            let base = *reg(pc, 1, regs);
            if crate::props::is_object(key) && !base.is_undefined() && !base.is_null() {
                let at = pc.offset_from((*frame_code(regs)).bytecode.as_ptr()) as u32;
                let cached = vm.key_cache.iter().rposition(|&(k, _, frame, set)| k == key && frame == regs && set == at);
                key = if let Some(i) = cached {
                    vm.key_cache.remove(i).1
                } else {
                    let k = crate::intrinsics::to_property_key(vm, key)?;
                    vm.key_value(k)
                };
            }
            // (`key`, a conversion's or the cache's, held across the
            // setters and traps: rooted.)
            let _rooted = vm.root_scope(&[key]);
            vm.store_failed = false;
            let r = vm.set_keyed(*reg(pc, 1, regs), key, a.get());
            let r = if vm.conv_thrown { Err(vm.take_conv_error()) } else { r };
            strict_store_check(vm, &*frame_code(regs), r, |_| crate::vm::shown(key)).map(|()| a.get())
        });
        next_or_throw!(Op::SetKeyed.size(), r)
    }

    // `enter_fast!`'s ways out. A call instruction run again starts in
    // ANY state, `acc` overwritten by the call.

    /// The callee's first call: its caches made, the call run again.
    #[cold]
    #[inline(never)]
    fn first_entry(pc, acc, regs, tag) {
        (*Obj::of(*reg(pc, 1, regs)).code()).ics();
        next!(any, 0, Value::UNDEFINED)
    }

    /// [`first_entry`] of a `Construct`, its receiver `acc`, made already:
    /// the callee's caches made, entered with it (not run again, which
    /// would make a second).
    #[cold]
    #[inline(never)]
    fn first_construct(pc, acc, regs, tag) {
        let f = Obj::of(*reg(pc, 1, regs));
        (*f.code()).ics();
        // (Its caches made: `enter_fast!`'s way to `first_entry` isn't taken.)
        enter_fast!(f, acc, reg(pc, 2, regs), *pc.add(3) as usize, CONSTRUCT, Op::Construct.size())
    }

    /// Another callee than way 0's: recorded, the call run again.
    #[cold]
    #[inline(never)]
    fn note_again(pc, acc, regs, tag) {
        note_callee(regs, ic_at(regs, pc, 4), Obj::of(*reg(pc, 1, regs)));
        next!(any, 0, Value::UNDEFINED)
    }

    /// The VM stack full: a `RangeError`, which a `catch` around the call
    /// catches.
    #[cold]
    #[inline(never)]
    fn call_overflow(pc, acc, regs, tag) {
        stack_overflow(regs);
        tail!(op_unwind, Value::EMPTY)
    }

    /// The callee's frame `regs` pushed for call `pc`: its `this` boxed if
    /// it must be, and its compiled code entered once its countdown ran
    /// out (as `enter!`).
    #[cold]
    #[inline(never)]
    fn enter_slow(pc, acc, regs, tag) {
        let callee: *const Code = header(regs, CODE);
        if !callee.live().strict {
            *regs = sloppy_this(frame_vm(regs), *regs, callee.live().realm);
        }
        if callee.live().calls_left.get() < 0 || callee.live().realm != (*frame_vm(regs)).realm {
            let caller: *mut Value = header(regs, CALLER);
            let ret: *const u8 = header(regs, RET_PC);
            let e = enter_compiled(regs);
            match e.kind {
                ENTER_RETURNED => jump_to!(ret, e.acc, caller),
                ENTER_RESUME => jump_to!(e.pc, e.acc, e.regs),
                ENTER_ERROR => unwind_from!(pc, caller),
                ENTER_UNWIND => unwind_from!(e.pc.sub(1), e.regs),
                _ => {}
            }
        }
        jump_to!(callee.live().bytecode.as_ptr(), Value::UNDEFINED, regs)
    }

    /// `Call` of what isn't a bytecode function: a leaf native (`is_leaf`)
    /// to `call_leaf`, the rest to `slow_call_other`. (Handlers of their
    /// own: the test alone is what other natives' calls pay.)
    #[cold]
    #[inline(never)]
    fn slow_call(pc, acc, regs, tag) {
        if is_leaf(tag, *reg(pc, 1, regs)) {
            tail!(call_leaf, acc)
        }
        tail!(slow_call_other, acc)
    }

    /// `CallUndefined`'s `slow_call`.
    #[cold]
    #[inline(never)]
    fn slow_call_undefined(pc, acc, regs, tag) {
        if is_leaf(tag, *reg(pc, 1, regs)) {
            tail!(call_undefined_leaf, acc)
        }
        tail!(slow_call_undefined_other, acc)
    }

    /// `Call` of a leaf native: called directly if its arguments let it
    /// (`leaf_call`), else as any native.
    #[inline(never)]
    fn call_leaf(pc, acc, regs, tag) {
        let w = reg(pc, 2, regs);
        if let Some(r) = leaf_call(regs, *reg(pc, 1, regs), *w, w.add(1), *pc.add(3) as usize) {
            // (As `slow_call` records it: not a `VIA_CALL`.)
            record_callee(pc, regs, tag);
            (*ic_at(regs, pc, 4)).loc = 0;
            next!(any, Op::Call.size(), r)
        }
        tail!(slow_call_other, acc)
    }

    /// `CallUndefined` of a leaf native: see `call_leaf`.
    #[inline(never)]
    fn call_undefined_leaf(pc, acc, regs, tag) {
        if let Some(r) = leaf_call(regs, *reg(pc, 1, regs), Value::UNDEFINED, reg(pc, 2, regs), *pc.add(3) as usize) {
            record_callee(pc, regs, tag);
            next!(any, Op::CallUndefined.size(), r)
        }
        tail!(slow_call_undefined_other, acc)
    }

    #[cold]
    #[inline(never)]
    fn slow_call_other(pc, acc, regs, tag) {
        let w = reg(pc, 2, regs);
        // `f.call(that, …args)` with `f` a bytecode function: call `f`,
        // with the window one register on. The cache records `f`, for the
        // JIT to call (`VIA_CALL`).
        let argc = *pc.add(3) as usize;
        let ic = ic_at(regs, pc, 4);
        if let Some(fo) = unwrap_call(frame_vm(regs), *reg(pc, 1, regs), *w) {
            note_callee(regs, ic, fo);
            (*ic).loc = VIA_CALL;
            let that = if argc == 0 { Value::UNDEFINED } else { *w.add(1) };
            enter!(fo, that, w.add(2), argc.saturating_sub(1), 0, Op::Call.size())
        }
        // `f.apply(that, list)` with `f` a bytecode function: call `f` with
        // `list`'s elements. The cache records `apply` (compiled code calls
        // it through the runtime, which unwraps it too).
        if let Some(fo) = unwrap_apply(frame_vm(regs), *reg(pc, 1, regs), *w)
            && let Some(spread) = crate::builtins::apply_list_fast(if argc < 2 { Value::UNDEFINED } else { *w.add(2) })
        {
            record_callee(pc, regs, tag);
            (*ic).loc = 0;
            let that = if argc == 0 { Value::UNDEFINED } else { *w.add(1) };
            enter!(fo, that, spread.as_ptr(), spread.len(), 0, Op::Call.size())
        }
        record_callee(pc, regs, tag);
        (*ic).loc = 0;
        // A bound function of a bytecode one, with no arguments bound: its
        // target, entered here with the bound `this`.
        if let Some((fo, that)) = crate::builtins::unwrap_bound(frame_vm(regs), *reg(pc, 1, regs)) {
            enter!(fo, that, w.add(1), argc, 0, Op::Call.size())
        }
        // SAFETY: the caller's frame's arguments, in the VM stack.
        let args = crate::brand::Args::rooted(std::slice::from_raw_parts(w.add(1), *pc.add(3) as usize));
        let r = with_top_acc(regs, acc, |vm, _| { let r = vm.call_own(*reg(pc, 1, regs), *w, args); if vm.conv_thrown { Err(vm.take_conv_error()) } else { r } });
        next_or_throw!(Op::Call.size(), r)
    }

    #[cold]
    #[inline(never)]
    fn slow_call_undefined_other(pc, acc, regs, tag) {
        record_callee(pc, regs, tag);
        if let Some((fo, that)) = crate::builtins::unwrap_bound(frame_vm(regs), *reg(pc, 1, regs)) {
            enter!(fo, that, reg(pc, 2, regs), *pc.add(3) as usize, 0, Op::CallUndefined.size())
        }
        // SAFETY: the caller's frame's arguments, in the VM stack.
        let args = crate::brand::Args::rooted(std::slice::from_raw_parts(reg(pc, 2, regs), *pc.add(3) as usize));
        let r = with_top_acc(regs, acc, |vm, _| { let r = vm.call_own(*reg(pc, 1, regs), Value::UNDEFINED, args); if vm.conv_thrown { Err(vm.take_conv_error()) } else { r } });
        next_or_throw!(Op::CallUndefined.size(), r)
    }

    #[cold]
    #[inline(never)]
    fn slow_construct(pc, acc, regs, tag) {
        record_callee(pc, regs, tag);
        // SAFETY: the caller's frame's arguments, in the VM stack.
        let args = crate::brand::Args::rooted(std::slice::from_raw_parts(reg(pc, 2, regs), *pc.add(3) as usize));
        let r = with_top_acc(regs, acc, |vm, _| { let r = vm.construct_own(*reg(pc, 1, regs), args); if vm.conv_thrown { Err(vm.take_conv_error()) } else { r } });
        next_or_throw!(Op::Construct.size(), r)
    }
}

handlers! {
    // ---- Superinstructions: a comparison and the conditional jump after it ----
    // The jump's offset is at `pc + n + 1`, where `n` is the comparison's
    // size, and is relative to the jump (`pc + n`). Slow paths are the
    // comparison's own: they leave the boolean in `acc` and dispatch to the
    // jump instruction, which is still there.

    fn op_test_less_than_jump_if_true(pc, acc, regs, tag) {
        let lhs = *reg(pc, 1, regs);
        if !tag.both_int32(lhs, acc) {
            tail!(slow_test_less_than, acc)
        }
        let c = lhs.as_i32_unchecked() < acc.as_i32_unchecked();
        if c {
            next!(any, 2 + imm32(pc, 2 + 1) as isize, Value::TRUE)
        }
        next!(any, 2 + Op::JumpIfTrue.size(), Value::FALSE)
    }

    fn i32_test_less_than_jump_if_true(pc, acc, regs, tag) {
        let lhs = *reg(pc, 1, regs);
        if !tag.is_int32(lhs) {
            tail!(slow_test_less_than, tag.rebox(acc))
        }
        let c = lhs.as_i32_unchecked() < raw_i32(acc);
        if c {
            next!(any, 2 + imm32(pc, 2 + 1) as isize, Value::TRUE)
        }
        next!(any, 2 + Op::JumpIfTrue.size(), Value::FALSE)
    }

    fn op_test_equal_jump_if_true(pc, acc, regs, tag) {
        let lhs = *reg(pc, 1, regs);
        let c = if tag.both_int32(lhs, acc) {
            lhs.as_i32_unchecked() == acc.as_i32_unchecked()
        } else if lhs == acc && !tag.is_double(acc) {
            true
        } else {
            tail!(slow_test_equal, acc)
        };
        if c {
            next!(any, 2 + imm32(pc, 2 + 1) as isize, Value::TRUE)
        }
        next!(any, 2 + Op::JumpIfTrue.size(), Value::FALSE)
    }

    fn op_test_equal_smi_jump_if_true(pc, acc, regs, tag) {
        if !tag.is_int32(acc) {
            tail!(slow_test_equal_smi, acc)
        }
        let c = acc.as_i32_unchecked() == imm32(pc, 1);
        if c {
            next!(any, 5 + imm32(pc, 5 + 1) as isize, Value::TRUE)
        }
        next!(any, 5 + Op::JumpIfTrue.size(), Value::FALSE)
    }

    fn i32_test_equal_smi_jump_if_true(pc, acc, regs, tag) {
        let c = raw_i32(acc) == imm32(pc, 1);
        if c {
            next!(any, 5 + imm32(pc, 5 + 1) as isize, Value::TRUE)
        }
        next!(any, 5 + Op::JumpIfTrue.size(), Value::FALSE)
    }

    fn op_test_less_than_jump_if_false(pc, acc, regs, tag) {
        let lhs = *reg(pc, 1, regs);
        if !tag.both_int32(lhs, acc) {
            tail!(slow_test_less_than, acc)
        }
        let c = lhs.as_i32_unchecked() < acc.as_i32_unchecked();
        if !c {
            next!(any, 2 + imm32(pc, 2 + 1) as isize, Value::FALSE)
        }
        next!(any, 2 + Op::JumpIfFalse.size(), Value::TRUE)
    }

    fn i32_test_less_than_jump_if_false(pc, acc, regs, tag) {
        let lhs = *reg(pc, 1, regs);
        if !tag.is_int32(lhs) {
            tail!(slow_test_less_than, tag.rebox(acc))
        }
        let c = lhs.as_i32_unchecked() < raw_i32(acc);
        if !c {
            next!(any, 2 + imm32(pc, 2 + 1) as isize, Value::FALSE)
        }
        next!(any, 2 + Op::JumpIfFalse.size(), Value::TRUE)
    }

    fn op_test_equal_jump_if_false(pc, acc, regs, tag) {
        let lhs = *reg(pc, 1, regs);
        let c = if tag.both_int32(lhs, acc) {
            lhs.as_i32_unchecked() == acc.as_i32_unchecked()
        } else if lhs == acc && !tag.is_double(acc) {
            true
        } else {
            tail!(slow_test_equal, acc)
        };
        if !c {
            next!(any, 2 + imm32(pc, 2 + 1) as isize, Value::FALSE)
        }
        next!(any, 2 + Op::JumpIfFalse.size(), Value::TRUE)
    }

    fn op_test_equal_smi_jump_if_false(pc, acc, regs, tag) {
        if !tag.is_int32(acc) {
            tail!(slow_test_equal_smi, acc)
        }
        let c = acc.as_i32_unchecked() == imm32(pc, 1);
        if !c {
            next!(any, 5 + imm32(pc, 5 + 1) as isize, Value::FALSE)
        }
        next!(any, 5 + Op::JumpIfFalse.size(), Value::TRUE)
    }

    fn i32_test_equal_smi_jump_if_false(pc, acc, regs, tag) {
        let c = raw_i32(acc) == imm32(pc, 1);
        if !c {
            next!(any, 5 + imm32(pc, 5 + 1) as isize, Value::FALSE)
        }
        next!(any, 5 + Op::JumpIfFalse.size(), Value::TRUE)
    }
}

// ---- Group 2: arithmetic, comparisons, compare-and-jumps ----

/// `r OP acc` (or `acc OP imm`) for any two values: as numbers, there being
/// no strings yet. The result is normalized like the other slow paths'.
#[cold]
#[inline(never)]
pub(crate) fn generic_arith(op: Op, a: Value, b: Value) -> Value {
    let (x, y) = match both_numbers(a, b) {
        Some(p) => p,
        None if a.is_cell() || b.is_cell() => {
            let (p, q) = to_numerics(a, b);
            if is_bigint(p) || is_bigint(q) {
                let op = match op {
                    Op::Sub | Op::SubSmi => BigOp::Sub,
                    Op::Mul | Op::MulSmi => BigOp::Mul,
                    _ => BigOp::Div,
                };
                return crate::bigint::binary(op, p, q);
            }
            (p.to_number(), q.to_number())
        }
        None => (to_number(a), to_number(b)),
    };
    Value::from_f64_arith(arith_f64(op, x, y))
}

/// `f` with `vs` rooted ([`Vm::rooted`]) when there is a VM (a test may
/// convert values with none): the conversions' Rust locals across the
/// next one's user code.
#[inline(always)]
fn rooted<T>(vs: &[Value], f: impl FnOnce() -> T) -> T {
    let vm = current_vm();
    if vm.is_null() {
        return f();
    }
    unsafe { (*vm).rooted(vs, |_| f()) }
}

/// ToNumeric of `a`, then of `b` (`a`'s, maybe a new BigInt, rooted
/// meanwhile).
fn to_numerics(a: Value, b: Value) -> (Value, Value) {
    let p = to_numeric(a);
    if !p.is_cell() || !b.is_cell() {
        return (p, to_numeric(b));
    }
    (p, rooted(&[p], || to_numeric(b)))
}

/// ToNumeric: a number, or a BigInt (an object's primitive's).
pub(crate) fn to_numeric(v: Value) -> Value {
    if !v.is_cell() {
        return Value::number(v.to_number());
    }
    let p = to_primitive(v);
    if is_bigint(p) { p } else { Value::number(to_number(p)) }
}

fn is_bigint(v: Value) -> bool {
    crate::bigint::is_bigint(v)
}

/// `a OP b` for `%` and the bitwise operators (`Mod`, `BitAnd`, …, as
/// their `…Smi` forms), where either may be a BigInt.
#[cold]
#[inline(never)]
pub(crate) fn generic_bitwise(op: Op, a: Value, b: Value) -> Value {
    let (p, q) = to_numerics(a, b);
    if is_bigint(p) || is_bigint(q) {
        let op = match op {
            Op::Mod => BigOp::Mod,
            Op::BitAnd => BigOp::And,
            Op::BitOr => BigOp::Or,
            Op::BitXor => BigOp::Xor,
            Op::ShiftLeft => BigOp::Shl,
            Op::ShiftRight => BigOp::Sar,
            _ => BigOp::Shr,
        };
        return crate::bigint::binary(op, p, q);
    }
    let (x, y) = (p.to_number(), q.to_number());
    let (l, n) = (to_int32(x), to_int32(y));
    match op {
        Op::Mod => remainder(x, y),
        Op::BitAnd => Value::from_i32(l & n),
        Op::BitOr => Value::from_i32(l | n),
        Op::BitXor => Value::from_i32(l ^ n),
        Op::ShiftLeft => Value::from_i32(l.wrapping_shl(n as u32 & 31)),
        Op::ShiftRight => Value::from_i32(l >> (n as u32 & 31)),
        _ => Value::number(((l as u32) >> (n as u32 & 31)) as f64),
    }
}

/// `-v`, `~v` or ToNumeric(v) (`Negate`, `BitNot`, `ToNumeric`).
#[cold]
#[inline(never)]
pub(crate) fn generic_unary(op: Op, v: Value) -> Value {
    let p = to_numeric(v);
    if is_bigint(p) {
        return match op {
            Op::Negate => crate::bigint::negate(p),
            Op::BitNot => crate::bigint::bit_not(p),
            _ => {
                // (Nothing to allocate: as compiled code's.)
                p
            }
        };
    }
    let x = p.to_number();
    match op {
        Op::Negate => Value::from_f64(-x),
        Op::BitNot => Value::from_i32(!to_int32(x)),
        _ => Value::number(x),
    }
}

/// `x OP y` for `Sub`, `Mul`, `Div` (or their `…Smi` forms).
#[inline(always)]
fn arith_f64(op: Op, x: f64, y: f64) -> f64 {
    match op {
        Op::Sub | Op::SubSmi => x - y,
        Op::Mul | Op::MulSmi => x * y,
        _ => x / y,
    }
}

/// `a < b` or `a <= b` (`le`) for any two values; false with NaN.
#[cold]
#[inline(never)]
pub(crate) fn generic_compare(le: bool, a: Value, b: Value) -> bool {
    generic_compare_ordered(le, a, b, false)
}

/// [`generic_compare`] with `b` (the source's left operand: `x > y` is
/// `y < x`) converted first if `b_first`; not the other after one throws.
pub(crate) fn generic_compare_ordered(le: bool, a: Value, b: Value, b_first: bool) -> bool {
    let (x, y) = match both_numbers(a, b) {
        Some(p) => p,
        None => {
            let thrown = || unsafe {
                let vm = current_vm();
                !vm.is_null() && std::ptr::read_volatile(&raw const (*vm).conv_thrown)
            };
            // (The first's primitive, maybe a new string, rooted across
            // the other's conversion.)
            let (a, b) = if b_first {
                let pb = to_primitive(b);
                if thrown() {
                    return false;
                }
                (rooted(&[pb], || to_primitive(a)), pb)
            } else {
                let pa = to_primitive(a);
                if thrown() {
                    return false;
                }
                (pa, rooted(&[pa], || to_primitive(b)))
            };
            // Two strings compare by code units.
            if let (Some(p), Some(q)) = (string_units(a), string_units(b)) {
                return if le { p <= q } else { p < q };
            }
            if is_bigint(a) || is_bigint(b) {
                return crate::bigint::less(a, b, le);
            }
            if b_first {
                let y = to_number(b);
                return if le { to_number(a) <= y } else { to_number(a) < y };
            }
            (to_number(a), to_number(b))
        }
    };
    if le { x <= y } else { x < y }
}

/// `a === b` (IsStrictlyEqual) for the values that exist so far.
pub(crate) fn strict_equals(a: Value, b: Value) -> bool {
    if let Some((x, y)) = both_numbers(a, b) {
        return x == y;
    }
    strings_equal(a, b).unwrap_or_else(|| a == b || a.is_cell() && b.is_cell() && bigints_equal(a, b))
}

/// Whether `a` and `b` are BigInts of the same value.
#[cold]
#[inline(never)]
pub(crate) fn bigints_equal(a: Value, b: Value) -> bool {
    is_bigint(a) && is_bigint(b) && crate::bigint::equal(a, b)
}

/// Whether two strings are equal, if both are strings: the same cell, or
/// of the same length and units (so strings of other lengths aren't
/// flattened to tell).
fn strings_equal(a: Value, b: Value) -> Option<bool> {
    let (n, m) = (string_len(a)?, string_len(b)?);
    Some(a == b || n == m && string_units(a) == string_units(b))
}

/// An int32 quotient `a / b`, if it is one: exact, not -0, not 2^31.
#[inline(always)]
fn int_div(a: i32, b: i32) -> Option<i32> {
    if b == 0 || (a == 0 && b < 0) {
        return None;
    }
    let q = a.checked_div(b)?;
    (q * b == a).then_some(q)
}

/// An int32 product `a * b`, if it is one: no overflow, not -0.
#[inline(always)]
fn int_mul(a: i32, b: i32) -> Option<i32> {
    let p = a.checked_mul(b)?;
    (p != 0 || (a | b) >= 0).then_some(p)
}

/// Arithmetic `r OP acc` with a register operand, int32 fast path `$int`.
macro_rules! arith_reg {
    ($op:ident, $any:ident, $i32:ident, $slow:ident, $int:path) => {
        handlers! {
            fn $any(pc, acc, regs, tag) {
                let lhs = *reg(pc, 1, regs);
                if tag.both_int32(lhs, acc)
                    && let Some(v) = $int(lhs.as_i32_unchecked(), acc.as_i32_unchecked())
                {
                    next_int!(Op::$op.size(), v)
                }
                if let Some((x, y)) = both_numbers(lhs, acc) {
                    next!(any, Op::$op.size(), Value::from_f64_arith(arith_f64(Op::$op, x, y)))
                }
                tail!($slow, acc)
            }

            fn $i32(pc, acc, regs, tag) {
                let lhs = *reg(pc, 1, regs);
                if tag.is_int32(lhs)
                    && let Some(v) = $int(lhs.as_i32_unchecked(), raw_i32(acc))
                {
                    next!(i32, Op::$op.size(), unboxed(v))
                }
                tail!($slow, tag.rebox(acc))
            }

            #[cold]
            #[inline(never)]
            fn $slow(pc, acc, regs, tag) {
                let lhs = *reg(pc, 1, regs);
                let v = match both_numbers(lhs, acc) {
                    Some((x, y)) => Value::from_f64_arith(arith_f64(Op::$op, x, y)),
                    None => conv!(generic_arith(Op::$op, lhs, acc)),
                };
                next!(any, Op::$op.size(), v)
            }
        }
    };
}

/// Arithmetic `acc OP imm` (`$int(acc, imm)`).
macro_rules! arith_smi {
    ($op:ident, $any:ident, $i32:ident, $slow:ident, $int:path) => {
        handlers! {
            fn $any(pc, acc, regs, tag) {
                if tag.is_int32(acc)
                    && let Some(v) = $int(acc.as_i32_unchecked(), imm32(pc, 1))
                {
                    next_int!(Op::$op.size(), v)
                }
                tail!($slow, acc)
            }

            fn $i32(pc, acc, regs, tag) {
                if let Some(v) = $int(raw_i32(acc), imm32(pc, 1)) {
                    next!(i32, Op::$op.size(), unboxed(v))
                }
                tail!($slow, tag.rebox(acc))
            }

            #[cold]
            #[inline(never)]
            fn $slow(pc, acc, regs, tag) {
                let k = imm32(pc, 1);
                let v = match acc.as_number() {
                    Some(x) => Value::from_f64_arith(arith_f64(Op::$op, x, k as f64)),
                    None => conv!(generic_arith(Op::$op, acc, Value::from_i32(k))),
                };
                next!(any, Op::$op.size(), v)
            }
        }
    };
}

arith_reg!(Sub, op_sub, i32_sub, slow_sub, i32::checked_sub);
arith_reg!(Mul, op_mul, i32_mul, slow_mul, int_mul);
arith_reg!(Div, op_div, i32_div, slow_div, int_div);
handlers! {
    // In place too (`sub r13d, eax; jo`); the slow path gets `acc` back
    // as `wrapped + k`, reboxed.
    fn op_sub_smi(pc, acc, regs, tag) {
        if tag.is_int32(acc) {
            let imm = imm32(pc, 1);
            let (v, overflow) = acc.as_i32_unchecked().overflowing_sub(imm);
            if !overflow {
                next_int!(Op::SubSmi.size(), v)
            }
            tail!(slow_sub_smi, tag.box_i32(v.wrapping_add(imm)))
        }
        tail!(slow_sub_smi, acc)
    }

    // In place, as `i32_add_smi`: on overflow, recover `acc` as `wrapped + k`.
    fn i32_sub_smi(pc, acc, regs, tag) {
        let imm = imm32(pc, 1);
        let (v, overflow) = raw_i32(acc).overflowing_sub(imm);
        if overflow {
            tail!(slow_sub_smi, tag.rebox(unboxed(v.wrapping_add(imm))))
        }
        next!(i32, Op::SubSmi.size(), unboxed(v))
    }

    #[cold]
    #[inline(never)]
    fn slow_sub_smi(pc, acc, regs, tag) {
        let v = conv!(generic_arith(Op::SubSmi, acc, Value::from_i32(imm32(pc, 1))));
        next!(any, Op::SubSmi.size(), v)
    }
}
arith_smi!(MulSmi, op_mul_smi, i32_mul_smi, slow_mul_smi, int_mul);
arith_smi!(DivSmi, op_div_smi, i32_div_smi, slow_div_smi, int_div);

/// A shift by a constant: on the int32 (after ToInt32), by `imm & 31`.
macro_rules! shift_smi {
    ($op:ident, $any:ident, $i32:ident, $slow:ident, $convert:ident, |$a:ident, $k:ident| $int:expr) => {
        handlers! {
            fn $any(pc, acc, regs, tag) {
                if tag.is_int32(acc) {
                    let ($a, $k) = (acc.as_i32_unchecked(), imm32(pc, 1) as u32 & 31);
                    if let Some(v) = $int {
                        next_int!(Op::$op.size(), v)
                    }
                }
                tail!($slow, acc)
            }

            fn $i32(pc, acc, regs, tag) {
                let ($a, $k) = (raw_i32(acc), imm32(pc, 1) as u32 & 31);
                if let Some(v) = $int {
                    next!(i32, Op::$op.size(), unboxed(v))
                }
                tail!($slow, tag.rebox(acc))
            }

            #[cold]
            #[inline(never)]
            fn $slow(pc, acc, regs, tag) {
                // (`i32_…` comes here with an int32 too, whose `>>>` isn't one.)
                if acc.is_number() {
                    let d = if tag.is_int32(acc) { acc.as_i32_unchecked() } else { to_int32(acc.as_f64_unchecked()) };
                    let ($a, $k) = (d, imm32(pc, 1) as u32 & 31);
                    if let Some(v) = $int {
                        next_int!(Op::$op.size(), v)
                    }
                    // Only `>>>` leaves int32: a uint32 above 2^31 - 1.
                    next!(any, Op::$op.size(), Value::from_f64_arith(($a as u32 >> $k) as f64))
                }
                tail!($convert, acc)
            }

            #[cold]
            #[inline(never)]
            fn $convert(pc, acc, regs, tag) {
                let ($a, $k) = (to_int32(conv_if!((acc), to_number(acc))), imm32(pc, 1) as u32 & 31);
                if let Some(v) = $int {
                    next_int!(Op::$op.size(), v)
                }
                // Only `>>>` leaves int32: a uint32 above 2^31 - 1.
                next!(any, Op::$op.size(), Value::from_f64_arith(($a as u32 >> $k) as f64))
            }
        }
    };
}

shift_smi!(ShiftLeftSmi, op_shl_smi, i32_shl_smi, slow_shl_smi, convert_shl_smi, |a, k| Some(a << k));
shift_smi!(ShiftRightSmi, op_sar_smi, i32_sar_smi, slow_sar_smi, convert_sar_smi, |a, k| Some(a >> k));
shift_smi!(ShiftRightLogicalSmi, op_shr_smi, i32_shr_smi, slow_shr_smi, convert_shr_smi, |a, k| {
    i32::try_from(a as u32 >> k).ok()
});

// ---- `bytecode::PAIRS` ----

/// `Op r; Star s` for an `arith_reg` operator: its fast paths with `star!`.
macro_rules! arith_reg_star {
    ($op:ident, $any:ident, $i32:ident, $slow:ident, $int:path) => {
        handlers! {
            fn $any(pc, acc, regs, tag) {
                let lhs = *reg(pc, 1, regs);
                if tag.both_int32(lhs, acc)
                    && let Some(v) = $int(lhs.as_i32_unchecked(), acc.as_i32_unchecked())
                {
                    star_int!(Op::$op.size(), v)
                }
                if let Some((x, y)) = both_numbers(lhs, acc) {
                    star!(Op::$op.size(), Value::from_f64_arith(arith_f64(Op::$op, x, y)))
                }
                tail!($slow, acc)
            }

            fn $i32(pc, acc, regs, tag) {
                let lhs = *reg(pc, 1, regs);
                if tag.is_int32(lhs)
                    && let Some(v) = $int(lhs.as_i32_unchecked(), raw_i32(acc))
                {
                    star_int!(Op::$op.size(), v)
                }
                tail!($slow, tag.rebox(acc))
            }
        }
    };
}

arith_reg_star!(Sub, op_sub_star, i32_sub_star, slow_sub, i32::checked_sub);
arith_reg_star!(Mul, op_mul_star, i32_mul_star, slow_mul, int_mul);

/// `Star r; Op …`: the `Star`, then `Op`'s handler (`$then`, an ANY one).
macro_rules! star_then {
    ($any:ident, $i32:ident, $then:ident) => {
        handlers! {
            fn $any(pc, acc, regs, tag) {
                *reg(pc, 1, regs) = acc;
                then!($then, Op::Star.size(), acc)
            }

            fn $i32(pc, acc, regs, tag) {
                let acc = tag.rebox(acc);
                *reg(pc, 1, regs) = acc;
                then!($then, Op::Star.size(), acc)
            }
        }
    };
}

star_then!(op_star_lda_upvalue, i32_star_lda_upvalue, op_lda_upvalue);
star_then!(op_star_lda_global, i32_star_lda_global, op_lda_global);
star_then!(op_star_lda_smi, i32_star_lda_smi, op_lda_smi);
star_then!(op_star_mov, i32_star_mov, op_mov);
star_then!(op_star_call, i32_star_call, op_call);

/// `Ldar r; Op …`: the `Ldar`, then `Op`'s handler (`$then`, an ANY one).
/// In both states: the `Ldar` replaces `acc`.
macro_rules! ldar_then {
    ($name:ident, $then:ident) => {
        handlers! {
            fn $name(pc, acc, regs, tag) {
                acc = *reg(pc, 1, regs);
                then!($then, Op::Ldar.size(), acc)
            }
        }
    };
}

ldar_then!(op_ldar_get_keyed, op_get_keyed);
ldar_then!(op_ldar_set_named, op_set_named);
/// `Ldar r; Op s` for arithmetic `$op`: its number paths here (`$int(s,
/// r)` and `s $f r`), as LLVM no longer inlines `$op`'s handler, which
/// computes doubles too; the rest in `$slow`.
macro_rules! ldar_arith {
    ($name:ident, $op:ident, $slow:ident, $int:path, $f:tt) => {
        handlers! {
            fn $name(pc, acc, regs, tag) {
                acc = *reg(pc, 1, regs);
                let other = *reg(pc, Op::Ldar.size() + 1, regs);
                if tag.both_int32(other, acc)
                    && let Some(v) = $int(other.as_i32_unchecked(), acc.as_i32_unchecked())
                {
                    next_int!(Op::Ldar.size() + Op::$op.size(), v)
                }
                if let Some((x, y)) = both_numbers(other, acc) {
                    next!(any, Op::Ldar.size() + Op::$op.size(), Value::from_f64_arith(x $f y))
                }
                then!($slow, Op::Ldar.size(), acc)
            }
        }
    };
}

ldar_arith!(op_ldar_add, Add, slow_add, i32::checked_add, +);
ldar_arith!(op_ldar_mul, Mul, slow_mul, int_mul, *);
ldar_then!(op_ldar_add_smi, op_add_smi);
ldar_then!(op_ldar_sar_smi, op_sar_smi);
ldar_then!(op_ldar_return, op_return);

handlers! {
    fn op_lda_undefined_return(pc, acc, regs, tag) {
        then!(op_return, Op::LdaUndefined.size(), Value::UNDEFINED)
    }

    fn op_add_star(pc, acc, regs, tag) {
        let rhs = *reg(pc, 1, regs);
        if tag.both_int32(acc, rhs)
            && let Some(sum) = acc.as_i32_unchecked().checked_add(rhs.as_i32_unchecked())
        {
            star_int!(Op::Add.size(), sum)
        }
        if let Some((a, b)) = both_numbers(acc, rhs) {
            star!(Op::Add.size(), Value::from_f64_arith(a + b))
        }
        tail!(slow_add, acc)
    }

    // As `i32_add`: on overflow, `acc` recovered as `wrapped - operand`.
    fn i32_add_star(pc, acc, regs, tag) {
        let rhs = *reg(pc, 1, regs);
        if !tag.is_int32(rhs) {
            tail!(slow_add, tag.rebox(acc))
        }
        let (sum, overflow) = raw_i32(acc).overflowing_add(rhs.as_i32_unchecked());
        if overflow {
            let acc = unboxed(sum.wrapping_sub(rhs.as_i32_unchecked()));
            tail!(slow_add, tag.rebox(acc))
        }
        star_int!(Op::Add.size(), sum)
    }

    fn op_bit_or_smi_star(pc, acc, regs, tag) {
        if tag.is_int32(acc) {
            star_int!(Op::BitOrSmi.size(), acc.as_i32_unchecked() | imm32(pc, 1))
        }
        tail!(slow_bit_or_smi, acc)
    }

    fn i32_bit_or_smi_star(pc, acc, regs, tag) {
        star_int!(Op::BitOrSmi.size(), raw_i32(acc) | imm32(pc, 1))
    }

    fn op_sar_smi_star(pc, acc, regs, tag) {
        if tag.is_int32(acc) {
            star_int!(Op::ShiftRightSmi.size(), acc.as_i32_unchecked() >> (imm32(pc, 1) as u32 & 31))
        }
        tail!(slow_sar_smi, acc)
    }

    fn i32_sar_smi_star(pc, acc, regs, tag) {
        star_int!(Op::ShiftRightSmi.size(), raw_i32(acc) >> (imm32(pc, 1) as u32 & 31))
    }

    fn op_get_keyed_star(pc, acc, regs, tag) {
        let obj = *reg(pc, 1, regs);
        if is_cell(tag, obj) && tag.is_int32(acc) {
            let o = crate::object::Obj::from_ptr(as_object(obj));
            let i = acc.as_i32_unchecked() as u32;
            if elems_hit(o.shape(), (*ic_at(regs, pc, 2)).shape) && i < o.elems_len() {
                let v = *o.elems().add(i as usize);
                if v != Value::EMPTY {
                    star!(Op::GetKeyed.size(), v)
                }
            }
        }
        tail!(typed_get_keyed, acc)
    }

    fn i32_get_keyed_star(pc, acc, regs, tag) {
        let obj = *reg(pc, 1, regs);
        if is_cell(tag, obj) {
            let o = crate::object::Obj::from_ptr(as_object(obj));
            let i = raw_i32(acc) as u32;
            if elems_hit(o.shape(), (*ic_at(regs, pc, 2)).shape) && i < o.elems_len() {
                let v = *o.elems().add(i as usize);
                if v != Value::EMPTY {
                    star!(Op::GetKeyed.size(), v)
                }
            }
        }
        tail!(typed_get_keyed, tag.rebox(acc))
    }

    // Loads ignore `acc`: also the I32 entries.
    fn op_lda_global_star(pc, acc, regs, tag) {
        let g = (*frame_vm(regs)).global;
        let ic = ic_at(regs, pc, 1);
        if (*g).shape.get() == (*ic).shape && (*ic).holder.is_null() {
            star!(Op::LdaGlobal.size(), *Object::slot(g, (*ic).loc))
        }
        tail!(slow_lda_global, acc)
    }

    fn op_lda_upvalue_star(pc, acc, regs, tag) {
        let f: *const crate::object::Object = header(regs, FUNC);
        #[cfg(debug_assertions)]
        check_upvalue(regs, index_at(pc, 1) as usize);
        let u = *Vm::upvalues(Obj::from_ptr(f.cast_mut())).add(index_at(pc, 1) as usize);
        star!(Op::LdaUpvalue.size(), *(*u).at)
    }
}

/// A relational test `r OP acc` (`$le` picks `<=`; `$swap` compares `acc OP
/// r`, so `>` is `acc < r` and `>=` is `acc <= r`), its fused forms with
/// the following `JumpIfTrue` / `JumpIfFalse`, all in both states.
macro_rules! relational {
    ($op:ident, $jt:ident, $jf:ident, $le:literal, $swap:literal,
     $any:ident, $i32:ident, $slow:ident, $any_jt:ident, $any_jf:ident, $i32_jt:ident, $i32_jf:ident) => {
        handlers! {
            fn $any(pc, acc, regs, tag) {
                let lhs = *reg(pc, 1, regs);
                if tag.both_int32(lhs, acc) {
                    let c = rel_i32($le, $swap, lhs.as_i32_unchecked(), acc.as_i32_unchecked());
                    next!(any, Op::$op.size(), Value::from_bool(c))
                }
                tail!($slow, acc)
            }

            fn $i32(pc, acc, regs, tag) {
                let lhs = *reg(pc, 1, regs);
                if tag.is_int32(lhs) {
                    let c = rel_i32($le, $swap, lhs.as_i32_unchecked(), raw_i32(acc));
                    next!(any, Op::$op.size(), Value::from_bool(c))
                }
                tail!($slow, tag.rebox(acc))
            }

            #[cold]
            #[inline(never)]
            fn $slow(pc, acc, regs, tag) {
                let lhs = *reg(pc, 1, regs);
                let c = conv!(if $swap { generic_compare_ordered($le, acc, lhs, true) } else { generic_compare($le, lhs, acc) });
                next!(any, Op::$op.size(), Value::from_bool(c))
            }

            fn $any_jt(pc, acc, regs, tag) {
                let lhs = *reg(pc, 1, regs);
                if !tag.both_int32(lhs, acc) {
                    tail!($slow, acc)
                }
                if rel_i32($le, $swap, lhs.as_i32_unchecked(), acc.as_i32_unchecked()) {
                    next!(any, 2 + imm32(pc, 2 + 1) as isize, Value::TRUE)
                }
                next!(any, 2 + Op::JumpIfTrue.size(), Value::FALSE)
            }

            fn $any_jf(pc, acc, regs, tag) {
                let lhs = *reg(pc, 1, regs);
                if !tag.both_int32(lhs, acc) {
                    tail!($slow, acc)
                }
                if !rel_i32($le, $swap, lhs.as_i32_unchecked(), acc.as_i32_unchecked()) {
                    next!(any, 2 + imm32(pc, 2 + 1) as isize, Value::FALSE)
                }
                next!(any, 2 + Op::JumpIfFalse.size(), Value::TRUE)
            }

            fn $i32_jt(pc, acc, regs, tag) {
                let lhs = *reg(pc, 1, regs);
                if !tag.is_int32(lhs) {
                    tail!($slow, tag.rebox(acc))
                }
                if rel_i32($le, $swap, lhs.as_i32_unchecked(), raw_i32(acc)) {
                    next!(any, 2 + imm32(pc, 2 + 1) as isize, Value::TRUE)
                }
                next!(any, 2 + Op::JumpIfTrue.size(), Value::FALSE)
            }

            fn $i32_jf(pc, acc, regs, tag) {
                let lhs = *reg(pc, 1, regs);
                if !tag.is_int32(lhs) {
                    tail!($slow, tag.rebox(acc))
                }
                if !rel_i32($le, $swap, lhs.as_i32_unchecked(), raw_i32(acc)) {
                    next!(any, 2 + imm32(pc, 2 + 1) as isize, Value::FALSE)
                }
                next!(any, 2 + Op::JumpIfFalse.size(), Value::TRUE)
            }
        }
    };
}

/// `a === b` without a runtime call, if the bits decide: equal bits (but
/// a NaN's), or different ones where neither is a double and not both are
/// cells (two cells may be equal strings).
#[inline(always)]
fn strict_fast(tag: NumberTag, a: Value, b: Value) -> Option<bool> {
    if tag.is_double(a) || tag.is_double(b) {
        return None;
    }
    if a == b {
        return Some(true);
    }
    // Two cells are equal only as strings or BigInts.
    if a.is_cell()
        && b.is_cell()
        && (Obj::of(a).class() == Obj::of(b).class())
        && matches!(Obj::of(a).class(), Class::String | Class::BigInt)
    {
        return None;
    }
    Some(false)
}

/// `l < r` or `l <= r`, or with `swap` `r < l` / `r <= l`.
#[inline(always)]
fn rel_i32(le: bool, swap: bool, l: i32, r: i32) -> bool {
    let (a, b) = if swap { (r, l) } else { (l, r) };
    if le { a <= b } else { a < b }
}

relational!(
    TestGreaterThan,
    TestGreaterThanJumpIfTrue,
    TestGreaterThanJumpIfFalse,
    false,
    true,
    op_test_gt,
    i32_test_gt,
    slow_test_gt,
    op_test_gt_jt,
    op_test_gt_jf,
    i32_test_gt_jt,
    i32_test_gt_jf
);
relational!(
    TestLessThanOrEqual,
    TestLessThanOrEqualJumpIfTrue,
    TestLessThanOrEqualJumpIfFalse,
    true,
    false,
    op_test_le,
    i32_test_le,
    slow_test_le,
    op_test_le_jt,
    op_test_le_jf,
    i32_test_le_jt,
    i32_test_le_jf
);
relational!(
    TestGreaterThanOrEqual,
    TestGreaterThanOrEqualJumpIfTrue,
    TestGreaterThanOrEqualJumpIfFalse,
    true,
    true,
    op_test_ge,
    i32_test_ge,
    slow_test_ge,
    op_test_ge_jt,
    op_test_ge_jf,
    i32_test_ge_jt,
    i32_test_ge_jf
);

/// A test of `acc` alone (`TestUndefined`, …), plain and fused with the
/// jump after it, and its I32-state forms: an int32 is none of these
/// (though an unboxed one's bits may be 0x2 or 0xA).
macro_rules! acc_test {
    ($op:ident, $test:ident, $jt:ident, $jf:ident, $i32_test:ident, $i32_jt:ident, $i32_jf:ident, |$v:ident| $c:expr) => {
        handlers! {
            fn $i32_test(pc, acc, regs, tag) {
                next!(any, Op::$op.size(), Value::FALSE)
            }

            fn $i32_jt(pc, acc, regs, tag) {
                next!(any, 1 + Op::JumpIfTrue.size(), Value::FALSE)
            }

            fn $i32_jf(pc, acc, regs, tag) {
                next!(any, 1 + imm32(pc, 1 + 1) as isize, Value::FALSE)
            }

            fn $test(pc, acc, regs, tag) {
                let $v = acc;
                next!(any, Op::$op.size(), Value::from_bool($c))
            }

            fn $jt(pc, acc, regs, tag) {
                let $v = acc;
                if $c {
                    next!(any, 1 + imm32(pc, 1 + 1) as isize, Value::TRUE)
                }
                next!(any, 1 + Op::JumpIfTrue.size(), Value::FALSE)
            }

            fn $jf(pc, acc, regs, tag) {
                let $v = acc;
                if !$c {
                    next!(any, 1 + imm32(pc, 1 + 1) as isize, Value::FALSE)
                }
                next!(any, 1 + Op::JumpIfFalse.size(), Value::TRUE)
            }
        }
    };
}

acc_test!(
    TestUndefined,
    op_test_undefined,
    op_test_undefined_jt,
    op_test_undefined_jf,
    i32_test_undefined,
    i32_test_undefined_jt,
    i32_test_undefined_jf,
    |v| v == Value::UNDEFINED
);
acc_test!(
    TestNull,
    op_test_null,
    op_test_null_jt,
    op_test_null_jf,
    i32_test_null,
    i32_test_null_jt,
    i32_test_null_jf,
    |v| v == Value::NULL
);
acc_test!(
    TestNullish,
    op_test_nullish,
    op_test_nullish_jt,
    op_test_nullish_jf,
    i32_test_nullish,
    i32_test_nullish_jt,
    i32_test_nullish_jf,
    |v| v.to_bits() & !Value::UNDEFINED_TAG == Value::NULL.to_bits()
);

handlers! {
    // Without a double on either side, strict equality is equality of the
    // bits; a double needs a numeric compare (NaN, ±0, an int32 equal to
    // it).
    fn op_test_strict_equal(pc, acc, regs, tag) {
        let lhs = *reg(pc, 1, regs);
        if let Some(c) = strict_fast(tag, lhs, acc) {
            next!(any, Op::TestStrictEqual.size(), Value::from_bool(c))
        }
        tail!(slow_test_strict_equal, acc)
    }

    #[cold]
    #[inline(never)]
    fn slow_test_strict_equal(pc, acc, regs, tag) {
        let c = strict_equals(*reg(pc, 1, regs), acc);
        next!(any, Op::TestStrictEqual.size(), Value::from_bool(c))
    }

    fn op_test_strict_equal_jt(pc, acc, regs, tag) {
        let lhs = *reg(pc, 1, regs);
        let Some(c) = strict_fast(tag, lhs, acc) else {
            tail!(slow_test_strict_equal, acc)
        };
        if c {
            next!(any, 2 + imm32(pc, 2 + 1) as isize, Value::TRUE)
        }
        next!(any, 2 + Op::JumpIfTrue.size(), Value::FALSE)
    }

    fn op_test_strict_equal_jf(pc, acc, regs, tag) {
        let lhs = *reg(pc, 1, regs);
        let Some(c) = strict_fast(tag, lhs, acc) else {
            tail!(slow_test_strict_equal, acc)
        };
        if !c {
            next!(any, 2 + imm32(pc, 2 + 1) as isize, Value::FALSE)
        }
        next!(any, 2 + Op::JumpIfFalse.size(), Value::TRUE)
    }
}

/// A compare-and-jump `acc OP x` (`x` a register or the immediate; `$le`
/// picks `<=`, `$swap` compares `x OP acc`: `>` is `x < acc`), plain and
/// loop forms, in both states.
macro_rules! compare_jump {
    ($op:ident, $loop_op:ident, $le:literal, $swap:literal, $smi:tt,
     $any:ident, $i32:ident, $slow:ident, $any_loop:ident, $i32_loop:ident, $slow_loop:ident) => {
        handlers! {
            fn $any(pc, acc, regs, tag) {
                let x = compare_jump!(@operand $smi, pc, regs);
                if !tag.both_int32(acc, x) {
                    tail!($slow, acc)
                }
                let c = rel_i32($le, $swap, acc.as_i32_unchecked(), x.as_i32_unchecked());
                if c {
                    if ACC_I32 { next!(i32, compare_jump!(@off $smi, pc), acc) } else { next!(any, compare_jump!(@off $smi, pc), acc) }
                }
                if ACC_I32 { next!(i32, Op::$op.size(), acc) } else { next!(any, Op::$op.size(), acc) }
            }

            fn $i32(pc, acc, regs, tag) {
                let x = compare_jump!(@operand $smi, pc, regs);
                if !tag.is_int32(x) {
                    tail!($slow, tag.rebox(acc))
                }
                if rel_i32($le, $swap, raw_i32(acc), x.as_i32_unchecked()) {
                    next!(i32, compare_jump!(@off $smi, pc), acc)
                }
                next!(i32, Op::$op.size(), acc)
            }

            #[cold]
            #[inline(never)]
            fn $slow(pc, acc, regs, tag) {
                let x = compare_jump!(@operand $smi, pc, regs);
                let c = conv!(if $swap { generic_compare_ordered($le, x, acc, true) } else { generic_compare($le, acc, x) });
                if c {
                    next!(any, compare_jump!(@off $smi, pc), acc)
                }
                next!(any, Op::$op.size(), acc)
            }

            fn $any_loop(pc, acc, regs, tag) {
                let x = compare_jump!(@operand $smi, pc, regs);
                if !tag.both_int32(acc, x) {
                    tail!($slow_loop, acc)
                }
                if rel_i32($le, $swap, acc.as_i32_unchecked(), x.as_i32_unchecked()) {
                    let off = compare_jump!(@off $smi, pc);
                    back_edge!(regs, pc.offset(off as isize), acc);
                    if ACC_I32 { next!(i32, off, acc) } else { next!(any, off, acc) }
                }
                if ACC_I32 { next!(i32, Op::$op.size(), acc) } else { next!(any, Op::$op.size(), acc) }
            }

            fn $i32_loop(pc, acc, regs, tag) {
                let x = compare_jump!(@operand $smi, pc, regs);
                if !tag.is_int32(x) {
                    tail!($slow_loop, tag.rebox(acc))
                }
                if rel_i32($le, $swap, raw_i32(acc), x.as_i32_unchecked()) {
                    let off = compare_jump!(@off $smi, pc);
                    back_edge!(regs, pc.offset(off as isize), tag.rebox(acc));
                    next!(i32, off, acc)
                }
                next!(i32, Op::$op.size(), acc)
            }

            #[cold]
            #[inline(never)]
            fn $slow_loop(pc, acc, regs, tag) {
                let x = compare_jump!(@operand $smi, pc, regs);
                let c = conv!(if $swap { generic_compare_ordered($le, x, acc, true) } else { generic_compare($le, acc, x) });
                if c {
                    let off = compare_jump!(@off $smi, pc);
                    back_edge!(regs, pc.offset(off as isize), acc);
                    next!(any, off, acc)
                }
                next!(any, Op::$op.size(), acc)
            }
        }
    };
    (@operand reg, $pc:ident, $regs:ident) => { *reg($pc, 1, $regs) };
    (@operand smi, $pc:ident, $regs:ident) => { Value::from_i32(imm32($pc, 1)) };
    (@off reg, $pc:ident) => { imm32($pc, 2) };
    (@off smi, $pc:ident) => { imm32($pc, 5) };
}

handlers! {
    fn op_jump_if_strict_equal_smi(pc, acc, regs, tag) {
        let k = imm32(pc, 1);
        let c = if tag.is_int32(acc) {
            acc.as_i32_unchecked() == k
        } else {
            tag.is_double(acc) && tag.decode_f64(acc) == k as f64
        };
        if c {
            next!(any, imm32(pc, 5), acc)
        }
        next!(any, Op::JumpIfStrictEqualSmi.size(), acc)
    }

    fn i32_jump_if_strict_equal_smi(pc, acc, regs, tag) {
        if raw_i32(acc) == imm32(pc, 1) {
            next!(i32, imm32(pc, 5), acc)
        }
        next!(i32, Op::JumpIfStrictEqualSmi.size(), acc)
    }
}

compare_jump!(
    JumpIfLessEqual,
    JumpIfLessEqualLoop,
    true,
    false,
    reg,
    op_jle,
    i32_jle,
    slow_jle,
    op_jle_loop,
    i32_jle_loop,
    slow_jle_loop
);
compare_jump!(
    JumpIfGreater,
    JumpIfGreaterLoop,
    false,
    true,
    reg,
    op_jgt,
    i32_jgt,
    slow_jgt,
    op_jgt_loop,
    i32_jgt_loop,
    slow_jgt_loop
);
compare_jump!(
    JumpIfGreaterEqual,
    JumpIfGreaterEqualLoop,
    true,
    true,
    reg,
    op_jge,
    i32_jge,
    slow_jge,
    op_jge_loop,
    i32_jge_loop,
    slow_jge_loop
);
compare_jump!(
    JumpIfLessEqualSmi,
    JumpIfLessEqualSmiLoop,
    true,
    false,
    smi,
    op_jle_smi,
    i32_jle_smi,
    slow_jle_smi,
    op_jle_smi_loop,
    i32_jle_smi_loop,
    slow_jle_smi_loop
);
compare_jump!(
    JumpIfGreaterSmi,
    JumpIfGreaterSmiLoop,
    false,
    true,
    smi,
    op_jgt_smi,
    i32_jgt_smi,
    slow_jgt_smi,
    op_jgt_smi_loop,
    i32_jgt_smi_loop,
    slow_jgt_smi_loop
);
compare_jump!(
    JumpIfGreaterEqualSmi,
    JumpIfGreaterEqualSmiLoop,
    true,
    true,
    smi,
    op_jge_smi,
    i32_jge_smi,
    slow_jge_smi,
    op_jge_smi_loop,
    i32_jge_smi_loop,
    slow_jge_smi_loop
);

#[inline(never)]
pub(crate) fn create_closure(regs: *mut Value, i: u32) -> Value {
    unsafe {
        (*frame_vm(regs)).safepoint(regs);
        let code = &*frame_code(regs);
        let callee = code.closures[i as usize];
        if (&(*callee).upvalues).is_empty() {
            return (*frame_vm(regs)).new_closure(callee);
        }
        // Upvalues of this frame's registers: closed when it ends.
        if callee.live().upvalues.iter().any(|&(local, _)| local) {
            *regs.sub(FLAGS) = Value::from_bits((*regs.sub(FLAGS)).to_bits() | CAPTURED);
        }
        let current: *const crate::object::Object = header(regs, FUNC);
        (*frame_vm(regs)).create_closure_in(code, i, regs, current.cast_mut())
    }
}

#[inline(never)]
fn create_object(regs: *mut Value, ic: u32, n: u32) -> Value {
    unsafe {
        (*frame_vm(regs)).safepoint(regs);
        (*frame_vm(regs)).create_object(&*frame_code(regs), ic, n)
    }
}

#[inline(never)]
// (The interpreter: its values live in the VM stack, which the collector
// scans; it allocates directly.)
#[allow(clippy::disallowed_methods)]
fn new_array(regs: *mut Value) -> Value {
    unsafe {
        (*frame_vm(regs)).safepoint(regs);
        (*frame_vm(regs)).new_array()
    }
}

// Generic runtime (tier 3): ordinary Rust functions, called (not tail-called)
// from the slow paths. Here go ToPrimitive, strings, BigInt and exceptions
// once they exist; they'll reach the VM through the frame. A call from a `preserve_none`
// handler is cheap: the callee preserves r12–r15 / x19–x28, where most of
// the interpreter state already lives.

/// `a + b` where at least one side is not a number.
#[cold]
#[inline(never)]
// (The interpreter: its values live in the VM stack, which the collector
// scans; it allocates directly.)
#[allow(clippy::disallowed_methods)]
pub(crate) fn generic_add(a: Value, b: Value) -> Value {
    if let Some(v) = concat_fast(a, b) {
        return v;
    }
    // Strings and int32s, the common case, straight into the result.
    // (Only when both are: `Piece::of` flattens a cons string, which a
    // number or an object on the other side would only waste.)
    let piece = |v: Value| v.is_int32() || is_string(v);
    if piece(a)
        && piece(b)
        && let (Some(p), Some(q)) = (Piece::of(a), Piece::of(b))
        && (p.is_string() || q.is_string())
    {
        return concat(p, q);
    }
    // ToPrimitive, hint "default" (a date's string). (`a`'s, maybe a new
    // string, rooted across `b`'s conversion; both, and then their
    // strings, across the strings made below.)
    let a = to_primitive_default(a);
    let b = if a.is_cell() { rooted(&[a], || to_primitive_default(b)) } else { to_primitive_default(b) };
    if is_string(a) || is_string(b) {
        // The other side's string (short: a number's, a boolean's, ...),
        // then the two joined as strings are, so that a long one isn't
        // copied (`s = s + 1.5` in a loop was quadratic).
        let vm = unsafe { &mut *current_vm() };
        let string_of = |vm: &mut crate::vm::Vm, v: Value| {
            if is_string(v) {
                v
            } else {
                vm.primitive_string(v).unwrap_or_else(|| match v.as_number() {
                    // (A number's digits written straight into the string.)
                    Some(d) => {
                        let digits = crate::vm::number_ascii(d);
                        let b = digits.as_str().as_bytes();
                        vm.new_string_with(b.len(), |out| {
                            for (o, &c) in out.iter_mut().zip(b) {
                                *o = c as u16;
                            }
                        })
                    }
                    None => vm.new_string(&to_string_units(v)),
                })
            }
        };
        let (a, b) = vm.rooted(&[a, b], |vm| {
            let a = string_of(vm, a);
            (a, vm.rooted(&[a], |vm| string_of(vm, b)))
        });
        return vm.rooted(&[a, b], |vm| {
            if let Some(v) = concat_fast(a, b) {
                return v;
            }
            if let (Some(p), Some(q)) = (Piece::of(a), Piece::of(b)) {
                return concat(p, q);
            }
            let mut units = to_string_units(a);
            units.extend(to_string_units(b));
            vm.new_string(&units)
        });
    }
    if is_bigint(a) || is_bigint(b) {
        return crate::bigint::binary(BigOp::Add, a, b);
    }
    Value::number(to_number(a) + to_number(b))
}

use crate::layout::CONS_MIN;

/// `a + b` for two strings, or a string and an int32 (`"v" + i`): the
/// string copied straight into the new string, a word at a time, and the
/// int32's digits written there. In Octane's DeltaBlue (2.65M a run) going
/// through [`Piece`] cost about 290 instructions each, a third of them
/// calls to `memmove`; reading the digits back a word at a time from where
/// they were written a unit at a time stalled each copy (no store
/// forwarding from narrower stores): 2% of DeltaBlue's cycles.
#[inline(always)]
// (The interpreter: its values live in the VM stack, which the collector
// scans; it allocates directly.)
#[allow(clippy::disallowed_methods)]
fn concat_fast(a: Value, b: Value) -> Option<Value> {
    // (Taken only for strings: a test may add other values with no VM.)
    let vm = || unsafe { &mut *current_vm() };
    // The words the copies write: `copy_words` whole words from where it
    // starts (up to three units past its end), `write_int` its digits
    // exactly.
    let words = |units: usize| units.div_ceil(4);
    // A long result is a cons string (see `Vm::new_cons`): the pieces not
    // copied, nor flattened. (A cons piece is that long itself, so a short
    // result's pieces are flat.) An empty side leaves the other as it is
    // (a string's identity can't be told from JS).
    match (raw_units(a), raw_units(b)) {
        (Some(_), Some((_, 0))) => Some(a),
        (Some((_, 0)), Some(_)) => Some(b),
        (Some((_, 0)), None) if b.is_int32() => Some(int_string(vm(), b.as_i32_unchecked())),
        (None, Some((_, 0))) if a.is_int32() => Some(int_string(vm(), a.as_i32_unchecked())),
        (Some((x, m)), Some((y, n))) => {
            let len = m + n;
            if len >= CONS_MIN {
                return Some(vm().new_cons(a, b));
            }
            Some(vm().new_string_raw(len, words(m + n.next_multiple_of(4)), |out| unsafe {
                copy_words(out, x, m);
                copy_words(out.add(m), y, n);
            }))
        }
        (Some((x, m)), None) if b.is_int32() => {
            let i = b.as_i32_unchecked();
            let (n, len) = (int_len(i), m + int_len(i));
            if len >= CONS_MIN {
                let d = int_string(vm(), i);
                return Some(vm().new_cons(a, d));
            }
            // The copy may run into the digits' units: they come after.
            Some(vm().new_string_raw(len, words(m.next_multiple_of(4).max(len)), |out| unsafe {
                copy_words(out, x, m);
                write_int(out.add(m), i, n);
            }))
        }
        (None, Some((y, m))) if a.is_int32() => {
            let i = a.as_i32_unchecked();
            let (n, len) = (int_len(i), int_len(i) + m);
            if len >= CONS_MIN {
                let d = int_string(vm(), i);
                return Some(vm().new_cons(d, b));
            }
            Some(vm().new_string_raw(len, words(n + m.next_multiple_of(4)), |out| unsafe {
                write_int(out, i, n);
                copy_words(out.add(n), y, m);
            }))
        }
        _ => None,
    }
}

/// A string's units and length, without flattening it (null units for a
/// cons string).
#[inline(always)]
fn raw_units(v: Value) -> Option<(*const u16, usize)> {
    if !v.is_cell() {
        return None;
    }
    let o = Obj::of(v);
    (o.class() == Class::String).then(|| (o.elems().cast::<u16>().cast_const(), o.elems_len() as usize))
}

/// `i`'s decimal string.
// (The interpreter: its values live in the VM stack, which the collector
// scans; it allocates directly.)
#[allow(clippy::disallowed_methods)]
fn int_string(vm: &mut Vm, i: i32) -> Value {
    let n = int_len(i);
    vm.new_string_raw(n, n.div_ceil(4), |out| unsafe { write_int(out, i, n) })
}

/// The units of `i`'s decimal form: its digits, and a sign.
#[inline(always)]
fn int_len(i: i32) -> usize {
    let n = i.unsigned_abs();
    let digits = match n {
        0..10 => 1,
        10..100 => 2,
        100..1_000 => 3,
        1_000..10_000 => 4,
        10_000..100_000 => 5,
        100_000..1_000_000 => 6,
        1_000_000..10_000_000 => 7,
        10_000_000..100_000_000 => 8,
        100_000_000..1_000_000_000 => 9,
        _ => 10,
    };
    digits + (i < 0) as usize
}

/// Write `i`'s decimal form, `len` units ([`int_len`]), to `to`.
///
/// # Safety
/// `to` must have room for `len` units.
#[inline(always)]
unsafe fn write_int(to: *mut u16, i: i32, len: usize) {
    let mut n = i.unsigned_abs();
    let mut at = len;
    loop {
        at -= 1;
        unsafe { *to.add(at) = b'0' as u16 + (n % 10) as u16 };
        n /= 10;
        if n == 0 {
            break;
        }
    }
    if i < 0 {
        unsafe { *to = b'-' as u16 };
    }
}

/// Copy `n` units from `from` to `to` four at a time, reading and writing
/// up to three past them: a string's units are padded to whole words.
///
/// # Safety
/// Both must have room for `n` rounded up to a multiple of four.
#[inline(always)]
unsafe fn copy_words(to: *mut u16, from: *const u16, n: usize) {
    let mut k = 0;
    while k < n {
        unsafe {
            let w = from.add(k).cast::<u64>().read_unaligned();
            to.add(k).cast::<u64>().write_unaligned(w);
        }
        k += 4;
    }
}

/// An operand of a concatenation that needs no conversion through a
/// `String`: a string's code units, or an int32's decimal digits.
enum Piece<'a> {
    Units(&'a [u16]),
    /// The digits are `digits[start..]`.
    Int {
        digits: [u8; 11],
        start: usize,
    },
}

impl Piece<'_> {
    fn of(v: Value) -> Option<Self> {
        if v.is_int32() {
            let mut digits = [0u8; 11];
            let i = v.as_i32_unchecked();
            let mut n = i.unsigned_abs();
            let mut at = digits.len();
            loop {
                at -= 1;
                digits[at] = b'0' + (n % 10) as u8;
                n /= 10;
                if n == 0 {
                    break;
                }
            }
            if i < 0 {
                at -= 1;
                digits[at] = b'-';
            }
            return Some(Piece::Int { digits, start: at });
        }
        string_units(v).map(Piece::Units)
    }

    fn is_string(&self) -> bool {
        matches!(self, Piece::Units(_))
    }

    fn len(&self) -> usize {
        match self {
            Piece::Units(u) => u.len(),
            Piece::Int { digits, start } => digits.len() - start,
        }
    }

    fn write(&self, out: &mut [u16]) {
        match self {
            Piece::Units(u) => out.copy_from_slice(u),
            Piece::Int { digits, start } => {
                for (o, &d) in out.iter_mut().zip(&digits[*start..]) {
                    *o = d as u16;
                }
            }
        }
    }
}

/// `p + q` as a new string.
// (The interpreter: its values live in the VM stack, which the collector
// scans; it allocates directly.)
#[allow(clippy::disallowed_methods)]
fn concat(p: Piece, q: Piece) -> Value {
    let (m, n) = (p.len(), q.len());
    unsafe {
        (*current_vm()).new_string_with(m + n, |out| {
            p.write(&mut out[..m]);
            q.write(&mut out[m..]);
        })
    }
}

/// `a + d` (`++`, `--`: `d` is 1 or -1) where `a` is not a number.
#[cold]
#[inline(never)]
pub(crate) fn generic_inc(a: Value, d: i32) -> Value {
    let p = to_numeric(a);
    if is_bigint(p) {
        return crate::bigint::inc(p, d as i64);
    }
    Value::number(p.to_number() + d as f64)
}

/// `a < b` (IsLessThan) where at least one side is not a number.
#[cold]
#[inline(never)]
pub(crate) fn generic_less_than(a: Value, b: Value) -> bool {
    generic_compare(false, a, b)
}

/// ECMAScript ToBoolean.
pub(crate) fn to_boolean(v: Value) -> bool {
    if let Some(d) = v.as_number() {
        return d != 0.0 && !d.is_nan();
    }
    if !v.is_cell() {
        return v == Value::TRUE;
    }
    let o = Obj::of(v);
    match o.class() {
        // A string's length, not its units: a cons string isn't flattened
        // to tell, which allocates. (Compiled code relies on nothing here
        // panicking: see `jit::cloison_rt_to_boolean`.) A BigInt but 0n.
        Class::String | Class::BigInt => o.elems_len() != 0,
        // Objects are true but one with the [[IsHTMLDDA]] internal slot
        // (ECMA-262 B.3.6.1).
        Class::Native => !crate::props::native_is_html_dda(o),
        _ => true,
    }
}

/// `n % d` (ECMA-262 6.1.6.1.6, Number::remainder) where both are whole and
/// below 2^53 in magnitude: an integer remainder, exact as Rust's `%` is
/// (C's `fmod`, a call), an int32 where it is one. `None` for the others,
/// and a zero divisor: `%`'s.
#[inline(always)]
pub(crate) fn whole_remainder(n: f64, d: f64) -> Option<Value> {
    let whole = |x: f64| {
        // (False for NaN.)
        if x.abs() < 9007199254740992.0 {
            // SAFETY: in range, and not NaN.
            let i = unsafe { x.to_int_unchecked::<i64>() };
            (i as f64 == x).then_some(i)
        } else {
            None
        }
    };
    let (a, b) = (whole(n)?, whole(d)?);
    if b == 0 {
        return None;
    }
    let r = a.wrapping_rem(b);
    // (A zero has the dividend's sign.)
    if r == 0 && n.is_sign_negative() {
        return Some(Value::from_f64(-0.0));
    }
    let i = r as i32;
    Some(if i as i64 == r { Value::from_i32(i) } else { Value::from_f64_arith(r as f64) })
}

/// `n % d` of any two numbers, an int32 where it is one.
#[inline]
pub(crate) fn remainder(n: f64, d: f64) -> Value {
    whole_remainder(n, d).unwrap_or_else(|| Value::number(n % d))
}

/// ToInt32 of any value (ToNumber first).
#[inline]
fn int32_of(v: Value) -> i32 {
    if v.is_int32() { v.as_i32_unchecked() } else { to_int32(to_number(v)) }
}

/// ECMAScript ToInt32 of a number.
#[inline]
pub(crate) fn to_int32(d: f64) -> i32 {
    // Below 2^63 in magnitude, the truncation's low 32 bits (`cvttsd2si`).
    if d.abs() < 9223372036854775808.0 {
        // SAFETY: in range, and not NaN.
        return unsafe { d.to_int_unchecked::<i64>() } as i32;
    }
    huge_to_int32(d)
}

/// [`to_int32`] of a number of 2^63 or more in magnitude, or NaN.
#[cold]
#[inline(never)]
fn huge_to_int32(d: f64) -> i32 {
    if !d.is_finite() {
        return 0;
    }
    d.trunc().rem_euclid(4294967296.0) as u32 as i32
}

/// `a == b` (IsLooselyEqual) for the values that exist so far.
pub(crate) fn loose_equals(a: Value, b: Value) -> Result<bool, Error> {
    if let (Some(x), Some(y)) = (a.as_number(), b.as_number()) {
        return Ok(x == y);
    }
    if a == b {
        return Ok(true);
    }
    if let Some(r) = strings_equal(a, b) {
        return Ok(r);
    }
    // (An object with the [[IsHTMLDDA]] internal slot is equal to both:
    // ECMA-262 B.3.6.2.)
    let nullish = |v: Value| v.is_null() || v.is_undefined();
    if nullish(a) || nullish(b) {
        return Ok(nullish(a) && nullish(b) || crate::props::is_html_dda(if nullish(a) { b } else { a }));
    }
    if is_bigint(a) || is_bigint(b) {
        let (x, y) = if is_bigint(a) { (a, b) } else { (b, a) };
        if crate::props::is_object(y) {
            return loose_equals(x, to_primitive_default(y));
        }
        return Ok(crate::bigint::loose_equal(x, y));
    }
    if a.is_bool() {
        return loose_equals(Value::from_i32((a == Value::TRUE) as i32), b);
    }
    if b.is_bool() {
        return loose_equals(a, Value::from_i32((b == Value::TRUE) as i32));
    }
    // Two objects: the same one only. (Strings and symbols are cells too.)
    let (oa, ob) = (crate::props::is_object(a), crate::props::is_object(b));
    if oa && ob {
        return Ok(false);
    }
    match (string_units(a), string_units(b)) {
        (Some(p), Some(q)) => return Ok(p == q),
        // A string and a number: as numbers.
        (Some(_), None) if b.is_number() => return Ok(to_number(a) == to_number(b)),
        (None, Some(_)) if a.is_number() => return Ok(to_number(a) == to_number(b)),
        _ => {}
    }
    // An object and a primitive: the object's primitive.
    if oa {
        return loose_equals(to_primitive_default(a), b);
    }
    if ob {
        return loose_equals(a, to_primitive_default(b));
    }
    // (A symbol and something else.)
    Ok(false)
}

/// Whether a cached transition's store to location `loc` fits `o`: in
/// the object, or out of line within its `props`' room (else the slow
/// path grows them).
#[inline(always)]
unsafe fn has_room(o: Obj, loc: i32) -> bool {
    loc >= 0 || unsafe { (!loc as u32) < Object::props_cap(o.ptr().cast_const()) }
}

/// The VM running (stencils' runtime calls and slow paths reach it this
/// way to allocate strings): null outside `Vm::run` and its like (see
/// [`Running`]).
pub(crate) fn current_vm() -> *mut Vm {
    CURRENT_VM.with(|v| v.get())
}

thread_local! {
    static CURRENT_VM: std::cell::Cell<*mut Vm> = const { std::cell::Cell::new(std::ptr::null_mut()) };
}

/// A VM made the one running, as the current VM and its heap's owner
/// (`heap::owner`), until dropped (on return, an early one, or unwinding):
/// then those before are back, so that neither is left pointing at a VM
/// that may move or be dropped once its run is over.
pub(crate) struct Running {
    vm: *mut Vm,
    current: *mut Vm,
    owner: *mut Vm,
}

impl Running {
    pub(crate) fn new(vm: &mut Vm) -> Running {
        let p: *mut Vm = vm;
        // (A run of it going on, which entered it elsewhere: a native
        // moved it through its `&mut Vm`, #357. Its frames run the code
        // `rehome` would drop.)
        if !vm.entered_at.is_null() && vm.entered_at != p.cast_const() {
            crate::vm::moved_running("a run entering it")
        }
        // (Compiled code made where the VM was before it moved: dropped.)
        vm.rehome();
        vm.entered_at = p;
        let owner = vm.heap.set_owner(p);
        Running { vm: p, current: CURRENT_VM.with(|v| v.replace(p)), owner }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        CURRENT_VM.with(|v| v.set(self.current));
        // (The heap's owner before is also where the run before entered
        // the VM, `Vm::entered_at`: set together.)
        unsafe {
            (*self.vm).heap.set_owner(self.owner);
            (*self.vm).entered_at = self.owner;
        }
    }
}

/// ToPrimitive (hint "default", as "number"): an object's `valueOf`, else
/// its `toString`, whichever gives a primitive first.
pub(crate) fn to_primitive(v: Value) -> Value {
    to_primitive_hint(v, NUMBER)
}

/// ToPrimitive with hint "default": "number", but a date's "string".
pub(crate) fn to_primitive_default(v: Value) -> Value {
    if v.is_cell() && crate::date::date_value(v).is_some() {
        return to_primitive_hint(v, STRING);
    }
    to_primitive_hint(v, DEFAULT)
}

/// ToPrimitive with hint "string".
pub(crate) fn to_primitive_string(v: Value) -> Value {
    to_primitive_hint(v, STRING)
}

/// ToPrimitive's hints.
const NUMBER: u8 = 0;
const STRING: u8 = 1;
const DEFAULT: u8 = 2;

/// ToPrimitive with `hint`: the object's `Symbol.toPrimitive` method's
/// result, if it has one (looked for once some object has had one or a
/// proxy became a prototype, and always in a proxy, whose `get` trap may
/// give one), else the first of `valueOf` and `toString` (`toString` first for hint
/// "string") giving a primitive.
/// A bytecode one is called where something can call it (`native_top`
/// set: a native, an interpreter slow path in `conv!`); elsewhere (compiled
/// code's runtime calls) it is skipped and `Vm::conv_redo` set, for the
/// operation to be redone where it can. In an operation that is redone
/// then (`Vm::conv_replays`), it runs only natives that read: what it ran
/// is run again. Conversions can't fail: what one throws is left in
/// `Vm::conv_error` for the operation to throw.
fn to_primitive_hint(v: Value, hint: u8) -> Value {
    if !v.is_cell() || is_string(v) || crate::symbol::is_symbol(v) || is_bigint(v) {
        return v;
    }
    // (`v` read again after each getter and method: rooted.)
    unsafe { (*current_vm()).rooted(&[v], |vm| to_primitive_object(vm, v, hint)) }
}

/// [`to_primitive_hint`] of an object `v`.
// (The interpreter: its values live in the VM stack, which the collector
// scans; it allocates directly.)
#[allow(clippy::disallowed_methods)]
unsafe fn to_primitive_object(vm: &mut Vm, v: Value, hint: u8) -> Value {
    unsafe {
        // An earlier conversion threw, its error not taken yet: no more of
        // the operation's runs user code (`Math.atan2(x, y)` with `x`'s
        // `valueOf` throwing doesn't call `y`'s), as it would have stopped.
        if vm.conv_failed() {
            return Value::UNDEFINED;
        }
        // (A `Symbol` wrapper's is `Symbol.prototype`'s, unless deleted:
        // its symbol, which ToString and ToNumber then refuse.)
        if vm.to_primitive_defined
            || crate::vm::wrapped(v).is_some_and(crate::symbol::is_symbol)
            || crate::host_exotic::chain_has_host_exotic(Obj::from_ptr(as_object(v)))
            || vm.proxies_exist && crate::proxy::is_proxy(vm, Obj::from_ptr(as_object(v)))
        {
            let fail = |vm: &mut Vm, e: Error| {
                vm.conv_error.get_or_insert(e);
                vm.conv_thrown = true;
                Value::UNDEFINED
            };
            let m = match vm.get(v, vm.a_sym_to_primitive) {
                Ok(m) => m,
                // (A bytecode getter or trap: again where it can run.)
                Err(e) if is_no_top(vm, &e) => {
                    vm.conv_redo = true;
                    return Value::UNDEFINED;
                }
                Err(e) => return fail(vm, e),
            };
            if !m.is_undefined() && !m.is_null() {
                if !crate::props::is_callable(m) {
                    return fail(vm, Error::type_error("Symbol.toPrimitive is not a function"));
                }
                if (vm.native_top.is_null() && Obj::of(m).class() != Class::Native) || (vm.conv_replays && !replays(m))
                {
                    vm.conv_redo = true;
                    return Value::UNDEFINED;
                }
                let name = ["number", "string", "default"][hint as usize];
                // (`m`, maybe a getter's or a trap's only: rooted.)
                let h = vm.rooted(&[m], |vm| vm.new_string(&name.encode_utf16().collect::<Vec<u16>>()));
                return match call_function(vm, m, v, &[h]) {
                    Ok(r) if !crate::props::is_object(r) => r,
                    Ok(_) => fail(vm, Error::type_error("Cannot convert object to primitive value")),
                    // (A native that calls a bytecode function: again.)
                    Err(e) if is_no_top(vm, &e) => {
                        vm.conv_redo = true;
                        Value::UNDEFINED
                    }
                    Err(e) => fail(vm, e),
                };
            }
        }
        let order = if hint == STRING { [vm.a_to_string, vm.a_value_of] } else { [vm.a_value_of, vm.a_to_string] };
        for name in order {
            let m = match vm.get(v, name) {
                Ok(m) => m,
                Err(e) if is_no_top(vm, &e) => {
                    vm.conv_redo = true;
                    return Value::UNDEFINED;
                }
                // (A getter's error is the conversion's.)
                Err(e) => {
                    vm.conv_error.get_or_insert(e);
                    vm.conv_thrown = true;
                    return Value::UNDEFINED;
                }
            };
            if !m.is_cell() {
                continue;
            }
            let r = match Obj::of(m).class() {
                // (Not the next method either: it may throw, and the redo
                // would throw that.)
                Class::Function if vm.native_top.is_null() => {
                    vm.conv_redo = true;
                    return Value::UNDEFINED;
                }
                Class::Native if vm.conv_replays && !replays(m) => {
                    vm.conv_redo = true;
                    return Value::UNDEFINED;
                }
                // (Another realm's: run there.)
                // (`m`, maybe a getter's only, rooted while it runs.)
                Class::Native if !vm.realms.is_empty() => vm.rooted(&[m], |vm| vm.call_other(m, v, &[])),
                // (Called directly, not through `Vm::call_own`: its stack
                // check here. A native converting its `this` again, an
                // object whose `toString` is `String.prototype.at`, or an
                // error whose `message` is itself, recurses through here
                // alone.)
                Class::Native if native_stack_exhausted(vm) => {
                    Err(Error::range_error("Maximum call stack size exceeded"))
                }
                Class::Native => vm.rooted(&[m], |vm| {
                    vm.callee = as_object(m);
                    let native = (*Obj::of(m).code()).native.unwrap();
                    vm.run_native(|vm| native(vm, v, crate::brand::Args::NONE))
                }),
                Class::Function => call_function(vm, m, v, &[]),
                Class::Host if crate::host_exotic::is_callable_host(Obj::of(m)) => {
                    if vm.native_top.is_null() {
                        vm.conv_redo = true;
                        return Value::UNDEFINED;
                    }
                    call_function(vm, m, v, &[])
                }
                _ => continue,
            };
            match r {
                Ok(r) if !crate::props::is_object(r) => return r,
                Ok(_) => {}
                // (A native that calls a bytecode function, an array's
                // own `join`: again where it can.)
                Err(e) if is_no_top(vm, &e) => {
                    vm.conv_redo = true;
                    return Value::UNDEFINED;
                }
                Err(e) => {
                    vm.conv_error.get_or_insert(e);
                    vm.conv_thrown = true;
                    return Value::UNDEFINED;
                }
            }
        }
        // (Neither gave a primitive: a TypeError, frame top or not, as a
        // redo would find the same; unless one is pending, to throw it.)
        if !vm.conv_redo {
            vm.conv_error.get_or_insert_with(|| Error::type_error("Cannot convert object to primitive value"));
            vm.conv_thrown = true;
        }
        Value::UNDEFINED
    }
}

/// A symbol converted to a string or a number: a TypeError, left for the
/// operation to throw (see `to_primitive_hint`).
fn symbol_conversion(to: &str) {
    unsafe {
        let vm = &mut *current_vm();
        vm.conv_error.get_or_insert_with(|| Error::type_error(format!("Cannot convert a Symbol value to a {to}")));
        vm.conv_thrown = true;
    }
}

/// ToString, as UTF-16 code units.
pub(crate) fn to_string_units(v: Value) -> Vec<u16> {
    if let Some(u) = string_units(v) {
        return u.to_vec();
    }
    if crate::symbol::is_symbol(v) {
        symbol_conversion("string");
        return Vec::new();
    }
    if is_bigint(v) {
        return crate::bigint::to_string(v).encode_utf16().collect();
    }
    if v.is_cell() {
        return to_string_units(to_primitive_hint(v, STRING));
    }
    crate::vm::display_raw(v).encode_utf16().collect()
}

/// ToNumber: a string is parsed (StringToNumber), an object goes through
/// its primitive.
#[inline]
pub(crate) fn to_number(v: Value) -> f64 {
    if !v.is_cell() {
        return v.to_number();
    }
    cell_to_number(v)
}

/// [`to_number`] of a cell.
#[inline(never)]
fn cell_to_number(v: Value) -> f64 {
    if crate::symbol::is_symbol(v) {
        symbol_conversion("number");
        return f64::NAN;
    }
    if is_bigint(v) {
        // (Compiled code's runtime calls leave the instruction to the
        // interpreter, whose BigInt cases are before ToNumber.)
        if !crate::bigint::redo() {
            unsafe {
                let vm = &mut *current_vm();
                vm.conv_error.get_or_insert_with(|| Error::type_error("Cannot convert a BigInt value to a number"));
                vm.conv_thrown = true;
            }
        }
        return f64::NAN;
    }
    // (A Date too: through its `@@toPrimitive` and `valueOf`, which code
    // may have replaced.)
    match string_units(v) {
        // (A few digits: an integer, exactly.)
        Some(u) if (1..=15).contains(&u.len()) && u.iter().all(|c| (0x30..0x3A).contains(c)) => {
            u.iter().fold(0u64, |n, &c| n * 10 + (c - 0x30) as u64) as f64
        }
        Some(u) => string_to_number(&String::from_utf16_lossy(u)),
        None => to_number(to_primitive(v)),
    }
}

/// StringToNumber: whitespace-trimmed decimal (with sign, fraction and
/// exponent), `0x`/`0o`/`0b` integers, or `Infinity`; empty is 0, anything
/// else NaN.
pub(crate) fn string_to_number(s: &str) -> f64 {
    let t = s.trim_matches(|c: char| c <= '\u{FFFF}' && crate::builtins::is_space(c as u16));
    if t.is_empty() {
        return 0.0;
    }
    let radix = match t.get(..2) {
        Some("0x" | "0X") => 16,
        Some("0o" | "0O") => 8,
        Some("0b" | "0B") => 2,
        _ => 10,
    };
    if radix != 10 {
        let digits = &t[2..];
        if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
            return f64::NAN;
        }
        return crate::math::integer_of_digits(digits.chars().filter_map(|c| c.to_digit(radix)), radix);
    }
    let unsigned = t.strip_prefix(['+', '-']).unwrap_or(t);
    if unsigned == "Infinity" {
        return if t.starts_with('-') { f64::NEG_INFINITY } else { f64::INFINITY };
    }
    // A StrDecimalLiteral: digits, an optional fraction, an exponent.
    let b = unsigned.as_bytes();
    let mut i = 0;
    let digits = |i: &mut usize| {
        let start = *i;
        while *i < b.len() && b[*i].is_ascii_digit() {
            *i += 1;
        }
        *i - start
    };
    let mut n = digits(&mut i);
    if i < b.len() && b[i] == b'.' {
        i += 1;
        n += digits(&mut i);
    }
    if n == 0 {
        return f64::NAN;
    }
    if i < b.len() && (b[i] | 0x20) == b'e' {
        i += 1;
        if i < b.len() && matches!(b[i], b'+' | b'-') {
            i += 1;
        }
        if digits(&mut i) == 0 {
            return f64::NAN;
        }
    }
    if i != b.len() {
        return f64::NAN;
    }
    t.parse().unwrap_or(f64::NAN)
}

static TABLE: Table = {
    let mut t: [Handler; 256] = [op_invalid; 256];
    t[Op::Nop as usize] = op_nop;
    t[Op::LdaSmi as usize] = op_lda_smi;
    t[Op::Ldar as usize] = op_ldar;
    t[Op::LdarIncStar as usize] = op_ldar_inc_star;
    t[Op::PostIncStar as usize] = op_post_inc_star;
    t[Op::PostDecStar as usize] = op_post_dec_star;
    t[Op::PostIncLdar as usize] = op_post_inc_ldar;
    t[Op::PostDecLdar as usize] = op_post_dec_ldar;
    t[Op::LdarIncStarLdar as usize] = op_ldar_inc_star_ldar;
    t[Op::LdarDecStarLdar as usize] = op_ldar_dec_star_ldar;
    t[Op::LdarDecStar as usize] = op_ldar_dec_star;
    t[Op::Star as usize] = op_star;
    t[Op::StarLdar as usize] = op_star_ldar;
    t[Op::StarLdarIncStar as usize] = op_star_ldar_inc_star;
    t[Op::GetNamedStar as usize] = op_get_named_star;
    t[Op::GetNamedStarGetNamed as usize] = op_get_named_star_get_named;
    t[Op::StarGetNamed as usize] = op_star_get_named;
    t[Op::StarGetNamedStar as usize] = op_star_get_named_star;
    t[Op::StarLdarDecStar as usize] = op_star_ldar_dec_star;
    t[Op::AddStar as usize] = op_add_star;
    t[Op::SubStar as usize] = op_sub_star;
    t[Op::MulStar as usize] = op_mul_star;
    t[Op::BitOrSmiStar as usize] = op_bit_or_smi_star;
    t[Op::ShiftRightSmiStar as usize] = op_sar_smi_star;
    t[Op::GetKeyedStar as usize] = op_get_keyed_star;
    t[Op::LdaGlobalStar as usize] = op_lda_global_star;
    t[Op::LdaUpvalueStar as usize] = op_lda_upvalue_star;
    t[Op::StarLdaUpvalue as usize] = op_star_lda_upvalue;
    t[Op::StarLdaGlobal as usize] = op_star_lda_global;
    t[Op::StarLdaSmi as usize] = op_star_lda_smi;
    t[Op::StarMov as usize] = op_star_mov;
    t[Op::StarCall as usize] = op_star_call;
    t[Op::LdarGetKeyed as usize] = op_ldar_get_keyed;
    t[Op::LdarSetNamed as usize] = op_ldar_set_named;
    t[Op::LdarAdd as usize] = op_ldar_add;
    t[Op::LdarMul as usize] = op_ldar_mul;
    t[Op::LdarAddSmi as usize] = op_ldar_add_smi;
    t[Op::LdarShiftRightSmi as usize] = op_ldar_sar_smi;
    t[Op::LdarReturn as usize] = op_ldar_return;
    t[Op::LdaUndefinedReturn as usize] = op_lda_undefined_return;
    t[Op::Add as usize] = op_add;
    t[Op::Inc as usize] = op_inc;
    t[Op::Dec as usize] = op_dec;
    t[Op::ToNumeric as usize] = op_to_numeric;
    t[Op::JumpIfLess as usize] = op_jump_if_less;
    t[Op::Jump as usize] = op_jump;
    t[Op::AddSmi as usize] = op_add_smi;
    t[Op::JumpIfLessSmi as usize] = op_jump_if_less_smi;
    t[Op::JumpLoop as usize] = op_jump_loop;
    t[Op::JumpIfLessLoop as usize] = op_jump_if_less_loop;
    t[Op::JumpIfLessSmiLoop as usize] = op_jump_if_less_smi_loop;
    t[Op::Return as usize] = op_return;
    t[Op::Throw as usize] = op_throw;
    t[Op::TypeOf as usize] = op_type_of;
    t[Op::ToNumber as usize] = op_to_number;
    t[Op::Negate as usize] = op_negate;
    t[Op::BitNot as usize] = op_bit_not;
    t[Op::Mod as usize] = op_mod;
    t[Op::BitAnd as usize] = op_bit_and;
    t[Op::BitOr as usize] = op_bit_or;
    t[Op::BitXor as usize] = op_bit_xor;
    t[Op::ShiftLeft as usize] = op_shift_left;
    t[Op::ShiftRight as usize] = op_shift_right;
    t[Op::ShiftRightLogical as usize] = op_shift_right_logical;
    t[Op::LdaUpvalue as usize] = op_lda_upvalue;
    t[Op::StaUpvalue as usize] = op_sta_upvalue;
    t[Op::LdaGlobalInsideTypeof as usize] = op_lda_global_inside_typeof;
    t[Op::LdaUndefined as usize] = op_lda_undefined;
    t[Op::LdaNull as usize] = op_lda_null;
    t[Op::LdaTrue as usize] = op_lda_true;
    t[Op::LdaFalse as usize] = op_lda_false;
    t[Op::Mov as usize] = op_mov;
    t[Op::ModSmi as usize] = op_mod_smi;
    t[Op::BitAndSmi as usize] = op_bit_and_smi;
    t[Op::BitOrSmi as usize] = op_bit_or_smi;
    t[Op::TestLessThan as usize] = op_test_less_than;
    t[Op::TestEqual as usize] = op_test_equal;
    t[Op::TestEqualSmi as usize] = op_test_equal_smi;
    t[Op::JumpIfTrue as usize] = op_jump_if_true;
    t[Op::JumpIfFalse as usize] = op_jump_if_false;
    t[Op::JumpIfToBooleanTrue as usize] = op_jump_if_to_boolean_true;
    t[Op::JumpIfToBooleanFalse as usize] = op_jump_if_to_boolean_false;
    t[Op::LdaGlobal as usize] = op_lda_global;
    t[Op::CreateArguments as usize] = op_create_arguments;
    t[Op::CallApplyArguments as usize] = op_call_apply_arguments;
    t[Op::CompileLazy as usize] = op_compile_lazy;
    t[Op::TestInstanceOf as usize] = op_test_instance_of;
    t[Op::TestIn as usize] = op_test_in;
    t[Op::ForInHas as usize] = op_for_in_has;
    t[Op::DeleteProperty as usize] = op_delete_property;
    t[Op::DeleteGlobal as usize] = op_delete_global;
    t[Op::InitGlobal as usize] = op_init_global;
    t[Op::CreateGlobalFunctionBinding as usize] = op_create_global_function_binding;
    t[Op::CreateGlobalVarBinding as usize] = op_create_global_var_binding;
    t[Op::ResolveGlobal as usize] = op_resolve_global;
    t[Op::StaGlobalResolved as usize] = op_sta_global_resolved;
    t[Op::StaGlobalAssign as usize] = op_sta_global_assign;
    t[Op::LdaCallee as usize] = op_lda_callee;
    t[Op::DefineAccessor as usize] = op_define_accessor;
    t[Op::CreateRegExp as usize] = op_create_regexp;
    t[Op::Intrinsic as usize] = op_intrinsic;
    t[Op::IteratorOpen as usize] = op_iterator_open;
    t[Op::IteratorNext as usize] = op_iterator_next;
    t[Op::LdaHole as usize] = op_lda_hole;
    t[Op::CheckHole as usize] = op_check_hole;
    t[Op::CloseUpvalue as usize] = op_close_upvalue;
    t[Op::LdaNewTarget as usize] = op_lda_new_target;
    t[Op::SuperConstructor as usize] = op_super_constructor;
    t[Op::InitialYield as usize] = op_initial_yield;
    t[Op::AsyncStart as usize] = op_async_start;
    t[Op::CreateMappedArguments as usize] = op_create_mapped_arguments;
    t[Op::Yield as usize] = op_yield;
    t[Op::CreateRest as usize] = op_create_rest;
    t[Op::StaGlobal as usize] = op_sta_global;
    t[Op::GetNamed as usize] = op_get_named;
    t[Op::SetNamed as usize] = op_set_named;
    t[Op::GetKeyed as usize] = op_get_keyed;
    t[Op::SetKeyed as usize] = op_set_keyed;
    t[Op::CreateClosure as usize] = op_create_closure;
    t[Op::CreateArray as usize] = op_create_array;
    t[Op::PushLiteral as usize] = op_push_literal;
    t[Op::LdaConstant as usize] = op_lda_constant;
    t[Op::CreateObject as usize] = op_create_object;
    t[Op::ForInKeys as usize] = op_for_in_keys;
    t[Op::Call as usize] = op_call;
    t[Op::CallUndefined as usize] = op_call_undefined;
    t[Op::Construct as usize] = op_construct;
    t[Op::TailCall as usize] = op_tail_call;
    t[Op::TailCallUndefined as usize] = op_tail_call_undefined;
    t[Op::TestLessThanJumpIfTrue as usize] = op_test_less_than_jump_if_true;
    t[Op::TestEqualJumpIfTrue as usize] = op_test_equal_jump_if_true;
    t[Op::TestEqualSmiJumpIfTrue as usize] = op_test_equal_smi_jump_if_true;
    t[Op::TestLessThanJumpIfFalse as usize] = op_test_less_than_jump_if_false;
    t[Op::TestEqualJumpIfFalse as usize] = op_test_equal_jump_if_false;
    t[Op::TestEqualSmiJumpIfFalse as usize] = op_test_equal_smi_jump_if_false;
    t[Op::Sub as usize] = op_sub;
    t[Op::SubSmi as usize] = op_sub_smi;
    t[Op::Mul as usize] = op_mul;
    t[Op::MulSmi as usize] = op_mul_smi;
    t[Op::Div as usize] = op_div;
    t[Op::DivSmi as usize] = op_div_smi;
    t[Op::ShiftLeftSmi as usize] = op_shl_smi;
    t[Op::ShiftRightSmi as usize] = op_sar_smi;
    t[Op::ShiftRightLogicalSmi as usize] = op_shr_smi;
    t[Op::TestGreaterThan as usize] = op_test_gt;
    t[Op::TestLessThanOrEqual as usize] = op_test_le;
    t[Op::TestGreaterThanOrEqual as usize] = op_test_ge;
    t[Op::TestStrictEqual as usize] = op_test_strict_equal;
    t[Op::TestUndefined as usize] = op_test_undefined;
    t[Op::TestNull as usize] = op_test_null;
    t[Op::TestNullish as usize] = op_test_nullish;
    t[Op::JumpIfLessEqual as usize] = op_jle;
    t[Op::JumpIfGreater as usize] = op_jgt;
    t[Op::JumpIfGreaterEqual as usize] = op_jge;
    t[Op::JumpIfLessEqualSmi as usize] = op_jle_smi;
    t[Op::JumpIfGreaterSmi as usize] = op_jgt_smi;
    t[Op::JumpIfGreaterEqualSmi as usize] = op_jge_smi;
    t[Op::JumpIfLessEqualLoop as usize] = op_jle_loop;
    t[Op::JumpIfGreaterLoop as usize] = op_jgt_loop;
    t[Op::JumpIfGreaterEqualLoop as usize] = op_jge_loop;
    t[Op::JumpIfLessEqualSmiLoop as usize] = op_jle_smi_loop;
    t[Op::JumpIfGreaterSmiLoop as usize] = op_jgt_smi_loop;
    t[Op::JumpIfGreaterEqualSmiLoop as usize] = op_jge_smi_loop;
    t[Op::JumpIfStrictEqualSmi as usize] = op_jump_if_strict_equal_smi;
    t[Op::TestGreaterThanJumpIfTrue as usize] = op_test_gt_jt;
    t[Op::TestGreaterThanJumpIfFalse as usize] = op_test_gt_jf;
    t[Op::TestLessThanOrEqualJumpIfTrue as usize] = op_test_le_jt;
    t[Op::TestLessThanOrEqualJumpIfFalse as usize] = op_test_le_jf;
    t[Op::TestGreaterThanOrEqualJumpIfTrue as usize] = op_test_ge_jt;
    t[Op::TestGreaterThanOrEqualJumpIfFalse as usize] = op_test_ge_jf;
    t[Op::TestStrictEqualJumpIfTrue as usize] = op_test_strict_equal_jt;
    t[Op::TestStrictEqualJumpIfFalse as usize] = op_test_strict_equal_jf;
    t[Op::TestUndefinedJumpIfTrue as usize] = op_test_undefined_jt;
    t[Op::TestUndefinedJumpIfFalse as usize] = op_test_undefined_jf;
    t[Op::TestNullJumpIfTrue as usize] = op_test_null_jt;
    t[Op::TestNullJumpIfFalse as usize] = op_test_null_jf;
    t[Op::TestNullishJumpIfTrue as usize] = op_test_nullish_jt;
    t[Op::TestNullishJumpIfFalse as usize] = op_test_nullish_jf;
    Table(t)
};

static TABLE_I32: Table = {
    let mut t: [Handler; 256] = [i32_to_any; 256];
    t[Op::Nop as usize] = i32_nop;
    t[Op::LdaSmi as usize] = op_lda_smi;
    t[Op::Ldar as usize] = op_ldar;
    t[Op::LdarIncStar as usize] = op_ldar_inc_star;
    t[Op::PostIncStar as usize] = op_post_inc_star;
    t[Op::PostDecStar as usize] = op_post_dec_star;
    t[Op::PostIncLdar as usize] = op_post_inc_ldar;
    t[Op::PostDecLdar as usize] = op_post_dec_ldar;
    t[Op::LdarIncStarLdar as usize] = op_ldar_inc_star_ldar;
    t[Op::LdarDecStarLdar as usize] = op_ldar_dec_star_ldar;
    t[Op::LdarDecStar as usize] = op_ldar_dec_star;
    t[Op::Star as usize] = i32_star;
    t[Op::StarLdar as usize] = i32_star_ldar;
    t[Op::StarLdarIncStar as usize] = i32_star_ldar_inc_star;
    t[Op::GetNamedStar as usize] = op_get_named_star;
    t[Op::GetNamedStarGetNamed as usize] = op_get_named_star_get_named;
    t[Op::StarGetNamed as usize] = i32_star_get_named;
    t[Op::StarGetNamedStar as usize] = i32_star_get_named_star;
    t[Op::StarLdarDecStar as usize] = i32_star_ldar_dec_star;
    t[Op::AddStar as usize] = i32_add_star;
    t[Op::SubStar as usize] = i32_sub_star;
    t[Op::MulStar as usize] = i32_mul_star;
    t[Op::BitOrSmiStar as usize] = i32_bit_or_smi_star;
    t[Op::ShiftRightSmiStar as usize] = i32_sar_smi_star;
    t[Op::GetKeyedStar as usize] = i32_get_keyed_star;
    t[Op::LdaGlobalStar as usize] = op_lda_global_star;
    t[Op::LdaUpvalueStar as usize] = op_lda_upvalue_star;
    t[Op::StarLdaUpvalue as usize] = i32_star_lda_upvalue;
    t[Op::StarLdaGlobal as usize] = i32_star_lda_global;
    t[Op::StarLdaSmi as usize] = i32_star_lda_smi;
    t[Op::StarMov as usize] = i32_star_mov;
    t[Op::StarCall as usize] = i32_star_call;
    t[Op::LdarGetKeyed as usize] = op_ldar_get_keyed;
    t[Op::LdarSetNamed as usize] = op_ldar_set_named;
    t[Op::LdarAdd as usize] = op_ldar_add;
    t[Op::LdarMul as usize] = op_ldar_mul;
    t[Op::LdarAddSmi as usize] = op_ldar_add_smi;
    t[Op::LdarShiftRightSmi as usize] = op_ldar_sar_smi;
    t[Op::LdarReturn as usize] = op_ldar_return;
    t[Op::LdaUndefinedReturn as usize] = op_lda_undefined_return;
    t[Op::Add as usize] = i32_add;
    t[Op::Inc as usize] = i32_inc;
    t[Op::Dec as usize] = i32_dec;
    t[Op::JumpIfLess as usize] = i32_jump_if_less;
    t[Op::Jump as usize] = i32_jump;
    t[Op::AddSmi as usize] = i32_add_smi;
    t[Op::JumpIfLessSmi as usize] = i32_jump_if_less_smi;
    t[Op::JumpLoop as usize] = i32_jump_loop;
    t[Op::JumpIfLessLoop as usize] = i32_jump_if_less_loop;
    t[Op::JumpIfLessSmiLoop as usize] = i32_jump_if_less_smi_loop;
    t[Op::Return as usize] = i32_return;
    // Handlers that ignore the incoming `acc` serve both states.
    t[Op::LdaUndefined as usize] = op_lda_undefined;
    t[Op::LdaNull as usize] = op_lda_null;
    t[Op::LdaTrue as usize] = op_lda_true;
    t[Op::LdaFalse as usize] = op_lda_false;
    t[Op::LdaGlobal as usize] = op_lda_global;
    t[Op::GetNamed as usize] = op_get_named;
    t[Op::CreateClosure as usize] = op_create_closure;
    t[Op::CreateArray as usize] = op_create_array;
    t[Op::LdaConstant as usize] = op_lda_constant;
    t[Op::CreateObject as usize] = op_create_object;
    t[Op::Call as usize] = op_call;
    t[Op::CallUndefined as usize] = op_call_undefined;
    t[Op::Construct as usize] = op_construct;
    t[Op::CallApplyArguments as usize] = op_call_apply_arguments;
    t[Op::CompileLazy as usize] = op_compile_lazy;
    t[Op::Mov as usize] = i32_mov;
    t[Op::ModSmi as usize] = i32_mod_smi;
    t[Op::BitAndSmi as usize] = i32_bit_and_smi;
    t[Op::BitOrSmi as usize] = i32_bit_or_smi;
    t[Op::TestLessThan as usize] = i32_test_less_than;
    t[Op::TestEqualSmi as usize] = i32_test_equal_smi;
    t[Op::JumpIfToBooleanTrue as usize] = i32_jump_if_to_boolean_true;
    t[Op::JumpIfToBooleanFalse as usize] = i32_jump_if_to_boolean_false;
    t[Op::GetKeyed as usize] = i32_get_keyed;
    t[Op::SetNamed as usize] = i32_set_named;
    t[Op::TestLessThanJumpIfTrue as usize] = i32_test_less_than_jump_if_true;
    t[Op::TestEqualSmiJumpIfTrue as usize] = i32_test_equal_smi_jump_if_true;
    t[Op::TestLessThanJumpIfFalse as usize] = i32_test_less_than_jump_if_false;
    t[Op::TestEqualSmiJumpIfFalse as usize] = i32_test_equal_smi_jump_if_false;
    t[Op::Sub as usize] = i32_sub;
    t[Op::SubSmi as usize] = i32_sub_smi;
    t[Op::Mul as usize] = i32_mul;
    t[Op::MulSmi as usize] = i32_mul_smi;
    t[Op::Div as usize] = i32_div;
    t[Op::DivSmi as usize] = i32_div_smi;
    t[Op::ShiftLeftSmi as usize] = i32_shl_smi;
    t[Op::ShiftRightSmi as usize] = i32_sar_smi;
    t[Op::ShiftRightLogicalSmi as usize] = i32_shr_smi;
    t[Op::TestGreaterThan as usize] = i32_test_gt;
    t[Op::TestLessThanOrEqual as usize] = i32_test_le;
    t[Op::TestGreaterThanOrEqual as usize] = i32_test_ge;
    t[Op::TestUndefined as usize] = i32_test_undefined;
    t[Op::TestNull as usize] = i32_test_null;
    t[Op::TestNullish as usize] = i32_test_nullish;
    t[Op::JumpIfLessEqual as usize] = i32_jle;
    t[Op::JumpIfGreater as usize] = i32_jgt;
    t[Op::JumpIfGreaterEqual as usize] = i32_jge;
    t[Op::JumpIfLessEqualSmi as usize] = i32_jle_smi;
    t[Op::JumpIfGreaterSmi as usize] = i32_jgt_smi;
    t[Op::JumpIfGreaterEqualSmi as usize] = i32_jge_smi;
    t[Op::JumpIfLessEqualLoop as usize] = i32_jle_loop;
    t[Op::JumpIfGreaterLoop as usize] = i32_jgt_loop;
    t[Op::JumpIfGreaterEqualLoop as usize] = i32_jge_loop;
    t[Op::JumpIfLessEqualSmiLoop as usize] = i32_jle_smi_loop;
    t[Op::JumpIfGreaterSmiLoop as usize] = i32_jgt_smi_loop;
    t[Op::JumpIfGreaterEqualSmiLoop as usize] = i32_jge_smi_loop;
    t[Op::JumpIfStrictEqualSmi as usize] = i32_jump_if_strict_equal_smi;
    t[Op::TestGreaterThanJumpIfTrue as usize] = i32_test_gt_jt;
    t[Op::TestGreaterThanJumpIfFalse as usize] = i32_test_gt_jf;
    t[Op::TestLessThanOrEqualJumpIfTrue as usize] = i32_test_le_jt;
    t[Op::TestLessThanOrEqualJumpIfFalse as usize] = i32_test_le_jf;
    t[Op::TestGreaterThanOrEqualJumpIfTrue as usize] = i32_test_ge_jt;
    t[Op::TestGreaterThanOrEqualJumpIfFalse as usize] = i32_test_ge_jf;
    t[Op::TestUndefinedJumpIfTrue as usize] = i32_test_undefined_jt;
    t[Op::TestUndefinedJumpIfFalse as usize] = i32_test_undefined_jf;
    t[Op::TestNullJumpIfTrue as usize] = i32_test_null_jt;
    t[Op::TestNullJumpIfFalse as usize] = i32_test_null_jf;
    t[Op::TestNullishJumpIfTrue as usize] = i32_test_nullish_jt;
    t[Op::TestNullishJumpIfFalse as usize] = i32_test_nullish_jf;
    Table(t)
};

/// Leave the interpreter to tier up at `target` (a loop header) with `acc`
/// (boxed): record both in the frame header and return the `EMPTY` marker,
/// which no bytecode function returns.
#[cold]
#[inline(never)]
fn osr_exit(regs: *mut Value, target: *const u8, acc: Value) -> Value {
    unsafe {
        *regs.sub(OSR_PC) = Value::from_bits(target as u64);
        *regs.sub(OSR_ACC) = acc;
        // A VM frame: tell `run_script` which one.
        let vm = frame_vm(regs);
        if !vm.is_null() {
            (*vm).osr_regs = regs;
        }
    }
    Value::EMPTY
}

/// Frame header slots, in front of the register file (see the module
/// docs). `regs[-BUDGET]` is the back-edge budget (an `i64`);
/// `regs[-OSR_PC]` and `regs[-OSR_ACC]` hold the target and accumulator
/// when the interpreter leaves to tier up.
const BUDGET: usize = 1;
const OSR_PC: usize = 2;
const OSR_ACC: usize = 3;
const CODE: usize = 4;
const ICS: usize = 5;
const VM: usize = 6;
const RET_PC: usize = 7;
const CALLER: usize = 8;
pub(crate) const FLAGS: usize = 9;
/// The function object called (for its upvalues; set by the interpreter's
/// calls, not by compiled code, which runs no function that has any).
const FUNC: usize = 10;
pub const HEADER: usize = 10;

/// `regs[-FLAGS]` of a frame entered by `Construct`.
pub(crate) const CONSTRUCT: u64 = 1;
/// `regs[-FLAGS]` of a frame whose registers open upvalues point to: its
/// return (or an unwind past it) closes them.
const CAPTURED: u64 = 2;
const TERMINATION_CLEANUP: u64 = 8;
/// `regs[-FLAGS]` of a frame a tail call reused for a callee that finds its
/// arguments through its frame's header (`Code::frame_args`): they are its
/// parameters' registers as the frame starts, their count in the bits from
/// [`TAILED_ARGC`] on (see `frame_args`).
const TAILED: u64 = 4;
const TAILED_ARGC: u32 = 8;

/// A pointer kept in a frame header slot.
#[inline(always)]
unsafe fn header<T>(regs: *mut Value, slot: usize) -> *mut T {
    unsafe { (*regs.sub(slot)).to_bits() as *mut T }
}

#[inline(always)]
unsafe fn set_header<T>(regs: *mut Value, slot: usize, p: *const T) {
    unsafe { *regs.sub(slot) = Value::from_bits(p as u64) }
}

/// A new frame's tier-up slots, written only when it leaves to tier up:
/// otherwise what an earlier frame left at their addresses, which the
/// collector, marking the VM stack word by word, took for live (a removed
/// Splay node there, never overwritten without the JIT, kept every node
/// removed since through their links: 1.85 GB).
#[inline(always)]
unsafe fn clear_osr(regs: *mut Value) {
    unsafe {
        *regs.sub(OSR_PC) = Value::from_bits(0);
        *regs.sub(OSR_ACC) = Value::from_bits(0);
    }
}

#[inline(always)]
unsafe fn frame_vm(regs: *mut Value) -> *mut Vm {
    unsafe { header(regs, VM) }
}

#[inline(always)]
unsafe fn frame_code(regs: *mut Value) -> *const Code {
    unsafe { header(regs, CODE) }
}

/// The inline-cache slot named by the `u32` operand at `pc + off`: its
/// way 0, the others following.
#[inline(always)]
unsafe fn ic_at(regs: *mut Value, pc: *const u8, off: usize) -> *mut Ic {
    unsafe { header::<Ic>(regs, ICS).add(index_at(pc, off) as usize * IC_WAYS) }
}

/// What [`call_function`] says when it can't call a bytecode function: no
/// frame top recorded (compiled code's runtime calls, see [`with_top_acc`]).
/// Or a native that writes, in a conversion that may be redone
/// (`Vm::conv_replays`).
pub(crate) const NO_TOP: &str = "calling a function from here (compiled code)";

/// Whether `f` is a native a conversion may run and then run again, when
/// it is redone (see [`to_primitive_hint`]): one that only reads.
#[inline(always)]
fn replays(f: Value) -> bool {
    let o = unsafe { crate::object::Obj::from_ptr(as_object(f)) };
    o.class() == Class::Native && o.code().live().reads_only
}

/// Whether `native` only reads: one of the built-ins' `toString` and
/// `valueOf` methods (what they call checked again, see [`replays`]), or
/// an accessor's getter (see `Vm::native_code`).
pub(crate) fn reads_only(native: crate::vm::NativeFn) -> bool {
    use crate::{builtins as b, vm::NativeFn};
    [
        b::object_to_string as NativeFn,
        b::object_value_of,
        b::function_to_string,
        b::boolean_to_string,
        b::boolean_value_of,
        b::number_value_of,
        crate::vm::number_to_string_method,
        b::string_to_string,
        b::error_to_string,
        b::regexp_to_string,
        b::regexp_get::<0>,
        crate::array::array_to_string,
        crate::array::array_join,
        crate::typed::typed_join,
        crate::date::to_string,
        crate::date::date_get_time,
        crate::date::date_to_primitive,
        crate::symbol::symbol_to_string,
        crate::symbol::symbol_value_of,
        crate::bigint::bigint_to_string,
        crate::bigint::bigint_value_of,
    ]
    .iter()
    .any(|&g| g as usize == native as usize)
}

/// Whether `e` is [`call_function`]'s error for a call it couldn't make
/// without a frame top: before the function ran, so the operation can be
/// redone where it can (`Vm::conv_redo`).
fn is_no_top(vm: &Vm, e: &Error) -> bool {
    vm.native_top.is_null() && e.0.strip_prefix("unsupported: ") == Some(NO_TOP)
}

/// Record the object a call at `pc` calls in its inline cache, as the fast
/// paths do for bytecode functions: a cache left empty then means the call
/// never ran (the JIT leaves such calls to the interpreter).
#[inline(always)]
/// Call `f` with `this` and `args` from the runtime (a native, a getter or
/// a setter): a native directly; a bytecode function in a new frame at the
/// VM stack's free top, which the runtime code that may get here records
/// (`Vm::native_top`, see [`with_top_acc`]), run to completion.
pub(crate) fn call_function(vm: &mut Vm, f: Value, this: Value, args: &[Value]) -> crate::vm::Result<Value> {
    // A conversion of the operation calling threw, its error not taken
    // yet: thrown, the call not made. Every getter, setter, trap and
    // callback the runtime calls comes here, so none runs after an
    // abrupt conversion its operation would have stopped at (the spec's
    // `?`), whatever the operation checks itself. (Not when the operation
    // is to be redone, whose conversions run again: see `Vm::conv_redo`.)
    if vm.conv_failed() && !vm.conv_redo {
        return Err(vm.take_conv_error());
    }
    if !crate::props::is_callable(f) {
        return Err(Error::type_error(format!("{} is not a function", crate::vm::shown(f))));
    }
    with_args_on_stack(vm, args, |vm, args| call_function_on(vm, f, this, args))
}

/// Whether `args` lie in the VM stack.
fn on_vm_stack(vm: &Vm, args: &[Value]) -> bool {
    let a = args.as_ptr() as usize;
    (vm.stack.as_ptr() as usize..vm.stack_end as usize).contains(&a)
}

/// Run `f` with `args` where a collection finds them as roots and could
/// update them, the VM stack: copied to its free top (`Vm::native_top`,
/// moved past them meanwhile, so what `f` calls goes above) unless they
/// are there already. A native reads its arguments again after calling into
/// JS (`map` its callback), and a function's `arguments` and rest are made
/// from them after its entry's safepoint (`Vm::pending_args`): from a Rust
/// `Vec` (`apply`'s list, a bound function's), they would be copies no
/// collection updates. Without a free top (compiled code's runtime calls),
/// as they are, in a handle scope: held in its handles (a cell only `args`
/// refers to, the pattern string `builtins::delegate` makes, stays alive)
/// and no cell moving meanwhile (`Vm::unmovable`). No safepoint comes
/// before the copy.
#[inline(always)]
pub(crate) fn with_args_on_stack(
    vm: &mut Vm,
    args: &[Value],
    f: impl FnOnce(&mut Vm, &[Value]) -> crate::vm::Result<Value>,
) -> crate::vm::Result<Value> {
    let top = vm.native_top;
    if args.is_empty() || on_vm_stack(vm, args) {
        return f(vm, args);
    }
    if top.is_null() {
        return vm.handle_scope(|vm| {
            vm.handles.extend_from_slice(args);
            f(vm, args)
        });
    }
    unsafe {
        let n = args.len();
        if !fits(top, n + HEADER, vm.stack_end) {
            return Err(Error::range_error("Maximum call stack size exceeded"));
        }
        #[expect(clippy::disallowed_methods, reason = "the VM stack: only this thread reads it")]
        std::ptr::copy_nonoverlapping(args.as_ptr(), top, n);
        vm.native_top = top.add(n);
        let r = f(vm, std::slice::from_raw_parts(top, n));
        vm.native_top = top;
        // (Not left for the VM stack's scan to keep alive.)
        #[expect(clippy::disallowed_methods, reason = "the VM stack: only this thread reads it")]
        std::slice::from_raw_parts_mut(top, n).fill(Value::UNDEFINED);
        r
    }
}

/// [`call_function`], `f` a function, `args` on the VM stack (or no cell
/// moving).
#[inline(always)]
fn call_function_on(vm: &mut Vm, f: Value, this: Value, args: &[Value]) -> crate::vm::Result<Value> {
    unsafe {
        if Obj::of(f).class() == Class::Native {
            if vm.conv_replays && !replays(f) {
                // (Recognized as such only there: see `is_no_top`.)
                debug_assert!(vm.native_top.is_null());
                return Err(Error::unsupported(NO_TOP));
            }
            // (`f` and `this`, maybe a Rust caller's only, rooted while it
            // runs: no frame holds them.)
            // SAFETY: given by `with_args_on_stack`: in the VM stack, or in
            // `vm.handles` with no cell moving.
            let a = crate::brand::Args::rooted(args);
            let r = vm.rooted(&[f, this], |vm| {
                if vm.running() { vm.call_own(f, this, a) } else { vm.call_other(f, this, args) }
            });
            // (Its conversion's exception thrown to its caller, a native
            // maybe: not left for it to go on. The interpreter's calls
            // check after `call_other` themselves.)
            if vm.conv_failed() {
                return Err(vm.take_conv_error());
            }
            return r;
        }
        if Obj::of(f).class() == Class::Host {
            if vm.native_top.is_null() {
                return Err(Error::unsupported(NO_TOP));
            }
            let a = crate::brand::Args::rooted(args);
            let r = vm.rooted(&[f, this], |vm| {
                if vm.running() { vm.call_own(f, this, a) } else { vm.call_other(f, this, args) }
            });
            if vm.conv_failed() {
                return Err(vm.take_conv_error());
            }
            return r;
        }
        let top = vm.native_top;
        if top.is_null() {
            return Err(Error::unsupported(NO_TOP));
        }
        let fo = as_object(f);
        let callee = (*fo).code.get();
        let n = callee.live().nregs as usize;
        // (Past the compiled calls' limit, the callee is interpreted: its
        // calls take no native stack.)
        if !fits(top, HEADER + n, vm.stack_end) || native_stack_exhausted(vm) {
            return Err(Error::range_error("Maximum call stack size exceeded"));
        }
        let new = top.add(HEADER);
        write_frame_header(vm, new, callee, std::ptr::null(), maker(vm), 0);
        set_header(new, FUNC, fo);
        *new = if callee.live().strict { this } else { sloppy_this(vm, this, callee.live().realm) };
        let k = args.len().min(callee.live().nparams as usize);
        for i in 0..k {
            *new.add(1 + i) = args[i];
        }
        for i in 1 + k..n {
            *new.add(i) = Value::UNDEFINED;
        }
        // (After the frame is written: `f` and `this` are its roots.)
        vm.safepoint(top);
        // (Roots while the callee runs; an outer call's again after.)
        let outer = std::mem::replace(&mut vm.pending_args, (args.as_ptr(), args.len()));
        let saved = vm.native_top;
        vm.native_top = std::ptr::null_mut();
        let v = run_new_frame(vm, callee, new, 0);
        vm.native_top = saved;
        vm.pending_args = outer;
        if v == Value::EMPTY {
            return Err(vm.error.take().unwrap_or_else(|| Error::unsupported("a call from the runtime")));
        }
        Ok(v)
    }
}

/// Run the script `code` (`eval`'s, `Function`'s) in a new frame at the VM
/// stack's free top (as [`call_function`]), `this` the global object.
/// Whether `n` values from `p`, in the VM stack, end by `end`: compared as
/// addresses, so that no pointer past the stack's allocation is formed
/// to find out (`ptr::add` past it is undefined behavior, which an
/// oversized frame's end would be, before the `RangeError`).
#[inline(always)]
pub(crate) fn fits(p: *const Value, n: usize, end: *const Value) -> bool {
    (end as usize).saturating_sub(p as usize) / std::mem::size_of::<Value>() >= n
}

pub(crate) fn run_script_at(vm: &mut Vm, code: *const Code) -> crate::vm::Result<Value> {
    let g = vm.global_this();
    run_script_with(vm, code, g, false, std::ptr::null_mut())
}

/// [`run_script_at`] with `this` (direct `eval`'s caller's); `again`: the
/// code is kept to run again (a direct `eval`'s, cached), its caches too;
/// `func` the frame's function, whose upvalues are the code's (a direct
/// `eval`'s site's bindings function: see `intrinsics::direct_eval_bound`),
/// or null.
pub(crate) fn run_script_with(
    vm: &mut Vm,
    code: *const Code,
    this: Value,
    again: bool,
    func: *mut Object,
) -> crate::vm::Result<Value> {
    unsafe {
        let top = vm.native_top;
        if top.is_null() {
            return Err(Error::unsupported("eval from here (compiled code)"));
        }
        let n = code.live().nregs as usize;
        if !fits(top, HEADER + n, vm.stack_end) || native_stack_low(vm) {
            return Err(Error::range_error("Maximum call stack size exceeded"));
        }
        let new = top.add(HEADER);
        write_frame_header(vm, new, code, std::ptr::null(), maker(vm), 0);
        set_header(new, FUNC, func);
        *new = this;
        for i in 1..n {
            *new.add(i) = Value::UNDEFINED;
        }
        let saved = vm.native_top;
        vm.native_top = std::ptr::null_mut();
        let v = drive(vm, code.live().bytecode.as_ptr(), Value::UNDEFINED, new);
        vm.native_top = saved;
        // It has run, for good: its caches go (see `Code::release`).
        if !again {
            vm.forget_megamorphic(std::iter::once(code.live()));
            code.live().release(&mut vm.heap);
        }
        if v == Value::EMPTY {
            return Err(vm.error.take().unwrap_or_else(|| Error::unsupported("eval")));
        }
        Ok(v)
    }
}

/// The accumulator as [`with_top_acc`] keeps it, in the VM stack's slot
/// past the frame: read it there ([`Acc::get`]) after any call that may
/// collect, not a copy taken before, which a collection moving its cell
/// leaves stale (#373's review, of precise roots with
/// evacuation).
#[derive(Clone, Copy)]
struct Acc(*mut Value);

impl Acc {
    /// The accumulator now, where a collection may have moved it.
    #[inline(always)]
    unsafe fn get(self) -> Value {
        unsafe { *self.0 }
    }
}

/// Run `f` with `Vm::native_top` at the free VM stack above the frame
/// `regs`, what it calls through [`call_function`] going there, and the
/// interpreter's `acc` kept on the VM stack meanwhile (a root of the
/// collections it may reach, not in a Rust local only).
#[inline(always)]
unsafe fn with_top_acc<T>(regs: *mut Value, acc: Value, f: impl FnOnce(&mut Vm, Acc) -> T) -> T {
    unsafe {
        let vm = &mut *frame_vm(regs);
        let saved = vm.native_top;
        // (None at a handler's: the run's, `Vm::run_js`, see
        // `active_frame_of`.)
        debug_assert!(vm.interp_top.is_null());
        let top = regs.add((*frame_code(regs)).nregs as usize);
        // (In the stack: a frame ends by `stack_end`, the slot past it
        // spare, `vm::STACK_SPARE`.)
        debug_assert!((top as usize) < vm.stack_limit());
        *top = acc;
        vm.native_top = top.add(1);
        vm.interp_top = regs;
        vm.safepoint(vm.native_top);
        let r = f(vm, Acc(top));
        let vm = &mut *frame_vm(regs);
        *top = Value::UNDEFINED;
        (vm.native_top, vm.interp_top) = (saved, std::ptr::null_mut());
        r
    }
}

/// A new closure of `callee`, which captures registers of frame `regs`
/// (compiled code's `CreateClosure`, which knows `callee`; the frame's
/// header may not have its code, but has its function if that has
/// upvalues). The frame is marked to close them when it ends.
///
/// # Safety
/// `regs` must be a frame with `FLAGS` and (if `callee` takes upvalues of
/// the frame's function) `FUNC` in its header.
pub(crate) unsafe fn create_closure_of(regs: *mut Value, callee: *const Code) -> Value {
    unsafe {
        let vm = &mut *current_vm();
        vm.safepoint(regs);
        *regs.sub(FLAGS) = Value::from_bits((*regs.sub(FLAGS)).to_bits() | CAPTURED);
        let current: *const crate::object::Object = header(regs, FUNC);
        vm.closure_of(callee, regs, current.cast_mut())
    }
}

/// Frame `regs`' `CAPTURED` flag (to keep when its header is written
/// again: see `jit::direct_exit`).
///
/// # Safety
/// `regs` must be a frame whose `FLAGS` is written.
pub(crate) unsafe fn captured_flag(regs: *mut Value) -> u64 {
    unsafe { (*regs.sub(FLAGS)).to_bits() & CAPTURED }
}

/// Close the open upvalues of frame `regs`' registers if it made any
/// (its `Return` does it in the interpreter; compiled code's, through the
/// runtime).
///
/// # Safety
/// `regs` must be a frame with its header.
pub(crate) unsafe fn close_frame_upvalues(vm: &mut Vm, regs: *mut Value) {
    unsafe {
        if (*regs.sub(FLAGS)).to_bits() & CAPTURED != 0 {
            vm.close_upvalues(regs);
        }
    }
}

/// The arguments frame `regs` was called with, extra ones included (its
/// `arguments`): from the call instruction that made it, or for a frame
/// the runtime made (no call instruction), `Vm::pending_args`. `spread`
/// holds them when they are a list's (`f.apply(that, list)`).
///
/// # Safety
/// `regs` must be a frame on the VM stack whose caller (if a call
/// instruction made it) is still there, its registers as at the call.
/// Make `f` frame `regs`' function (its upvalues' owner).
///
/// # Safety
/// `regs` must be a frame.
pub(crate) unsafe fn set_frame_function(regs: *mut Value, f: *mut Object) {
    unsafe { set_header(regs, FUNC, f) }
}

/// The function frame `regs` runs (null if none recorded).
pub(crate) unsafe fn frame_callee(regs: *mut Value) -> *mut Object {
    unsafe { header(regs, FUNC) }
}

/// The innermost frame running function `f` (a bytecode function) among
/// the frames the interpreter's runtime call running now (`Vm::interp_top`)
/// was made from: for the legacy `f.caller` (`builtins::legacy_caller`). None if JS ran since the interpreter's
/// last runtime call began (compiled code's, whose frames have no complete
/// header: a direct call writes none, an inlined call has no frame), or if
/// the walk reaches a frame compiled code made before `f`'s.
///
/// Every frame the interpreter runs has its header written, `FUNC`
/// included (the function, or null for a script's). A frame the
/// interpreter called (`RET_PC` set) has its caller in `CALLER`, and one
/// the runtime made for a native (`RET_PC` null) the interpreter's frame
/// whose runtime call that native's is, or null (see [`maker`]): the
/// interpreter ran them too. So the walk reads only headers written, and
/// costs the calls nothing.
#[cold]
#[inline(never)]
pub(crate) fn active_frame_of(vm: &Vm, f: Obj) -> Option<*mut Value> {
    unsafe {
        let mut regs = vm.interp_top;
        // (Its runtime call's top is past its registers.)
        if regs.is_null() || vm.native_top <= regs.add((*frame_code(regs)).nregs as usize) {
            return None;
        }
        let code = f.code();
        loop {
            if header::<Object>(regs, FUNC) == f.ptr() && frame_code(regs) == code {
                return Some(regs);
            }
            regs = header(regs, CALLER);
            if regs.is_null() {
                return None;
            }
        }
    }
}

/// The function whose frame called frame `regs` (from
/// [`active_frame_of`]): the interpreter's call's, or for a frame a
/// native's call made (`f.call(…)`, `[].map(f)`), the frame calling that
/// native, as the engines do. None for a script's or an `eval`'s code, or
/// a frame compiled code called.
#[cold]
#[inline(never)]
pub(crate) fn calling_function(regs: *mut Value) -> Option<Obj> {
    unsafe {
        let caller: *mut Value = header(regs, CALLER);
        if caller.is_null() {
            return None;
        }
        let g: *mut Object = header(caller, FUNC);
        if g.is_null() {
            return None;
        }
        let g = Obj::from_ptr(g);
        // (An `eval`'s frame has the function whose bindings it reads.)
        (g.class() == Class::Function && g.code() == frame_code(caller)).then_some(g)
    }
}

/// What a new frame the runtime makes for a native, an `eval` or a
/// generator's resumption gets as its `CALLER` (its `RET_PC` null, which
/// is what `Return` and unwinding read): the interpreter's frame whose
/// runtime call makes it, if no JS ran since that call began, else null.
/// Read by [`active_frame_of`] only.
#[inline(always)]
pub(crate) fn maker(vm: &Vm) -> *mut Value {
    vm.interp_top
}

pub(crate) unsafe fn frame_args(vm: &mut Vm, regs: *mut Value, spread: &mut Vec<Value>) -> (*const Value, usize) {
    unsafe {
        // (Read before anything writes the parameters: see `tail_callee`.)
        let flags = (*regs.sub(FLAGS)).to_bits();
        if flags & TAILED != 0 {
            return (regs.add(1).cast_const(), (flags >> TAILED_ARGC) as usize);
        }
        forwarded_args(vm, regs, spread)
    }
}

/// [`frame_args`] of a frame that passes its arguments on
/// (`CallApplyArguments`), which a tail call never reuses (see
/// `tail_callee`): those of the caller's call, without `frame_args`'s
/// test (box2d's `apply(this, arguments)`: 0.25% more instructions).
pub(crate) unsafe fn forwarded_args(vm: &mut Vm, regs: *mut Value, spread: &mut Vec<Value>) -> (*const Value, usize) {
    unsafe {
        let ret: *const u8 = header(regs, RET_PC);
        let caller: *mut Value = header(regs, CALLER);
        if ret.is_null() || caller.is_null() {
            return vm.pending_args;
        }
        // (Every call instruction has `Call`'s size.)
        let call = ret.sub(Op::Call.size());
        let (f, w, n) = (*call.add(1) as usize, *call.add(2) as usize, *call.add(3) as usize);
        let (fv, this) = (*caller.add(f), *caller.add(w));
        match Op::from_u8(*call).map(Op::plain) {
            Some(Op::Call) if unwrap_call(vm, fv, this).is_some() => {
                (caller.add(w + 2).cast_const(), n.saturating_sub(1))
            }
            Some(Op::Call) if unwrap_apply(vm, fv, this).is_some() => {
                let list = if n < 2 { Value::UNDEFINED } else { *caller.add(w + 2) };
                *spread = crate::builtins::applied_list(list);
                (spread.as_ptr(), spread.len())
            }
            // The caller's own arguments, passed on.
            Some(Op::CallApplyArguments) if unwrap_apply(vm, fv, this).is_some() => forwarded_args(vm, caller, spread),
            Some(Op::Call | Op::CallApplyArguments) => (caller.add(w + 1).cast_const(), n),
            _ => (caller.add(w).cast_const(), n),
        }
    }
}

/// For a call of `f` with receiver `this`: if `f` is
/// `Function.prototype.apply` and `this` a bytecode function, `this`, which
/// is what the call calls.
pub(crate) unsafe fn unwrap_apply(vm: *const Vm, f: Value, this: Value) -> Option<Obj> {
    unsafe {
        let is = |v: Value, c: Class| v.is_cell() && Obj::of(v).class() == c;
        (is(f, Class::Native) && crate::object::object_value((*vm).function_apply_fn) == f && is(this, Class::Function))
            .then(|| Obj::from_ptr(as_object(this)))
    }
}

/// The `this` a bytecode function of realm `realm` gets for receiver
/// `this`: that realm's global object for `undefined` or `null`, a
/// wrapper object of that realm for another primitive (sloppy mode;
/// cloison has no strict mode).
///
/// The callee's realm, not the caller's: OrdinaryCallBindThis (10.2.1.2)
/// takes the global object and makes the wrapper in the callee's
/// (steps 3 and 5, both "calleeRealm"), and the difference shows. A
/// receiver the caller passes is passed on as it is, so a global object
/// handed to a function of another realm stays that global, where
/// substituting the callee's for every receiver equal to the caller's
/// global would lose it (`Reflect.apply(f, globalThis, [])` of another
/// realm's `f` returned the callee's global).
pub(crate) unsafe fn sloppy_this(vm: *mut Vm, this: Value, realm: u32) -> Value {
    if crate::props::is_object(this) {
        return this;
    }
    unsafe { box_this(vm, this, realm) }
}

/// The global object a sloppy bytecode function of realm `realm` gets
/// for an `undefined` receiver, which its call passes without making a
/// value of it ([`sloppy_this`]'s case, inline): its own realm's, the one
/// running but for a call into another realm.
///
/// (One comparison in the call's path: `realm::NONE`, code that runs in
/// its caller's realm, takes the cold one, which enters no realm for it
/// and reads the same global object.)
#[inline(always)]
pub(crate) unsafe fn sloppy_global(vm: *mut Vm, realm: u32) -> Value {
    unsafe {
        if realm == (*vm).realm {
            return (*vm).global_this();
        }
        box_this(vm, Value::UNDEFINED, realm)
    }
}

#[cold]
#[inline(never)]
// (The interpreter: its values live in the VM stack, which the collector
// scans; it allocates directly.)
#[allow(clippy::disallowed_methods)]
unsafe fn box_this(vm: *mut Vm, this: Value, realm: u32) -> Value {
    unsafe {
        // (Nothing to enter and nothing to put back with one realm, where
        // `realm` is the one running or `realm::NONE`.)
        let old = crate::realm::enter(&mut *vm, realm);
        let v =
            if this == Value::UNDEFINED || this == Value::NULL { (*vm).global_this() } else { (*vm).new_wrapper(this) };
        crate::realm::enter(&mut *vm, old);
        v
    }
}

/// For a call of `f` with receiver `this`: if `f` is
/// `Function.prototype.call` and `this` a bytecode function, `this`, which
/// is what the call calls.
pub(crate) unsafe fn unwrap_call(vm: *const Vm, f: Value, this: Value) -> Option<Obj> {
    unsafe {
        let is = |v: Value, c: Class| v.is_cell() && Obj::of(v).class() == c;
        (is(f, Class::Native) && crate::object::object_value((*vm).function_call_fn) == f && is(this, Class::Function))
            .then(|| Obj::from_ptr(as_object(this)))
    }
}

/// Record that a call calls `f`: way 0's `holder` is the latest callee,
/// the other ways' the ones before it (distinct; the JIT inlines up to all
/// four). Only a change of callee costs more than a compare; another
/// closure of the same code (a function made anew at each call) just
/// replaces the one in way 0.
/// The cache is a Rust structure: a young `f` is logged for the next
/// minor collection (`Heap::note`).
#[inline(always)]
unsafe fn note_callee(regs: *mut Value, ic: *mut Ic, f: Obj) {
    unsafe {
        let old = (*ic).holder;
        if old != f.ptr() {
            if !old.is_null() && crate::object::Obj::from_ptr(old).code_or_null() != f.code_or_null() {
                keep_callee(ic, crate::object::Obj::from_ptr(old), f);
            }
            (*ic).holder = f.ptr();
            // A Rust structure: its slot is a root of the next minor
            // collection, logged once (an old callee replaced by a young
            // one; a closure made per call replaces a young one each time).
            let heap = &mut (*frame_vm(regs)).heap;
            if heap.is_young(object_value(f.ptr())) && (old.is_null() || !heap.is_young(object_value(old))) {
                heap.note_slot(&raw const (*ic).holder);
            }
        }
    }
}

/// `note_callee`'s slow path: keep `old` in ways 1-3, unless there, and
/// take `new` out of them (it goes to way 0).
#[inline(never)]
unsafe fn keep_callee(ic: *mut Ic, old: Obj, new: Obj) {
    unsafe {
        for k in 1..IC_WAYS {
            let w = &mut *ic.add(k);
            if w.holder == new.ptr() {
                w.holder = old.ptr();
                log_ways(ic);
                return;
            }
        }
        for k in 1..IC_WAYS {
            let w = &mut *ic.add(k);
            if w.holder.is_null() || w.holder == old.ptr() {
                w.holder = old.ptr();
                log_ways(ic);
                return;
            }
        }
        // Megamorphic: the oldest goes.
        #[expect(clippy::disallowed_methods, reason = "an inline cache's ways: Rust memory only this thread reads")]
        std::ptr::copy(ic.add(2), ic.add(1), IC_WAYS - 2);
        (*ic.add(IC_WAYS - 1)).holder = old.ptr();
        log_ways(ic);
    }
}

/// Ways 1-3 of call cache `ic` changed: log their slots for the next minor
/// collection (see `note_callee`).
#[cold]
unsafe fn log_ways(ic: *mut Ic) {
    unsafe {
        let heap = &mut (*current_vm()).heap;
        for k in 1..IC_WAYS {
            let h = (*ic.add(k)).holder;
            if !h.is_null() && heap.is_young(object_value(h)) {
                heap.note_slot(&raw const (*ic.add(k)).holder);
            }
        }
    }
}

unsafe fn record_callee(pc: *const u8, regs: *mut Value, tag: NumberTag) {
    unsafe {
        let f = *reg(pc, 1, regs);
        if is_cell(tag, f) {
            note_callee(regs, ic_at(regs, pc, 4), crate::object::Obj::from_ptr(as_object(f)));
        }
    }
}

/// Whether `f` is a leaf native (`Code::leaf`).
#[inline(always)]
unsafe fn is_leaf(tag: NumberTag, f: Value) -> bool {
    unsafe {
        is_cell(tag, f)
            && crate::object::Obj::from_ptr(as_object(f)).class() == Class::Native
            && (*crate::object::Obj::from_ptr(as_object(f)).code()).leaf
    }
}

/// A call of leaf native `f` (`is_leaf`) whose arguments let it run as
/// one, none a cell but strings (which leaf natives convert to numbers
/// running no JS and allocating no cell: `isNaN(s)`): its result, called
/// directly, without `Vm::call_other`'s entry (no frame top, safepoint or
/// held atoms: it runs no JS, interns nothing and can't fail). Else
/// `None`, for the general path.
#[inline(always)]
unsafe fn leaf_call(regs: *mut Value, f: Value, this: Value, args: *const Value, argc: usize) -> Option<Value> {
    unsafe {
        let o = as_object(f);
        let code = (*o).code.get();
        let args = std::slice::from_raw_parts(args, argc);
        if args.iter().any(|&a| a.is_cell() && !crate::vm::is_string(a)) {
            return None;
        }
        let vm = &mut *frame_vm(regs);
        if !vm.realms.is_empty() && crate::realm::of_function(Obj::from_ptr(o)) != vm.realm {
            return None;
        }
        vm.constructing = false;
        vm.callee = o;
        // SAFETY: the frame's registers, in the VM stack (and nothing
        // collects in a leaf native).
        code.live().native.unwrap()(vm, this, crate::brand::Args::rooted(args)).ok()
    }
}

/// Whether a keyed load cached for shape `c` reads the elements of an
/// object of shape `s` directly: `c`, or a shape of its family, which
/// differs in the elements' type only. (A cached shape may be a zombie,
/// still readable: see `Vm::sweep_shapes`.)
#[inline(always)]
fn elems_hit(s: *const Shape, c: *const Shape) -> bool {
    s == c || !c.is_null() && s.live().family == c.live().family
}

/// Push a frame for `callee`, whose caches are `ics`, past the caller's
/// registers: header, `this` (as it is: `enter!` boxes it for a sloppy
/// callee), the first `argc` values at `args` as parameters, the rest
/// `undefined`. Null if the VM stack is full.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
unsafe fn push_frame(
    regs: *mut Value,
    fo: Obj,
    callee: *const Code,
    ics: *const std::cell::UnsafeCell<[Ic; IC_WAYS]>,
    this: Value,
    args: *const Value,
    argc: usize,
    flags: u64,
    ret: *const u8,
) -> *mut Value {
    unsafe {
        let vm = frame_vm(regs);
        let at = (*frame_code(regs)).nregs as usize + HEADER;
        let n = callee.live().nregs as usize;
        if !fits(regs, at + n, (*vm).stack_end) {
            return std::ptr::null_mut();
        }
        let new = regs.add(at);
        *new.sub(BUDGET) = Value::from_bits(callee.live().loop_budget.get() as u64);
        clear_osr(new);
        set_header(new, CODE, callee);
        set_header(new, ICS, ics);
        set_header(new, VM, vm);
        set_header(new, RET_PC, ret);
        set_header(new, CALLER, regs);
        *new.sub(FLAGS) = Value::from_bits(flags);
        set_header(new, FUNC, fo.ptr());
        *new = this;
        // Scalar loops: counts are small, and vectorized ones would bloat
        // the handler with prologues and remainders.
        let k = argc.min(callee.live().nparams as usize);
        for i in 0..k {
            *new.add(1 + i) = *args.add(i);
            core::arch::asm!("", options(nomem, nostack, preserves_flags));
        }
        for i in 1 + k..n {
            *new.add(i) = Value::UNDEFINED;
            core::arch::asm!("", options(nomem, nostack, preserves_flags));
        }
        new
    }
}

/// The bytecode function `f` if a tail call of it with `argc` arguments
/// from frame `regs` may reuse the frame (see `op_tail_call`): its code
/// compiled (not a stub, whose `CompileLazy` doesn't know yet), its
/// caches made (as `enter_fast!` needs: the call made once), an ordinary
/// function, an arrow function or a method (a class constructor throws, a
/// generator's frame is its object's); and the frame not a `new` one's,
/// whose result `Return` makes from `this`. One that finds its arguments
/// through its frame's header (`Code::frame_args`) finds them in the
/// frame (`TAILED`) rather than in its caller's call: so they must all be
/// parameters, and it must not pass them on (`Code::forwards_args`, which
/// may be after a parameter's store; `arguments` and a rest parameter are
/// made in the prologue, before).
#[inline(always)]
unsafe fn tail_callee(tag: NumberTag, regs: *mut Value, f: Value, argc: usize) -> Option<Obj> {
    unsafe {
        if !is_cell(tag, f) {
            return None;
        }
        let fo = Obj::from_ptr(as_object(f));
        if fo.class() != Class::Function {
            return None;
        }
        let c = fo.code().live();
        // (A function of another realm: an ordinary call, whose entry
        // runs it in its realm, see `enter_compiled`.)
        let vm = &*frame_vm(regs);
        let ok = c.kind <= 1
            && (vm.realms.is_empty() || c.realm == vm.realm || c.realm == crate::realm::NONE)
            && (!c.frame_args || !c.forwards_args && argc <= c.nparams as usize)
            && c.lazy.is_none()
            && c.ics_if_made().is_some()
            && (*regs.sub(FLAGS)).to_bits() & (CONSTRUCT | TERMINATION_CLEANUP) == 0;
        ok.then_some(fo)
    }
}

/// Frame `regs` made the frame of a tail call of `fo` (see `tail_callee`)
/// with `this` and `argc` arguments at `args` (registers of the frame), as
/// `push_frame` makes one: what `Return` does as a frame ends (its loop
/// budget kept, its captured registers closed), then the callee's
/// registers and header but for where it returns, which stays. False,
/// with nothing changed, if the callee's registers don't fit.
#[inline(always)]
unsafe fn reuse_frame(regs: *mut Value, fo: Obj, this: Value, args: *const Value, argc: usize) -> bool {
    unsafe {
        let vm = frame_vm(regs);
        let callee: *const Code = fo.code();
        let n = callee.live().nregs as usize;
        if !fits(regs, n, (*vm).stack_end) {
            return false;
        }
        let code = frame_code(regs);
        let left = (*regs.sub(BUDGET)).to_bits() as i64;
        if left != code.live().loop_budget.get() {
            code.live().loop_budget.set(left);
        }
        if (*regs.sub(FLAGS)).to_bits() & CAPTURED != 0 {
            (*vm).close_upvalues(regs);
        }
        // The arguments into the parameters, in the order that reads each
        // before it is overwritten (they may overlap), then `this`.
        let k = argc.min(callee.live().nparams as usize);
        let to = regs.add(1);
        if args >= to.cast_const() {
            for i in 0..k {
                *to.add(i) = *args.add(i);
            }
        } else {
            for i in (0..k).rev() {
                *to.add(i) = *args.add(i);
            }
        }
        *regs = this;
        for i in 1 + k..n {
            *regs.add(i) = Value::UNDEFINED;
        }
        *regs.sub(BUDGET) = Value::from_bits(callee.live().loop_budget.get() as u64);
        clear_osr(regs);
        set_header(regs, CODE, callee);
        set_header(regs, ICS, callee.live().ics_if_made().expect("caches made (see `tail_callee`)"));
        let flags = if callee.live().frame_args { TAILED | (argc as u64) << TAILED_ARGC } else { 0 };
        *regs.sub(FLAGS) = Value::from_bits(flags);
        set_header(regs, FUNC, fo.ptr());
        true
    }
}

/// After a store that did nothing as it can't happen (`Vm::store_failed`):
/// in strict code, a `TypeError` naming the property (`name`).
fn strict_store_check(
    vm: &mut Vm,
    code: &Code,
    r: crate::vm::Result<()>,
    name: impl FnOnce(&Vm) -> String,
) -> crate::vm::Result<()> {
    if r.is_ok() && std::mem::take(&mut vm.store_failed) && code.strict {
        return Err(Error::type_error(format!("Cannot assign to read only property '{}' of object", name(vm))));
    }
    r
}

#[cold]
#[inline(never)]
fn stack_overflow(regs: *mut Value) -> Value {
    throw(unsafe { frame_vm(regs) }, Error::range_error("Maximum call stack size exceeded"))
}

/// End the run with `e`: record it in the VM and return the `EMPTY` marker
/// straight to the host (every handler call is a tail call).
#[cold]
#[inline(never)]
fn throw(vm: *mut Vm, e: Error) -> Value {
    unsafe { (*vm).error = Some(e) };
    Value::EMPTY
}

/// `Return` from a `new` frame: the result is `acc` if it is an object,
/// else `this`, whose shape feeds the constructor's slack tracking.
#[inline(never)]
fn construct_result(regs: *mut Value, acc: Value) -> Value {
    // (An object; a string or a symbol is a cell too, but a primitive.)
    if crate::props::is_object(acc) {
        return acc;
    }
    unsafe {
        let this = *regs;
        Vm::construct_done(&*frame_code(regs), Obj::from_ptr(as_object(this)));
        this
    }
}

/// The receiver of a `new` on bytecode function `f`.
#[inline(never)]
fn construct_this(regs: *mut Value, f: Obj) -> Value {
    unsafe {
        (*frame_vm(regs)).safepoint(regs);
        (*frame_vm(regs)).construct_this(f)
    }
}

/// `v` as a store whose inline cache holds field type `want` writes it: in
/// a field typed `Num` (2), an int32 as a double (see `FieldType::Num`).
#[inline(always)]
fn as_named(tag: NumberTag, want: u64, v: Value) -> Value {
    if want == 2 && tag.is_int32(v) { Value::from_f64(v.as_i32_unchecked() as f64) } else { v }
}

/// Whether `v` fits the field type a store's inline cache holds (encoded by
/// `FieldType::encode`; 0, the common case, checks nothing).
#[inline(always)]
fn fits_field(tag: NumberTag, want: u64, v: Value) -> bool {
    match want {
        0 => true,
        1 => tag.is_int32(v),
        2 => v.to_bits() & tag.to_bits() != 0,
        s => is_cell(tag, v) && unsafe { *(v.to_bits() as *const u64) } == s,
    }
}

/// Whether `v` is a cell (a heap pointer), testing against the tag
/// register rather than a 64-bit constant. Like JSC's, the test passes
/// `EMPTY`, which never reaches a register or the accumulator.
#[inline(always)]
fn is_cell(tag: NumberTag, v: Value) -> bool {
    v.to_bits() & tag.to_bits() == 0 && v.to_bits() & Value::OTHER_TAG == 0
}

/// A register file with the interpreter's frame header in front.
pub struct Frame {
    slots: Vec<Value>,
}

impl Frame {
    /// A frame holding a copy of `regs`.
    pub fn new(regs: &[Value]) -> Frame {
        // Null code and return pc: `Return` goes back to the host.
        let mut slots = vec![Value::EMPTY; HEADER];
        slots.extend_from_slice(regs);
        Frame { slots }
    }

    pub fn regs(&mut self) -> &mut [Value] {
        &mut self.slots[HEADER..]
    }

    fn budget(&self) -> i64 {
        self.slots[HEADER - BUDGET].to_bits() as i64
    }

    fn set_budget(&mut self, n: i64) {
        self.slots[HEADER - BUDGET] = Value::from_bits(n as u64);
    }
}

/// How an interpreter run ended.
pub enum Run {
    Return(Value),
    /// The back-edge budget ran out at the loop header at bytecode offset
    /// `pc`, with `acc`; the register file is up to date.
    Osr {
        pc: usize,
        acc: Value,
    },
}

/// Run `code` from bytecode offset `pc` with accumulator `acc` over `frame`,
/// allowing `budget` loop back edges before leaving to tier up. Returns the
/// remaining budget too.
///
/// # Safety
/// `code` must be well formed: every instruction complete, every register
/// operand `< frame.regs().len()`, every jump landing on an instruction
/// boundary, and every path ending in `Return`: `js::compile`'s code, or
/// code `asm::verify` accepts.
pub unsafe fn run_frame(code: &[u8], pc: usize, acc: Value, frame: &mut Frame, budget: i64) -> (Run, i64) {
    frame.set_budget(budget.max(1));
    let pc = unsafe { code.as_ptr().add(pc) };
    // Launder the tables (and, in `NumberTag::new`, the tag) so LLVM can't
    // fold them back into constants (`lea`/`movabs`) in every handler. They
    // must stay register arguments.
    let tbl: &'static Table = std::hint::black_box(&TABLE);
    let ti32: &'static Table = std::hint::black_box(&TABLE_I32);
    let tag = NumberTag::new();
    let regs = frame.regs().as_mut_ptr();
    let v = unsafe { (tbl.0[*pc as usize])(pc, acc, regs, tag, tbl, ti32) };
    let left = frame.budget();
    if v != Value::EMPTY {
        return (Run::Return(v), left);
    }
    let target = frame.slots[HEADER - OSR_PC].to_bits() as usize;
    let acc = frame.slots[HEADER - OSR_ACC];
    (Run::Osr { pc: target - code.as_ptr() as usize, acc }, left)
}

/// Run `code` over the register file `regs` and return the accumulator at
/// `Return`. The accumulator starts as `undefined`.
///
/// # Safety
/// As [`run_frame`], with register operands `< regs.len()`.
pub unsafe fn run(code: &[u8], regs: &mut [Value]) -> Value {
    unsafe { run_from(code, 0, Value::UNDEFINED, regs) }
}

/// Run `code` from bytecode offset `pc` with accumulator `acc`, without
/// tiering up.
///
/// # Safety
/// As [`run`], and `pc` must be an instruction boundary.
pub unsafe fn run_from(code: &[u8], pc: usize, acc: Value, regs: &mut [Value]) -> Value {
    let mut frame = Frame::new(regs);
    let (run, _) = unsafe { run_frame(code, pc, acc, &mut frame, i64::MAX) };
    regs.copy_from_slice(frame.regs());
    match run {
        Run::Return(v) => v,
        Run::Osr { .. } => unreachable!("an unlimited budget never runs out"),
    }
}

/// Run `code`, a module's top-level code, in a fresh frame at the free top
/// of `vm`'s stack, with the global object as `this`. Returns the
/// completion value.
///
/// The free top is the stack's base between runs (`native_top` null), and
/// above the frames of a run already going on: a host callback runs a
/// script of its own through here, and a frame at the base would overwrite
/// the registers and the headers of the frames it was called from (found
/// by review, 2026-12-15; `run_script_at` has always placed `eval`'s frame
/// this way).
///
/// # Safety
/// `code` must have been loaded into `vm` and be well formed, as for
/// [`run_frame`]; in addition, every inline-cache and closure operand must
/// be in range.
pub unsafe fn run_script(vm: &mut Vm, code: *const Code) -> Result<Value, Error> {
    unsafe {
        let n = code.live().nregs as usize;
        let top = if vm.native_top.is_null() { vm.stack.as_mut_ptr() } else { vm.native_top };
        if !fits(top, HEADER + n, vm.stack_end) || native_stack_low(vm) {
            return Err(Error::range_error("Maximum call stack size exceeded"));
        }
        let regs = top.add(HEADER);
        // (Its own: none if it must stay interpreted, as with exception
        // handlers.)
        *regs.sub(BUDGET) = Value::from_bits(code.live().loop_budget.get() as u64);
        clear_osr(regs);
        set_header(regs, CODE, code);
        set_header(regs, ICS, code.live().ics().as_ptr());
        set_header(regs, VM, vm as *mut Vm);
        set_header(regs, RET_PC, std::ptr::null::<u8>());
        set_header(regs, CALLER, std::ptr::null::<Value>());
        *regs.sub(FLAGS) = Value::from_bits(0);
        // (No function: see `calling_function`.)
        set_header(regs, FUNC, std::ptr::null::<Object>());
        *regs = vm.global_this();
        for i in 1..n {
            *regs.add(i) = Value::UNDEFINED;
        }
        // (As `run_script_with`: the frames this drives set it at their
        // own calls, and nothing may place a frame over this one.)
        let saved = vm.native_top;
        vm.native_top = std::ptr::null_mut();
        let v = drive(vm, code.live().bytecode.as_ptr(), Value::UNDEFINED, regs);
        vm.native_top = saved;
        match vm.error.take() {
            Some(e) => Err(e),
            None => Ok(v),
        }
    }
}

/// Run the interpreter from `pc` with `acc` over the VM frame `regs` until
/// that frame returns (with `RET_PC` null), handling tier-up requests: the
/// interpreter returns `EMPTY` (`osr_exit`), the frame's compiled code runs
/// from the loop header, and the interpreter resumes where the code exited,
/// maybe in a frame the code had inlined. The VM stack holds every frame,
/// so leaving the handler chain loses nothing. Returns `EMPTY` on an error,
/// left in `vm.error`.
pub(crate) unsafe fn drive(vm: &mut Vm, pc: *const u8, acc: Value, regs: *mut Value) -> Value {
    unsafe { drive_from(vm, pc, acc, regs, false) }
}

/// [`drive`], from unwinding `vm.error` at `pc` if `unwinding` (compiled
/// code left there throwing: the frames' handlers, from there out, catch
/// it). An error compiled code leaves with is a call's (other
/// instructions leave before they throw, for the interpreter to run them
/// again), and it resumes past the call: unwinding starts inside it, as
/// `op_unwind` does in callers' frames (a call last in a `try` is in it).
pub(crate) unsafe fn drive_from(vm: &mut Vm, pc: *const u8, acc: Value, regs: *mut Value, unwinding: bool) -> Value {
    // (JS the runtime runs, a generator resumed, a script: not the atoms of
    // a native calling it, see `Vm::held_atoms`.)
    #[cfg(feature = "gc-check")]
    crate::brand::may_collect(vm);
    vm.run_js(|vm| unsafe { drive_js(vm, pc, acc, regs, unwinding) })
}

/// [`drive_from`]'s body.
unsafe fn drive_js(vm: &mut Vm, pc: *const u8, acc: Value, regs: *mut Value, unwinding: bool) -> Value {
    unsafe {
        let mut v = if unwinding { unwind_at(pc.sub(1), regs) } else { dispatch_at(pc, acc, regs) };
        loop {
            if vm.error.is_some() || v != Value::EMPTY {
                return v;
            }
            let regs = std::mem::replace(&mut vm.osr_regs, std::ptr::null_mut());
            assert!(!regs.is_null(), "EMPTY without an error or a tier-up request");
            let code = &*frame_code(regs);
            let start = code.bytecode.as_ptr();
            let target = (*regs.sub(OSR_PC)).to_bits() as usize - start as usize;
            let acc = *regs.sub(OSR_ACC);
            if let Err(e) = vm.poll_interrupt() {
                *regs.sub(BUDGET) = Value::from_bits(crate::vm::POLL_BACK_EDGES as u64);
                vm.error = Some(e);
                v = unwind_at(start.add(target), regs);
                continue;
            }
            if !code.osr_enabled || vm.terminated() {
                code.loop_budget.set(crate::vm::POLL_BACK_EDGES);
                *regs.sub(BUDGET) = Value::from_bits(crate::vm::POLL_BACK_EDGES as u64);
                v = dispatch_at(start.add(target), acc, regs);
                continue;
            }
            let rem = code.osr_remaining.get();
            if rem > 0 {
                let slice = rem.min(crate::vm::POLL_BACK_EDGES);
                code.osr_remaining.set(rem - slice);
                code.loop_budget.set(slice);
                *regs.sub(BUDGET) = Value::from_bits(slice as u64);
                v = dispatch_at(start.add(target), acc, regs);
                continue;
            }
            // Re-arm the full tiering budget (split into poll slices) even if
            // this loop isn't compiled: another loop of the frame may be.
            let slice = vm.frame_budget.min(crate::vm::POLL_BACK_EDGES);
            code.osr_remaining.set(vm.frame_budget.saturating_sub(crate::vm::POLL_BACK_EDGES));
            code.loop_budget.set(slice);
            *regs.sub(BUDGET) = Value::from_bits(slice as u64);
            vm.safepoint(regs);
            let resume = match crate::jit::vm_run(vm, code, regs, target, acc) {
                VmRun::NotCompiled | VmRun::Interpret => Resume { regs, pc: start.add(target), acc },
                VmRun::Exit(r) => r,
                VmRun::Returned(v) => match finish_return(regs, v) {
                    Ok(r) => r,
                    Err(v) => return v,
                },
            };
            // An error in the compiled code: unwind from where it left (its
            // frames have no handlers; a caller's may).
            v = if vm.error.is_some() {
                unwind_at(resume.pc.sub(1), resume.regs)
            } else {
                dispatch_at(resume.pc, resume.acc, resume.regs)
            };
        }
    }
}

/// Finish frame `regs` returning `v` from compiled code, as `Return` does:
/// where the caller resumes, or `Err` with the result if the frame returns
/// to native code.
unsafe fn finish_return(regs: *mut Value, v: Value) -> Result<Resume, Value> {
    unsafe {
        let v = if (*regs.sub(FLAGS)).to_bits() & CONSTRUCT != 0 { construct_result(regs, v) } else { v };
        let ret: *const u8 = header(regs, RET_PC);
        if ret.is_null() {
            return Err(v);
        }
        Ok(Resume { regs: header(regs, CALLER), pc: ret, acc: v })
    }
}

/// How [`enter_compiled`] ended, for the call handlers.
#[repr(C)]
struct Entered {
    kind: u64,
    regs: *mut Value,
    pc: *const u8,
    acc: Value,
}
const ENTER_INTERPRET: u64 = 0;
const ENTER_RETURNED: u64 = 1;
const ENTER_RESUME: u64 = 2;
const ENTER_ERROR: u64 = 3;
const ENTER_UNWIND: u64 = 4;

/// A call found no compiled code for `code`'s start. Not refused for good:
/// the next call tries again, as calls from compiled code do (`run_new_frame`;
/// the start's last compilation waits for calls, see `JitFunction::spent`).
/// Refused for good: calls stop counting down, but for a start that may
/// compile once more (`JitFunction::regrant`), which counts down the calls
/// it waits for.
fn not_compiled(code: &Code) {
    let left = if !code.calls_interpret.get() {
        0
    } else {
        let Ok(mut slot) = code.jit.try_borrow_mut() else { return };
        slot.as_mut().and_then(|f| f.regrant_calls_left()).unwrap_or(i32::MAX)
    };
    code.calls_left.set(left);
}

/// A call to `code` whose countdown ran out, its loops having hardly
/// turned over all its calls so far: counts down again instead of
/// compiling, a few times (see `vm::COLD_LOOP_TURNS`). Not once the
/// function has compiled code (a loop's, or a compiled caller's binding
/// it): what remains is to enter it.
#[cold]
#[inline(never)]
fn loops_cold(vm: &Vm, code: &Code) -> bool {
    let looks = code.cold_looks.get();
    if looks == 0 {
        return false;
    }
    // (The turns not used yet, which each frame gives back as it returns.
    // Not one a throw leaves, and a recursion's outer frame gives back its
    // own over the inner ones': those count as fewer turns than were made,
    // and compile some calls later, `COLD_LOOP_LOOKS` bounding how many:
    // the calls, not the work under each, which small functions that wait
    // for a compiled caller do interpreted meanwhile.)
    let left = code.loop_budget.get() + code.osr_remaining.get().max(0);
    if vm.frame_budget - left >= crate::vm::COLD_LOOP_TURNS || code.jit.try_borrow().map_or(true, |f| f.is_some()) {
        code.cold_looks.set(0);
        return false;
    }
    code.cold_looks.set(looks - 1);
    // (This call is the first of the next ten.)
    code.calls_left.set(crate::vm::TIER_CALLS - 1);
    true
}

/// A call whose countdown ran out: a start refused for good compiles once
/// more (see `not_compiled`).
fn regrant(code: &Code) {
    if code.calls_interpret.get()
        && let Ok(mut slot) = code.jit.try_borrow_mut()
        && slot.as_mut().is_some_and(|f| f.calls_refused())
    {
        code.calls_interpret.set(false);
    }
}

/// A call to a hot function (its call countdown ran out): run its compiled
/// code for the new frame `regs`. Returned: the result, for the caller
/// (`construct_result` applied). Exited: where the interpreter resumes.
/// Not compiled: the function won't be entered compiled again.
#[inline(never)]
fn enter_compiled(regs: *mut Value) -> Entered {
    unsafe {
        let vm = &mut *frame_vm(regs);
        let code = &*frame_code(regs);
        let done = |kind, acc| Entered { kind, regs, pc: std::ptr::null(), acc };
        // A call into another realm runs its frame there, to its end: its
        // caller's registers hold its arguments, and the realms are
        // swapped around it, so it can't return into the middle of its
        // caller's instruction (see `realm`).
        if code.realm != vm.realm && code.realm != crate::realm::NONE {
            if native_stack_low(vm) {
                vm.error = Some(Error::range_error("Maximum call stack size exceeded"));
                return done(ENTER_ERROR, Value::EMPTY);
            }
            let mut spread = Vec::new();
            let args = frame_args(vm, regs, &mut spread);
            let outer = std::mem::replace(&mut vm.pending_args, args);
            let held = vm.held_args.len();
            hold_args(vm, args.0, args.1, outer.0);
            set_header(regs, RET_PC, std::ptr::null::<u8>());
            // (Counted down for this call by the caller.)
            let left = code.calls_left.get();
            let flags = (*regs.sub(FLAGS)).to_bits() & CONSTRUCT;
            let start = Resume { regs, pc: code.bytecode.as_ptr(), acc: Value::UNDEFINED };
            let v = run_in_realm(vm, code, regs, start, flags, left);
            vm.held_args.truncate(held);
            vm.pending_args = outer;
            return if v == Value::EMPTY { done(ENTER_ERROR, v) } else { done(ENTER_RETURNED, v) };
        }
        if loops_cold(vm, code) {
            return done(ENTER_INTERPRET, Value::UNDEFINED);
        }
        regrant(code);
        match crate::jit::vm_run(vm, code, regs, 0, Value::UNDEFINED) {
            VmRun::NotCompiled => {
                not_compiled(code);
                done(ENTER_INTERPRET, Value::UNDEFINED)
            }
            VmRun::Interpret => done(ENTER_INTERPRET, Value::UNDEFINED),
            VmRun::Returned(v) => {
                let v = if (*regs.sub(FLAGS)).to_bits() & CONSTRUCT != 0 { construct_result(regs, v) } else { v };
                done(ENTER_RETURNED, v)
            }
            // (Unwinding from where it left: its handlers catch it.)
            VmRun::Exit(r) if vm.error.is_some() => Entered { kind: ENTER_UNWIND, regs: r.regs, pc: r.pc, acc: r.acc },
            VmRun::Exit(r) => Entered { kind: ENTER_RESUME, regs: r.regs, pc: r.pc, acc: r.acc },
        }
    }
}

/// Where the interpreter resumes after compiled code exits.
pub(crate) struct Resume {
    pub regs: *mut Value,
    pub pc: *const u8,
    pub acc: Value,
}

/// Write the header of a frame of `code` at `regs`, as `push_frame` does:
/// it returns to `ret` (null: to native code) in the frame at `caller`.
///
/// # Safety
/// `regs` must have room for the header below it, in `vm`'s stack.
pub(crate) unsafe fn write_frame_header(
    vm: &Vm,
    regs: *mut Value,
    code: *const Code,
    ret: *const u8,
    caller: *mut Value,
    flags: u64,
) {
    unsafe {
        *regs.sub(BUDGET) = Value::from_bits(code.live().loop_budget.get() as u64);
        clear_osr(regs);
        set_header(regs, CODE, code);
        set_header(regs, ICS, code.live().ics().as_ptr());
        set_header(regs, VM, vm as *const Vm);
        set_header(regs, RET_PC, ret);
        set_header(regs, CALLER, caller);
        *regs.sub(FLAGS) = Value::from_bits(flags);
    }
}

/// Set the function object frame `regs` runs (`regs[-FUNC]`), whose
/// upvalues `LdaUpvalue` reads.
///
/// # Safety
/// `regs` must be a frame's registers.
pub(crate) unsafe fn set_frame_func(regs: *mut Value, f: *mut Object) {
    unsafe { set_header(regs, FUNC, f) }
}

/// `regs[-FUNC]`'s offset in bytes below the registers (compiled code
/// reads a function's upvalues through it).
pub(crate) const FUNC_OFF: usize = crate::layout::FUNC_OFF;
const _: () = assert!(FUNC_OFF == 8 * FUNC);
const _: () = assert!(crate::layout::FLAGS_OFF == 8 * FLAGS && crate::layout::CONSTRUCT_FLAG == CONSTRUCT);
const _: () = assert!(crate::layout::EXIT_CODE_OFF == 8 * OSR_PC);

/// The address of the compiled code whose exit left frame `regs` (see
/// `layout::EXIT_CODE_OFF`).
///
/// # Safety
/// `regs` must be a frame's registers.
pub(crate) unsafe fn exit_code(regs: *mut Value) -> u64 {
    unsafe { (*regs.sub(OSR_PC)).to_bits() }
}

/// Native stack a run lets calls from compiled code use (each runs its
/// callee to completion on the native stack). Past it, the interpreter
/// makes them, in its own frames. On a thread with less stack left than
/// this (a host's thread of 512 KiB), the limit is the thread's
/// [`crate::stack::floor_at`] instead.
pub(crate) const NATIVE_STACK: usize = 1 << 20;

/// Whether the native stack is past the run's limit (`Vm::native_limit`).
#[inline(always)]
pub(crate) fn native_stack_low(vm: &Vm) -> bool {
    let here = 0u8;
    (&raw const here as usize) < vm.native_limit
}

/// Native stack a native may use past the run's limit for compiled calls
/// (`Vm::native_limit`). Compiled code calling compiled code runs each
/// callee on the native stack, so a deep but ordinary JavaScript recursion
/// (ECharts' force layout, a step calling the next from its callback)
/// can use up that limit; the interpreter then makes the calls in its own
/// frames, and the natives it calls there (`Math.random`, `forEach` and
/// its callback) still need some stack of their own.
pub(crate) const NATIVE_EXTRA: usize = 512 << 10;

/// Whether the native stack is past what natives may use: [`NATIVE_EXTRA`]
/// past the run's limit, and never past the thread's
/// [`crate::stack::floor_at`].
#[inline(always)]
pub(crate) fn native_stack_exhausted(vm: &Vm) -> bool {
    let here = 0u8;
    let here = &raw const here as usize;
    here < vm.native_limit && {
        let floor = vm.native_limit.saturating_sub(NATIVE_EXTRA).max(crate::stack::floor_at(here));
        here < floor
    }
}

/// A `RangeError` if the native stack is past what natives may use (see
/// [`native_stack_exhausted`]): for natives that recurse over their input
/// (`JSON.parse`'s nesting).
#[inline(always)]
pub(crate) fn check_native_stack(vm: &Vm) -> crate::vm::Result<()> {
    if native_stack_exhausted(vm) {
        return Err(Error::range_error("Maximum call stack size exceeded"));
    }
    Ok(())
}

/// A call from compiled code (`jit`'s `call` stencil): `op` is `Call`,
/// `CallUndefined` or `Construct` with operands `f`, `w`, `argc` over the
/// compiled frame `regs`, whose registers it reads from memory. A bytecode
/// callee runs to completion in a new frame `frame` values past `regs`
/// (past the calling frame's registers, over compiled registers beyond
/// them that hold nothing across a call: see `jit::CallSite`), through
/// [`drive`], so its loops can tier up too. Returns the result, or `EMPTY` on an error
/// (left in `vm.error`), or `EMPTY` with `vm.redo_call` set if the native
/// stack is low ([`native_stack_low`]): the compiled code then leaves, to
/// make the call in the interpreter.
///
/// # Safety
/// `regs` must be a live VM frame whose registers cover the operands.
pub(crate) unsafe fn call_from_jit(
    vm: &mut Vm,
    regs: *mut Value,
    op: Op,
    f: usize,
    w: usize,
    argc: usize,
    frame: usize,
) -> Value {
    unsafe {
        let mut fv = *regs.add(f);
        let (mut this, mut args, mut argc) = match op {
            Op::Call | Op::CallApplyArguments => (*regs.add(w), regs.add(w + 1), argc),
            // (`undefined`, as `CallUndefined` passes it: a sloppy bytecode
            // callee's frame gets the global object below; a strict one, a
            // native or a proxy's `apply` trap sees `undefined`.)
            _ => (Value::UNDEFINED, regs.add(w), argc),
        };
        // `g.apply(x, arguments)` passing the frame's arguments: `g` called
        // with them, or `apply` (not the builtin's, or `g` native) called
        // with `x` and the `arguments` object, as `Call` would.
        let mut forwarded = Vec::new();
        let mut pair: [Value; 2];
        let op = if op == Op::CallApplyArguments {
            let (a, n) = forwarded_args(vm, regs, &mut forwarded);
            if let Some(fo) = unwrap_apply(vm, fv, this) {
                (fv, this) = (object_value(fo.ptr()), *args);
                (args, argc) = (a.cast_mut(), n);
            } else {
                pair = [*args, crate::builtins::arguments_object(vm, std::slice::from_raw_parts(a, n))];
                (args, argc) = (pair.as_mut_ptr(), 2);
            }
            Op::Call
        } else {
            op
        };
        // A bound function with no bound arguments: its target, called with
        // the bound `this`.
        if op != Op::Construct
            && let Some((fo, that)) = crate::builtins::unwrap_bound(vm, fv)
        {
            (fv, this) = (object_value(fo.ptr()), that);
        }
        let bytecode = fv.is_cell() && Obj::of(fv).class() == Class::Function;
        // `f.apply(that, list)`'s arguments (alive until the call returns).
        let spread: Vec<Value>;
        // (`new` of a bytecode function that isn't a constructor, a method,
        // an arrow, a generator or an async one, goes to `construct_own`,
        // which throws, as `op_construct`'s slow path does.)
        if !bytecode || op == Op::Construct && !Obj::of(fv).code().live().constructor() {
            // `f.call(that, …args)` with `f` a bytecode function: call `f`;
            // `f.apply(that, list)`: call `f` with `list`'s elements.
            if op == Op::Call
                && let Some(fo) = unwrap_apply(vm, fv, this)
                && let Some(s) =
                    crate::builtins::apply_list_fast(if argc < 2 { Value::UNDEFINED } else { *args.add(1) })
            {
                spread = s;
                fv = object_value(fo.ptr());
                this = if argc == 0 { Value::UNDEFINED } else { *args };
                args = spread.as_ptr().cast_mut();
                argc = spread.len();
            } else {
                match unwrap_call(vm, fv, this) {
                    Some(fo) if op == Op::Call => {
                        fv = object_value(fo.ptr());
                        this = if argc == 0 { Value::UNDEFINED } else { *args };
                        args = args.add(1);
                        argc = argc.saturating_sub(1);
                    }
                    _ => {
                        // (Past every register the compiled code uses.)
                        let saved = vm.native_top;
                        vm.native_top = regs.add(frame - HEADER);
                        // SAFETY: the compiled frame's registers, in the VM
                        // stack (the VM is running: compiled code is).
                        let rooted = crate::brand::Args::rooted(std::slice::from_raw_parts(args, argc));
                        let r = if op == Op::Construct {
                            vm.construct_own(fv, rooted)
                        } else {
                            vm.call_own(fv, this, rooted)
                        };
                        vm.native_top = saved;
                        if vm.conv_thrown {
                            let e = vm.take_conv_error();
                            return throw(vm, e);
                        }
                        return r.unwrap_or_else(|e| throw(vm, e));
                    }
                }
            }
        }
        let fo = as_object(fv);
        let callee = (*fo).code.get();
        // (A `Call` the JIT made of `f.call(that, …)` passes `that`.)
        let this = if op == Op::Construct {
            // (A derived class's `this` is its base's, from `super()`, as
            // `op_construct` has it.)
            if callee.live().kind == 3 { Value::HOLE } else { vm.construct_this(Obj::from_ptr(fo)) }
        } else if callee.live().strict {
            this
        } else if this == Value::UNDEFINED {
            // (A call without a receiver's, inline.)
            sloppy_global(vm, callee.live().realm)
        } else {
            sloppy_this(vm, this, callee.live().realm)
        };
        let n = callee.live().nregs as usize;
        if !fits(regs, frame + n, vm.stack_end) {
            return throw(vm, Error::range_error("Maximum call stack size exceeded"));
        }
        let new = regs.add(frame);
        // Too deep in native calls: the compiled code leaves, before the
        // call (`EMPTY` without an error), and the interpreter makes it,
        // in its own frames.
        if native_stack_low(vm) {
            vm.redo_call = true;
            return Value::EMPTY;
        }
        let flags = if op == Op::Construct { CONSTRUCT } else { 0 };
        // (No `CALLER`: compiled code's frame, whose header isn't written;
        // see `active_frame_of`.)
        write_frame_header(vm, new, callee, std::ptr::null(), std::ptr::null_mut(), flags);
        set_header(new, FUNC, fo);
        let k = argc.min(callee.live().nparams as usize);
        // A direct call site's window is its callee's frame (see
        // `place_direct_frames`): the arguments may be in the registers
        // written below. Past the parameters (a callee declaring fewer
        // than the call passes: its rest, its `arguments`), or shifted
        // (`f.call(that, …)`), they are copied aside first. So are those of
        // a callee passing its arguments on (`g.apply(this, arguments)`),
        // which reads them when it calls, after its body may have
        // assigned its parameters' registers (unmapped `arguments` keeps
        // the values passed). (Copied after the allocations above.)
        let past: Vec<Value>;
        let (lo, hi) = (args.cast_const(), args.add(argc).cast_const());
        if (argc > k || args != new.add(1) || callee.live().forwards_args)
            && lo < new.add(n).cast_const()
            && hi > new.cast_const()
        {
            past = std::slice::from_raw_parts(args, argc).to_vec();
            args = past.as_ptr().cast_mut();
        }
        *new = this;
        for i in 0..k {
            *new.add(1 + i) = *args.add(i);
        }
        for i in 1 + k..n {
            *new.add(i) = Value::UNDEFINED;
        }
        // For a `CreateArguments` (the frame has no call instruction).
        let outer = std::mem::replace(&mut vm.pending_args, (args, argc));
        // Arguments out of the VM stack (the copy above, `apply`'s list)
        // are roots till the callee returns, before anything collects:
        // `pending_args` is one only until a call the callee makes
        // replaces it, and the callee may read them after (passing its
        // arguments on). (Not the outer call's own, rooted already.)
        // (Taken out again as the call returns, or by the run's
        // `RunState` as it unwinds.)
        let held = vm.held_args.len();
        hold_args(vm, args, argc, outer.0);
        let v = run_new_frame(vm, callee, new, flags);
        vm.held_args.truncate(held);
        vm.pending_args = outer;
        v
    }
}

/// [`call_from_jit`] of native `fv` (`Call` or `CallUndefined`, its
/// operands `w` and `argc`), with none of the cases for other callees
/// (`f.call`, `f.apply`, bound functions): as `Vm::call_own` calls it,
/// without the check that its values are the VM's (they are the
/// compiled frame's). `EMPTY` on an error.
///
/// # Safety
/// As [`call_from_jit`]; `fv` must be a native function.
pub(crate) unsafe fn call_native_from_jit(
    vm: &mut Vm,
    regs: *mut Value,
    op: Op,
    w: usize,
    argc: usize,
    frame: usize,
    fv: Value,
) -> Value {
    unsafe {
        let (this, args) =
            if op == Op::Call { (*regs.add(w), regs.add(w + 1)) } else { (Value::UNDEFINED, regs.add(w)) };
        // (Past every register the compiled code uses.)
        let saved = vm.native_top;
        vm.native_top = regs.add(frame - HEADER);
        // SAFETY: the compiled frame's registers, in the VM stack.
        let rooted = crate::brand::Args::rooted(std::slice::from_raw_parts(args, argc));
        let o = Obj::of(fv);
        let code = o.code().live();
        let r = if !vm.realms.is_empty() && crate::realm::of_function(o) != vm.realm {
            vm.call_own(fv, this, rooted)
        } else if let Err(e) = check_native_stack(vm) {
            Err(e)
        } else {
            let native = code.native.unwrap();
            vm.constructing = false;
            vm.callee = o.ptr();
            vm.run_native(|vm| native(vm, this, rooted))
        };
        vm.native_top = saved;
        if vm.conv_thrown {
            let e = vm.take_conv_error();
            return throw(vm, e);
        }
        r.unwrap_or_else(|e| throw(vm, e))
    }
}

/// For [`call_from_jit`]: `argc` arguments at `args` held in
/// `Vm::held_args`, unless they lie in the VM stack, which the collector
/// scans, or are `outer`, the outer call's.
fn hold_args(vm: &mut Vm, args: *const Value, argc: usize, outer: *const Value) {
    let a = args as usize;
    let on_stack = (vm.stack.as_ptr() as usize..vm.stack_end as usize).contains(&a);
    if argc != 0 && !on_stack && args != outer {
        vm.held_args.push((args, argc));
    }
}

/// Run the frame `new` of `callee`, set up by the runtime (no return
/// address: it returns to here), to completion: in its compiled code if
/// it has some, else in the interpreter. The result, or `EMPTY` on an
/// error (left in `vm.error`).
///
/// # Safety
/// `new` must be a frame of `callee` with its header and registers set.
unsafe fn run_new_frame(vm: &mut Vm, callee: *const Code, new: *mut Value, flags: u64) -> Value {
    // (JS the runtime runs: not the atoms of a native calling it, see
    // `Vm::held_atoms`.)
    vm.run_js(|vm| unsafe { run_new_frame_js(vm, callee, new, flags) })
}

/// [`run_new_frame`]'s body.
unsafe fn run_new_frame_js(vm: &mut Vm, callee: *const Code, new: *mut Value, flags: u64) -> Value {
    unsafe {
        let start = Resume { regs: new, pc: callee.live().bytecode.as_ptr(), acc: Value::UNDEFINED };
        let left = callee.live().calls_left.get() - 1;
        callee.live().calls_left.set(left);
        let r = callee.live().realm;
        if r != vm.realm && r != crate::realm::NONE {
            return run_in_realm(vm, callee.live(), new, start, flags, left);
        }
        run_own_frame(vm, callee.live(), new, flags, start, left)
    }
}

/// Run the frame `new` of `callee` (its header and registers set) to its
/// end, in the current realm, which must be `callee`'s: in its compiled
/// code if it is hot, else in the interpreter. `left` is its call
/// countdown, decremented for this call already. The result, or `EMPTY`
/// on an error (left in `vm.error`).
///
/// # Safety
/// As [`run_new_frame`]'s.
unsafe fn run_own_frame(vm: &mut Vm, callee: &Code, new: *mut Value, flags: u64, start: Resume, left: i32) -> Value {
    unsafe {
        let callee: *const Code = callee;
        let mut start = start;
        // A hot callee runs compiled; an exit resumes in the interpreter.
        // So does one compiled before (for direct calls, say: a function
        // without loops has no countdown, and a site that stopped calling
        // it directly waits for it to compile again), unless its start
        // can't be entered anymore. (Only a frame at its start: a
        // generator's resumed in the middle of its body is entered by its
        // loops alone, see `jit::vm_run`.)
        let fresh = start.pc == callee.live().bytecode.as_ptr();
        let hot = fresh && left < 0 && !loops_cold(vm, callee.live());
        if hot {
            regrant(callee.live());
        }
        if fresh && (hot || !callee.live().calls_interpret.get() && runtime_call_hot(vm, callee.live())) {
            match crate::jit::vm_start(vm, callee.live(), new) {
                // Entered for its runtime countdown, not refused for good:
                // the next call from the runtime tries again on its own
                // (`runtime_call_hot`), and the interpreter's calls go on
                // running it interpreted.
                VmRun::NotCompiled
                    if !hot
                        && callee.live().runtime_calls_left.get() != i32::MAX
                        && !callee.live().calls_interpret.get() => {}
                VmRun::NotCompiled => not_compiled(callee.live()),
                VmRun::Interpret => {}
                VmRun::Returned(v) => {
                    return if flags == CONSTRUCT { construct_result(new, v) } else { v };
                }
                VmRun::Exit(r) if vm.error.is_some() => {
                    return drive_from(vm, r.pc, r.acc, r.regs, true);
                }
                VmRun::Exit(r) => start = r,
            }
        }
        drive(vm, start.pc, start.acc, start.regs)
    }
}

/// Whether a call from the runtime to `code` (not counted down by
/// `calls_left`, or not run out) enters compiled code: if it has some, or
/// if it is a small loop-free function called so from the runtime often
/// enough (`Code::runtime_calls_left`). Not such a function past a
/// quarter of the native stack compiled calls may use (`NATIVE_STACK`):
/// a recursion through natives (a `map` callback mapping again) takes
/// more of it at each level compiled than interpreted, and reached the
/// `RangeError` at depth 1238 compiled all the way, 1490 interpreted
/// (1371 compiled to half the stack, 1437 to a quarter).
#[inline]
fn runtime_call_hot(vm: &Vm, code: &Code) -> bool {
    let n = code.runtime_calls_left.get();
    if n == i32::MAX {
        return code.jit.borrow().is_some();
    }
    let here = 0u8;
    if (&raw const here as usize) < vm.native_limit + NATIVE_STACK / 4 * 3 {
        return false;
    }
    if n > 0 {
        code.runtime_calls_left.set(n - 1);
    }
    n == 0 || code.jit.borrow().is_some()
}

/// Run frame `regs` of `code` from `start` to its end (it returns to
/// native code) in `code`'s realm: the result, or `EMPTY` with what it
/// threw made an object of that realm's.
pub(crate) unsafe fn run_in_realm(
    vm: &mut Vm,
    code: &Code,
    regs: *mut Value,
    start: Resume,
    flags: u64,
    left: i32,
) -> Value {
    unsafe {
        let r = code.realm;
        if r == vm.realm || r == crate::realm::NONE {
            return run_own_frame(vm, code, regs, flags, start, left);
        }
        // (A sloppy function's `this` for `undefined`, and a primitive's
        // wrapper, are its own realm's already: `sloppy_this` makes them
        // in the callee's realm, where this used to replace a receiver
        // equal to the caller's global object -- which an explicit one
        // can be.)
        let old = crate::realm::enter(vm, r);
        // (In its realm now: its compiled code may be entered, which reads
        // that realm's intrinsics.)
        let v = run_own_frame(vm, code, regs, flags, start, left);
        if v == Value::EMPTY {
            crate::realm::own_pending_error(vm);
        }
        crate::realm::enter(vm, old);
        v
    }
}

/// `op_unwind` from `pc` of frame `regs`, called from outside a handler.
unsafe fn unwind_at(pc: *const u8, regs: *mut Value) -> Value {
    let tbl: &'static Table = std::hint::black_box(&TABLE);
    let ti32: &'static Table = std::hint::black_box(&TABLE_I32);
    op_unwind(pc, Value::EMPTY, regs, NumberTag::new(), tbl, ti32)
}

/// Run the interpreter from `pc` with `acc` over the VM frame `regs`, until
/// the outermost frame returns, an error, or a tier-up request (`EMPTY`).
unsafe fn dispatch_at(pc: *const u8, acc: Value, regs: *mut Value) -> Value {
    let tbl: &'static Table = std::hint::black_box(&TABLE);
    let ti32: &'static Table = std::hint::black_box(&TABLE_I32);
    let tag = NumberTag::new();
    unsafe { (tbl.0[*pc as usize])(pc, acc, regs, tag, tbl, ti32) }
}

#[cfg(test)]
mod tests {
    use crate::value::Value;

    /// `remainder` gives `fmod`'s result to the bit, its zeros' signs too,
    /// for every pair of the edges (zeros, infinities, NaN, subnormals, the
    /// ends of int32, 2^53 and 2^63 and their neighbors) and of many random
    /// numbers, whole and not, of every magnitude.
    #[test]
    fn remainder_is_fmods() {
        let same = |n: f64, d: f64| {
            let (v, want) = (super::remainder(n, d), std::hint::black_box(n) % std::hint::black_box(d));
            let r = v.to_number();
            assert!(v == Value::number(want), "{n:?} % {d:?}: {v:?} isn't normal");
            assert!(r.to_bits() == want.to_bits() || r.is_nan() && want.is_nan(), "{n:?} % {d:?}: {r:?}, not {want:?}");
        };
        let mut edges = vec![0.0, 0.5, 1.0, 1.5, 2.0, 3.0, 7.0, 1e6, 1e21, 1e300, f64::MIN_POSITIVE, f64::MAX];
        edges.extend([f64::INFINITY, f64::NAN, f64::from_bits(1), f64::from_bits(0xF_FFFF_FFFF_FFFF)]);
        for e in [31, 32, 52, 53, 54, 62, 63, 64] {
            let p = 2f64.powi(e);
            edges.extend([p.next_down(), p - 1.0, p, p + 1.0, p.next_up()]);
        }
        edges.extend(edges.clone().iter().map(|d| -d));
        for &n in &edges {
            for &d in &edges {
                same(n, d);
            }
        }
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for _ in 0..1_000_000 {
            let (a, b, k) = (next(), next(), next());
            let whole = |v: u64, k: u64| (v as i64 >> (k & 63)) as f64;
            same(whole(a, k), whole(b, k >> 6));
            same(whole(a, k) / 8.0, whole(b, k >> 6));
            same(f64::from_bits(a), f64::from_bits(b));
        }
    }

    /// The natives the built-ins' own conversions run (each prototype's
    /// `toString`, `valueOf`, `join` and `Symbol.toPrimitive`, the RegExp
    /// `source` getter) are marked as reading only: compiled code's
    /// conversion through one not marked is redone in the interpreter
    /// (`Vm::conv_replays`), which took a typed array's `+ ""` 1.8x as
    /// long.
    #[test]
    fn the_built_ins_conversions_run_natives_that_replay() {
        let mut vm = crate::vm::Vm::new();
        let src = r#"
var T = Object.getPrototypeOf(Uint8Array.prototype);
var fs = [Object.prototype.toString, Object.prototype.valueOf, Function.prototype.toString,
  Array.prototype.toString, Array.prototype.join, T.toString, T.join,
  String.prototype.toString, String.prototype.valueOf, Number.prototype.toString,
  Number.prototype.valueOf, Boolean.prototype.toString, Boolean.prototype.valueOf,
  Symbol.prototype.toString, Symbol.prototype.valueOf, Symbol.prototype[Symbol.toPrimitive],
  BigInt.prototype.toString, BigInt.prototype.valueOf, Date.prototype.toString,
  Date.prototype.valueOf, Date.prototype[Symbol.toPrimitive], RegExp.prototype.toString,
  Object.getOwnPropertyDescriptor(RegExp.prototype, "source").get, Error.prototype.toString];
fs.push(fs.length);
fs;
"#;
        let fs = vm.run_raw(&crate::js::compile(src).unwrap()).unwrap();
        let n = vm.get_keyed(fs, Value::from_i32(24)).unwrap();
        assert_eq!(n, Value::from_i32(24));
        for i in 0..24 {
            let f = vm.get_keyed(fs, Value::from_i32(i)).unwrap();
            assert!(f.is_cell(), "{i}");
            assert!(super::replays(f), "function {i} doesn't replay");
        }
    }
}
