//! The text assembly format for bytecode modules, and the module itself.
//!
//! A module is what a JS front end produces from a script: its functions'
//! bytecode, with the names each inline-cache slot looks up and the nested
//! functions each one creates. It is independent of any VM; [`crate::vm::Vm`]
//! loads it, interning names. A binary encoding of the same structure will
//! be the bytecode compiler's output format.
//!
//! The text format (see `bench/bytecode/` for examples):
//!
//! ```text
//! ; comment
//! script                          ; the top-level code
//!         CreateClosure f
//!         StaGlobal f             ; the operand names the property
//!         …
//! end
//!
//! function f(a, b)                ; parameter names only document; r1 = a, r2 = b
//! loop:   Ldar r1                 ; a label, then an instruction
//!         JumpIfLessSmi 10, loop  ; backward jumps get the loop form
//!         Return
//! end
//! ```
//!
//! Registers are `r0` (`this`), then the parameters, then locals and
//! temporaries; a function's register count is the highest one it uses,
//! plus one. Operands are separated by commas: registers, integers, labels,
//! property names (for inline-cache slots) and function names.

use std::collections::HashMap;

use crate::bytecode::{Arg, Assembler, Label, Op, Operand};

/// High bit of the exceptional cleanup target in a handler range.
pub(crate) const FINALLY: u32 = 1 << 31;

/// One function's bytecode and its tables.
#[derive(Clone, Debug)]
pub struct FunctionDef {
    pub name: String,
    pub nparams: u32,
    /// Register count, `r0` (`this`) and the parameters included.
    pub nregs: u32,
    pub code: Vec<u8>,
    /// The property name of each inline-cache slot.
    pub ics: Vec<std::rc::Rc<str>>,
    /// The `SetNamed` slots of object literals' properties, which define
    /// them (see `vm::Code::define_ics`).
    pub defines: Vec<u32>,
    /// Module function index of each nested function (`CreateClosure`'s
    /// operand indexes this).
    pub closures: Vec<usize>,
    /// The constants `LdaConstant` loads.
    pub constants: Vec<Constant>,
    /// Exception handlers: an exception at a bytecode offset in
    /// `start..end` continues at `handler` with its value in `acc` (the
    /// first that covers it: inner `try`s come first). The high bit of the
    /// target marks the exceptional copy of a `finally` block.
    pub handlers: Vec<(u32, u32, u32)>,
    /// The `GetKeyed` and the `SetKeyed` of each `o[k] op= v`, `o[k]++` or
    /// `o[k] ??= v` (bytecode offsets): an object key is converted once
    /// for both (see `Vm::key_cache`).
    pub compound_keys: Vec<(u32, u32)>,
    /// Where each upvalue `CreateClosure` gives the function comes from in
    /// the function creating it: a register (`true`) or an upvalue of its
    /// own (see `vm::Upvalue`).
    pub upvalues: Vec<(bool, u32)>,
    /// Nested functions use some of its variables (they stay in its
    /// registers, which its closures' upvalues point to until it returns).
    pub captures: bool,
    /// Its `arguments` object may be reachable once it has returned (see
    /// `codegen::arguments_escape`): what a mapped one's parameters a
    /// closure captured then are matters (`Vm::release_mapped`).
    pub arguments_escape: bool,
    /// Strict mode code: `this` is passed as is (see `ast::Function::strict`).
    pub strict: bool,
    /// Its parameter list is simple (no default, rest or pattern): if
    /// sloppy, its `arguments` gets the function as `callee`, else the
    /// %ThrowTypeError% accessor (see `builtins::arguments_object_of`).
    pub simple_parameters: bool,
    /// Where it starts in its source (its parameter list's `(`), 1-based
    /// line and column, for `CLOISON_JIT_LOG` and `CLOISON_JIT_DUMP_FN`: (0, 0)
    /// if unknown or neither is set (see `codegen::positions`).
    pub line: u32,
    pub col: u32,
    /// Not compiled yet: compiled from its source at its first call (its
    /// `code` the one `CompileLazy`; `name`, `nparams` and `upvalues` as
    /// compiled).
    pub lazy: Option<LazyFn>,
    /// What it is (see `vm::Code::kind`).
    pub kind: u8,
    /// Its `length` property.
    pub length: u32,
    /// Its source text: the source and the span in it, for
    /// `Function.prototype.toString`; the source as
    /// `js::lex::units_to_string` has its code units (see
    /// [`FunctionDef::text_units`]).
    pub(crate) text: Option<(std::rc::Rc<str>, u32, u32)>,
}

impl FunctionDef {
    /// Its source text's code units (`Function.prototype.toString`'s), if
    /// it has one.
    pub fn text_units(&self) -> Option<Vec<u16>> {
        text_units(&self.text)
    }
}

/// The code units of source text `text` (see [`FunctionDef::text`]).
pub(crate) fn text_units(text: &Option<(std::rc::Rc<str>, u32, u32)>) -> Option<Vec<u16>> {
    let (src, a, b) = text.as_ref()?;
    Some(crate::js::lex::to_units(src.get(*a as usize..*b as usize)?))
}

/// A function to compile when it is first called: its text in the source
/// it came from, and its upvalues' names, in order (see
/// `js::compile_lazy`).
#[derive(Clone, Debug)]
pub struct LazyFn {
    /// The source, as `js::lex::units_to_string` has its code units (see
    /// [`LazyFn::text_units`]).
    pub(crate) source: std::rc::Rc<str>,
    /// The parameter list's `(`, and past the body's `}`: offsets in `source`.
    pub(crate) start: u32,
    pub(crate) end: u32,
    /// A named function expression's name, bound in its body.
    pub own_name: Option<std::rc::Rc<str>>,
    pub upvalues: Vec<std::rc::Rc<str>>,
    /// Those of `upvalues` that are an enclosing named function
    /// expression's own name: immutable (see `codegen::own_name_binding`).
    pub own_names: Vec<std::rc::Rc<str>>,
    /// Nested in strict code.
    pub strict: bool,
}

impl LazyFn {
    /// The code units of its text: from its parameter list's `(` to past
    /// its body's `}`.
    pub fn text_units(&self) -> Vec<u16> {
        crate::js::lex::to_units(&self.source[self.start as usize..self.end as usize])
    }
}

/// A constant: a string or a number (one that isn't an int32).
#[derive(Clone, Debug, PartialEq)]
pub enum Constant {
    Number(f64),
    String(String),
}

impl Constant {
    /// As the text format writes it: a quoted string, or a number Rust
    /// reads back exactly.
    fn text(&self) -> String {
        match self {
            Constant::Number(d) => format!("{d:?}"),
            Constant::String(s) => format!("{s:?}"),
        }
    }

    /// The constant written as `t`, if it is one.
    fn parse(t: &str) -> Option<Constant> {
        if let Some(inner) = t.strip_prefix('"').and_then(|r| r.strip_suffix('"')) {
            let mut out = String::new();
            let mut cs = inner.chars();
            while let Some(c) = cs.next() {
                if c != '\\' {
                    out.push(c);
                    continue;
                }
                match cs.next()? {
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'r' => out.push('\r'),
                    '0' => out.push('\0'),
                    'u' => {
                        // `\u{…}`, as Rust's `{:?}` writes.
                        let rest: String = cs.by_ref().take_while(|&c| c != '}').collect();
                        let hex = rest.strip_prefix('{')?;
                        out.push(char::from_u32(u32::from_str_radix(hex, 16).ok()?)?);
                    }
                    c => out.push(c),
                }
            }
            return Some(Constant::String(out));
        }
        let d = match t {
            "inf" => f64::INFINITY,
            "-inf" => f64::NEG_INFINITY,
            "NaN" => f64::NAN,
            _ => t.parse().ok()?,
        };
        Some(Constant::Number(d))
    }
}

/// `line` up to a `;` comment, but not one in a string.
fn strip_comment(line: &str) -> &str {
    let mut quoted = false;
    let mut escaped = false;
    for (i, c) in line.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            ';' if !quoted => return &line[..i],
            _ => {}
        }
    }
    line
}

#[derive(Clone, Debug)]
pub struct Module {
    pub functions: Vec<FunctionDef>,
    /// Index of the top-level code in `functions`.
    pub script: usize,
    /// The script's `var` and function names: globals made (`undefined`)
    /// before it runs (see `Vm::global_declarations`).
    pub declared: Vec<String>,
    /// Non-Annex-B `var` and top-level function occurrences in source order
    /// (preserving duplicates for exotic global `CanDeclareGlobalVar`
    /// validation; excludes Annex B block-scoped function declarations).
    pub plain_declared: Vec<String>,
    /// Which of `declared` are functions' (declarations at its top level).
    pub function_names: Vec<String>,
    /// Its own block-scoped names (`let`, `const`, `class`): a script's
    /// may not be declared by another script (see `Vm::declare_script`).
    pub lexical: Vec<String>,
    /// Which of `lexical` are `const`s.
    pub constants: Vec<String>,
    /// Which of `declared` only Annex B's functions in blocks declare
    /// (B.3.2.2, B.3.2.3): no `var` where the global scope has a
    /// block-scoped binding of the name (see `Vm::annex_b_skipped`).
    pub annex_b: Vec<String>,
    /// Top-level Annex B block-function declarations in exact source order
    /// (preserving duplicates, matching `Gen::annex_b_slots` 1-to-1) for
    /// interleaved exotic global instantiation before lexical bindings.
    pub annex_b_decls: Vec<String>,
    /// How many upvalues the code of a direct `eval` borrows from the
    /// function it runs in (`js::compile_direct_eval_source`, through
    /// `ast::Program::eval_upvalues`), which is where its own
    /// `LdaUpvalue`s index: its script has no `upvalues` of its own, so
    /// this is the bound those are held to. 0 in every other module,
    /// whose script borrows nothing.
    ///
    /// The front end's own, and only run through `Checked::new_unchecked`:
    /// a script of a module given to [`verify`] has no function to borrow
    /// from (`interp::run_script` leaves the frame's `FUNC` null), so
    /// [`verify`] refuses any value but 0.
    pub eval_upvalues: usize,
}

/// A module safe to run, which [`crate::vm::Vm::run`] takes:
/// `js::compile`'s (right by construction), `asm::parse`'s, or one
/// [`verify`] accepted. It derefs to the module read-only, so code
/// edited after the check can't be run without checking it again.
///
/// ```compile_fail,E0596
/// let mut m = cloison::js::compile("'a' + 'b'").unwrap();
/// m.functions[m.script].constants.clear();
/// ```
///
/// Nor loaded unchecked: `Vm::load` is the crate's own.
///
/// ```compile_fail,E0624
/// let m = cloison::js::compile("0").unwrap().into_inner();
/// cloison::vm::Vm::new().load(m);
/// ```
#[derive(Clone, Debug)]
pub struct Checked(Module);

impl Checked {
    /// `m`, if [`verify`] accepts it.
    pub fn new(m: Module) -> Result<Checked, String> {
        verify(&m)?;
        Ok(Checked(m))
    }

    /// `m`, unchecked.
    ///
    /// # Safety
    /// `m` must be safe to run as `verify` describes, as `js::compile`'s
    /// modules are.
    pub unsafe fn new_unchecked(m: Module) -> Checked {
        Checked(m)
    }

    /// The module, to edit (and check again).
    pub fn into_inner(self) -> Module {
        self.0
    }
}

impl std::ops::Deref for Checked {
    type Target = Module;
    fn deref(&self) -> &Module {
        &self.0
    }
}

/// Assemble a module from its text form.
pub fn parse(src: &str) -> Result<Checked, String> {
    // Pass 1: find the blocks, so `CreateClosure` can name functions
    // defined further down.
    struct Block<'a> {
        name: String,
        params: u32,
        lines: Vec<(usize, &'a str)>,
    }
    let mut blocks: Vec<Block> = Vec::new();
    let mut open: Option<Block> = None;
    for (n, raw) in src.lines().enumerate() {
        let n = n + 1;
        let line = strip_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        match &mut open {
            None => {
                let (name, params) = if line == "script" {
                    ("<script>".to_string(), 0)
                } else if let Some(rest) = line.strip_prefix("function ") {
                    parse_signature(rest).ok_or(format!("line {n}: bad function header"))?
                } else {
                    return Err(format!("line {n}: expected `script` or `function`"));
                };
                if blocks.iter().any(|b| b.name == name) {
                    return Err(format!("line {n}: {name} defined twice"));
                }
                open = Some(Block { name, params, lines: Vec::new() });
            }
            Some(b) if line == "end" => {
                let _ = b;
                blocks.push(open.take().unwrap());
            }
            Some(b) => b.lines.push((n, line)),
        }
    }
    if let Some(b) = open {
        return Err(format!("{} has no `end`", b.name));
    }
    let index: HashMap<&str, usize> = blocks.iter().enumerate().map(|(i, b)| (b.name.as_str(), i)).collect();
    let script = *index.get("<script>").ok_or("no `script` block")?;

    // Pass 2: assemble each block.
    let mut functions = Vec::new();
    for b in &blocks {
        let mut a = Assembler::new();
        let mut labels: HashMap<String, (Label, bool)> = HashMap::new();
        let mut ics: Vec<std::rc::Rc<str>> = Vec::new();
        let mut closures: Vec<usize> = Vec::new();
        let mut constants: Vec<Constant> = Vec::new();
        let mut nregs = 1 + b.params as usize;
        fn label(labels: &mut HashMap<String, (Label, bool)>, a: &mut Assembler, name: &str) -> Label {
            labels.entry(name.to_string()).or_insert_with(|| (a.label(), false)).0
        }
        for &(n, line) in &b.lines {
            let err = |m: String| format!("line {n}: {m}");
            let mut rest = line;
            if let Some((l, after)) = line.split_once(':') {
                let l = l.trim();
                if !is_ident(l) {
                    return Err(err(format!("bad label `{l}`")));
                }
                let lab = label(&mut labels, &mut a, l);
                let bound = &mut labels.get_mut(l).unwrap().1;
                if *bound {
                    return Err(err(format!("label `{l}` bound twice")));
                }
                *bound = true;
                a.bind(lab);
                rest = after.trim();
                if rest.is_empty() {
                    continue;
                }
            }
            let (mnemonic, operands) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
            let op = Op::from_name(mnemonic).ok_or_else(|| err(format!("unknown opcode `{mnemonic}`")))?;
            // (A function read here has no upvalues: one indexed would be
            // past the closure's. Nor the superinstructions with one.)
            if matches!(op, Op::LdaUpvalue | Op::StaUpvalue | Op::LdaUpvalueStar | Op::StarLdaUpvalue) {
                return Err(err(format!("{mnemonic}: the text form has no upvalues")));
            }
            // A constant is the only operand, and may contain commas.
            let toks: Vec<&str> = if op.operands() == [Operand::Const] {
                vec![operands.trim()]
            } else {
                operands.split(',').map(str::trim).filter(|t| !t.is_empty()).collect()
            };
            let kinds = op.operands();
            let written = kinds.iter().filter(|&&k| k != Operand::AutoIc).count();
            if toks.len() != written {
                return Err(err(format!("{mnemonic} takes {written} operands")));
            }
            let mut toks = toks.iter();
            let mut args = Vec::new();
            for &k in kinds {
                if k == Operand::AutoIc {
                    // Keyed accesses' caches are named after no property.
                    ics.push("[]".into());
                    args.push(Arg::Index(
                        u32::try_from(ics.len() - 1).map_err(|_| err("too many inline caches".into()))?,
                    ));
                    continue;
                }
                let t = *toks.next().unwrap();
                let arg = match k {
                    Operand::Reg => {
                        let r = t
                            .strip_prefix('r')
                            .and_then(|d| d.parse::<u8>().ok())
                            .ok_or_else(|| err(format!("expected a register, got `{t}`")))?;
                        nregs = nregs.max(r as usize + 1);
                        Arg::Reg(r)
                    }
                    Operand::Imm => Arg::Imm(t.parse().map_err(|_| err(format!("expected an integer, got `{t}`")))?),
                    Operand::Count => Arg::Count(t.parse().map_err(|_| err(format!("expected a count, got `{t}`")))?),
                    // (Refused above: the text form has no upvalues.)
                    Operand::Upvalue => unreachable!(),
                    Operand::Off => {
                        if !is_ident(t) {
                            return Err(err(format!("expected a label, got `{t}`")));
                        }
                        Arg::Label(label(&mut labels, &mut a, t))
                    }
                    Operand::Ic => {
                        if !is_ident(t) {
                            return Err(err(format!("expected a property name, got `{t}`")));
                        }
                        ics.push(t.into());
                        Arg::Index(u32::try_from(ics.len() - 1).map_err(|_| err("too many inline caches".into()))?)
                    }
                    Operand::AutoIc => unreachable!(),
                    Operand::Const => {
                        let c = Constant::parse(t).ok_or_else(|| err(format!("expected a constant, got `{t}`")))?;
                        let i = match constants.iter().position(|x| x.text() == c.text()) {
                            Some(i) => i,
                            None => {
                                constants.push(c);
                                constants.len() - 1
                            }
                        };
                        Arg::Index(u32::try_from(i).map_err(|_| err("too many constants".into()))?)
                    }
                    Operand::Fn => {
                        let f = *index.get(t).ok_or_else(|| err(format!("no function `{t}`")))?;
                        let i = closures.iter().position(|&c| c == f).unwrap_or_else(|| {
                            closures.push(f);
                            closures.len() - 1
                        });
                        Arg::Index(u32::try_from(i).map_err(|_| err("too many functions".into()))?)
                    }
                };
                args.push(arg);
            }
            // A call's argument window counts as used registers.
            if let [_, Arg::Reg(w), Arg::Count(c), ..] = args[..] {
                let extra = usize::from(matches!(op.plain(), Op::Call | Op::CallApplyArguments));
                nregs = nregs.max(w as usize + c as usize + extra);
            }
            a.emit(op, &args);
        }
        if let Some((name, _)) = labels.iter().find(|(_, (_, bound))| !bound) {
            return Err(format!("{}: label `{name}` is never bound", b.name));
        }
        if nregs > 256 {
            return Err(format!("{}: more than 256 registers", b.name));
        }
        functions.push(FunctionDef {
            name: b.name.clone(),
            nparams: b.params,
            nregs: nregs as u32,
            code: a.finish(),
            ics,
            defines: Vec::new(),
            closures,
            constants,
            handlers: Vec::new(),
            compound_keys: Vec::new(),
            upvalues: Vec::new(),
            captures: false,
            arguments_escape: true,
            strict: false,
            simple_parameters: true,
            line: 0,
            col: 0,
            lazy: None,
            kind: 0,
            length: b.params,
            text: None,
        });
    }
    let module = Module {
        lexical: Vec::new(),
        constants: Vec::new(),
        annex_b: Vec::new(),
        annex_b_decls: Vec::new(),
        functions,
        script,
        declared: Vec::new(),
        plain_declared: Vec::new(),
        function_names: Vec::new(),
        eval_upvalues: 0,
    };
    Checked::new(module)
}

/// Check that `m` is bytecode the interpreter can run safely, which it
/// assumes without checking (see `interp::run_frame`): every instruction
/// a known one and complete, every path ending in a `Return`, `Throw` or
/// jump, jumps and handlers landing on instructions, registers (calls'
/// windows too) within the frame, table indices within their tables, and
/// each cache slot one instruction's.
/// A module from `js::compile` is right by construction; one made any
/// other way (the text format, or [`Module`] built directly) must pass
/// this to be run (see [`Checked`]).
///
/// Only bytecode whose safety this can see is accepted: not the
/// instructions whose operands must hold what the front end put there
/// (generators' `InitialYield`, `Yield` and `AsyncStart`, `PushLiteral`'s
/// array, `DefineAccessor`'s object, `Intrinsic`'s arguments), nor the
/// hole `LdaHole` loads, which only the front end's code keeps from
/// reaching other instructions, nor `InitGlobal`, of a binding only
/// the front end's script declares; nor the script's use of a callee or
/// arguments; nor lazily compiled stubs, class constructors, generators
/// or async functions (`kind` over 1); nor a script borrowing the
/// upvalues of the function it runs in ([`Module::eval_upvalues`]), which
/// only the front end's direct-eval code does.
pub fn verify(m: &Module) -> Result<(), String> {
    verify_module(m, false)
}

/// Check the structure of a module the front end generated: the same
/// checks as [`verify`], but over the bytecode only this can hold
/// (lazily compiled stubs, class constructors, generators and async
/// functions), and of the instructions whose operands [`verify`] leaves
/// to the front end, whose structure this still checks -- a register of
/// `Intrinsic`'s or `IteratorOpen`'s window within the frame, the
/// upvalue `LdaUpvalue` reads within the closure's, the constant
/// a `DefineAccessor`'s constant within the table.
///
/// `js::compile`'s modules are right by construction, so nothing checks
/// them in a release build, where this is not compiled. What it catches
/// is a code generator bug:
/// the interpreter indexes registers and upvalues without a check
/// (`interp::reg`, `op_lda_upvalue`), so a capture-layout bug of the
/// class found in the 2026-10-21 review would read or write out of
/// bounds instead of failing cleanly. A debug build runs it on every
/// function loaded (`Vm::load_functions`), so `cargo test --release`
/// does not: the CI job that runs the suite with debug assertions on
/// is what covers it.
#[cfg(any(debug_assertions, test))]
pub(crate) fn verify_generated(m: &Module) -> Result<(), String> {
    verify_module(m, true)
}

/// [`verify`], or [`verify_generated`] when `generated`.
fn verify_module(m: &Module, generated: bool) -> Result<(), String> {
    let n = m.functions.len();
    if m.script >= n {
        return Err("the script is not one of the functions".into());
    }
    // How many upvalues each function's closures get.
    let upvalues: Vec<usize> = m.functions.iter().map(|f| f.upvalues.len()).collect();
    // A lazily compiled stub's module is the function itself, which has
    // the upvalues of where it was written (`Vm::compile_lazy`).
    if !generated && upvalues[m.script] != 0 {
        return Err("the script has upvalues".into());
    }
    // Only the front end's own direct-eval code borrows the upvalues of
    // the function it runs in, and it is never checked here (`js::compile`
    // takes `Checked::new_unchecked`). A module from anywhere else runs
    // with no function in its frame (`interp::run_script` leaves `FUNC`
    // null), so an upvalue read would have none to read from: a script
    // that claims to borrow any is refused outright, and its own
    // `upvalues` is the bound below.
    if !generated && m.eval_upvalues != 0 {
        return Err("the script borrows a function's upvalues".into());
    }
    for (i, f) in m.functions.iter().enumerate() {
        let err = |at: usize, what: String| Err(format!("{}: at {at}: {what}", f.name));
        if !generated && (f.lazy.is_some() || f.kind > 1) {
            return Err(format!("{}: a stub, class constructor, generator or async function", f.name));
        }
        // (`this` and the parameters, without `nparams + 1` overflowing.)
        if f.nregs > 256 || f.nparams >= f.nregs {
            return Err(format!("{}: {} registers for {} parameters", f.name, f.nregs, f.nparams));
        }
        if let Some(&c) = f.closures.iter().find(|&&c| c >= n) {
            return Err(format!("{}: nested function {c} is not one of the module's", f.name));
        }
        // Where a closure's upvalues come from: here. An upvalue of
        // this function's own is one of the enclosing closure's for a
        // direct eval's code, which has none of its own (as
        // `Op::LdaUpvalue` below).
        // A direct `eval`'s code indexes the upvalues of the function it
        // runs in, which are not in this module: the count is
        // `m.eval_upvalues`. Every other script borrows nothing, so its
        // own `upvalues` is the bound, as a function's is.
        let upvalues_here = if generated && i == m.script && f.upvalues.is_empty() {
            m.eval_upvalues.max(f.upvalues.len())
        } else {
            f.upvalues.len()
        };
        for &c in &f.closures {
            for &(local, k) in &m.functions[c].upvalues {
                if local && k >= f.nregs || !local && k as usize >= upvalues_here {
                    return Err(format!("{}: an upvalue of {} out of range", f.name, m.functions[c].name));
                }
            }
        }
        // A stub's code is its `CompileLazy` alone, which compiles the
        // function into it and runs it in the same frame: there is no
        // bytecode of its own to check yet. Its frame size, its closure
        // table and the captures taken from it are checked above, since
        // the frame is built and the closures made from the stub. What
        // the rest of the loop checks is that nothing points outside the
        // bytecode or the caches, and a stub has neither, so for one the
        // check is that nothing points into them at all.
        if generated && f.lazy.is_some() {
            if !f.handlers.is_empty() || !f.compound_keys.is_empty() || !f.defines.is_empty() || !f.ics.is_empty() {
                return Err(format!("{}: a stub with handlers, keys, defines or caches of its own", f.name));
            }
            continue;
        }
        let code = &f.code;
        // Instruction boundaries.
        let mut starts = vec![false; code.len() + 1];
        let mut at = 0;
        let mut last = None;
        while at < code.len() {
            starts[at] = true;
            let Some(op) = Op::from_u8(code[at]) else {
                return err(at, format!("opcode {} unknown", code[at]));
            };
            if at + op.size() > code.len() {
                return err(at, format!("{op:?} incomplete"));
            }
            last = Some(op);
            at += op.size();
        }
        let Some(last) = last else {
            return Err(format!("{}: no instructions", f.name));
        };
        if !matches!(last, Op::Return | Op::Throw | Op::Jump | Op::JumpLoop) {
            return Err(format!("{}: its last instruction ({last:?}) falls off its end", f.name));
        }
        // Each cache slot is one instruction's: what a slot caches is
        // read as that instruction's kind of entry.
        // Per slot: 0 unused, 1 a named cache (`Ic`), 2 an automatic one.
        let mut cached: Vec<u8> = vec![0; f.ics.len()];
        // Only a function with more cache slots than the front end
        // starts sharing at (`codegen::SHARED_ICS`) may have two
        // instructions on one slot.
        // Strictly more: `Gen::ic` starts sharing on the slot it takes
        // when it already has `SHARED_ICS` of them, so the first
        // function that can share has one more than that.
        let shares_slots = generated && f.ics.len() > crate::js::codegen::SHARED_ICS;
        let mut at = 0;
        while at < code.len() {
            let op = Op::from_u8(code[at]).unwrap();
            let mut regs: Vec<usize> = Vec::new();
            let mut operand = at + 1;
            let mut vals: Vec<i64> = Vec::new();
            for &k in op.operands() {
                let b = &code[operand..operand + k.width()];
                let v = match k {
                    _ if k.width() == 1 => b[0] as i64,
                    Operand::Imm | Operand::Off => i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as i64,
                    _ => u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as i64,
                };
                vals.push(v);
                match k {
                    Operand::Reg => regs.push(v as usize),
                    Operand::Off => {
                        let t = at as i64 + v;
                        if t < 0 || t as usize >= code.len() || !starts[t as usize] {
                            return err(at, format!("{op:?} jumps to {t}, not an instruction"));
                        }
                    }
                    Operand::Ic | Operand::AutoIc if v as usize >= f.ics.len() => {
                        return err(at, format!("{op:?}: cache slot {v} out of range"));
                    }
                    // Past `codegen::SHARED_ICS` slots the front end
                    // gives instructions of one kind (opcode, and what
                    // else their caches depend on) one slot to share
                    // (`Gen::ic`). It shares only slots it takes at or
                    // after that bound, so in such a function the slots
                    // below it are still one instruction's each and are
                    // still held to that; above it two instructions may
                    // meet, and what is still checked is that they read
                    // the slot the same way -- a named cache (`Ic`,
                    // whose name is `ics[v]`) is never also an automatic
                    // one (`AutoIc`, whose name is `[]`). Which kinds may
                    // share one slot is the front end's rule and is not
                    // restated here: `GetKeyed` and `SetKeyed` share one
                    // keyed cache by design. What matters for safety,
                    // that the slot is one of the function's, is checked
                    // above either way.
                    Operand::Ic | Operand::AutoIc => {
                        let kind = 1 + u8::from(matches!(k, Operand::AutoIc));
                        let may_share = shares_slots && v as usize >= crate::js::codegen::SHARED_ICS;
                        let before = std::mem::replace(&mut cached[v as usize], kind);
                        if before != 0 && (!may_share || before != kind) {
                            return err(at, format!("{op:?}: cache slot {v} another instruction's too"));
                        }
                    }
                    Operand::Fn if v as usize >= f.closures.len() => {
                        return err(at, format!("{op:?}: nested function {v} out of range"));
                    }
                    Operand::Const if v as usize >= f.constants.len() => {
                        return err(at, format!("{op:?}: constant {v} out of range"));
                    }
                    _ => {}
                }
                operand += k.width();
            }
            // (A superinstruction's operands are its first instruction's.)
            let plain = op.plain();
            // Registers past the operands': calls' argument windows.
            let end = match plain {
                Op::Call => Some(vals[1] + vals[2] + 1),
                Op::CallUndefined | Op::Construct => Some(vals[1] + vals[2]),
                Op::CallApplyArguments => Some(vals[1] + 3),
                // `INTRINSICS[k](r[f..f + n])`.
                Op::Intrinsic => Some(vals[1] + vals[2]),
                // `r` and `r + 1` are the iteration's state.
                Op::IteratorOpen | Op::IteratorNext => Some(vals[0] + 2),
                _ => None,
            };
            if regs.iter().any(|&r| r >= f.nregs as usize) || end.is_some_and(|e| e > f.nregs as i64) {
                return err(at, format!("{op:?}: a register out of the frame's {}", f.nregs));
            }
            let string = |k: i64| matches!(f.constants[k as usize], Constant::String(_));
            match plain {
                Op::CompileLazy
                | Op::InitialYield
                | Op::Yield
                | Op::AsyncStart
                | Op::PushLiteral
                | Op::DefineAccessor
                | Op::Intrinsic
                | Op::IteratorOpen
                | Op::IteratorNext
                | Op::InitGlobal
                | Op::LdaHole
                    if !generated =>
                {
                    return err(at, format!("{op:?} is the front end's only"));
                }
                // The script's frame has no callee, nor arguments. (A
                // stub's module is the function itself, whose `script`
                // is a function and may read either.)
                Op::LdaCallee | Op::CreateArguments | Op::CreateMappedArguments | Op::CallApplyArguments
                    if i == m.script && !generated =>
                {
                    return err(at, format!("{op:?} outside a function"));
                }
                // A direct eval's code reads the variables of the
                // function it runs in through that function's own
                // upvalues (`js::compile_direct_eval_source`'s `bound`),
                // so the bound is `Module::eval_upvalues`, not its own,
                // which it has none of (`upvalues_here`). Every other
                // function's upvalues are its own.
                Op::LdaUpvalue | Op::StaUpvalue if vals[0] as usize >= upvalues_here => {
                    return err(at, format!("{op:?}: upvalue {} out of range", vals[0]));
                }
                Op::CreateRegExp if !string(vals[0]) || !string(vals[1]) => {
                    return err(at, "CreateRegExp of a constant that isn't a string".into());
                }
                Op::CheckHole if !string(vals[0]) => {
                    return err(at, "CheckHole of a constant that isn't a string".into());
                }
                _ => {}
            }
            // A fused comparison reads the jump after it, an in-place `++`
            // its `Inc` and `Star`, `StarLdar` its `Ldar` (see `quicken`).
            if matches!(op, Op::LdarIncStarLdar | Op::LdarDecStarLdar) {
                let want = if op == Op::LdarIncStarLdar { Op::LdarIncStar } else { Op::LdarDecStar };
                if crate::bytecode::in_place(code, at) != Some(want) || !crate::bytecode::reloads(code, at) {
                    return err(at, format!("{op:?} not followed by its own"));
                }
            } else if matches!(op, Op::LdarIncStar | Op::LdarDecStar) {
                if crate::bytecode::in_place(code, at) != Some(op) {
                    return err(at, format!("{op:?} not followed by its own"));
                }
            } else if matches!(
                op,
                Op::GetNamedStar | Op::GetNamedStarGetNamed | Op::StarGetNamed | Op::StarGetNamedStar
            ) {
                let plain_at = |k: usize| code.get(k).and_then(|&b| Op::from_u8(b)).map(Op::plain);
                let next = at + op.size();
                let want: &[Op] = match op {
                    Op::GetNamedStar => &[Op::Star],
                    Op::GetNamedStarGetNamed => &[Op::Star, Op::GetNamed],
                    Op::StarGetNamed => &[Op::GetNamed],
                    _ => &[Op::GetNamed, Op::Star],
                };
                let mut k = next;
                for &w in want {
                    if plain_at(k) != Some(w) {
                        return err(at, format!("{op:?} not followed by its own"));
                    }
                    k += w.size();
                }
            } else if matches!(op, Op::PostIncStar | Op::PostDecStar | Op::PostIncLdar | Op::PostDecLdar) {
                if crate::bytecode::post_inc(code, at) != Some(op) {
                    return err(at, format!("{op:?} not followed by its own"));
                }
            } else if matches!(op, Op::StarLdarIncStar | Op::StarLdarDecStar) {
                let want = if op == Op::StarLdarIncStar { Op::LdarIncStar } else { Op::LdarDecStar };
                if crate::bytecode::in_place(code, at + op.size()) != Some(want) {
                    return err(at, format!("{op:?} not followed by its own"));
                }
            } else if op == Op::StarLdar {
                let next = code.get(at + op.size()).and_then(|&b| Op::from_u8(b)).map(Op::plain);
                if next != Some(Op::Ldar) {
                    return err(at, format!("{op:?} not followed by an Ldar"));
                }
            } else if let Some((_, second)) = crate::bytecode::pair(op) {
                let next = code.get(at + op.size()).and_then(|&b| Op::from_u8(b)).map(Op::plain);
                if next != Some(second) {
                    return err(at, format!("{op:?} not followed by a {second:?}"));
                }
            } else if op.plain() != op && !op.is_loop() && !matches!(op, Op::TailCall | Op::TailCallUndefined) {
                let next = at + op.size();
                if !matches!(code.get(next).and_then(|&b| Op::from_u8(b)), Some(Op::JumpIfTrue | Op::JumpIfFalse)) {
                    return err(at, format!("{op:?} not followed by its jump"));
                }
            }
            at += op.size();
        }
        let inside = |o: u32| (o as usize) < code.len() && starts[o as usize];
        for &(start, end, handler) in &f.handlers {
            if start > end || end as usize > code.len() || !inside(handler & !FINALLY) {
                return Err(format!("{}: a handler out of range", f.name));
            }
        }
        if f.compound_keys.iter().any(|&(g, s)| !inside(g) || !inside(s)) {
            return Err(format!("{}: a compound key out of range", f.name));
        }
        if f.defines.iter().any(|&d| d as usize >= f.ics.len()) {
            return Err(format!("{}: a define slot out of range", f.name));
        }
    }
    Ok(())
}

/// The text form of a module, which [`parse`] reads back into the same
/// module. Jump targets get labels `L1`, `L2`, … in address order,
/// parameters are named `p1`, `p2`, …, and functions keep their names
/// (an anonymous one's `<x>` too, see [`display_name`]), numbered (`f_2`,
/// `<x_2>`) where two share one.
pub fn disassemble(m: &Module) -> String {
    use std::fmt::Write;
    let mut names: Vec<String> = Vec::new();
    for (i, f) in m.functions.iter().enumerate() {
        let base = if i == m.script {
            "script".to_string()
        } else if is_ident(&f.name) && f.name != "script" || display_name(&f.name).is_some() {
            f.name.clone()
        } else {
            "anonymous".to_string()
        };
        let mut name = base.clone();
        let mut n = 1;
        while names.contains(&name) {
            n += 1;
            name = match display_name(&base) {
                Some(d) => format!("<{d}_{n}>"),
                None => format!("{base}_{n}"),
            };
        }
        names.push(name);
    }
    let mut out = String::new();
    for (i, f) in m.functions.iter().enumerate() {
        if i == m.script {
            out.push_str("script\n");
        } else {
            let params: Vec<String> = (1..=f.nparams).map(|p| format!("p{p}")).collect();
            let _ = writeln!(out, "function {}({})", names[i], params.join(", "));
        }
        // (Not read back: the text form has no handlers yet.)
        for &(start, end, handler) in &f.handlers {
            let kind = if handler & FINALLY != 0 { "finally" } else { "handler" };
            let _ = writeln!(out, "        ; {kind}: {start}..{end} -> {}", handler & !FINALLY);
        }
        let code = &f.code;
        let decode = |pc: usize| {
            let op = Op::from_u8(code[pc]).expect("valid bytecode");
            (op, pc + op.size())
        };
        // Label the jump targets.
        let mut targets = Vec::new();
        let mut pc = 0;
        while pc < code.len() {
            let (op, next) = decode(pc);
            let mut at = pc + 1;
            for &k in op.operands() {
                if k == Operand::Off {
                    let off = i32::from_le_bytes(code[at..at + 4].try_into().unwrap());
                    targets.push((pc as i64 + off as i64) as usize);
                }
                at += k.width();
            }
            pc = next;
        }
        targets.sort_unstable();
        targets.dedup();
        let label = |t: usize| format!("L{}", targets.binary_search(&t).unwrap() + 1);
        let mut pc = 0;
        while pc < code.len() {
            let (op, next) = decode(pc);
            let head = if targets.binary_search(&pc).is_ok() { format!("{}:", label(pc)) } else { String::new() };
            let mut args = Vec::new();
            let mut at = pc + 1;
            for &k in op.operands() {
                let index = || u32::from_le_bytes(code[at..at + 4].try_into().unwrap()) as usize;
                match k {
                    Operand::Reg => args.push(format!("r{}", code[at])),
                    Operand::Count => args.push(code[at].to_string()),
                    Operand::Imm => args.push(i32::from_le_bytes(code[at..at + 4].try_into().unwrap()).to_string()),
                    Operand::Off => {
                        let off = i32::from_le_bytes(code[at..at + 4].try_into().unwrap());
                        args.push(label((pc as i64 + off as i64) as usize));
                    }
                    Operand::Ic => args.push(f.ics[index()].to_string()),
                    Operand::Fn => args.push(names[f.closures[index()]].clone()),
                    Operand::Const => args.push(f.constants[index()].text()),
                    Operand::Upvalue => args.push(index().to_string()),
                    Operand::AutoIc => {}
                }
                at += k.width();
            }
            let _ = writeln!(
                out,
                "{head:<8}{}{}{}",
                // (A tail call's own: it differs from its plain form.)
                if matches!(op, Op::TailCall | Op::TailCallUndefined) { op.name() } else { op.plain().name() },
                if args.is_empty() { "" } else { " " },
                args.join(", ")
            );
            pc = next;
        }
        out.push_str("end\n\n");
    }
    out
}

/// `name(a, b)` → `(name, 2)`.
fn parse_signature(s: &str) -> Option<(String, u32)> {
    let (name, rest) = s.split_once('(')?;
    let params = rest.trim().strip_suffix(')')?;
    let name = name.trim();
    if !is_ident(name) && display_name(name).is_none() {
        return None;
    }
    let names: Vec<&str> = params.split(',').map(str::trim).filter(|p| !p.is_empty()).collect();
    if !names.iter().all(|p| is_ident(p)) {
        return None;
    }
    Some((name.to_string(), names.len() as u32))
}

/// `x` of a function name `<x>`: an anonymous function's, which shows
/// what it was assigned to (`o.x = function () {}`), its `name` "".
fn display_name(s: &str) -> Option<&str> {
    s.strip_prefix('<').and_then(|s| s.strip_suffix('>')).filter(|d| is_ident(d) && *d != "anonymous")
}

fn is_ident(s: &str) -> bool {
    let mut cs = s.chars();
    matches!(cs.next(), Some(c) if c.is_ascii_alphabetic() || c == '_' || c == '$')
        && cs.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_functions_labels_and_tables() {
        let m = parse(
            "script\n  CreateClosure f\n  StaGlobal f\n  Return\nend\n\
             function f(a, b) ; doc\nl: Ldar r2\n  GetNamed r1, x\n  JumpIfLessSmi 3, l\n  CallUndefined r1, r5, 2\n  Return\nend\n",
        )
        .unwrap();
        let f = &m.functions[1];
        assert_eq!((f.name.as_str(), f.nparams, f.nregs), ("f", 2, 7));
        // The call has an implicit cache slot.
        assert_eq!(f.ics, ["x".into(), "[]".into()]);
        assert_eq!(m.functions[m.script].closures, [1]);
        assert_eq!(f.code[8], Op::JumpIfLessSmiLoop as u8);
    }

    #[test]
    fn disassembly_reads_back_as_the_same_module() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("bench/bytecode");
        for e in std::fs::read_dir(dir).unwrap() {
            let path = e.unwrap().path();
            if path.extension().is_none_or(|x| x != "asm") {
                continue;
            }
            let m = parse(&std::fs::read_to_string(&path).unwrap()).unwrap();
            let text = disassemble(&m);
            let back = parse(&text).unwrap_or_else(|e| panic!("{}: {e}\n{text}", path.display()));
            assert_eq!(text, disassemble(&back), "{}", path.display());
            for (a, b) in m.functions.iter().zip(&back.functions) {
                assert_eq!(
                    (&a.code, &a.ics, &a.closures, a.nparams, a.nregs),
                    (&b.code, &b.ics, &b.closures, b.nparams, b.nregs),
                    "{}: {}",
                    path.display(),
                    a.name
                );
            }
        }
    }

    #[test]
    fn constants_read_back() {
        let m = parse(
            "script\n  LdaConstant \"a, b; \\\"c\\\" \\u{e9}\"\n  LdaConstant 2.5\n  LdaConstant -0.0 ; neg\n  LdaConstant 2.5\n  Return\nend\n",
        )
        .unwrap();
        let f = &m.functions[0];
        assert_eq!(
            f.constants,
            [Constant::String("a, b; \"c\" é".into()), Constant::Number(2.5), Constant::Number(-0.0),]
        );
        let back = parse(&disassemble(&m)).unwrap();
        assert_eq!(back.functions[0].constants, f.constants);
        assert_eq!(back.functions[0].code, f.code);
    }

    #[test]
    fn reports_errors_with_lines() {
        let e = parse("script\n  Bogus r1\nend\n").unwrap_err();
        assert!(e.starts_with("line 2:"), "{e}");
        let e = parse("script\n  Jump nowhere\nend\n").unwrap_err();
        assert!(e.contains("never bound"), "{e}");
        let e = parse("script\n  Ldar 3\nend\n").unwrap_err();
        assert!(e.contains("register"), "{e}");
        for code in ["LdaUpvalue 0", "StaUpvalue 0", "LdaUpvalueStar 0", "StarLdaUpvalue r0"] {
            let e = parse(&format!("script\n  {code}\n  Return\nend\n")).unwrap_err();
            assert!(e.contains("no upvalues"), "{code}: {e}");
        }
    }

    /// What [`verify_generated`] rejects of the front end's own
    /// bytecode: the structure [`verify`] checks, over the instructions
    /// it refuses to see at all. A code generator bug of the class the
    /// 2026-10-21 review found (a capture layout naming an upvalue the
    /// closure doesn't have) would otherwise read out of the upvalue
    /// array, which the interpreter indexes unchecked.
    #[test]
    fn verify_generated_rejects_unsafe_bytecode() {
        let ok = parse("script\n  LdaSmi 1\n  Return\nend\n").unwrap().into_inner();
        let bad = |edit: &dyn Fn(&mut Module)| {
            let mut m = ok.clone();
            edit(&mut m);
            verify_generated(&m).expect_err("accepted")
        };
        // The instructions only the front end emits pass, with their
        // operands checked: `Intrinsic`'s window, the registers
        // `IteratorOpen` leaves its state in.
        let good = |edit: &dyn Fn(&mut Module)| {
            let mut m = ok.clone();
            edit(&mut m);
            verify_generated(&m).expect("rejected")
        };
        good(&|m| {
            m.functions[0].nregs = 4;
            m.functions[0].code = vec![Op::Intrinsic as u8, 7, 1, 3, Op::Return as u8];
        });
        good(&|m| {
            m.functions[0].nregs = 3;
            m.functions[0].code = vec![Op::IteratorOpen as u8, 1, Op::Return as u8];
        });
        good(&|m| m.functions[0].code = vec![Op::LdaHole as u8, Op::Return as u8]);
        // An intrinsic's window past the frame, and an iteration's state
        // register: what nothing checked before.
        assert!(
            bad(&|m| {
                m.functions[0].nregs = 3;
                m.functions[0].code = vec![Op::Intrinsic as u8, 7, 1, 3, Op::Return as u8];
            })
            .contains("register"),
        );
        assert!(
            bad(&|m| {
                m.functions[0].nregs = 2;
                m.functions[0].code = vec![Op::IteratorOpen as u8, 1, Op::Return as u8];
            })
            .contains("register"),
        );
        // An upvalue the closure doesn't have, in an ordinary script,
        // which borrows none.
        assert!(
            bad(&|m| m.functions[0].code = vec![Op::LdaUpvalue as u8, 0, 0, 0, 0, Op::Return as u8])
                .contains("upvalue 0 out of range")
        );
        // A direct eval's code indexes the upvalues of the function it
        // runs in: `eval_upvalues` of them, and no more.
        good(&|m| {
            m.eval_upvalues = 2;
            m.functions[0].code = vec![Op::LdaUpvalue as u8, 1, 0, 0, 0, Op::Return as u8];
        });
        assert!(
            bad(&|m| {
                m.eval_upvalues = 2;
                m.functions[0].code = vec![Op::LdaUpvalue as u8, 2, 0, 0, 0, Op::Return as u8];
            })
            .contains("upvalue 2 out of range")
        );
        // A nested function's capture naming a register the function
        // creating it doesn't have, or an upvalue of its own it hasn't.
        for (upvalue, what) in [((true, 9), "register 9"), ((false, 3), "upvalue 3")] {
            let e = bad(&|m| {
                let mut nested = m.functions[0].clone();
                nested.name = "nested".into();
                nested.upvalues = vec![upvalue];
                m.functions.push(nested);
                m.eval_upvalues = 1;
                m.functions[0].closures = vec![1];
            });
            assert!(e.contains("an upvalue of nested out of range"), "{what}: {e}");
        }
        // Past `codegen::SHARED_ICS` slots the front end gives
        // instructions of one kind one slot to share, and shares only
        // slots it takes at or after that bound: the slots below it are
        // still one instruction's each, and two instructions on a shared
        // slot must read it the same way. A review of 2026-12-10 found
        // the rule dropped for every slot of such a function.
        let slots = crate::js::codegen::SHARED_ICS;
        let two_on = |slot: usize, second: Op| {
            move |m: &mut Module| {
                let f = &mut m.functions[0];
                f.ics = vec!["x".into(); slots + 1];
                let ic = (slot as u32).to_le_bytes();
                f.code = vec![Op::GetNamed as u8, 0, ic[0], ic[1], ic[2], ic[3], second as u8, 0];
                f.code.extend(ic);
                f.code.push(Op::Return as u8);
            }
        };
        // Two named loads on a slot the front end may share: allowed.
        good(&two_on(slots, Op::GetNamed));
        // The same pair on a slot below the bound, which it never shares.
        assert!(bad(&two_on(0, Op::GetNamed)).contains("another instruction's"));
        // A named cache and an automatic one on one slot: `ics[v]` names
        // the first and the second's name is `[]`, so they cannot be one
        // cache however many slots the function has.
        assert!(bad(&two_on(slots, Op::GetKeyed)).contains("another instruction's"));
        // A stub has no bytecode of its own yet, and a generator's or a
        // class constructor's is the front end's to get right.
        good(&|m| m.functions[0].kind = 4);
    }

    /// What [`verify`] rejects: code the interpreter would run off, out
    /// of its frame or its tables with.
    #[test]
    fn verify_rejects_unsafe_bytecode() {
        let ok = parse("script\n  LdaSmi 1\n  Return\nend\n").unwrap().into_inner();
        let bad = |edit: &dyn Fn(&mut FunctionDef)| {
            let mut m = ok.clone();
            edit(&mut m.functions[0]);
            verify(&m).unwrap_err()
        };
        assert!(parse("script\nend\n").unwrap_err().contains("no instructions"));
        assert!(parse("script\n  LdaSmi 1\nend\n").unwrap_err().contains("falls off"));
        assert!(bad(&|f| f.code.truncate(3)).contains("incomplete"));
        assert!(bad(&|f| f.code[0] = 255).contains("unknown"));
        // `Jump` into the middle of `LdaSmi`.
        assert!(bad(&|f| f.code = vec![Op::Jump as u8, 2, 0, 0, 0, Op::Return as u8]).contains("not an instruction"));
        assert!(bad(&|f| f.code = vec![Op::Ldar as u8, 9, Op::Return as u8]).contains("register"));
        // `Call r0, r0, 5`'s window past the frame.
        assert!(
            bad(&|f| {
                f.code = vec![Op::Call as u8, 0, 0, 5, 0, 0, 0, 0, Op::Return as u8];
                f.ics.push("".into());
            })
            .contains("register")
        );
        assert!(bad(&|f| f.code = vec![Op::LdaConstant as u8, 0, 0, 0, 0, Op::Return as u8]).contains("constant"));
        assert!(bad(&|f| f.code = vec![Op::TestNullJumpIfTrue as u8, Op::Return as u8]).contains("its jump"));
        // A superinstruction's operands are checked as its first
        // instruction's: no upvalue 0 here.
        assert!(
            bad(&|f| {
                f.nregs = 1;
                f.code = vec![Op::LdaUpvalueStar as u8, 0, 0, 0, 0, Op::Star as u8, 0, Op::Return as u8];
            })
            .contains("upvalue 0 out of range")
        );
        assert!(bad(&|f| f.kind = 4).contains("generator"));
        assert!(bad(&|f| f.handlers.push((0, 6, 3))).contains("handler"));
        // What only a function's frame has.
        for code in [
            vec![Op::LdaCallee as u8, Op::Return as u8],
            vec![Op::CreateArguments as u8, 0, Op::Return as u8],
            vec![Op::CreateMappedArguments as u8, 0, Op::Return as u8],
        ] {
            assert!(bad(&|f| f.code = code.clone()).contains("outside a function"));
        }
        assert!(
            bad(&|f| {
                f.nregs = 4;
                f.code = vec![Op::CallApplyArguments as u8, 1, 1, 0, 0, 0, 0, 0, Op::Return as u8];
                f.ics.push("".into());
            })
            .contains("outside a function")
        );
        // Two instructions of one cache slot: a store reading a literal's
        // cached shape as a transition.
        assert!(
            bad(&|f| {
                f.nregs = 2;
                f.code = vec![
                    Op::CreateObject as u8,
                    0,
                    0,
                    0,
                    0,
                    0,
                    Op::Star as u8,
                    1,
                    Op::SetNamed as u8,
                    1,
                    0,
                    0,
                    0,
                    0,
                    Op::Return as u8,
                ];
                f.ics.push("x".into());
            })
            .contains("another instruction's")
        );
        // Intrinsics take what the front end passes them (`define_field`
        // an object), and the hole is no value for other instructions.
        assert!(
            bad(&|f| {
                f.nregs = 4;
                f.code = vec![Op::Intrinsic as u8, 7, 1, 3, Op::Return as u8];
            })
            .contains("front end's only")
        );
        assert!(
            bad(&|f| f.code = vec![Op::LdaHole as u8, Op::ToNumber as u8, Op::Return as u8])
                .contains("front end's only")
        );
        // (A global scope's binding the module doesn't declare.)
        assert!(
            bad(&|f| {
                f.code = vec![Op::LdaUndefined as u8, Op::InitGlobal as u8, 0, 0, 0, 0, Op::Return as u8];
                f.ics.push("x".into());
            })
            .contains("front end's only")
        );
        // Calls fill `nparams` registers: not wrapped around to fit one.
        assert!(
            bad(&|f| {
                f.nparams = u32::MAX;
                f.nregs = 1;
            })
            .contains("registers for")
        );
        // Only the front end's direct-eval code borrows the upvalues of
        // the function it runs in, and it never comes through here. A
        // script of a module from anywhere else runs with no function in
        // its frame, so one claiming to borrow any is refused, and an
        // upvalue read in it stays out of range (it would have read
        // through a null function).
        let borrowing = |n: usize, code: Vec<u8>| {
            let mut m = ok.clone();
            m.eval_upvalues = n;
            m.functions[0].code = code;
            verify(&m).unwrap_err()
        };
        let read = vec![Op::LdaUpvalue as u8, 0, 0, 0, 0, Op::Return as u8];
        assert!(borrowing(1, read.clone()).contains("borrows a function's upvalues"));
        assert!(borrowing(0, read).contains("upvalue 0 out of range"));
    }
    /// A compiled module edited is checked again before it can be run
    /// (it couldn't be edited in place: [`Checked`] derefs read-only).
    #[test]
    fn edited_modules_are_checked_again() {
        let mut m = crate::js::compile("'a' + 'b'").unwrap().into_inner();
        let s = m.script;
        assert!(Checked::new(m.clone()).is_ok());
        m.functions[s].constants.clear();
        assert!(Checked::new(m).unwrap_err().contains("constant 0 out of range"));
    }
}
