//! Bytecode format: an accumulator + register machine (in the spirit of V8's
//! Ignition). Instructions are variable length: a one-byte opcode followed by
//! its operands, little-endian, unaligned.

/// The kinds of instruction operands, in encoding order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operand {
    /// A register index (1 byte).
    Reg,
    /// A signed 32-bit immediate (4 bytes).
    Imm,
    /// A jump offset relative to the start of the instruction (4 bytes).
    Off,
    /// An inline-cache slot of the function (4 bytes). Each slot also
    /// records the property name it is for.
    Ic,
    /// An index into the function's table of nested functions (4 bytes).
    Fn,
    /// An inline-cache slot of the function, not written in the text
    /// format, which gives each such instruction its own (4 bytes).
    AutoIc,
    /// An argument count (1 byte).
    Count,
    /// An index into the function's constants (4 bytes): a string, or a
    /// number that isn't an int32.
    Const,
    /// An index into the function's upvalues (4 bytes).
    Upvalue,
}

impl Operand {
    pub const fn width(self) -> usize {
        match self {
            Operand::Reg | Operand::Count => 1,
            Operand::Ic | Operand::Fn | Operand::AutoIc | Operand::Const | Operand::Upvalue => 4,
            Operand::Imm | Operand::Off => 4,
        }
    }
}

macro_rules! define_ops {
    ($( $(#[$m:meta])* $name:ident ( $($k:ident),* ) ),* $(,)?) => {
        #[repr(u8)]
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Op {
            $( $(#[$m])* $name, )*
        }

        impl Op {
            pub const ALL: [Op; [$(Op::$name),*].len()] = [$(Op::$name),*];
            pub const COUNT: usize = Op::ALL.len();

            /// The operand kinds, in encoding order.
            pub const fn operands(self) -> &'static [Operand] {
                match self {
                    $( Op::$name => &[$(Operand::$k),*], )*
                }
            }

            /// The mnemonic, as the text assembler spells it.
            pub const fn name(self) -> &'static str {
                match self {
                    $( Op::$name => stringify!($name), )*
                }
            }
        }
    };
}

// Binary operators follow Ignition: `Op r` computes `r OP acc` (the left
// operand is the register), while the `…Smi` forms compute `acc OP imm`.
// So `x + y` is "y into acc, `Add r_x`", and `n += e` is "e into acc,
// `Add r_n`", with no temporary. The fused compare-and-jumps are the
// exception: `JumpIfLess r` tests `acc < r`.
define_ops! {
    /// No operation. Its handler is pure dispatch, which makes it the probe
    /// for measuring dispatch length.
    Nop(),
    /// `acc = imm32`
    LdaSmi(Imm),
    /// `acc = r[a]`
    Ldar(Reg),
    /// `r[a] = acc`
    Star(Reg),
    /// `acc = r[a] + acc`
    Add(Reg),
    /// `acc = acc + 1`
    Inc(),
    /// `if acc < r[a] { pc += off32 }` (offset relative to this instruction)
    JumpIfLess(Reg, Off),
    /// `pc += off32` (offset relative to this instruction)
    Jump(Off),
    /// `acc = acc + imm32`. Like V8's `AddSmi`, it saves the operand fetch
    /// and its type check.
    AddSmi(Imm),
    /// `if acc < imm32 { pc += off32 }` (offset relative to this instruction)
    JumpIfLessSmi(Imm, Off),
    /// `Jump` backwards: a loop's back edge. Like V8's `JumpLoop`, the loop
    /// forms count iterations in the interpreter, to tier up hot loops into
    /// the JIT. The assembler emits them for jumps to already-bound labels.
    JumpLoop(Off),
    /// `JumpIfLess` backwards.
    JumpIfLessLoop(Reg, Off),
    /// `JumpIfLessSmi` backwards.
    JumpIfLessSmiLoop(Imm, Off),
    /// Return `acc` to the caller, or to the host from the outermost frame.
    Return(),
    /// Throw `acc`.
    Throw(),
    /// `acc = typeof acc`.
    TypeOf(),
    /// `acc = r[a] % acc`
    Mod(Reg),
    /// `acc = r[a] & acc`
    BitAnd(Reg),
    /// `acc = r[a] | acc`
    BitOr(Reg),
    /// `acc = r[a] ^ acc`
    BitXor(Reg),
    /// `acc = r[a] << acc`
    ShiftLeft(Reg),
    /// `acc = r[a] >> acc`
    ShiftRight(Reg),
    /// `acc = r[a] >>> acc`
    ShiftRightLogical(Reg),
    /// `acc = +acc` (ToNumber)
    ToNumber(),
    /// `acc = -acc`
    Negate(),
    /// `acc = ~acc`
    BitNot(),
    /// `acc` = the function's upvalue `k` (an enclosing function's
    /// variable).
    LdaUpvalue(Upvalue),
    /// Upvalue `k` = `acc`.
    StaUpvalue(Upvalue),

    // ---- Constants and registers ----
    /// `acc = undefined`
    LdaUndefined(),
    /// `acc = null`
    LdaNull(),
    /// `acc = true`
    LdaTrue(),
    /// `acc = false`
    LdaFalse(),
    /// `r[b] = r[a]`
    Mov(Reg, Reg),

    // ---- Arithmetic and comparisons ----
    /// `acc = acc % imm32`
    ModSmi(Imm),
    /// `acc = acc & imm32`
    BitAndSmi(Imm),
    /// `acc = acc | imm32`
    BitOrSmi(Imm),
    /// `acc = r[a] < acc`
    TestLessThan(Reg),
    /// `acc = r[a] == acc`
    TestEqual(Reg),
    /// `acc = acc == imm32`
    TestEqualSmi(Imm),

    // ---- Conditional jumps (forward only) ----
    /// `if acc === true { pc += off32 }`; `acc` must be a boolean.
    JumpIfTrue(Off),
    /// `if acc === false { pc += off32 }`; `acc` must be a boolean.
    JumpIfFalse(Off),
    /// `if ToBoolean(acc) { pc += off32 }`
    JumpIfToBooleanTrue(Off),
    /// `if !ToBoolean(acc) { pc += off32 }`
    JumpIfToBooleanFalse(Off),

    // ---- Properties ----
    /// `acc = global.name`, where the inline-cache slot names the property.
    /// A ReferenceError if there is no such property.
    LdaGlobal(Ic),
    /// `global.name = acc`
    StaGlobal(Ic),
    /// `LdaGlobal`, but `undefined` if there is no such property (`typeof
    /// name`).
    LdaGlobalInsideTypeof(Ic),
    /// `acc = r[a].name`
    GetNamed(Reg, Ic),
    /// `r[a].name = acc`
    SetNamed(Reg, Ic),
    /// `acc = r[a][acc]`. The inline cache remembers the receiver's shape
    /// (its elements' type) for the JIT.
    GetKeyed(Reg, AutoIc),
    /// `r[a][r[b]] = acc`. The inline cache remembers a typed array's
    /// element kind for the JIT (see `Vm::set_keyed_miss`).
    SetKeyed(Reg, Reg, AutoIc),

    // ---- Allocation ----
    /// `acc` = a new closure of nested function `f`.
    CreateClosure(Fn),
    /// `acc = []`, with room for `n` elements (a literal's count).
    CreateArray(Count),
    /// `r[a].push(acc)`, `r[a]` an array literal being made: `acc` = its
    /// length after.
    PushLiteral(Reg),
    /// `acc = constants[k]`: a string, or a number that isn't an int32.
    LdaConstant(Const),
    /// `acc` = the enumerable property names of `acc` (an array of
    /// strings): `for … in`'s keys.
    ForInKeys(),
    /// `acc = {}`: a plain object with room for `n` properties in itself
    /// (a literal's count), whose shape the inline cache keeps.
    CreateObject(Count, AutoIc),

    // ---- Calls ----
    /// `acc = r[f](r[w+1], …, r[w+n])` with `this = r[w]`. The calls'
    /// inline cache remembers the last function called, for the JIT to
    /// inline.
    Call(Reg, Reg, Count, AutoIc),
    /// `acc = r[f](r[a], …, r[a+n-1])` with `this = undefined`.
    CallUndefined(Reg, Reg, Count, AutoIc),
    /// `acc = new r[f](r[a], …, r[a+n-1])`
    Construct(Reg, Reg, Count, AutoIc),

    // ---- Arithmetic, group 2 ----
    /// `acc = r[a] - acc`
    Sub(Reg),
    /// `acc = acc - imm32`
    SubSmi(Imm),
    /// `acc = r[a] * acc`
    Mul(Reg),
    /// `acc = acc * imm32`
    MulSmi(Imm),
    /// `acc = r[a] / acc`
    Div(Reg),
    /// `acc = acc / imm32`
    DivSmi(Imm),
    /// `acc = acc << imm32`
    ShiftLeftSmi(Imm),
    /// `acc = acc >> imm32`
    ShiftRightSmi(Imm),
    /// `acc = acc >>> imm32`
    ShiftRightLogicalSmi(Imm),

    // ---- Comparisons, group 2 ----
    /// `acc = r[a] > acc`
    TestGreaterThan(Reg),
    /// `acc = r[a] <= acc`
    TestLessThanOrEqual(Reg),
    /// `acc = r[a] >= acc`
    TestGreaterThanOrEqual(Reg),
    /// `acc = r[a] === acc`
    TestStrictEqual(Reg),
    /// `acc = acc === undefined`
    TestUndefined(),
    /// `acc = acc === null`
    TestNull(),
    /// `acc = acc == null` (null or undefined)
    TestNullish(),

    // ---- Compare-and-jumps, group 2: `acc OP r[a]` / `acc OP imm32` ----
    /// `if acc <= r[a] { pc += off32 }`
    JumpIfLessEqual(Reg, Off),
    /// `if acc > r[a] { pc += off32 }`
    JumpIfGreater(Reg, Off),
    /// `if acc >= r[a] { pc += off32 }`
    JumpIfGreaterEqual(Reg, Off),
    /// `if acc <= imm32 { pc += off32 }`
    JumpIfLessEqualSmi(Imm, Off),
    /// `if acc > imm32 { pc += off32 }`
    JumpIfGreaterSmi(Imm, Off),
    /// `if acc >= imm32 { pc += off32 }`
    JumpIfGreaterEqualSmi(Imm, Off),
    /// `JumpIfLessEqual` backwards.
    JumpIfLessEqualLoop(Reg, Off),
    /// `JumpIfGreater` backwards.
    JumpIfGreaterLoop(Reg, Off),
    /// `JumpIfGreaterEqual` backwards.
    JumpIfGreaterEqualLoop(Reg, Off),
    /// `JumpIfLessEqualSmi` backwards.
    JumpIfLessEqualSmiLoop(Imm, Off),
    /// `JumpIfGreaterSmi` backwards.
    JumpIfGreaterSmiLoop(Imm, Off),
    /// `JumpIfGreaterEqualSmi` backwards.
    JumpIfGreaterEqualSmiLoop(Imm, Off),
    /// `if acc === imm32 { pc += off32 }` (an int32 equal to it, or a
    /// double); `acc` is unchanged. A `switch`'s cases.
    JumpIfStrictEqualSmi(Imm, Off),

    // ---- Superinstructions (see `quicken`) ----
    // Each is a comparison immediately followed by a `JumpIfTrue` or
    // `JumpIfFalse`, which [`quicken`] fuses by rewriting the comparison's
    // opcode byte. The handler does both: it reads the jump's offset from
    // the instruction after it, and either jumps or skips it. The jump
    // instruction stays in place, so offsets and jump targets don't change,
    // and the accumulator ends as the comparison's boolean, as it would.
    /// `TestLessThan r` + `JumpIfTrue`.
    TestLessThanJumpIfTrue(Reg),
    /// `TestLessThan r` + `JumpIfFalse`.
    TestLessThanJumpIfFalse(Reg),
    /// `TestEqual r` + `JumpIfTrue`.
    TestEqualJumpIfTrue(Reg),
    /// `TestEqual r` + `JumpIfFalse`.
    TestEqualJumpIfFalse(Reg),
    /// `TestEqualSmi k` + `JumpIfTrue`.
    TestEqualSmiJumpIfTrue(Imm),
    /// `TestEqualSmi k` + `JumpIfFalse`.
    TestEqualSmiJumpIfFalse(Imm),
    TestGreaterThanJumpIfTrue(Reg),
    TestGreaterThanJumpIfFalse(Reg),
    TestLessThanOrEqualJumpIfTrue(Reg),
    TestLessThanOrEqualJumpIfFalse(Reg),
    TestGreaterThanOrEqualJumpIfTrue(Reg),
    TestGreaterThanOrEqualJumpIfFalse(Reg),
    TestStrictEqualJumpIfTrue(Reg),
    TestStrictEqualJumpIfFalse(Reg),
    TestUndefinedJumpIfTrue(),
    TestUndefinedJumpIfFalse(),
    TestNullJumpIfTrue(),
    TestNullJumpIfFalse(),
    TestNullishJumpIfTrue(),
    TestNullishJumpIfFalse(),

    // ---- Added later, last so the groups above stay contiguous ----
    /// `r[a]` = the call's `arguments` object (an array of the arguments
    /// passed, extra ones included). First in a function that reads
    /// `arguments`; such a function runs only in the interpreter.
    CreateArguments(Reg),
    /// `acc = r[a] instanceof acc`
    TestInstanceOf(Reg),
    /// `acc = r[a] in acc`
    TestIn(Reg),
    /// `acc = delete r[a][acc]`
    DeleteProperty(Reg),
    /// `acc = delete <global named acc>`
    DeleteGlobal(),
    /// Initialize the global scope's block-scoped binding the
    /// inline-cache slot names (a script's top-level `let`, `const` or
    /// class) to `acc`.
    InitGlobal(Ic),
    /// Global function declaration (`CreateGlobalFunctionBinding`, ES2026
    /// §9.1.1.4.18): `acc` is the newly created function closure, `Ic` names
    /// the binding, and `Count` is `1` if configurable (`eval`) or `0`
    /// (script). On exotic globals performs `DefinePropertyOrThrow` followed
    /// by sloppy `Set`; on ordinary globals stores into the declared slot.
    CreateGlobalFunctionBinding(Ic, Count),
    /// Global `var` or Annex B block-function binding
    /// (`CreateGlobalVarBinding`, ES2026 §9.1.1.4.17): `Ic` names the
    /// binding and `Count` is `1` if configurable (`eval`) or `0` (script).
    /// Skips if blocked by a lexical binding, already an own property, or the
    /// global is non-extensible; on exotic globals performs
    /// `DefinePropertyOrThrow(undefined)` followed by `Set(undefined, false)`.
    CreateGlobalVarBinding(Ic, Count),
    /// Resolve a global assignment target before evaluating its RHS
    /// (`ResolveBinding`, ES2026 §13.15.2): `undefined` on plain globals or
    /// lexical bindings; on exotic globals performs `HasProperty` and returns
    /// `true` (existing) or `false` (unresolvable).
    ResolveGlobal(Ic),
    /// Store `acc` into global `Ic` using the resolution result in `Reg`
    /// produced by `ResolveGlobal`.
    StaGlobalResolved(Reg, Ic),
    /// Store `acc` into global `Ic` when no RHS evaluation occurred between
    /// `ResolveBinding` and `PutValue` (literal RHS or already-evaluated
    /// loop/pattern value): identical fast path to `StaGlobal`; on exotic
    /// globals performs `HasProperty` before `SetMutableBinding`/`PutValue`.
    StaGlobalAssign(Ic),
    /// Define the getter (`k` 0) or setter (1) `acc` of `r[a]`'s property
    /// named by constant `c` (an object literal's `get`/`set`).
    DefineAccessor(Reg, Const, Count),
    /// `acc` = the function object running (a named function expression's
    /// own name). Such a function runs only in the interpreter.
    LdaCallee(),
    /// `acc` = a new `RegExp` of pattern and flags constants `p`, `f` (a
    /// regular expression literal).
    CreateRegExp(Const, Const),
    /// `acc = r[f](r[w+1], arguments)` with `this = r[w]`, where
    /// `arguments` is the frame's own arguments, extra ones included:
    /// `g.apply(x, arguments)` in a function that reads `arguments` only
    /// that way (and so makes no `arguments` object). When `r[f]` is
    /// `Function.prototype.apply` and `r[w]` a bytecode function, that is
    /// called with the arguments as they are; otherwise the object is made
    /// into `r[w+2]` and the call is `Call`'s, with `n` 2. Laid out as
    /// `Call`, whose size it has (`CreateArguments` reads either).
    CallApplyArguments(Reg, Reg, Count, AutoIc),
    /// The whole code of a function not compiled yet (`asm::LazyFn`):
    /// compile it, and run it in this frame. Never compiled by the JIT.
    CompileLazy(),
    /// `acc = INTRINSICS[k](r[f..f + n])` (see `crate::intrinsics`).
    Intrinsic(Count, Reg, Count),
    /// GetIterator for `for … of` and an array pattern: the iterable in
    /// `r`, then `r` and `r + 1` its iteration's state. An array iterated
    /// by the builtins (see `symbol::iterator_open`) leaves itself in `r`
    /// and the next index in `r + 1`, with no iterator object, as
    /// JavaScriptCore's `op_iterator_open` does; anything else an
    /// iterator record in `r` (and `undefined` in `r + 1`). `acc` is
    /// `undefined` after: a copy of what it held, kept across the open's
    /// safepoint, is one a collection moving cells wouldn't update.
    IteratorOpen(Reg),
    /// The step of `IteratorOpen r`'s iteration: `acc` = the next value,
    /// or `HOLE` when done (or when `r` is `undefined`: a pattern's
    /// iteration done).
    IteratorNext(Reg),
    /// `acc` = an array of the frame's arguments from the `k`th on (a
    /// rest parameter's).
    CreateRest(Count),
    /// `acc = HOLE` (a block-scoped binding's value before its
    /// declaration: see `Value::HOLE`).
    LdaHole(),
    /// Throw a ReferenceError if `acc` is `HOLE`: the variable named by
    /// constant `c` is read before its declaration.
    CheckHole(Const),
    /// Close the open upvalue of register `r`, if any: closures that
    /// captured it keep its value, and the register starts a new binding
    /// (a loop's block-scoped variable, per iteration).
    CloseUpvalue(Reg),
    /// `acc = new.target`: a function's first instruction, if it reads it
    /// (see `Vm::new_target`).
    LdaNewTarget(),
    /// A generator's start (its parameters set): `r` = a new generator
    /// object, which keeps this frame; the frame returns it (see
    /// `generator`).
    InitialYield(Reg),
    /// `yield acc`: generator `r` keeps this frame, which returns `acc`;
    /// resumed, it goes on from the next instruction with the value sent.
    Yield(Reg),
    /// `r` = a sloppy function's `arguments`, its elements mapped to the
    /// parameters while the frame runs (see `Vm::mapped_args`).
    CreateMappedArguments(Reg),
    /// An async function's start (its parameters set): as `InitialYield`,
    /// then its coroutine run to its first `await`; the frame returns its
    /// promise (see `generator::async_start`).
    AsyncStart(Reg),
    /// `acc = acc - 1` (`--`: `SubSmi 1` but for a BigInt, which `x - 1`
    /// can't take).
    Dec(),
    /// `acc = ToNumeric(acc)`: a postfix `++`'s or `--`'s old value (a
    /// number, or a BigInt).
    ToNumeric(),
    /// `acc` = whether `for … in`'s key `r[a]` is still to visit in object
    /// `acc`: it still has the property, not deleted since the keys were
    /// listed (always true of a primitive, and of a proxy or an object
    /// with one on its prototype chain, whose traps aren't run). Laid out
    /// as `TestIn`, as which the JIT reads it.
    ForInHas(Reg),

    // ---- Superinstructions of the interpreter alone (see `quicken`) ----
    // Laid out as their first instruction, the rest kept after them: the
    // JIT reads them as their `plain` form, and a handler that can't do the
    // whole goes on as the first instruction alone.
    /// `Ldar r; Inc; Star r` (a statement's `r++`): `r += 1` in place for
    /// an int32, the result in `acc`.
    LdarIncStar(Reg),
    /// `Ldar r; Dec; Star r`.
    LdarDecStar(Reg),
    /// `Star r; Ldar s`: the `Star`'s handler goes straight on to the
    /// `Ldar`'s, with no dispatch between them.
    StarLdar(Reg),
    /// `Star r; Ldar s; Inc; Star s`: the `Star`, then `LdarIncStar`'s
    /// handler directly.
    StarLdarIncStar(Reg),
    /// `Star r; Ldar s; Dec; Star s`.
    StarLdarDecStar(Reg),
    /// `Ldar r; Inc; Star r; Ldar r` (a loop's `i++` before its test).
    LdarIncStarLdar(Reg),
    /// `Ldar r; Dec; Star r; Ldar r`.
    LdarDecStarLdar(Reg),
    /// `Ldar r; ToNumeric; Star t; Inc; Star r` (`r++`'s value kept in
    /// `t`): an int32 `r` incremented in place, `t` the old value, `acc`
    /// the new one.
    PostIncStar(Reg),
    /// `Ldar r; ToNumeric; Star t; Dec; Star r`.
    PostDecStar(Reg),
    /// `PostIncStar`'s sequence and `Ldar t` (`a[i++]`): `acc` the old value.
    PostIncLdar(Reg),
    /// `PostDecStar`'s sequence and `Ldar t`.
    PostDecLdar(Reg),
    /// `GetNamed o, n; Star r`: a cache hit writes `r` too, past the `Star`.
    GetNamedStar(Reg, Ic),
    /// `GetNamed o, n; Star r; GetNamed …` (`a.b.c`): a hit goes straight
    /// on to the second `GetNamed`'s handler.
    GetNamedStarGetNamed(Reg, Ic),
    /// `Star r; GetNamed …`: the `Star`, then the `GetNamed`'s handler.
    StarGetNamed(Reg),
    /// `Star r; GetNamed …; Star s`: the `Star`, then `GetNamedStar`'s.
    StarGetNamedStar(Reg),
    // The pairs of `PAIRS`: an instruction and the `Star` of its result,
    // whose fast path writes the register too, past the `Star` (a slow
    // path dispatches to it); a `Star`, `Ldar` or `LdaUndefined` and the
    // instruction after it, whose handler it calls directly.
    /// `Add r; Star s`.
    AddStar(Reg),
    /// `Sub r; Star s`.
    SubStar(Reg),
    /// `Mul r; Star s`.
    MulStar(Reg),
    /// `BitOrSmi k; Star s`.
    BitOrSmiStar(Imm),
    /// `ShiftRightSmi k; Star s`.
    ShiftRightSmiStar(Imm),
    /// `GetKeyed o; Star s`.
    GetKeyedStar(Reg, AutoIc),
    /// `LdaGlobal n; Star s`.
    LdaGlobalStar(Ic),
    /// `LdaUpvalue u; Star s`.
    LdaUpvalueStar(Upvalue),
    /// `Star r; LdaUpvalue u`.
    StarLdaUpvalue(Reg),
    /// `Star r; LdaGlobal n`.
    StarLdaGlobal(Reg),
    /// `Star r; LdaSmi k`.
    StarLdaSmi(Reg),
    /// `Star r; Mov s, t`.
    StarMov(Reg),
    /// `Star r; Call …`.
    StarCall(Reg),
    /// `Ldar r; GetKeyed o`.
    LdarGetKeyed(Reg),
    /// `Ldar r; SetNamed o, n`.
    LdarSetNamed(Reg),
    /// `Ldar r; Add s`.
    LdarAdd(Reg),
    /// `Ldar r; Mul s`.
    LdarMul(Reg),
    /// `Ldar r; AddSmi k`.
    LdarAddSmi(Reg),
    /// `Ldar r; ShiftRightSmi k`.
    LdarShiftRightSmi(Reg),
    /// `Ldar r; Return`.
    LdarReturn(Reg),
    /// `LdaUndefined; Return`.
    LdaUndefinedReturn(),

    // ---- Classes ----
    /// `acc` = the prototype of `acc`, a class: GetSuperConstructor, read
    /// before `super(…)`'s arguments run (ECMA-262 13.3.7.1, steps 2-3);
    /// a TypeError if `acc` is no object. (A class is an ordinary object:
    /// no trap runs.)
    SuperConstructor(),

    // ---- Proper tail calls (`js::set_tail_calls`) ----
    /// `Call` in tail position (ECMA-262 15.10.1 IsInTailPosition): the
    /// callee's frame takes this one's place (PrepareForTailCall, 15.10.3),
    /// when the interpreter can do that (see `interp::op_tail_call`);
    /// otherwise a `Call`, which the `Return` after it ends. Laid out as
    /// `Call`, its plain form.
    TailCall(Reg, Reg, Count, AutoIc),
    /// `CallUndefined` in tail position: see `TailCall`.
    TailCallUndefined(Reg, Reg, Count, AutoIc),
}

/// Superinstructions of two instructions that `quicken` makes wherever
/// they meet, unless a fusion of its own applies first: `(fused, first,
/// second)`. Each has its first instruction's operands.
const PAIRS: [(Op, Op, Op); 21] = [
    (Op::AddStar, Op::Add, Op::Star),
    (Op::SubStar, Op::Sub, Op::Star),
    (Op::MulStar, Op::Mul, Op::Star),
    (Op::BitOrSmiStar, Op::BitOrSmi, Op::Star),
    (Op::ShiftRightSmiStar, Op::ShiftRightSmi, Op::Star),
    (Op::GetKeyedStar, Op::GetKeyed, Op::Star),
    (Op::LdaGlobalStar, Op::LdaGlobal, Op::Star),
    (Op::LdaUpvalueStar, Op::LdaUpvalue, Op::Star),
    (Op::StarLdaUpvalue, Op::Star, Op::LdaUpvalue),
    (Op::StarLdaGlobal, Op::Star, Op::LdaGlobal),
    (Op::StarLdaSmi, Op::Star, Op::LdaSmi),
    (Op::StarMov, Op::Star, Op::Mov),
    (Op::StarCall, Op::Star, Op::Call),
    (Op::LdarGetKeyed, Op::Ldar, Op::GetKeyed),
    (Op::LdarSetNamed, Op::Ldar, Op::SetNamed),
    (Op::LdarAdd, Op::Ldar, Op::Add),
    (Op::LdarMul, Op::Ldar, Op::Mul),
    (Op::LdarAddSmi, Op::Ldar, Op::AddSmi),
    (Op::LdarShiftRightSmi, Op::Ldar, Op::ShiftRightSmi),
    (Op::LdarReturn, Op::Ldar, Op::Return),
    (Op::LdaUndefinedReturn, Op::LdaUndefined, Op::Return),
];

/// The first and second instructions of `PAIRS` superinstruction `op`.
pub const fn pair(op: Op) -> Option<(Op, Op)> {
    let mut i = 0;
    while i < PAIRS.len() {
        if PAIRS[i].0 as u8 == op as u8 {
            return Some((PAIRS[i].1, PAIRS[i].2));
        }
        i += 1;
    }
    None
}

/// The `PAIRS` superinstruction of `first` followed by `second`.
fn paired(first: Op, second: Op) -> Option<Op> {
    PAIRS.iter().find(|p| p.1 == first && p.2 == second).map(|p| p.0)
}

impl Op {
    /// Decode an opcode byte.
    pub fn from_u8(b: u8) -> Option<Op> {
        Self::ALL.get(b as usize).copied()
    }

    /// The opcode named `name` (its mnemonic).
    pub fn from_name(name: &str) -> Option<Op> {
        Self::ALL.iter().copied().find(|op| op.name() == name)
    }

    /// Total encoded length in bytes, opcode included.
    pub const fn size(self) -> usize {
        SIZES[self as usize] as usize
    }

    /// Whether it is a loop's back edge (`JumpLoop`, `JumpIfLessLoop`, …).
    pub const fn is_loop(self) -> bool {
        matches!(
            self,
            Op::JumpLoop
                | Op::JumpIfLessLoop
                | Op::JumpIfLessSmiLoop
                | Op::JumpIfLessEqualLoop
                | Op::JumpIfGreaterLoop
                | Op::JumpIfGreaterEqualLoop
                | Op::JumpIfLessEqualSmiLoop
                | Op::JumpIfGreaterSmiLoop
                | Op::JumpIfGreaterEqualSmiLoop
        )
    }

    /// The plain form of a loop opcode (`JumpLoop` → `Jump`, …) or of a
    /// superinstruction (`TestLessThanJumpIfTrue` → `TestLessThan`); any
    /// other opcode as is. They behave the same apart from counting
    /// iterations or dispatching once less. (A tail call's is its call,
    /// which it is but for the frame it reuses.)
    pub const fn plain(self) -> Op {
        match self {
            Op::JumpLoop => Op::Jump,
            Op::JumpIfLessLoop => Op::JumpIfLess,
            Op::JumpIfLessSmiLoop => Op::JumpIfLessSmi,
            Op::JumpIfLessEqualLoop => Op::JumpIfLessEqual,
            Op::JumpIfGreaterLoop => Op::JumpIfGreater,
            Op::JumpIfGreaterEqualLoop => Op::JumpIfGreaterEqual,
            Op::JumpIfLessEqualSmiLoop => Op::JumpIfLessEqualSmi,
            Op::JumpIfGreaterSmiLoop => Op::JumpIfGreaterSmi,
            Op::JumpIfGreaterEqualSmiLoop => Op::JumpIfGreaterEqualSmi,
            Op::TestGreaterThanJumpIfTrue | Op::TestGreaterThanJumpIfFalse => Op::TestGreaterThan,
            Op::TestLessThanOrEqualJumpIfTrue | Op::TestLessThanOrEqualJumpIfFalse => Op::TestLessThanOrEqual,
            Op::TestGreaterThanOrEqualJumpIfTrue | Op::TestGreaterThanOrEqualJumpIfFalse => Op::TestGreaterThanOrEqual,
            Op::TestStrictEqualJumpIfTrue | Op::TestStrictEqualJumpIfFalse => Op::TestStrictEqual,
            Op::TestUndefinedJumpIfTrue | Op::TestUndefinedJumpIfFalse => Op::TestUndefined,
            Op::TestNullJumpIfTrue | Op::TestNullJumpIfFalse => Op::TestNull,
            Op::TestNullishJumpIfTrue | Op::TestNullishJumpIfFalse => Op::TestNullish,
            Op::TestLessThanJumpIfTrue | Op::TestLessThanJumpIfFalse => Op::TestLessThan,
            Op::TestEqualJumpIfTrue | Op::TestEqualJumpIfFalse => Op::TestEqual,
            Op::TestEqualSmiJumpIfTrue | Op::TestEqualSmiJumpIfFalse => Op::TestEqualSmi,
            Op::LdarIncStar | Op::LdarDecStar | Op::LdarIncStarLdar | Op::LdarDecStarLdar => Op::Ldar,
            Op::PostIncStar | Op::PostDecStar | Op::PostIncLdar | Op::PostDecLdar => Op::Ldar,
            Op::StarLdar | Op::StarLdarIncStar | Op::StarLdarDecStar => Op::Star,
            Op::StarGetNamed | Op::StarGetNamedStar => Op::Star,
            Op::GetNamedStar | Op::GetNamedStarGetNamed => Op::GetNamed,
            Op::TailCall => Op::Call,
            Op::TailCallUndefined => Op::CallUndefined,
            op => match pair(op) {
                Some((first, _)) => first,
                None => op,
            },
        }
    }

    /// The superinstruction for `self` followed by `next`, if there is one.
    pub const fn fused_with(self, next: Op) -> Option<Op> {
        Some(match (self, next) {
            (Op::TestLessThan, Op::JumpIfTrue) => Op::TestLessThanJumpIfTrue,
            (Op::TestLessThan, Op::JumpIfFalse) => Op::TestLessThanJumpIfFalse,
            (Op::TestEqual, Op::JumpIfTrue) => Op::TestEqualJumpIfTrue,
            (Op::TestEqual, Op::JumpIfFalse) => Op::TestEqualJumpIfFalse,
            (Op::TestEqualSmi, Op::JumpIfTrue) => Op::TestEqualSmiJumpIfTrue,
            (Op::TestEqualSmi, Op::JumpIfFalse) => Op::TestEqualSmiJumpIfFalse,
            (Op::TestGreaterThan, Op::JumpIfTrue) => Op::TestGreaterThanJumpIfTrue,
            (Op::TestGreaterThan, Op::JumpIfFalse) => Op::TestGreaterThanJumpIfFalse,
            (Op::TestLessThanOrEqual, Op::JumpIfTrue) => Op::TestLessThanOrEqualJumpIfTrue,
            (Op::TestLessThanOrEqual, Op::JumpIfFalse) => Op::TestLessThanOrEqualJumpIfFalse,
            (Op::TestGreaterThanOrEqual, Op::JumpIfTrue) => Op::TestGreaterThanOrEqualJumpIfTrue,
            (Op::TestGreaterThanOrEqual, Op::JumpIfFalse) => Op::TestGreaterThanOrEqualJumpIfFalse,
            (Op::TestStrictEqual, Op::JumpIfTrue) => Op::TestStrictEqualJumpIfTrue,
            (Op::TestStrictEqual, Op::JumpIfFalse) => Op::TestStrictEqualJumpIfFalse,
            (Op::TestUndefined, Op::JumpIfTrue) => Op::TestUndefinedJumpIfTrue,
            (Op::TestUndefined, Op::JumpIfFalse) => Op::TestUndefinedJumpIfFalse,
            (Op::TestNull, Op::JumpIfTrue) => Op::TestNullJumpIfTrue,
            (Op::TestNull, Op::JumpIfFalse) => Op::TestNullJumpIfFalse,
            (Op::TestNullish, Op::JumpIfTrue) => Op::TestNullishJumpIfTrue,
            (Op::TestNullish, Op::JumpIfFalse) => Op::TestNullishJumpIfFalse,
            _ => return None,
        })
    }

    /// The loop form of a jump opcode.
    const fn looping(self) -> Op {
        match self {
            Op::Jump => Op::JumpLoop,
            Op::JumpIfLess => Op::JumpIfLessLoop,
            Op::JumpIfLessSmi => Op::JumpIfLessSmiLoop,
            Op::JumpIfLessEqual => Op::JumpIfLessEqualLoop,
            Op::JumpIfGreater => Op::JumpIfGreaterLoop,
            Op::JumpIfGreaterEqual => Op::JumpIfGreaterEqualLoop,
            Op::JumpIfLessEqualSmi => Op::JumpIfLessEqualSmiLoop,
            Op::JumpIfGreaterSmi => Op::JumpIfGreaterSmiLoop,
            Op::JumpIfGreaterEqualSmi => Op::JumpIfGreaterEqualSmiLoop,
            op => op,
        }
    }
}

/// Fuse comparison + conditional-jump pairs, `Ldar r; Inc; Star r` and
/// its `Dec`, and `Star r; Ldar s` into superinstructions, in place (see the
/// superinstruction opcodes). Only opcode bytes change, so
/// the result is equivalent instruction by instruction; a pair whose jump
/// is also a jump target still works, as the jump stays. Idempotent.
///
/// # Panics
/// On an invalid opcode or a truncated instruction.
pub fn quicken(code: &mut [u8]) {
    let mut pc = 0;
    while pc < code.len() {
        let op = Op::from_u8(code[pc]).expect("bad opcode").plain();
        let next = pc + op.size();
        assert!(next <= code.len(), "truncated instruction at {pc}");
        if next < code.len()
            && let Some(q) = op.fused_with(Op::from_u8(code[next]).expect("bad opcode"))
        {
            code[pc] = q as u8;
        } else if op == Op::Ldar
            && let Some(q) = in_place(code, pc)
        {
            code[pc] = (if reloads(code, pc) {
                if q == Op::LdarIncStar { Op::LdarIncStarLdar } else { Op::LdarDecStarLdar }
            } else {
                q
            }) as u8;
        } else if op == Op::Ldar
            && let Some(q) = post_inc(code, pc)
        {
            code[pc] = q as u8;
        } else if op == Op::GetNamed
            && next + Op::Star.size() <= code.len()
            && Op::from_u8(code[next]).map(Op::plain) == Some(Op::Star)
        {
            let after = next + Op::Star.size();
            let chain = after < code.len() && Op::from_u8(code[after]).map(Op::plain) == Some(Op::GetNamed);
            code[pc] = if chain { Op::GetNamedStarGetNamed } else { Op::GetNamedStar } as u8;
        } else if op == Op::Star && next < code.len() && code[next] == Op::GetNamed as u8 {
            let after = next + Op::GetNamed.size();
            let star = after < code.len() && Op::from_u8(code[after]).map(Op::plain) == Some(Op::Star);
            code[pc] = if star { Op::StarGetNamedStar } else { Op::StarGetNamed } as u8;
        } else if op == Op::Star
            && next < code.len()
            && code[next] == Op::Ldar as u8
            && let Some(q) = in_place(code, next)
        {
            code[pc] = if q == Op::LdarIncStar { Op::StarLdarIncStar } else { Op::StarLdarDecStar } as u8;
        } else if op == Op::Star
            && next < code.len()
            && code[next] == Op::Ldar as u8
            && in_place(code, next).is_none()
            && post_inc(code, next).is_none()
        {
            // (Not an in-place `++`'s `Ldar`, nor a postfix `++`'s, which
            // `StarLdar` would run as a plain one.)
            code[pc] = Op::StarLdar as u8;
        } else if next < code.len()
            && code[pc] == op as u8
            // (Not a `Star` and a tail call, which `StarCall` would make a
            // plain one.)
            && !matches!(Op::from_u8(code[next]), Some(Op::TailCall | Op::TailCallUndefined))
            && let Some(q) = paired(op, Op::from_u8(code[next]).expect("bad opcode").plain())
        {
            code[pc] = q as u8;
        }
        pc = next;
    }
}

/// The fused form of a postfix `r++` (or `--`) whose old value is kept in
/// a register, `Ldar r; ToNumeric; Star t; Inc; Star r` and maybe `Ldar t`,
/// at `pc`, if that's what is there.
pub fn post_inc(code: &[u8], pc: usize) -> Option<Op> {
    let plain = |k: usize| code.get(k).and_then(|&b| Op::from_u8(b)).map(Op::plain);
    let r = *code.get(pc + 1)?;
    let tn = pc + Op::Ldar.size();
    let st = tn + Op::ToNumeric.size();
    let inc = st + Op::Star.size();
    let sr = inc + Op::Inc.size();
    let after = sr + Op::Star.size();
    if plain(pc) != Some(Op::Ldar)
        || plain(tn) != Some(Op::ToNumeric)
        || plain(st) != Some(Op::Star)
        || plain(sr) != Some(Op::Star)
        || code.get(sr + 1) != Some(&r)
        || code.get(st + 1) == Some(&r)
    {
        return None;
    }
    let t = code[st + 1];
    let ldar_t = plain(after) == Some(Op::Ldar) && code.get(after + 1) == Some(&t);
    match (Op::from_u8(code[inc])?, ldar_t) {
        (Op::Inc, false) => Some(Op::PostIncStar),
        (Op::Dec, false) => Some(Op::PostDecStar),
        (Op::Inc, true) => Some(Op::PostIncLdar),
        (Op::Dec, true) => Some(Op::PostDecLdar),
        _ => None,
    }
}

/// Whether the in-place `++` at `pc` is followed by an `Ldar` of its own
/// register.
pub fn reloads(code: &[u8], pc: usize) -> bool {
    let next = pc + Op::Ldar.size() + Op::Inc.size() + Op::Star.size();
    code.get(next).and_then(|&b| Op::from_u8(b)).map(Op::plain) == Some(Op::Ldar)
        && code.get(next + 1) == code.get(pc + 1)
}

/// The in-place form of `Ldar r; Inc; Star r` (or `Dec`) at `pc`, if that's
/// what is there.
pub fn in_place(code: &[u8], pc: usize) -> Option<Op> {
    let (ldar, mid) = (Op::Ldar.size(), Op::Inc.size());
    let star = pc + ldar + mid;
    if Op::from_u8(code[pc])?.plain() != Op::Ldar
        || star + Op::Star.size() > code.len()
        || code[star] != Op::Star as u8
        || code[star + 1] != code[pc + 1]
    {
        return None;
    }
    match Op::from_u8(code[pc + ldar])? {
        Op::Inc => Some(Op::LdarIncStar),
        Op::Dec => Some(Op::LdarDecStar),
        _ => None,
    }
}

/// An operand value for [`Assembler::emit`].
#[derive(Clone, Copy, Debug)]
pub enum Arg {
    Reg(u8),
    Imm(i32),
    Label(Label),
    Index(u32),
    Count(u8),
}

/// A tiny assembler with backpatched labels.
#[derive(Default, Clone)]
pub struct Assembler {
    code: Vec<u8>,
    labels: Vec<Option<usize>>,
    /// (position of the offset field, label, start of the instruction)
    fixups: Vec<(usize, usize, usize)>,
}

#[derive(Clone, Copy, Debug)]
pub struct Label(usize);

impl Assembler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn label(&mut self) -> Label {
        self.labels.push(None);
        Label(self.labels.len() - 1)
    }

    pub fn bind(&mut self, l: Label) {
        self.labels[l.0] = Some(self.code.len());
    }

    fn op(&mut self, op: Op) -> &mut Self {
        self.code.push(op as u8);
        self
    }

    fn reg(&mut self, r: u8) -> &mut Self {
        self.code.push(r);
        self
    }

    fn imm(&mut self, v: i32) -> &mut Self {
        self.code.extend_from_slice(&v.to_le_bytes());
        self
    }

    /// Emit a placeholder offset for the jump instruction that starts at `start`.
    fn jump_to(&mut self, start: usize, l: Label) {
        let at = self.code.len();
        self.code.extend_from_slice(&0i32.to_le_bytes());
        self.fixups.push((at, l.0, start));
    }

    pub fn nop(&mut self) -> &mut Self {
        self.op(Op::Nop)
    }
    pub fn lda_smi(&mut self, v: i32) -> &mut Self {
        self.op(Op::LdaSmi).imm(v)
    }
    pub fn ldar(&mut self, r: u8) -> &mut Self {
        self.op(Op::Ldar).reg(r)
    }
    pub fn star(&mut self, r: u8) -> &mut Self {
        self.op(Op::Star).reg(r)
    }
    pub fn add(&mut self, r: u8) -> &mut Self {
        self.op(Op::Add).reg(r)
    }
    pub fn inc(&mut self) -> &mut Self {
        self.op(Op::Inc)
    }
    /// `op`, or its loop form if `l` is already bound (a backward jump).
    fn jump_op(&self, op: Op, l: Label) -> Op {
        if self.labels[l.0].is_some() { op.looping() } else { op }
    }

    pub fn jump_if_less(&mut self, r: u8, l: Label) -> &mut Self {
        let start = self.code.len();
        let op = self.jump_op(Op::JumpIfLess, l);
        self.op(op).reg(r).jump_to(start, l);
        self
    }
    pub fn add_smi(&mut self, v: i32) -> &mut Self {
        self.op(Op::AddSmi).imm(v)
    }
    pub fn jump_if_less_smi(&mut self, v: i32, l: Label) -> &mut Self {
        let start = self.code.len();
        let op = self.jump_op(Op::JumpIfLessSmi, l);
        self.op(op).imm(v).jump_to(start, l);
        self
    }
    pub fn jump(&mut self, l: Label) -> &mut Self {
        let start = self.code.len();
        let op = self.jump_op(Op::Jump, l);
        self.op(op).jump_to(start, l);
        self
    }
    pub fn ret(&mut self) -> &mut Self {
        self.op(Op::Return)
    }

    /// Emit `op` with `args`, which must match its operand kinds. A jump to
    /// an already-bound label takes the loop form; only `Jump` and the
    /// compare-and-jumps (`JumpIfLess`, `JumpIfGreaterEqualSmi`, …) have one.
    pub fn emit(&mut self, op: Op, args: &[Arg]) -> &mut Self {
        let kinds = op.operands();
        assert_eq!(kinds.len(), args.len(), "{op:?} takes {} operands", kinds.len());
        let start = self.code.len();
        // (A tail call as it is: it differs from its plain form.)
        let mut op = if matches!(op, Op::TailCall | Op::TailCallUndefined) { op } else { op.plain() };
        for a in args {
            if let Arg::Label(l) = *a
                && self.labels[l.0].is_some()
            {
                assert_ne!(op.looping(), op, "{op:?} cannot jump backwards");
                op = op.looping();
            }
        }
        self.op(op);
        for (k, a) in kinds.iter().zip(args) {
            match (k, *a) {
                (Operand::Reg, Arg::Reg(r)) => {
                    self.reg(r);
                }
                (Operand::Count, Arg::Count(n)) => {
                    self.reg(n);
                }
                (Operand::Imm, Arg::Imm(v)) => {
                    self.imm(v);
                }
                (Operand::Off, Arg::Label(l)) => self.jump_to(start, l),
                (Operand::Ic | Operand::Fn | Operand::AutoIc | Operand::Const | Operand::Upvalue, Arg::Index(i)) => {
                    self.code.extend_from_slice(&i.to_le_bytes());
                }
                (k, a) => panic!("{op:?}: operand {a:?} is not a {k:?}"),
            }
        }
        self
    }

    /// Where the next instruction goes.
    pub fn offset(&self) -> usize {
        self.code.len()
    }

    pub fn finish(mut self) -> Vec<u8> {
        for &(at, label, start) in &self.fixups {
            let target = self.labels[label].expect("unbound label");
            let off = target as i64 - start as i64;
            self.code[at..at + 4].copy_from_slice(&(off as i32).to_le_bytes());
        }
        self.code
    }
}

/// Each opcode's [`Op::size`], from its operands' widths.
const SIZES: [u8; Op::COUNT] = {
    let mut t = [0; Op::COUNT];
    let mut k = 0;
    while k < Op::COUNT {
        let ops = Op::ALL[k].operands();
        let mut n = 1;
        let mut i = 0;
        while i < ops.len() {
            n += ops[i].width();
            i += 1;
        }
        t[k] = n as u8;
        k += 1;
    }
    t
};

#[cfg(test)]
mod tests {
    use super::{Arg, Assembler, Op};

    #[test]
    fn from_u8_round_trips() {
        for (i, op) in Op::ALL.iter().enumerate() {
            assert_eq!(*op as usize, i);
            assert_eq!(Op::from_u8(i as u8), Some(*op));
        }
        assert_eq!(Op::from_u8(Op::COUNT as u8), None);
        for op in Op::ALL {
            assert_eq!(Op::from_name(op.name()), Some(op));
        }
    }

    #[test]
    fn sizes_match_the_original_encodings() {
        assert_eq!(Op::Return.size(), 1);
        assert_eq!(Op::Ldar.size(), 2);
        assert_eq!(Op::LdaSmi.size(), 5);
        assert_eq!(Op::JumpIfLess.size(), 6);
        assert_eq!(Op::JumpIfLessSmi.size(), 9);
        assert_eq!(Op::GetNamed.size(), 6);
        assert_eq!(Op::Call.size(), 8);
    }

    #[test]
    fn pairs_quicken_and_decode_as_their_parts() {
        for &(fused, first, second) in &super::PAIRS {
            assert_eq!(fused.operands(), first.operands(), "{fused:?}");
            assert_eq!((fused.plain(), super::pair(fused)), (first, Some((first, second))));
            // Operand bytes that start no other fusion.
            let mut code = vec![first as u8];
            code.resize(first.size(), 0);
            code.push(second as u8);
            code.resize(first.size() + second.size(), 0);
            let plain = code.clone();
            super::quicken(&mut code);
            assert_eq!(code[0], fused as u8, "{first:?} {second:?}");
            assert_eq!(code[1..], plain[1..]);
            super::quicken(&mut code);
            assert_eq!(code[0], fused as u8, "idempotent");
        }
    }

    #[test]
    fn quicken_rewrites_only_opcode_bytes() {
        let mut a = Assembler::new();
        let out = a.label();
        a.emit(Op::TestLessThan, &[Arg::Reg(1)]);
        a.emit(Op::JumpIfFalse, &[Arg::Label(out)]);
        a.emit(Op::TestEqualSmi, &[Arg::Imm(3)]);
        a.emit(Op::Return, &[]);
        a.bind(out);
        // In place: the same register only. `Star; Ldar`, but not before
        // an in-place `++` (it'd run its `Ldar` as a plain one).
        for (op, r) in [
            (Op::Ldar, Some(2)),
            (Op::Dec, None),
            (Op::Star, Some(2)),
            (Op::Star, Some(3)),
            (Op::Ldar, Some(2)),
            (Op::Inc, None),
            (Op::Star, Some(2)),
            (Op::Ldar, Some(3)),
            (Op::Dec, None),
            (Op::Star, Some(4)),
            (Op::Return, None),
        ] {
            let args: Vec<Arg> = r.map(Arg::Reg).into_iter().collect();
            a.emit(op, &args);
        }
        let plain = a.finish();
        let mut q = plain.clone();
        super::quicken(&mut q);
        let at = plain.len() - 18;
        let changed = [
            (0, Op::TestLessThanJumpIfFalse),
            (at, Op::LdarDecStar),
            (at + 5, Op::StarLdarIncStar),
            (at + 7, Op::LdarIncStar),
            (at + 10, Op::StarLdar),
        ];
        let mut want = plain.clone();
        for (k, op) in changed {
            want[k] = op as u8;
        }
        assert_eq!(q, want);
        let again = q.clone();
        super::quicken(&mut q);
        assert_eq!(q, again);
        for op in Op::ALL {
            assert_eq!(op.size(), op.plain().size(), "{op:?}");
        }
    }

    #[test]
    fn emit_picks_loop_forms_for_backward_jumps() {
        let mut a = Assembler::new();
        let top = a.label();
        let out = a.label();
        a.bind(top);
        a.emit(Op::JumpIfLessSmi, &[Arg::Imm(3), Arg::Label(out)]);
        a.emit(Op::JumpIfLessSmi, &[Arg::Imm(3), Arg::Label(top)]);
        a.bind(out);
        a.emit(Op::Return, &[]);
        let code = a.finish();
        assert_eq!(code[0], Op::JumpIfLessSmi as u8);
        assert_eq!(code[9], Op::JumpIfLessSmiLoop as u8);
        assert_eq!(i32::from_le_bytes(code[14..18].try_into().unwrap()), -9);
    }
}
