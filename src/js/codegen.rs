//! Bytecode generation: a [`Program`] into a [`Module`], one function at a
//! time, following the conventions of `bench/bytecode/README.md`:
//!
//! - registers: `r0` is `this`, then the parameters, then the function's
//!   `var`s and function declarations in order of declaration, then
//!   temporaries, allocated as a stack;
//! - binary operators take the left operand in a register and the right
//!   one in the accumulator, or as an immediate (`…Smi`) if it's a literal;
//! - loops are rotated (the test at the bottom jumps back to the body), and
//!   skip the initial jump to the test when the first one is known to pass;
//! - within a basic block, a value already in the accumulator isn't loaded
//!   again.
//!
//! Variables captured by nested functions are not supported (there are no
//! context slots yet), and neither is anything the instruction set has no
//! opcode for: such programs are rejected with an error naming the
//! construct.

use crate::jit::{HashMap, HashSet};

use super::Error;
use super::ast::*;
use std::rc::Rc;

use crate::asm::{Constant, FunctionDef, LazyFn, Module};
use crate::bytecode::{Arg, Assembler, Label, Op};

/// Compile `p`, parsed from a script's or module's text `text` (with
/// `parse::parse_source` or `parse::parse_module`: its offsets, and an
/// error's, the text's).
pub fn generate(p: &Program, text: &str) -> Result<Module, Error> {
    generate_source(p, &super::lex::Source::from_text(text))
}

/// [`generate`] of `p`, parsed from source code `src` (its offsets, and
/// an error's, `src`'s).
pub fn generate_source(p: &Program, src: &super::lex::Source) -> Result<Module, Error> {
    generate_from(p, None, src).map(|(m, _)| m)
}

/// Compile only function `root` of `p` and leave the functions nested in
/// it for later: each a stub ([`LazyFn`]) that compiles at its first call
/// from its text in `source` (at the offsets `at` maps `p`'s to), a
/// script's text. Also `root`'s upvalues, by name. (`eval`'s and
/// `Function`'s code; their functions mostly are never called:
/// CodeLoad's.)
pub fn generate_lazy<'p>(
    p: &'p Program,
    root: usize,
    source: &Rc<str>,
    at: &dyn Fn(Pos) -> Pos,
    upvalues: &'p [Rc<str>],
) -> Result<Module, Error> {
    // (The text as functions keep it: see `lex::Source::unit_string`.)
    let (units, map) = super::lex::Source::from_text(source).unit_string();
    generate_lazy_units(p, root, &units, &|pos| map(at(pos)), upvalues)
}

/// [`generate_lazy`] of `source` as `lex::units_to_string` has code units
/// (a string's source code, or `lex::Source::unit_string`'s), as
/// functions keep their text.
pub(crate) fn generate_lazy_units<'p>(
    p: &'p Program,
    root: usize,
    source: &Rc<str>,
    at: &dyn Fn(Pos) -> Pos,
    upvalues: &'p [Rc<str>],
) -> Result<Module, Error> {
    // (`p`'s offsets, for lines, in `source` at `at`'s: as code units.)
    generate_from(p, Some((root, source, at, upvalues)), &super::lex::Source::of_unit_string(source)).map(|(m, _)| m)
}

/// What [`generate_lazy`] fails with when a skimmed function (see
/// `Function::free`) can't wait: one whose upvalues would include a
/// scope object, or too many to declare again. Parsing in full then
/// leaves it out (see `js::compile_script_lazy`).
pub const SKIMMED_TOO_SOON: &str = "a skimmed function compiled now";

/// Upvalues past which a function compiles now: a lazily compiled one's
/// are declared again, as parameters (see `js::compile_lazy`).
const LAZY_UPVALUES: usize = 120;

/// What [`generate_from`] makes of a function.
#[derive(Clone, Copy, PartialEq)]
enum Emit {
    /// Nothing: an enclosing function compiles it.
    Skip,
    Compile,
    Stub,
}

/// What a function whose variables and temporaries don't fit in the
/// registers fails with (see [`generate_from`]).
const VARIABLES_PAST_REGISTERS: &str = "more variables than registers";
const EXPRESSION_PAST_REGISTERS: &str = "an expression needing more than 256 registers";

/// `lazy`: compile only the root given, the functions in it stubs; with
/// the upvalues the root's stub had (no fewer than it uses).
///
/// A script, a generator, an async function and a function with a direct
/// `eval` keep their block-scoped variables in registers. One that then
/// has no registers left (its variables', or an expression's) is compiled
/// again with those of its loops that nested functions use in the loops'
/// scope objects (see [`LoopBoxes`]): only then, so what fits compiles
/// as it always did.
#[allow(clippy::type_complexity)]
fn generate_from<'p>(
    p: &'p Program,
    lazy: Option<(usize, &Rc<str>, &dyn Fn(Pos) -> Pos, &'p [Rc<str>])>,
    src: &super::lex::Source,
) -> Result<(Module, Vec<&'p str>), Error> {
    check_depth(p, src.as_str().len())?;
    // (By function, how its loops' variables are spilled: see
    // `generate_with`. Each function's first refusal.)
    let mut spilled: HashMap<usize, Spill> = HashMap::default();
    let mut refused: HashMap<usize, Error> = HashMap::default();
    loop {
        let mut pass = Pass::default();
        let r = generate_with(p, lazy, src, &spilled, &mut pass);
        if pass.full.is_empty() {
            return r;
        }
        // Each function that ran out of registers compiled again with its
        // loops' variables that nested functions use in scope objects,
        // those that leave as many registers as the others do; one whose
        // expression ran out of temporaries, or that still doesn't fit,
        // with all its loops' block-scoped variables so. (A few passes
        // whatever the number of such functions. One that doesn't fit
        // even so is refused, as it was at first: the first such.)
        let mut failed = None;
        for (i, e, expression) in pass.full {
            let next = match spilled.get(&i) {
                // (The script's, the last of its variables in a scope
                // object then, as a function's past the registers.)
                Some(Spill::All) if i == 0 => Spill::Overflow,
                Some(Spill::All | Spill::Overflow) => {
                    failed = Some(failed.map_or(i, |f: usize| f.min(i)));
                    continue;
                }
                Some(Spill::Captured) => Spill::All,
                None if expression => Spill::All,
                None => Spill::Captured,
            };
            spilled.insert(i, next);
            refused.entry(i).or_insert(e);
        }
        if let Some(i) = failed {
            return Err(refused.remove(&i).expect("its first refusal"));
        }
    }
}

/// Native stack the walks over a function's body take a level of its
/// nesting, at most (`expr_names`, `assigns`, `for_each_expr`…: 64
/// bytes measured in a release build, a debug build's frames larger).
const WALK_COST: usize = if cfg!(debug_assertions) { 1024 } else { 128 };

/// An error if `p`'s statements and expressions nest deeper than the
/// native stack left here lets the walks over them recurse (see
/// [`WALK_COST`]), `text` the length of its source.
///
/// The parser checks the stack as it recurses, so what it parses by
/// recursing nests no deeper than the stack allowed it; but it parses a
/// chain in a loop (`a + b + …`, `a.b.c…`, `f()()…`, `a, b, …`), which
/// then nests as deep as it is long: the walks before a function's code
/// (which check nothing) overflowed on a chain of a million. The code's
/// own generation checks as it goes (see [`deep`]); its frames, larger,
/// reach its limit first: no program it compiled is refused here.
fn check_depth(p: &Program, text: usize) -> R<()> {
    // (A level of nesting takes a source character or more, give or take
    // the parser's own nodes: a program too short to nest that deep
    // isn't walked.)
    if !crate::stack::low_by(text.saturating_mul(2 * WALK_COST)) {
        return Ok(());
    }
    let (mut deepest, mut at) = (0, 0);
    let mut work: Vec<(Node, usize)> = Vec::new();
    let mut kids = Vec::new();
    for f in &p.functions {
        work.extend(f.body.iter().map(|s| (Node::S(s), 1)));
        while let Some((n, d)) = work.pop() {
            if d > deepest {
                deepest = d;
                at = match n {
                    Node::E(e) => e.pos,
                    Node::S(s) => s.pos,
                    Node::P(_) => at,
                };
            }
            n.children(&mut kids);
            work.extend(kids.drain(..).map(|k| (k, d + 1)));
        }
    }
    if crate::stack::low_by(deepest.saturating_mul(WALK_COST)) {
        return Err(Error::new(at as usize, "too deeply nested".into()));
    }
    Ok(())
}

/// A node of a function's body, for [`check_depth`].
#[derive(Clone, Copy)]
enum Node<'b, 'a> {
    E(&'b Expr<'a>),
    S(&'b Stmt<'a>),
    P(&'b Pattern<'a>),
}

impl<'b, 'a> Node<'b, 'a> {
    /// Its children (not nested functions': theirs are bodies of their
    /// own), into `out`.
    fn children(self, out: &mut Vec<Node<'b, 'a>>) {
        use ExprKind as X;
        use StmtKind as S;
        let decls = |ds: &'b [(Name, Option<Expr<'a>>)], out: &mut Vec<Node<'b, 'a>>| {
            out.extend(ds.iter().filter_map(|(_, e)| e.as_ref()).map(Node::E))
        };
        let stmts = |ss: &'b [Stmt<'a>], out: &mut Vec<Node<'b, 'a>>| out.extend(ss.iter().map(Node::S));
        let exprs = |es: &'b [Expr<'a>], out: &mut Vec<Node<'b, 'a>>| out.extend(es.iter().map(Node::E));
        match self {
            Node::E(e) => match &e.kind {
                X::Num(_)
                | X::Str(_)
                | X::Bool(_)
                | X::Null
                | X::Ident(_)
                | X::This
                | X::Hole
                | X::TemplateObject(_)
                | X::Function(_)
                | X::RegExp(_)
                | X::Accessor(..)
                | X::Bound => {}
                X::Array(es) | X::Template(_, es) | X::Intrinsic(_, es) | X::SuperCall(_, es) => exprs(es, out),
                X::Object(ps, _) => {
                    for (k, v) in ps {
                        if let PropKey::Computed(k) = k {
                            out.push(Node::E(k));
                        }
                        out.push(Node::E(v));
                    }
                }
                X::Class(c) => {
                    out.extend(c.decorators.iter().map(Node::E));
                    out.extend(c.heritage.iter().map(Node::E));
                    for m in &c.members {
                        out.extend(m.decorators.iter().map(Node::E));
                        if let PropKey::Computed(k) = &m.key {
                            out.push(Node::E(k));
                        }
                    }
                }
                X::Yield(x, _) => out.extend(x.iter().map(|x| Node::E(x))),
                X::Spread(x)
                | X::Await(x)
                | X::Member(x, _)
                | X::Unary(_, x)
                | X::Update(x, ..)
                | X::Chain(x)
                | X::Optional(x) => out.push(Node::E(x)),
                X::SuperMember(_, a, b)
                | X::Index(a, b)
                | X::Binary(_, a, b)
                | X::Logical(_, a, b)
                | X::Nullish(a, b)
                | X::Assign(_, a, b)
                | X::LogicalAssign(_, a, b)
                | X::Comma(a, b) => out.extend([Node::E(a), Node::E(b)]),
                X::Cond(a, b, c) => out.extend([Node::E(a), Node::E(b), Node::E(c)]),
                X::Destructure(pt, v, _) => out.extend([Node::P(pt), Node::E(v)]),
                X::Call(f, args) | X::New(f, args) => {
                    out.push(Node::E(f));
                    exprs(args, out);
                }
            },
            Node::S(s) => match &s.kind {
                S::Function(_) | S::Break(_) | S::Continue(_) | S::Empty => {}
                S::Var(ds) | S::Lexical(_, ds) => decls(ds, out),
                S::Expr(e) | S::Throw(e) => out.push(Node::E(e)),
                S::Return(e) => out.extend(e.iter().map(Node::E)),
                S::If(c, t, f) => {
                    out.extend([Node::E(c), Node::S(t)]);
                    out.extend(f.iter().map(|f| Node::S(f)));
                }
                S::For { init, test, update, body } => {
                    match init {
                        Some(ForInit::Var(ds) | ForInit::Lexical(_, ds)) => decls(ds, out),
                        Some(ForInit::Expr(e)) => out.push(Node::E(e)),
                        None => {}
                    }
                    out.extend(test.iter().chain(update).map(|e| Node::E(e)));
                    out.push(Node::S(body));
                }
                S::ForIn { object, body, .. } => out.extend([Node::E(object), Node::S(body)]),
                S::ForOf { target, pattern, iterable, body, .. } => {
                    out.extend([Node::E(target), Node::E(iterable), Node::S(body)]);
                    out.extend(pattern.iter().map(|p| Node::P(p)));
                }
                S::While(e, b) | S::DoWhile(b, e) | S::With(e, _, b) => out.extend([Node::E(e), Node::S(b)]),
                S::Try(b, c, f) => {
                    stmts(b, out);
                    if let Some((_, c)) = c {
                        stmts(c, out);
                    }
                    if let Some(f) = f {
                        stmts(f, out);
                    }
                }
                S::Block(b) => stmts(b, out),
                S::Switch(e, cases) => {
                    out.push(Node::E(e));
                    for (t, b) in cases {
                        out.extend(t.iter().map(Node::E));
                        stmts(b, out);
                    }
                }
                S::Labeled(_, b) => out.push(Node::S(b)),
            },
            Node::P(pt) => match pt {
                Pattern::Name(_) => {}
                Pattern::Target(e) => out.push(Node::E(e)),
                Pattern::Array(es, rest) => {
                    for (p, d) in es.iter().flatten() {
                        out.push(Node::P(p));
                        out.extend(d.iter().map(|d| Node::E(d)));
                    }
                    out.extend(rest.iter().map(|r| Node::P(r)));
                }
                Pattern::Object(ps, rest) => {
                    for (k, p, d) in ps {
                        if let PatKey::Computed(k) = k {
                            out.push(Node::E(k));
                        }
                        out.push(Node::P(p));
                        out.extend(d.iter().map(|d| Node::E(d)));
                    }
                    out.extend(rest.iter().map(|r| Node::P(r)));
                }
            },
        }
    }
}

/// How a function's loops' block-scoped variables are spilled (see
/// [`generate_with`]).
#[derive(Clone, Copy, PartialEq)]
enum Spill {
    /// Those nested functions use, of the largest loops, until the rest
    /// leaves as many registers as a function's past them does.
    Captured,
    /// All of them, of every loop.
    All,
    /// The script's (or `eval` code's), when even so they don't fit: the
    /// last of its variables in a scope object, as a function's past the
    /// registers (see `generate_with`).
    Overflow,
}

/// Whether function `i` is inside one of the functions in `full` (see
/// [`Pass`]).
fn inside(p: &Program, i: usize, full: &[(usize, Error, bool)]) -> bool {
    let mut j = p.functions[i].parent;
    while let Some(k) = j {
        if full.iter().any(|f| f.0 == k) {
            return true;
        }
        j = p.functions[k].parent;
    }
    false
}

/// What a pass of [`generate_with`] found: the functions that ran out of
/// registers (their errors, and whether an expression's temporaries did).
#[derive(Default)]
struct Pass {
    full: Vec<(usize, Error, bool)>,
}

#[cfg(test)]
thread_local! {
    /// How many times [`generate_with`] has run, on this thread.
    static PASSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// [`generate_from`], the functions `spilled` with their loops'
/// variables in the loops' scope objects (see [`Spill`]). What has no
/// registers left (a
/// script, a generator, an async function or one with a direct `eval`:
/// see `generate_from`) goes in `pass`, and the others compile on.
#[allow(clippy::type_complexity)]
fn generate_with<'p>(
    p: &'p Program,
    lazy: Option<(usize, &Rc<str>, &dyn Fn(Pos) -> Pos, &'p [Rc<str>])>,
    src: &super::lex::Source,
    spilled: &HashMap<usize, Spill>,
    pass: &mut Pass,
) -> Result<(Module, Vec<&'p str>), Error> {
    #[cfg(test)]
    PASSES.with(|c| c.set(c.get() + 1));
    let position = positions(src.as_str(), lazy.map(|(_, _, at, _)| at));
    // Functions' source text (`Function.prototype.toString`), as
    // `lex::units_to_string` has its code units (see
    // `lex::Source::unit_string`), and where `p`'s offsets are there.
    let (text_source, own_at): (Rc<str>, Option<Box<dyn Fn(Pos) -> Pos>>) = match lazy {
        Some((_, s, ..)) => (s.clone(), None),
        None => {
            let (s, at) = src.unit_string();
            (s, Some(at))
        }
    };
    let text_at = |pos: Pos| match (&own_at, lazy) {
        (Some(at), _) => at(pos),
        (None, Some((_, _, at, _))) => at(pos),
        (None, None) => pos,
    };
    let text_of = |f: &Function| {
        let (a, b) = f.text.unwrap_or((f.pos, f.end));
        Some((text_source.clone(), text_at(a), text_at(b)))
    };

    let mut decls: Vec<Vec<&str>> = (0..p.functions.len()).map(|i| declarations(p, i)).collect();
    let used = nested_references(p);
    let mut boxed = boxed_lexicals(p, &decls, &used);
    // A loop's block-scoped variables in a scope object of the loop's, a
    // new one at each iteration, where there are too many for registers.
    let mut loop_boxes: Vec<LoopBoxes> = (0..p.functions.len()).map(|_| LoopBoxes::default()).collect();
    // A function with more variables than registers keeps the last ones
    // in a scope object (`%env`, a register; see `Gen::function`).
    let mut overflow: Vec<Vec<&str>> = vec![Vec::new(); p.functions.len()];
    // Its variables in another's register (see below), with that one.
    let mut shared: Vec<Vec<(&str, &str)>> = vec![Vec::new(); p.functions.len()];
    // (The script's own variables, its block-scoped ones, in registers:
    // if they don't fit, so its loops', see below; if even then they
    // don't, the last in a scope object, as a function's.)
    let top_overflows = spilled.get(&0) == Some(&Spill::Overflow) && decls[0].len() > LOCAL_REGS;
    if let Some(&how) = spilled.get(&0).filter(|_| !top_overflows) {
        let regs = decls[0].len();
        let mut nests = loop_lexicals(p, 0, how == Spill::Captured);
        let over = |_, placed, objects| how != Spill::Captured || regs - placed + objects > LOCAL_REGS;
        loop_boxes[0].take(p, &mut nests, false, over)?;
        let lb = &loop_boxes[0];
        decls[0].retain(|n| !lb.vars.contains_key(n));
        decls[0].splice(0..0, LOOP_BOXES[..lb.regs].iter().copied());
        shared[0].extend(lb.vars.iter().map(|(&n, &r)| (n, r)));
        boxed[0].extend(lb.vars.keys().copied());
    }
    for i in (if top_overflows { 0 } else { 1 })..p.functions.len() {
        if i != 0 && (p.functions[i].has_eval || p.functions[i].generator || p.functions[i].is_async) {
            // Its parameters and `var`s in its scope object, where direct
            // `eval`'s code finds them (block-scoped ones, and the parser's,
            // stay in registers; but a module's own, which other modules
            // import from it). A generator's, all of them: its frame
            // leaves the stack at each `yield`, its closures can't point
            // into it.
            let f = &p.functions[i];
            let params = f.params.len();
            let mut d: Vec<&str> = decls[i][..params].to_vec();
            d.push(ENV);
            // (Its body's, if apart: see `split_env`.)
            if split_env(p, i) {
                d.push(BODY_ENV);
            }
            let rest: Vec<&str> = decls[i][params..].iter().copied().filter(|&n| n != ENV).collect();
            // (A function expression's own name, immutable, stays apart:
            // not a parameter, `var` or `arguments` that shadows it.)
            let own = own_name(p, i);
            let generator = (f.generator || f.is_async) && !f.has_eval;
            // (A generator's variables no nested function names stay in
            // registers, which its state keeps across each `yield` with
            // the others: a closure can't point into its frame unless it
            // names them. All of them in its scope object if it has its
            // `arguments`, which may alias its parameters, or a nested
            // direct `eval`, which may name any; a module's, which other
            // modules import from; and if they wouldn't fit in the
            // registers. Hidden names (`%this`…) stay there too.)
            let nested = &used[i];
            let named = |n: &str| n.starts_with('%') || nested.names.contains(n);
            let in_scope =
                |n: &str| n != GEN && n != EVAL_SCOPE && n != MODULE_ENV && Some(n) != own && !boxed[i].contains(&n);
            let all = !generator
                || f.module
                || f.uses_arguments
                || nested.eval
                || spilled.contains_key(&i)
                || decls[i].contains(&"arguments")
                || params + 2 + rest.iter().filter(|&&n| !in_scope(n) || !named(n)).count() > LOCAL_REGS;
            let in_env = |n: &str| {
                if generator {
                    return in_scope(n) && (all || named(n));
                }
                !n.starts_with('%') && p.lexicals.get(n).is_none_or(|l| l.module_top) && Some(n) != own
            };
            d.extend(rest.iter().copied().filter(|&n| !in_env(n)));
            let env_vars: Vec<&str> = rest.iter().copied().filter(|&n| in_env(n)).collect();
            overflow[i] =
                decls[i][..params].iter().copied().filter(|&n| in_env(n)).chain(env_vars.iter().copied()).collect();
            // (If they didn't fit in the registers, its loops' variables
            // in the loops' scope objects: see `Spill`. Not those in its
            // scope object.)
            if let Some(&how) = spilled.get(&i) {
                let regs = d.len();
                let mut nests = loop_lexicals(p, i, how == Spill::Captured);
                for (_, ns) in &mut nests {
                    ns.retain(|n| !in_env(n));
                }
                nests.retain(|(_, ns)| !ns.is_empty());
                let over = |_, placed, objects| how == Spill::All || regs - placed + objects > LOCAL_REGS;
                loop_boxes[i].take(p, &mut nests, false, over)?;
                let lb = &loop_boxes[i];
                d.retain(|n| !lb.vars.contains_key(n));
                d.splice(params + 1..params + 1, LOOP_BOXES[..lb.regs].iter().copied());
                shared[i].extend(lb.vars.iter().map(|(&n, &r)| (n, r)));
                boxed[i].retain(|n| !lb.vars.contains_key(n));
                boxed[i].extend(lb.vars.keys().copied());
            }
            d.extend(env_vars);
            decls[i] = d;
            continue;
        }
        if decls[i].len() > LOCAL_REGS {
            let f = &p.functions[i];
            let params = f.params.len();
            let implicit: Vec<&str> = decls[i][params..]
                .iter()
                .copied()
                .filter(|&n| n == "arguments" || (f.binds_name && f.name.as_deref() == Some(n)))
                // (The script's hidden ones, some set before its scope
                // object is made: an `eval`'s `%e2`.)
                .chain(decls[i][params..].iter().copied().filter(|n| i == 0 && n.starts_with('%')))
                .collect();
            let mut d: Vec<&str> = decls[i][..params].to_vec();
            d.push(ENV);
            let fixed = d.len() + implicit.len();
            // (Registers first for the block-scoped ones of its loops that
            // nested functions use: each iteration's is a binding of its
            // own, which the one scope object can't hold. Those of one
            // loop, as many registers as the loop with the most has, are
            // the others' too: no two loops' are live at once, and a
            // binding's start closes what closures made of its register.)
            let mut loops = captured_loop_lexicals(p, i);
            // (A loop with more of them than the registers left has them
            // in a scope object of its own, a new one for each iteration,
            // and so the loops in it: one register for each such loop,
            // by depth. The largest loops, until the others' fit.)
            loop_boxes[i].take(p, &mut loops, true, |most, _, objects| fixed + objects + most > LOCAL_REGS)?;
            let lb = &loop_boxes[i];
            d.extend(LOOP_BOXES[..lb.regs].iter().copied());
            // (The objects' registers stay registers, whatever the
            // parameters leave.)
            let kept = d.len();
            d.extend(implicit.iter().copied());
            shared[i].extend(lb.vars.iter().map(|(&n, &r)| (n, r)));
            boxed[i].extend(lb.vars.keys().copied());
            let mut loops: Vec<Vec<&str>> = loops.into_iter().map(|l| l.1).collect();
            let most = (0..loops.len()).max_by_key(|&k| loops[k].len());
            let slots = most.map_or(Vec::new(), |k| loops.swap_remove(k));
            // (Without such a loop, what is past the registers overflows
            // as ever, `arguments` and the function's name too.)
            for (&n, &slot) in loops.iter().flat_map(|l| l.iter().zip(&slots)) {
                shared[i].push((n, slot));
            }
            d.extend(slots.iter().copied());
            let placed: HashSet<&str> = slots.iter().copied().chain(shared[i].iter().map(|s| s.0)).collect();
            let apart = |n: &&str| !implicit.contains(n) && !placed.contains(n);
            d.extend(decls[i][params..].iter().copied().filter(apart));
            // (A few of them in registers past the others', not to put
            // out of theirs the variables declared last.)
            overflow[i] = d.split_off((LOCAL_REGS + (lb.regs + slots.len()).min(LOOP_REGS)).max(kept).min(d.len()));
            d.extend(overflow[i].iter().copied());
            decls[i] = d;
        }
    }
    let decls: Vec<Decls> = decls
        .into_iter()
        .enumerate()
        .map(|(i, d)| Decls::new(d, if i == 0 { 0 } else { p.functions[i].params.len() }, &shared[i]))
        .collect();
    let mut scopes = upvalues(p, &decls, &overflow);
    if !p.eval_upvalues.is_empty() {
        scopes.upvalues[0] = p.eval_upvalues.iter().map(|(n, ..)| &**n).collect();
    }
    let names = Default::default();
    let root = lazy.map_or(0, |(r, ..)| r);
    // A stub's upvalues stand: they may be more than it uses, if it was
    // skimmed; its closures were made with them.
    if let Some((_, _, _, ups)) = lazy
        && root != 0
    {
        let ups: Vec<&str> = ups.iter().map(|n| &**n).collect();
        assert!(
            scopes.upvalues[root].iter().all(|n| ups.contains(n)),
            "a lazily compiled function's upvalues among its stub's"
        );
        scopes.upvalues[root] = ups;
    }
    // The functions in `root` (after it: the parser numbers them in
    // order), each compiled or a stub when its parent compiles; one whose
    // upvalues include a scope object (not a name to declare again: see
    // `js::compile_lazy`) or with too many parameters compiles now.
    let n = p.functions.len();
    let mut emit = vec![Emit::Skip; n];
    let mut index = vec![usize::MAX; n];
    let mut emitted = 0;
    for i in root..n {
        let f = &p.functions[i];
        emit[i] = match f.parent {
            _ if i == root => Emit::Compile,
            Some(k) if emit[k] == Emit::Compile => {
                if lazy.is_some()
                    && !f.eager
                    && f.withs.is_empty()
                    && !f.arrow
                    && !f.uses_this
                    && f.class_kind == 0
                    && !f.uses_new_target
                    && !f.generator
                    && !f.is_async
                    && !scopes.upvalues[i].contains(&ENV)
                    && !boxed_upvalue(p, &boxed, i, &scopes.upvalues[i])
                    // (Block-scoped ones' new names can't be declared again.)
                    && !scopes.upvalues[i].iter().any(|n| n.contains('%'))
                    && scopes.upvalues[i].len() <= LAZY_UPVALUES
                    // (A direct `eval`'s site's bindings are no parameters
                    // to declare again: constants, and the TDZ.)
                    && !scopes.upvalues[i].iter().any(|n| bound_kind(p, n).is_some())
                    && f.params.len() < LOCAL_REGS
                    && !in_held_params(p, i)
                {
                    Emit::Stub
                } else if f.free.is_some() {
                    return Err(Error::new(f.pos as usize, SKIMMED_TOO_SOON.to_string()));
                } else {
                    Emit::Compile
                }
            }
            _ => Emit::Skip,
        };
        if emit[i] != Emit::Skip {
            index[i] = emitted;
            emitted += 1;
        }
    }
    let mut functions = Vec::with_capacity(emitted);
    for i in root..n {
        match emit[i] {
            Emit::Skip => {}
            // (Not one inside a function that ran out of registers: what
            // it is compiled with, its upvalues, comes from that one's
            // layout, which changes.)
            Emit::Compile | Emit::Stub if inside(p, i, &pass.full) => {}
            Emit::Compile => {
                let r = Gen::new(
                    p,
                    &decls,
                    &overflow[i],
                    &overflow,
                    &boxed,
                    &loop_boxes[i],
                    &scopes,
                    &names,
                    i,
                    lazy.is_some(),
                )
                .function();
                let mut f = match r {
                    Ok(f) => f,
                    Err(e) => {
                        // (Its variables in registers whatever their
                        // number: see `generate_from`. The others are
                        // compiled on, for all such functions in one pass.)
                        let f = &p.functions[i];
                        let kept = i == 0 || f.has_eval || f.generator || f.is_async;
                        let expression = e.msg.ends_with(EXPRESSION_PAST_REGISTERS);
                        if kept && (expression || e.msg.ends_with(VARIABLES_PAST_REGISTERS)) {
                            pass.full.push((i, e, expression));
                            continue;
                        }
                        // (Another error: the first, as compiling stops at it.)
                        return Err(match pass.full.drain(..).next() {
                            Some((_, first, _)) => first,
                            None => e,
                        });
                    }
                };
                f.closures.iter_mut().for_each(|c| *c = index[*c]);
                (f.line, f.col) = position(p.functions[i].params_pos);
                if i != 0 {
                    f.text = text_of(&p.functions[i]);
                }
                functions.push(f);
            }
            Emit::Stub => {
                let (_, source, at, _) = lazy.unwrap();
                let f = &p.functions[i];
                let nparams = f.params.len() as u32;
                functions.push(FunctionDef {
                    name: function_name(p, i),
                    nparams,
                    nregs: nparams + 1,
                    code: vec![Op::CompileLazy as u8],
                    ics: Vec::new(),
                    defines: Vec::new(),
                    closures: Vec::new(),
                    constants: Vec::new(),
                    handlers: Vec::new(),
                    compound_keys: Vec::new(),
                    upvalues: upvalue_sources(p, &decls, &scopes, i)?,
                    captures: false,
                    arguments_escape: true,
                    strict: f.strict,
                    simple_parameters: simple_parameters(f),
                    line: position(f.params_pos).0,
                    col: position(f.params_pos).1,
                    lazy: Some(LazyFn {
                        source: source.clone(),
                        start: at(f.params_pos),
                        end: at(f.end),
                        own_name: f.name.clone().filter(|_| f.binds_name),
                        upvalues: scopes.upvalues[i].iter().map(|&n| n.into()).collect(),
                        own_names: scopes.upvalues[i]
                            .iter()
                            .filter(|n| own_name_binding(p, i, n))
                            .map(|&n| n.into())
                            .collect(),
                        strict: f.strict,
                    }),
                    kind: function_kind(f),
                    length: f.length as u32,
                    text: text_of(f),
                });
            }
        }
    }
    let declared = if root == 0 && !p.eval_locals {
        declarations_with_opts(p, 0, true, false)
            .iter()
            .filter(|n| !p.lexicals.contains_key(**n))
            .map(|s| s.to_string())
            .collect()
    } else {
        Vec::new()
    };
    let plain_declared = if root == 0 && !p.eval_locals {
        // Explicit non-Annex-B `var` and top-level function occurrences in
        // source order, preserving duplicates for exotic global validation.
        declarations_with_opts(p, 0, false, false)
            .iter()
            .filter(|n| !p.lexicals.contains_key(**n))
            .map(|s| s.to_string())
            .collect()
    } else {
        Vec::new()
    };
    let top_lexicals: Vec<&str> = if root == 0 {
        p.functions[0]
            .body
            .iter()
            .flat_map(|s| match &s.kind {
                StmtKind::Lexical(_, ds) => ds.iter().map(|(n, _)| &**n).filter(|n| !n.is_empty()).collect(),
                _ => Vec::new(),
            })
            .collect()
    } else {
        Vec::new()
    };
    let lexical = top_lexicals.iter().map(|n| original(n).to_string()).collect();
    let constants = (top_lexicals.iter())
        .filter(|n| p.lexicals.get(**n).is_some_and(|l| l.constant))
        .map(|n| original(n).to_string())
        .collect();
    let function_names = if root == 0 && !p.eval_locals {
        // ECMA-262 GlobalDeclarationInstantiation / EvalDeclarationInstantiation:
        // deduplicate top-level function declarations keeping only the last
        // declaration of each name, preserving the order of surviving ones.
        let mut seen = HashSet::default();
        let mut names = Vec::new();
        for s in p.functions[0].body.iter().rev() {
            if let StmtKind::Function(i) = &s.kind
                && let Some(n) = p.functions[*i].name.as_deref()
            {
                let orig = original(n);
                if seen.insert(orig) {
                    names.push(orig.to_string());
                }
            }
        }
        names.reverse();
        names
    } else {
        Vec::new()
    };
    // (Annex B's `var`s alone: see `Module::annex_b`.)
    let annex_b = if root == 0 && !p.eval_locals {
        let plain = declarations_with(p, 0, false);
        let mut out = Vec::new();
        for n in &declared {
            if !plain.contains(&n.as_str()) && !out.contains(n) {
                out.push(n.clone());
            }
        }
        out
    } else {
        Vec::new()
    };
    let annex_b_decls = if root == 0 && !p.eval_locals {
        p.functions
            .iter()
            .filter(|f| f.annex_b && f.parent == Some(0))
            .map(|f| original(f.name.as_deref().unwrap()).to_string())
            .collect()
    } else {
        Vec::new()
    };
    let module = Module {
        lexical,
        constants,
        annex_b,
        annex_b_decls,
        functions,
        script: 0,
        declared,
        plain_declared,
        function_names,
        eval_upvalues: p.eval_upvalues.len(),
    };
    Ok((module, std::mem::take(&mut scopes.upvalues[root])))
}

type R<T> = Result<T, Error>;

/// A function's declarations (see [`declarations`]), in order, its
/// `params` parameters first, and past a few, where each is, for lookups
/// by name: every global's reference looks in each enclosing function's.
/// A name is found at its first place, a parameter's at its last among
/// the parameters: a sloppy function's may repeat, and the last binds
/// the name (ECMA-262 FunctionDeclarationInstantiation), as in
/// `Gen::locals`. `shared`: variables not in the list, each found where
/// the one whose register it shares is (see [`generate_from`]).
struct Decls<'a> {
    list: Vec<&'a str>,
    params: usize,
    index: Option<HashMap<&'a str, usize>>,
    shared: Vec<(&'a str, &'a str)>,
}

impl<'a> Decls<'a> {
    fn new(list: Vec<&'a str>, params: usize, shared: &[(&'a str, &'a str)]) -> Self {
        let index = (list.len() > 8 || !shared.is_empty()).then(|| {
            let mut m = HashMap::default();
            for (i, &n) in list.iter().enumerate() {
                if i < params {
                    m.insert(n, i);
                } else {
                    m.entry(n).or_insert(i);
                }
            }
            for &(n, with) in shared {
                m.insert(n, m[with]);
            }
            m
        });
        Decls { list, params, index, shared: shared.to_vec() }
    }

    fn position(&self, name: &str) -> Option<usize> {
        match &self.index {
            Some(m) => m.get(name).copied(),
            None => match self.list[..self.params].iter().rposition(|&n| n == name) {
                Some(k) => Some(k),
                None => self.list.iter().position(|&n| n == name),
            },
        }
    }

    fn contains(&self, name: &&str) -> bool {
        self.position(name).is_some()
    }
}

impl<'a> std::ops::Deref for Decls<'a> {
    type Target = [&'a str];

    fn deref(&self) -> &[&'a str] {
        &self.list
    }
}

/// A function's parameters and variables in registers, at most; the rest
/// go in a scope object (see [`generate`]), leaving room for temporaries.
const LOCAL_REGS: usize = 160;

/// Registers past those for the variables of a loop that closures use
/// (see [`generate_from`]), at most.
const LOOP_REGS: usize = 8;

/// Registers an expression keeps free, past those of a list it puts in
/// consecutive ones (a call's arguments, a template's pieces), for
/// evaluating the elements: a longer list goes in an array, or in parts.
const SPARE_REGS: usize = 16;

/// Inline-cache slots past which instructions share them (see `Gen::ic`),
/// which bounds the caches of a huge function (a big generated script's).
pub(crate) const SHARED_ICS: usize = 60000;

/// An index into one of a function's tables (inline caches, constants,
/// nested functions) as its 4-byte operand. The JIT keeps them in `i32`s;
/// a function can't have 2^31 of anything, but if it did, it fails here
/// rather than wrapping around to another entry.
fn index(i: usize) -> u32 {
    match u32::try_from(i) {
        Ok(k) if k <= i32::MAX as u32 => k,
        _ => panic!("a function with more than 2^31 table entries"),
    }
}

/// The name of the register holding a function's scope object.
const ENV: &str = "%env";

/// The name of the register holding the second scope object of a function
/// that keeps its body's `var`s apart (see [`split_env`]).
const BODY_ENV: &str = "%benv";

/// The variable holding that object, which the code of the function's body
/// (the functions in it too) looks names up in first, before the
/// parameters' (`EVAL_SCOPE`), as in a `with`'s object (see `Gen::new`).
const EVAL_BODY: &str = "%evalbody";

/// Whether function `i` keeps its body's `var`s in a scope object of their
/// own (`BODY_ENV`), apart from its parameters': one with a direct `eval`
/// and parameter statements (defaults, patterns), whose parameter list
/// sees neither the body's `var`s nor those its `eval`s declare, nor the
/// body those of an `eval` in the parameter list but through the
/// parameters' scope (FunctionDeclarationInstantiation steps 20 and 28:
/// env, varEnv). Its body's `var`s are the parser's renamed ones (see
/// `Program::body_vars`).
fn split_env(p: &Program, i: usize) -> bool {
    let f = &p.functions[i];
    i != 0 && f.has_eval && f.param_stmts > 0 && !f.module
}

/// Whether variable `n` of function `i`'s is in its body's scope object.
fn in_body_env(p: &Program, i: usize, n: &str) -> bool {
    split_env(p, i) && p.body_vars.contains_key(n)
}

/// Whether function `i`, made in function `e` (at any depth), is made in
/// its body, not its parameter list.
fn in_body(p: &Program, i: usize, e: usize) -> bool {
    let mut child = i;
    while let Some(k) = p.functions[child].parent {
        if k == e {
            return !in_param_list(p, child, e);
        }
        child = k;
    }
    false
}

/// The name an enclosing function's scope object is passed down under,
/// by that function's depth (see [`depth`]), where a function between has
/// a scope object of its own (one with many variables, an async
/// function's, a generator's): the two can't share `ENV`.
///
/// Any depth has one. The names past the table's are made on demand and
/// kept for the process's life, one per depth of nesting ever compiled: a
/// function nested deeper than the table once had no name to pass the
/// object down under, and read the variables in it from another scope
/// object, as `undefined`.
fn outer_env(depth: usize) -> &'static str {
    outer_name(depth, false)
}

/// [`outer_env`] for a body's scope object (`BODY_ENV`).
fn outer_body_env(depth: usize) -> &'static str {
    outer_name(depth, true)
}

fn outer_name(depth: usize, body: bool) -> &'static str {
    const BODY: [&str; 32] = [
        "%benv^0", "%benv^1", "%benv^2", "%benv^3", "%benv^4", "%benv^5", "%benv^6", "%benv^7", "%benv^8", "%benv^9",
        "%benv^10", "%benv^11", "%benv^12", "%benv^13", "%benv^14", "%benv^15", "%benv^16", "%benv^17", "%benv^18",
        "%benv^19", "%benv^20", "%benv^21", "%benv^22", "%benv^23", "%benv^24", "%benv^25", "%benv^26", "%benv^27",
        "%benv^28", "%benv^29", "%benv^30", "%benv^31",
    ];
    const NAMES: [&str; 32] = [
        "%env^0", "%env^1", "%env^2", "%env^3", "%env^4", "%env^5", "%env^6", "%env^7", "%env^8", "%env^9", "%env^10",
        "%env^11", "%env^12", "%env^13", "%env^14", "%env^15", "%env^16", "%env^17", "%env^18", "%env^19", "%env^20",
        "%env^21", "%env^22", "%env^23", "%env^24", "%env^25", "%env^26", "%env^27", "%env^28", "%env^29", "%env^30",
        "%env^31",
    ];
    static DEEPER: std::sync::Mutex<Vec<&'static str>> = std::sync::Mutex::new(Vec::new());
    static DEEPER_BODY: std::sync::Mutex<Vec<&'static str>> = std::sync::Mutex::new(Vec::new());
    let (names, deeper, prefix) = if body { (&BODY, &DEEPER_BODY, "%benv^") } else { (&NAMES, &DEEPER, "%env^") };
    if let Some(&name) = names.get(depth) {
        return name;
    }
    let mut deeper = deeper.lock().unwrap_or_else(|e| e.into_inner());
    while deeper.len() <= depth - names.len() {
        let name = format!("{prefix}{}", names.len() + deeper.len());
        deeper.push(Box::leak(name.into_boxed_str()));
    }
    deeper[depth - names.len()]
}

/// How many functions enclose function `i`.
fn depth(p: &Program, i: usize) -> usize {
    let (mut d, mut j) = (0, p.functions[i].parent);
    while let Some(k) = j {
        d += 1;
        j = p.functions[k].parent;
    }
    d
}

/// Per function, its block-scoped variables kept in boxes: a generator's
/// (or an async function's) that nested functions use. Its other variables
/// those use are in its scope object, one for the call, as its frame
/// leaves the stack at each `yield`; but each binding of a block-scoped one
/// (each loop iteration's) is its own. So its register holds a box, an
/// object whose property of its name is the variable: a new one for each
/// binding (see [`Gen::fresh_binding`]), which closures capture as they
/// would the variable (see [`Gen::resolve`]).
fn boxed_lexicals<'a>(p: &'a Program, decls: &[Vec<&'a str>], used: &[Nested<'a>]) -> Vec<Vec<&'a str>> {
    (0..p.functions.len())
        .map(|i| {
            let f = &p.functions[i];
            if i == 0 || !(f.generator || f.is_async) {
                return Vec::new();
            }
            // (Not a module's own: its scope object's, which other modules
            // import from.)
            decls[i]
                .iter()
                .copied()
                .filter(|n| p.lexicals.get(*n).is_some_and(|l| !l.module_top) && used[i].names.contains(n))
                .collect()
        })
        .collect()
}

/// What the functions nested in one (at any depth) may reach of its
/// variables: the names they refer to, and whether one has a direct
/// `eval` (which may name any).
#[derive(Default)]
struct Nested<'a> {
    names: HashSet<&'a str>,
    eval: bool,
}

/// [`Nested`], per function.
fn nested_references<'a>(p: &'a Program) -> Vec<Nested<'a>> {
    let n = p.functions.len();
    let mut used: Vec<Nested<'a>> = (0..n).map(|_| Nested::default()).collect();
    for c in 1..n {
        let refs = references(&p.functions[c]);
        let mut j = p.functions[c].parent;
        while let Some(k) = j {
            used[k].names.extend(refs.iter().copied());
            used[k].eval |= p.functions[c].has_eval;
            j = p.functions[k].parent;
        }
    }
    used
}

/// Whether function `i` is made in the parameter list of a function holding
/// parameters uninitialized (see `Function::tdz_params`): compiled on its
/// own, lazily, it wouldn't check them.
fn in_held_params(p: &Program, i: usize) -> bool {
    let mut child = i;
    while let Some(k) = p.functions[child].parent {
        let f = &p.functions[k];
        if !f.tdz_params.is_empty() && f.param_ends.last().is_some_and(|&end| p.functions[child].pos < end) {
            return true;
        }
        child = k;
    }
    false
}

/// Whether one of function `i`'s upvalues is an enclosing function's boxed
/// variable (see [`boxed_lexicals`]): it can't compile on its own, lazily.
fn boxed_upvalue(p: &Program, boxed: &[Vec<&str>], i: usize, upvalues: &[&str]) -> bool {
    let mut j = p.functions[i].parent;
    while let Some(k) = j {
        if upvalues.iter().any(|n| boxed[k].contains(n)) {
            return true;
        }
        j = p.functions[k].parent;
    }
    false
}

/// Function `i`'s name, for its code.
/// Where a position of the program is in `src` (through `at`, for a
/// function compiled lazily), as 1-based line and column (bytes), for
/// `CLOISON_JIT_LOG` and `CLOISON_JIT_DUMP_FN` (`scripts/vs-maglev.sh` matches
/// functions by it with V8's, which places them at their parameter list's
/// `(` too). Without either, (0, 0): finding lines scans the source, which
/// a lazy compile would do again for every function.
fn positions<'a>(src: &'a str, at: Option<&'a dyn Fn(Pos) -> Pos>) -> impl Fn(Pos) -> (u32, u32) + 'a {
    static LOGGING: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let logging = *LOGGING.get_or_init(|| {
        std::env::var_os("CLOISON_JIT_LOG").is_some() || std::env::var_os("CLOISON_JIT_DUMP_FN").is_some()
    });
    let starts: Vec<usize> = if logging {
        std::iter::once(0).chain(src.match_indices('\n').map(|(k, _)| k + 1)).collect()
    } else {
        Vec::new()
    };
    move |pos| {
        if starts.is_empty() {
            return (0, 0);
        }
        let off = at.map_or(pos, |at| at(pos)) as usize;
        let line = starts.partition_point(|&s| s <= off);
        (line as u32, (off - starts[line - 1] + 1) as u32)
    }
}

fn function_name(p: &Program, i: usize) -> String {
    match (i, &p.functions[i].name) {
        (0, _) => "<script>".to_string(),
        (_, Some(n)) => n.to_string(),
        (_, None) => "<anonymous>".to_string(),
    }
}

/// A variable of the script's own, a register, not a global: one of its
/// block-scoped ones (but the global scope's), any of strict `eval`
/// code's, or its `this` for the arrows in it (`%this`).
fn script_local(p: &Program, n: &str) -> bool {
    p.eval_locals || p.lexicals.contains_key(n) && !global_lexical(p, n) || n == "%this"
}

/// A script's block-scoped variable at its top level (not in a block): a
/// binding of the global scope, which every script and `eval` of the
/// realm sees. A global by its name as written: the realm's (in
/// `Vm::global_lexicals`, made before the script runs by
/// `Vm::declare_script`), which global names find before the global
/// object's properties; initialized by `InitGlobal`.
fn global_lexical(p: &Program, n: &str) -> bool {
    p.script && p.lexicals.get(n).is_some_and(|l| l.script_top)
}

/// Whether `e` is a literal: an expression that runs no code.
fn literal(e: &Expr) -> bool {
    matches!(e.kind, ExprKind::Num(_) | ExprKind::Str(_) | ExprKind::Bool(_) | ExprKind::Null)
}

/// Where each of function `i`'s upvalues comes from, in its parent: a
/// register of the parent's (`true`), or an upvalue of its own.
fn upvalue_sources(p: &Program, decls: &[Decls], scopes: &Scopes, i: usize) -> R<Vec<(bool, u32)>> {
    let Some(parent) = p.functions[i].parent else {
        return Ok(Vec::new());
    };
    let pos = p.functions[i].pos;
    scopes.upvalues[i]
        .iter()
        .map(|&n| {
            // (The parent's own scope object, passed down under its depth.)
            let d = depth(p, parent);
            if outer_env(d) == n {
                ENV
            } else if outer_body_env(d) == n {
                BODY_ENV
            } else if n.starts_with(EVAL_SCOPE) && outer_eval(d, false) == n {
                // (And its `eval`s' scope objects: see `eval_scopes`.)
                EVAL_SCOPE
            } else if n.starts_with(EVAL_BODY) && outer_eval(d, true) == n {
                EVAL_BODY
            } else {
                n
            }
        })
        .map(|n| match decls[parent].position(n) {
            Some(k) if parent != 0 || script_local(p, n) || n == ENV => match u8::try_from(k + 1) {
                Ok(r) => Ok((true, r as u32)),
                Err(_) => unsupported(pos, "more variables than registers"),
            },
            _ => {
                let k = scopes.upvalues[parent].iter().position(|&d| d == n);
                Ok((false, upvalue(k.expect("passed down by the parent"))))
            }
        })
        .collect()
}

/// Upvalue `k`'s operand (`LdaUpvalue k`), 4 bytes, as a table index.
fn upvalue(k: usize) -> u32 {
    index(k)
}

/// The kind of direct `eval` site binding `name` (`EVAL_CONST`…) if its
/// code is compiled for one (see `Program::eval_upvalues`).
fn bound_kind(p: &Program, name: &str) -> Option<u8> {
    p.eval_upvalues.iter().find(|(n, ..)| &**n == name).map(|&(_, k, ..)| k)
}

/// Whether direct `eval` site binding `name` is a function expression's
/// own name (`EVAL_NAME`).
fn bound_name(p: &Program, name: &str) -> bool {
    bound_kind(p, name).is_some_and(|k| k & EVAL_NAME == EVAL_NAME)
}

/// The key of a direct `eval`'s site's binding in its box (`EVAL_BOXED`).
fn bound_box_key<'p>(p: &'p Program, name: &str) -> &'p str {
    p.eval_upvalues.iter().find(|(n, ..)| &**n == name).map_or("", |(_, _, key, _)| &**key)
}

/// Whether variable `name` is one the front end makes (`%newtarget`, a
/// home object, a private name's `#x%p0`…): never a property of the
/// program's own objects, such as a `with` statement's.
fn internal_name(name: &str) -> bool {
    name.starts_with('%') || name.starts_with('#')
}

/// A variable's name as written (a block-scoped one is renamed `x%3`:
/// see `ast::Program::lexicals`).
fn original(name: &str) -> &str {
    match name.find('%') {
        Some(k) if k > 0 => &name[..k],
        _ => name,
    }
}

/// A generator's own generator object's register (see `Op::InitialYield`).
const GEN: &str = "%gen";

/// The variable holding a direct `eval`'s function's scope object, which
/// the functions in it look names up in first (see `Gen::new`).
const EVAL_SCOPE: &str = "%evalscope";

/// The functions enclosing function `i` (not itself, nor the script) that
/// call `eval` directly, outermost first, each with the variables holding
/// the scope objects of its `eval`s that `i`'s code looks names up in, as
/// in a `with`'s (see `Gen::new`): its parameters' (`EVAL_SCOPE`), and its
/// body's, if apart, for `i` made in its body (`EVAL_BODY`, see
/// [`split_env`]). The nearest's under those names; one a function between
/// (or `i`) has its own of, under its depth's (see [`outer_eval`]), passed
/// down to `i` (see `upvalues`).
fn eval_scopes(p: &Program, i: usize) -> Vec<(usize, &'static str, Option<&'static str>)> {
    let mut out = Vec::new();
    let mut shadowed = p.functions[i].has_eval;
    let mut k = p.functions[i].parent;
    while let Some(e) = k.filter(|&e| e != 0) {
        if p.functions[e].has_eval {
            let body = split_env(p, e) && in_body(p, i, e);
            let names = if shadowed {
                (outer_eval(depth(p, e), false), outer_eval(depth(p, e), true))
            } else {
                (EVAL_SCOPE, EVAL_BODY)
            };
            out.push((e, names.0, body.then_some(names.1)));
            shadowed = true;
        }
        k = p.functions[e].parent;
    }
    out.reverse();
    out
}

/// The name a scope object of the direct `eval`s of the function at depth
/// `depth` is passed down under (its body's, with `body`), past functions
/// with their own (see [`eval_scopes`]).
fn outer_eval(depth: usize, body: bool) -> &'static str {
    static NAMES: std::sync::Mutex<Vec<[&'static str; 2]>> = std::sync::Mutex::new(Vec::new());
    let mut names = NAMES.lock().unwrap_or_else(|e| e.into_inner());
    while names.len() <= depth {
        let d = names.len();
        let leak = |s: String| -> &'static str { Box::leak(s.into_boxed_str()) };
        names.push([leak(format!("{EVAL_SCOPE}^{d}")), leak(format!("{EVAL_BODY}^{d}"))]);
    }
    names[depth][usize::from(body)]
}

/// Whether function `child`, made in function `j`, is made in its
/// parameter list, when it has statements for it (defaults, patterns):
/// it sees `j`'s parameters, not its body's variables.
fn in_param_list(p: &Program, child: usize, j: usize) -> bool {
    let f = &p.functions[j];
    f.param_stmts > 0 && p.functions[child].pos < f.body.get(f.param_stmts).map_or(f.end, |s| s.pos)
}

/// The variables of the functions enclosing function `i` (not the
/// script's, which are globals) a direct `eval` in it sees beyond its
/// own: their parameters, `var`s and functions, innermost first, none an
/// inner one's shadows. (Their block-scoped ones the parser lists where
/// the `eval` is: see `Parser::eval_visible`.) Each as the name the `eval`
/// sees and the variable: a renamed body `var`'s differ (see
/// `Program::body_vars`).
fn eval_outer_names<'a>(p: &'a Program, decls: &[Decls<'a>], i: usize) -> Vec<(&'a str, &'a str)> {
    let mut out: Vec<(&'a str, &'a str)> = Vec::new();
    let mut j = p.functions[i].parent;
    // (Through arrows only: the function's `arguments` and `new.target`
    // are an arrow's too.)
    let mut arrows = p.functions[i].arrow;
    let mut child = i;
    while let Some(k) = j.filter(|&k| k != 0) {
        // (From its parameter list, its parameters, not its body's `var`s;
        // else a parameter the body declares again is the body's.)
        let params = in_param_list(p, child, k);
        for &v in &decls[k].list {
            if if params { p.body_vars.contains_key(v) } else { p.shadowed_params.contains(&(k, v.into())) } {
                continue;
            }
            let n = p.body_vars.get(v).map_or(v, |n| &**n);
            let seen = out.iter().any(|&(o, _)| o == n);
            let own = matches!(n, "arguments" | "%newtarget");
            if own && arrows && !decls[i].contains(&n) && !seen {
                out.push((n, v));
                continue;
            }
            if n.contains('%') || n == "arguments" || p.lexicals.contains_key(n) || decls[i].contains(&n) || seen {
                continue;
            }
            out.push((n, v));
        }
        arrows &= p.functions[k].arrow;
        child = k;
        j = p.functions[k].parent;
    }
    out
}

/// `vm::Code::kind` for `f`.
fn function_kind(f: &Function) -> u8 {
    // (A module's: a generator, async or not, its loader drives: see
    // `module`.)
    if f.module {
        4
    } else if f.is_async && f.generator {
        6
    } else if f.is_async {
        5
    } else if f.generator {
        4
    } else if f.class_kind != 0 {
        f.class_kind
    } else if f.arrow || f.method {
        1
    } else {
        0
    }
}

fn unsupported<T>(pos: Pos, what: impl std::fmt::Display) -> R<T> {
    Err(Error::new(pos as usize, format!("unsupported: {what}")))
}

/// An error where nesting has used up the native stack (see
/// `crate::stack`): called by the functions every level of nesting goes
/// through (as the parser's `deep`).
fn deep(pos: Pos) -> R<()> {
    if crate::stack::low() {
        return Err(Error::new(pos as usize, "too deeply nested".into()));
    }
    Ok(())
}

/// Per function, the variables of enclosing functions it uses (its
/// upvalues, in order; for a function between the one declaring a
/// variable and one using it, too, to pass it down), and its own variables
/// that nested functions use (captured). The script's are globals: never
/// upvalues.
struct Scopes<'a> {
    upvalues: Vec<Vec<&'a str>>,
    captured: Vec<Vec<&'a str>>,
}

fn upvalues<'a>(p: &'a Program, decls: &[Decls<'a>], overflow: &[Vec<&'a str>]) -> Scopes<'a> {
    let n = p.functions.len();
    let (mut upvalues, mut captured) = (vec![Vec::new(); n], vec![Vec::new(); n]);
    for i in 1..n {
        let mut refs = references(&p.functions[i]);
        // (What a direct `eval` in it sees of the enclosing functions'.)
        if p.functions[i].has_eval {
            refs.extend(eval_outer_names(p, decls, i).into_iter().map(|(_, v)| v));
        }
        // (A direct `eval`'s bindings' function: those too, its upvalues.)
        if p.functions[i].name.as_deref() == Some(EVAL_BINDINGS)
            && let Some(k) = p.functions[i].parent
        {
            refs.extend(eval_outer_names(p, decls, k).into_iter().map(|(_, v)| v));
            // (And the function's own name, a function expression's.)
            refs.extend(own_name(p, k));
        }
        // (In a direct `eval`'s function: its scope object, and an arrow's
        // `this` for the `eval`.)
        // (Those of every enclosing one, each from its function down: see
        // `eval_scopes`.)
        for (e, scope, body) in eval_scopes(p, i) {
            for (name, own) in [(Some(scope), EVAL_SCOPE), (body, EVAL_BODY)] {
                let Some(name) = name else { continue };
                if name == own {
                    refs.push(name);
                    continue;
                }
                let mut j = Some(i);
                while let Some(m) = j.filter(|&m| m != e) {
                    if !upvalues[m].contains(&name) {
                        upvalues[m].push(name);
                    }
                    j = p.functions[m].parent;
                }
                if !captured[e].contains(&own) {
                    captured[e].push(own);
                }
            }
        }
        // (Not one in an `eval`'s code reading its caller's `this` binding:
        // see `ast::EVAL_LIVE_THIS`.)
        let mut k = i;
        while p.functions[k].arrow && k != 0 {
            k = p.functions[k].parent.unwrap_or(0);
        }
        if p.functions[i].has_eval && p.functions[i].arrow && !(k == 0 && p.eval_live_this) {
            refs.push("%this");
        }
        for name in refs {
            // An enclosing function's variable in its scope object: the
            // object's register is what is captured. (An import: the
            // module function's parameter holding it.)
            let mut name = p.imports.get(name).map_or(name, |imp| &*imp.holder);
            let mut env_of = None;
            let mut j = p.functions[i].parent;
            // (The script's too, if some are in its scope object.)
            while let Some(k) = j.filter(|&k| k != 0 || !overflow[0].is_empty()) {
                if decls[i].contains(&name) {
                    break;
                }
                if decls[k].contains(&name) {
                    if overflow[k].contains(&name) {
                        // (Its body's `var` in its body's: see `split_env`.)
                        let body = in_body_env(p, k, name);
                        name = if body { BODY_ENV } else { ENV };
                        env_of = Some((k, body));
                    }
                    break;
                }
                j = p.functions[k].parent;
            }
            // (Function `k`'s scope object, though this one has its own, an
            // async function's or a generator's, of the same name: from `k`
            // down, unless a function between has one too, which can't pass
            // it on under that name.)
            if let Some((k, body)) = env_of {
                let mut chain = vec![i];
                let mut j = p.functions[i].parent;
                while let Some(m) = j.filter(|&m| m != k) {
                    chain.push(m);
                    j = p.functions[m].parent;
                }
                // (Under another name where a function between has its own.)
                let env = if chain[1..].iter().any(|&m| decls[m].contains(&name)) {
                    outer_name(depth(p, k), body)
                } else {
                    name
                };
                for c in chain {
                    if !upvalues[c].contains(&env) {
                        upvalues[c].push(env);
                    }
                }
                if !captured[k].contains(&name) {
                    captured[k].push(name);
                }
                continue;
            }
            if decls[i].contains(&name) {
                continue;
            }
            let (mut chain, mut j) = (vec![i], p.functions[i].parent);
            // (The script's own variables: see `script_local`.)
            let lexical = script_local(p, name);
            let owner = loop {
                match j {
                    Some(k) if k != 0 || lexical => {
                        if decls[k].contains(&name) {
                            break Some(k);
                        }
                        chain.push(k);
                        j = p.functions[k].parent;
                    }
                    _ => break None,
                }
            };
            if let Some(k) = owner {
                for c in chain {
                    if !upvalues[c].contains(&name) {
                        upvalues[c].push(name);
                    }
                }
                if !captured[k].contains(&name) {
                    captured[k].push(name);
                }
            } else if bound_kind(p, name).is_some() {
                // (A direct `eval`'s site's binding: an upvalue of its code's
                // top level, passed down.)
                for c in chain {
                    if !upvalues[c].contains(&name) {
                        upvalues[c].push(name);
                    }
                }
            }
        }
    }
    Scopes { upvalues, captured }
}

/// The names expression `e` refers to, or with `forwarded`, only its
/// `arguments` that `g.apply(x, arguments)` passes on (see
/// [`forwards_arguments`]).
fn expr_names<'a>(e: &'a Expr, out: &mut Vec<&'a str>, forwarded: bool) {
    use ExprKind::*;
    let expr_refs = |e: &'a Expr, out: &mut Vec<&'a str>| expr_names(e, out, forwarded);
    match &e.kind {
        Ident(n) if !forwarded => out.push(n),
        Ident(_) => {}
        Call(f, args) if forwarded && apply_arguments(f, args) => {
            out.push("arguments");
            expr_refs(f, out);
            expr_refs(&args[0], out);
        }
        Num(_) | Str(_) | Bool(_) | Null | This | Function(_) | Accessor(..) | RegExp(..) | Hole
        | TemplateObject(_) => {}
        Array(es) | Template(_, es) | Intrinsic(_, es) => es.iter().for_each(|e| expr_refs(e, out)),
        Class(c) => {
            c.decorators.iter().for_each(|e| expr_refs(e, out));
            c.heritage.iter().for_each(|e| expr_refs(e, out));
            for m in &c.members {
                m.decorators.iter().for_each(|e| expr_refs(e, out));
                if let PropKey::Computed(k) = &m.key {
                    expr_refs(k, out);
                }
            }
        }
        SuperCall(ctor, args) => {
            if !forwarded {
                out.push(ctor);
                out.push("%newtarget");
                out.push("%this");
            }
            args.iter().for_each(|e| expr_refs(e, out));
        }
        SuperMember(home, k, this) => {
            if !forwarded {
                out.push(home);
            }
            expr_refs(k, out);
            expr_refs(this, out);
        }
        Bound => {}
        Destructure(p, v, _) => {
            pattern_refs(p, out, forwarded);
            expr_refs(v, out);
        }
        Yield(x, _) => x.iter().for_each(|x| expr_refs(x, out)),
        Await(x) => expr_refs(x, out),
        Object(ps, _) => ps.iter().for_each(|(k, e)| {
            if let PropKey::Computed(k) = k {
                expr_refs(k, out);
            }
            expr_refs(e, out)
        }),
        // (A private name's variable too.)
        Member(o, n) if n.starts_with('#') && !forwarded => {
            out.push(n);
            expr_refs(o, out);
        }
        Member(o, _) | Unary(_, o) | Update(o, ..) | Spread(o) | Chain(o) | Optional(o) => expr_refs(o, out),
        Index(a, b)
        | Binary(_, a, b)
        | Logical(_, a, b)
        | Nullish(a, b)
        | Comma(a, b)
        | Assign(_, a, b)
        | LogicalAssign(_, a, b) => {
            expr_refs(a, out);
            expr_refs(b, out);
        }
        Call(f, args) | New(f, args) => {
            expr_refs(f, out);
            args.iter().for_each(|e| expr_refs(e, out));
        }
        Cond(a, b, c) => [a, b, c].into_iter().for_each(|e| expr_refs(e, out)),
    }
}

/// The names pattern `p` assigns and its defaults and keys refer to.
fn pattern_refs<'a>(p: &'a Pattern, out: &mut Vec<&'a str>, forwarded: bool) {
    match p {
        Pattern::Name(n) => {
            if !forwarded {
                out.push(n)
            }
        }
        Pattern::Target(e) => expr_names(e, out, forwarded),
        Pattern::Array(es, rest) => {
            for (p, d) in es.iter().flatten() {
                pattern_refs(p, out, forwarded);
                d.iter().for_each(|d| expr_names(d, out, forwarded));
            }
            if let Some(r) = rest {
                pattern_refs(r, out, forwarded);
            }
        }
        Pattern::Object(ps, rest) => {
            for (k, p, d) in ps {
                if let PatKey::Computed(k) = k {
                    expr_names(k, out, forwarded);
                }
                pattern_refs(p, out, forwarded);
                d.iter().for_each(|d| expr_names(d, out, forwarded));
            }
            if let Some(r) = rest {
                pattern_refs(r, out, forwarded);
            }
        }
    }
}

/// Pattern `p`'s own name `n` (borrowed from the tree).
fn pattern_name<'a>(p: &'a Pattern, n: &str) -> Option<&'a str> {
    match p {
        Pattern::Name(m) if &**m == n => Some(m),
        Pattern::Name(_) | Pattern::Target(_) => None,
        Pattern::Array(es, rest) => es
            .iter()
            .flatten()
            .find_map(|(p, _)| pattern_name(p, n))
            .or_else(|| rest.as_ref().and_then(|r| pattern_name(r, n))),
        Pattern::Object(ps, rest) => ps
            .iter()
            .find_map(|(_, p, _)| pattern_name(p, n))
            .or_else(|| rest.as_ref().and_then(|r| pattern_name(r, n))),
    }
}

/// Whether pattern `p`'s defaults, keys or targets may assign `name`.
fn pattern_assigns(p: &Pattern, name: &str) -> bool {
    match p {
        Pattern::Name(_) => false,
        Pattern::Target(e) => assigns(e, name),
        Pattern::Array(es, rest) => {
            es.iter().flatten().any(|(p, d)| pattern_assigns(p, name) || d.is_some_and(|d| assigns(d, name)))
                || rest.as_ref().is_some_and(|r| pattern_assigns(r, name))
        }
        Pattern::Object(ps, rest) => {
            ps.iter().any(|(k, p, d)| {
                matches!(k, PatKey::Computed(k) if assigns(k, name))
                    || pattern_assigns(p, name)
                    || d.is_some_and(|d| assigns(d, name))
            }) || rest.as_ref().is_some_and(|r| pattern_assigns(r, name))
        }
    }
}

/// The names function `f`'s own code refers to (not its nested
/// functions').
fn references<'a>(f: &'a Function<'_>) -> Vec<&'a str> {
    let mut out = match &f.free {
        Some(free) => free.iter().map(|n| &**n).collect(),
        None => names(f, false),
    };
    // (The objects of the `with` statements enclosing it: captured.)
    out.extend(f.withs.iter().map(|n| &**n));
    // (Its class's fields' function, which it calls.)
    out.extend(f.fields.as_deref());
    out
}

/// Push the callees (by address) of the calls in tail position in `e`,
/// the value a `return` returns: ECMA-262 15.10.2 HasCallInTailPosition's
/// expression rules. A call (a member call, a tagged template), an optional
/// chain's last call, the branches of `?:`, the right operands of `&&`,
/// `||`, `??` and `,` (parentheses are gone); nothing else (`new`,
/// `super(…)`, a call inside another expression).
fn tail_callees(e: &Expr, out: &mut Vec<usize>) {
    // (A list of what is left to look at, not recursion: the nesting is
    // the source's.)
    let mut todo = vec![e];
    while let Some(e) = todo.pop() {
        match &e.kind {
            ExprKind::Call(f, _) => out.push(std::ptr::from_ref::<Expr>(f) as usize),
            ExprKind::Chain(c) => {
                if let ExprKind::Call(f, _) = &c.kind {
                    out.push(std::ptr::from_ref::<Expr>(f) as usize);
                }
            }
            ExprKind::Cond(_, a, b) => todo.extend([*a, *b]),
            ExprKind::Logical(_, _, r) | ExprKind::Nullish(_, r) | ExprKind::Comma(_, r) => todo.push(r),
            _ => {}
        }
    }
}

/// Whether `s` is the `try` statement of a statement list with `using`
/// declarations (see `ast::USING_CATCH`).
fn using_try(s: &Stmt) -> bool {
    matches!(&s.kind, StmtKind::Try(_, Some((c, _)), _) if c.starts_with(crate::js::ast::USING_CATCH))
}

/// Whether callee `f` is a method (`o.m` or `o[k]`), called with `o` as
/// `this`.
fn is_method(f: &Expr) -> bool {
    matches!(f.kind, ExprKind::Member(..) | ExprKind::Index(..))
}

/// Whether call `f(args)` is `g.apply(x, arguments)`.
fn apply_arguments(f: &Expr, args: &[Expr]) -> bool {
    matches!(&f.kind, ExprKind::Member(_, m) if &**m == "apply")
        && matches!(args, [_, a] if matches!(&a.kind, ExprKind::Ident(n) if &**n == "arguments"))
}

/// The names function `f`'s own code refers to, or with `forwarded`, the
/// `arguments` it passes on (see [`expr_names`]).
fn names<'a>(f: &'a Function<'_>, forwarded: bool) -> Vec<&'a str> {
    fn stmt<'a>(s: &'a Stmt, out: &mut Vec<&'a str>, fw: bool) {
        let expr_refs = |e: &'a Expr, out: &mut Vec<&'a str>| expr_names(e, out, fw);
        let stmt = |s: &'a Stmt, out: &mut Vec<&'a str>| stmt(s, out, fw);
        match &s.kind {
            StmtKind::Var(ds) | StmtKind::Lexical(_, ds) => {
                ds.iter().flat_map(|(_, e)| e).for_each(|e| expr_refs(e, out))
            }
            StmtKind::Function(_) | StmtKind::Empty | StmtKind::Break(_) | StmtKind::Continue(_) => {}
            StmtKind::Expr(e) | StmtKind::Throw(e) => expr_refs(e, out),
            StmtKind::Return(e) => e.iter().for_each(|e| expr_refs(e, out)),
            StmtKind::If(c, a, b) => {
                expr_refs(c, out);
                stmt(a, out);
                b.iter().for_each(|b| stmt(b, out));
            }
            StmtKind::For { init, test, update, body } => {
                match init {
                    Some(ForInit::Var(ds) | ForInit::Lexical(_, ds)) => {
                        ds.iter().flat_map(|(_, e)| e).for_each(|e| expr_refs(e, out))
                    }
                    Some(ForInit::Expr(e)) => expr_refs(e, out),
                    None => {}
                }
                test.iter().chain(update).for_each(|e| expr_refs(e, out));
                stmt(body, out);
            }
            StmtKind::ForOf { target, iterable, body, pattern, .. } => {
                if let Some(p) = pattern {
                    pattern_refs(p, out, fw);
                }
                expr_refs(target, out);
                expr_refs(iterable, out);
                stmt(body, out);
            }
            StmtKind::ForIn { name, object, body, .. } => {
                if !fw {
                    out.push(name);
                }
                expr_refs(object, out);
                stmt(body, out);
            }
            StmtKind::While(c, body) | StmtKind::DoWhile(body, c) | StmtKind::With(c, _, body) => {
                expr_refs(c, out);
                stmt(body, out);
            }
            StmtKind::Block(b) => b.iter().for_each(|s| stmt(s, out)),
            StmtKind::Switch(d, cases) => {
                expr_refs(d, out);
                for (t, b) in cases {
                    t.iter().for_each(|t| expr_refs(t, out));
                    b.iter().for_each(|s| stmt(s, out));
                }
            }
            StmtKind::Labeled(_, body) => stmt(body, out),
            StmtKind::Try(b, c, f) => try_blocks(b, c, f).for_each(|s| stmt(s, out)),
        }
    }
    let mut out = Vec::new();
    f.body.iter().for_each(|s| stmt(s, &mut out, forwarded));
    out
}

/// Every name a function declares: parameters, `var`s and function
/// declarations, in order of declaration.
fn declarations<'a>(p: &'a Program<'_>, f: usize) -> Vec<&'a str> {
    let mut out = explicit_declarations(p, f);
    out.extend(p.functions[f].hidden.iter().map(|n| &**n));
    if p.functions[f].uses_new_target {
        out.push("%newtarget");
    }
    if p.functions[f].has_eval && f != 0 {
        out.push(EVAL_SCOPE);
    }
    if split_env(p, f) {
        out.push(EVAL_BODY);
    }
    if p.functions[f].generator || p.functions[f].is_async {
        out.push(GEN);
    }
    // `%this`: the function's `this`, for the arrows in it (the script's
    // too: a register, not a global).
    let this = p.functions[f].uses_this.then_some("%this");
    // The script's variables are globals, but for its block-scoped ones
    // not the global scope's (and strict `eval` code's).
    if f == 0 && !p.eval_locals {
        out.retain(|n| p.lexicals.contains_key(*n) && !global_lexical(p, n));
        out.extend(this);
        return out;
    }
    // `arguments`: a variable `CreateArguments` sets.
    if arguments_object(p, f) && !out.contains(&"arguments") {
        out.push("arguments");
    }
    out.extend(this);
    // A named function expression's own name, if used: a variable set to
    // the function (`LdaCallee`).
    if let Some(n) = own_name(p, f)
        && !out.contains(&n)
    {
        out.push(n);
    }
    out
}

/// The parameters and the variables and functions a function declares.
fn explicit_declarations<'a>(p: &'a Program<'_>, f: usize) -> Vec<&'a str> {
    declarations_with(p, f, true)
}

/// `explicit_declarations`, the `var`s of Annex B's functions in blocks
/// among them if `annex_b`.
fn declarations_with<'a>(p: &'a Program<'_>, f: usize, annex_b: bool) -> Vec<&'a str> {
    declarations_with_opts(p, f, annex_b, true)
}

/// Like [`declarations_with`], optionally preserving duplicate occurrences
/// (`dedup = false`) for spec-order declaration validation.
fn declarations_with_opts<'a>(p: &'a Program<'_>, f: usize, annex_b: bool, dedup: bool) -> Vec<&'a str> {
    let f = &p.functions[f];
    let mut out: Vec<&str> = f.params.iter().map(|p| &**p).collect();
    for s in &f.body {
        declared_in(s, p, annex_b, dedup, &mut out);
    }
    out
}

/// What statement `s` declares, the statements in it too, added to `out`.
fn declared_in<'a>(s: &'a Stmt, p: &'a Program, annex_b: bool, dedup: bool, out: &mut Vec<&'a str>) {
    let add = |n: &'a str, out: &mut Vec<&'a str>| {
        if !dedup || !out.contains(&n) {
            out.push(n)
        }
    };
    match &s.kind {
        StmtKind::Var(ds)
        | StmtKind::Lexical(_, ds)
        | StmtKind::For { init: Some(ForInit::Var(ds) | ForInit::Lexical(_, ds)), .. } => {
            ds.iter().filter(|(n, _)| !n.is_empty()).for_each(|(n, _)| add(n, out))
        }
        StmtKind::ForOf { kind: 1..=3, pattern: Some(pat), .. } => {
            let mut ns = Vec::new();
            pat.names(&mut ns);
            for n in ns {
                if !dedup || !out.iter().any(|o| *o == &*n) {
                    // (The names live in the tree: find this one's.)
                    if let Some(n) = pattern_name(pat, &n) {
                        out.push(n);
                    }
                }
            }
        }
        StmtKind::Function(i) => {
            let f = &p.functions[*i];
            if let Some(b) = &f.binding {
                add(b, out);
            }
            if f.binding.is_none() || annex_b && f.annex_b {
                add(f.annex_var.as_deref().or(f.name.as_deref()).unwrap(), out)
            }
        }
        StmtKind::ForIn { var, fresh, name, .. } if *var || *fresh => add(name, out),
        StmtKind::ForOf { kind: 1..=3, target: Expr { kind: ExprKind::Ident(name), .. }, .. } => add(name, out),
        StmtKind::Try(_, Some((name, _)), _) if p.lexicals.contains_key(name) => add(name, out),
        _ => {}
    }
    match &s.kind {
        StmtKind::If(_, a, b) => {
            declared_in(a, p, annex_b, dedup, out);
            if let Some(b) = b {
                declared_in(b, p, annex_b, dedup, out);
            }
        }
        // (Its object's variable: `Function::hidden`.)
        StmtKind::With(_, _, body) => declared_in(body, p, annex_b, dedup, out),
        StmtKind::For { body, .. }
        | StmtKind::ForIn { body, .. }
        | StmtKind::ForOf { body, .. }
        | StmtKind::While(_, body)
        | StmtKind::DoWhile(body, _)
        | StmtKind::Labeled(_, body) => declared_in(body, p, annex_b, dedup, out),
        StmtKind::Block(b) => b.iter().for_each(|s| declared_in(s, p, annex_b, dedup, out)),
        StmtKind::Switch(_, cases) => {
            cases.iter().flat_map(|(_, b)| b).for_each(|s| declared_in(s, p, annex_b, dedup, out))
        }
        StmtKind::Try(b, c, f) => try_blocks(b, c, f).for_each(|s| declared_in(s, p, annex_b, dedup, out)),
        _ => {}
    }
}

/// Per loop of function `f` (not one in another), the block-scoped
/// variables declared in it (its head too; the parser's own, as a class's
/// home objects) that `f`'s nested functions use: each iteration's a
/// binding of its own, which the closures made in it keep.
fn captured_loop_lexicals<'a>(p: &'a Program<'_>, f: usize) -> Vec<(&'a Stmt<'a>, Vec<&'a str>)> {
    loop_lexicals(p, f, true)
}

/// [`captured_loop_lexicals`], or with `captured` false, all the loops'
/// block-scoped variables.
fn loop_lexicals<'a>(p: &'a Program<'_>, f: usize, captured: bool) -> Vec<(&'a Stmt<'a>, Vec<&'a str>)> {
    fn stmt<'a>(s: &'a Stmt<'a>, p: &'a Program, f: usize, out: &mut Vec<(&'a Stmt<'a>, Vec<&'a str>)>) {
        match &s.kind {
            StmtKind::For { .. }
            | StmtKind::ForIn { .. }
            | StmtKind::ForOf { .. }
            | StmtKind::While(..)
            | StmtKind::DoWhile(..) => {
                let mut ns = Vec::new();
                declared_in(s, p, false, true, &mut ns);
                ns.retain(|n| p.lexicals.contains_key(*n));
                let hidden = p.functions[f].hidden.iter().filter(|n| p.loop_hidden.get(*n).map(|l| l.0) == Some(s.pos));
                for n in hidden.map(|n| &**n) {
                    if !ns.contains(&n) {
                        ns.push(n);
                    }
                }
                if !ns.is_empty() {
                    out.push((s, ns));
                }
            }
            StmtKind::If(_, a, b) => {
                stmt(a, p, f, out);
                if let Some(b) = b {
                    stmt(b, p, f, out);
                }
            }
            StmtKind::With(_, _, body) | StmtKind::Labeled(_, body) => stmt(body, p, f, out),
            StmtKind::Block(b) => b.iter().for_each(|s| stmt(s, p, f, out)),
            StmtKind::Switch(_, cases) => cases.iter().flat_map(|(_, b)| b).for_each(|s| stmt(s, p, f, out)),
            StmtKind::Try(b, c, t) => try_blocks(b, c, t).for_each(|s| stmt(s, p, f, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    p.functions[f].body.iter().for_each(|s| stmt(s, p, f, &mut out));
    if out.is_empty() || !captured {
        return out;
    }
    let mut used: HashSet<&str> = HashSet::default();
    for c in f + 1..p.functions.len() {
        let mut j = p.functions[c].parent;
        while let Some(k) = j {
            if k == f {
                used.extend(references(&p.functions[c]));
                break;
            }
            j = p.functions[k].parent;
        }
    }
    for (_, ns) in &mut out {
        ns.retain(|n| used.contains(n));
    }
    out.retain(|(_, ns)| !ns.is_empty());
    out
}

/// The loops in statement `s` (itself, if one), not those in other loops,
/// or with `nested` those too.
fn loops_in<'a>(s: &'a Stmt<'a>, nested: bool, out: &mut Vec<&'a Stmt<'a>>) {
    match &s.kind {
        StmtKind::For { body, .. }
        | StmtKind::ForIn { body, .. }
        | StmtKind::ForOf { body, .. }
        | StmtKind::While(_, body)
        | StmtKind::DoWhile(body, _) => {
            out.push(s);
            if nested {
                loops_in(body, nested, out);
            }
        }
        StmtKind::If(_, a, b) => {
            loops_in(a, nested, out);
            if let Some(b) = b {
                loops_in(b, nested, out);
            }
        }
        StmtKind::With(_, _, body) | StmtKind::Labeled(_, body) => loops_in(body, nested, out),
        StmtKind::Block(b) => b.iter().for_each(|s| loops_in(s, nested, out)),
        StmtKind::Switch(_, cases) => cases.iter().flat_map(|(_, b)| b).for_each(|s| loops_in(s, nested, out)),
        StmtKind::Try(b, c, t) => try_blocks(b, c, t).for_each(|s| loops_in(s, nested, out)),
        _ => {}
    }
}

/// The registers of loops' scope objects (see [`LoopBoxes`]), by how many
/// loops with one enclose the loop: no two of a depth are live at once.
const LOOP_BOXES: [&str; 32] = [
    "%loop^0", "%loop^1", "%loop^2", "%loop^3", "%loop^4", "%loop^5", "%loop^6", "%loop^7", "%loop^8", "%loop^9",
    "%loop^10", "%loop^11", "%loop^12", "%loop^13", "%loop^14", "%loop^15", "%loop^16", "%loop^17", "%loop^18",
    "%loop^19", "%loop^20", "%loop^21", "%loop^22", "%loop^23", "%loop^24", "%loop^25", "%loop^26", "%loop^27",
    "%loop^28", "%loop^29", "%loop^30", "%loop^31",
];

/// A loop's scope object: the register it is in, and its variables.
struct LoopBox<'a> {
    reg: &'static str,
    vars: Vec<&'a str>,
}

/// A function's loops whose block-scoped variables that nested functions
/// use are in a scope object, a new one for each iteration, where the
/// function has no register for each (see [`generate_from`]): by loop
/// (its statement's address), and each such variable's object's register.
/// The object is a box of several variables (see [`boxed_lexicals`]),
/// which closures capture as they would each variable. A loop's own
/// variables, not those of the loops in it, which have theirs: a block's
/// bindings are made once in an iteration of the nearest loop, so one
/// object for the iteration holds them all.
#[derive(Default)]
struct LoopBoxes<'a> {
    loops: HashMap<usize, LoopBox<'a>>,
    vars: HashMap<&'a str, &'static str>,
    /// How many registers they take.
    regs: usize,
}

impl<'a> LoopBoxes<'a> {
    /// The scope objects of loop `s` and of the loops in it, for `names`,
    /// the variables to place (those of a loop in it there, the others
    /// in its own); `depth` loops with one enclose it.
    fn add(&mut self, p: &'a Program<'_>, s: &'a Stmt<'a>, names: &[&'a str], depth: usize) -> R<()> {
        deep(s.pos)?;
        let (StmtKind::For { body, .. }
        | StmtKind::ForIn { body, .. }
        | StmtKind::ForOf { body, .. }
        | StmtKind::While(_, body)
        | StmtKind::DoWhile(body, _)) = &s.kind
        else {
            return Ok(());
        };
        // What each loop in it places: the variables declared there, and
        // the parser's own made there.
        let mut inner = Vec::new();
        loops_in(body, false, &mut inner);
        let mut parts: Vec<Vec<&str>> = Vec::new();
        let mut own: Vec<&str> = names.to_vec();
        for l in &inner {
            let mut declared = Vec::new();
            declared_in(l, p, false, true, &mut declared);
            let mut all = Vec::new();
            loops_in(l, true, &mut all);
            let hidden = |n: &str| p.loop_hidden.get(n).is_some_and(|h| all.iter().any(|l| l.pos == h.1));
            let part: Vec<&str> = own.iter().copied().filter(|n| declared.contains(n) || hidden(n)).collect();
            own.retain(|n| !part.contains(n));
            parts.push(part);
        }
        let below = if own.is_empty() {
            depth
        } else {
            let Some(&reg) = LOOP_BOXES.get(depth) else {
                return unsupported(s.pos, "loops nested this deep with this many variables used by closures");
            };
            self.regs = self.regs.max(depth + 1);
            self.vars.extend(own.iter().map(|&n| (n, reg)));
            self.loops.insert(s as *const Stmt as usize, LoopBox { reg, vars: own });
            depth + 1
        };
        for (l, part) in inner.into_iter().zip(parts) {
            if !part.is_empty() {
                self.add(p, l, &part, below)?;
            }
        }
        Ok(())
    }

    /// The loops among `nests` (see [`captured_loop_lexicals`]), largest
    /// first, taken out of them and given scope objects while `over`:
    /// called with the largest left's variables, how many have been
    /// placed, and the registers of the objects so far. One nested too
    /// deep for that is refused if `must`, else left as it is (its
    /// variables may fit in registers).
    fn take(
        &mut self,
        p: &'a Program<'_>,
        nests: &mut Vec<(&'a Stmt<'a>, Vec<&'a str>)>,
        must: bool,
        over: impl Fn(usize, usize, usize) -> bool,
    ) -> R<()> {
        while let Some(k) = (0..nests.len()).max_by_key(|&k| nests[k].1.len()) {
            if !over(nests[k].1.len(), self.vars.len(), self.regs) {
                break;
            }
            let (s, names) = nests.swap_remove(k);
            let mut own = LoopBoxes::default();
            match own.add(p, s, &names, 0) {
                Ok(()) => {
                    self.loops.extend(own.loops);
                    self.vars.extend(own.vars);
                    self.regs = self.regs.max(own.regs);
                }
                Err(e) if must => return Err(e),
                Err(_) => {}
            }
        }
        Ok(())
    }
}

/// Whether `name` in function `index` is a named function expression's
/// own name: the function's, or an enclosing one's, with no parameter or
/// `var` of that name in it or in the functions between. (The function by
/// the name found first, by names alone: compiling stores it is on.) In a
/// lazily compiled function, one of its wrapper's parameters may be (see
/// `Program::own_names`).
fn own_name_binding(p: &Program, index: usize, name: &str) -> bool {
    let named = |g: usize| {
        let f = &p.functions[g];
        f.binds_name && f.name.as_deref() == Some(name)
    };
    let mut g = index;
    let top = loop {
        if g == 0 {
            // (A direct `eval`'s code compiled for its site's bindings: one
            // of them may be, unless its own block-scoped one has the name.)
            if bound_name(p, name) && !p.lexicals.contains_key(name) {
                break None;
            }
            return false;
        }
        if named(g) {
            break Some(g);
        }
        match p.functions[g].parent {
            // `js::compile_lazy`'s wrapper, the upvalues its parameters.
            Some(0) if p.own_names.iter().any(|n| &**n == name) => break None,
            Some(q) => g = q,
            None => return false,
        }
    };
    // (A function's `arguments` object shadows the name too.)
    let shadows = |g: usize| {
        let f = &p.functions[g];
        f.params.iter().any(|p| &**p == name)
            || explicit_declarations(p, g).contains(&name)
            || name == "arguments" && !f.arrow && arguments_object(p, g)
    };
    let mut g = index;
    loop {
        let f = &p.functions[g];
        if Some(g) == top {
            return !shadows(g);
        }
        // (The wrapper's parameter, or the `eval`'s code's upvalue.)
        if top.is_none() && (g == 0 || f.parent == Some(0) && !bound_name(p, name)) {
            return true;
        }
        if shadows(g) {
            return false;
        }
        g = f.parent.unwrap();
    }
}

/// The name a named function expression `f` binds in its body, if it or a
/// function nested in it refers to it (shadowed or not: then the variable
/// is just unused), or calls `eval` directly, whose code may.
fn own_name<'a>(p: &'a Program<'_>, f: usize) -> Option<&'a str> {
    let func = &p.functions[f];
    let name = func.name.as_deref().filter(|_| func.binds_name)?;
    // (Shadowed by a parameter, a `var` or a function declaration of the
    // name, or the `arguments` object, which are the function's own
    // bindings: the name's is in an environment around them, ECMA-262
    // InstantiateOrdinaryFunctionExpression's funcEnv.)
    if explicit_declarations(p, f).contains(&name) || name == "arguments" && arguments_object(p, f) {
        return None;
    }
    // (Each function's references looked up its chain of functions, once
    // for the program: a scan of them all per function took 1.5 s of
    // CyberChef's 30 MB.)
    let used = p.names_used.get_or_init(|| {
        let mut used = vec![false; p.functions.len()];
        for g in 0..p.functions.len() {
            let mut refs = None;
            let mut q = g;
            loop {
                let func = &p.functions[q];
                if func.binds_name
                    && let Some(n) = func.name.as_deref()
                    && !used[q]
                    // (A direct `eval`'s code may refer to any name.)
                    && (p.functions[g].has_eval
                        || refs.get_or_insert_with(|| references(&p.functions[g])).contains(&n))
                {
                    used[q] = true;
                }
                match func.parent {
                    Some(up) => q = up,
                    None => break,
                }
            }
        }
        used
    });
    used[f].then_some(name)
}

/// Whether function `f`'s code may see its `arguments` and parameters
/// aliased (a mapped `arguments` object is slower): it stores a
/// parameter, or an element of `arguments` (or deletes or defines one),
/// or lets `arguments` go anywhere: to a variable, a call (`apply`'s too,
/// which may be any function's own), a return. Arrows in it too, whose
/// `arguments` is its. Every place a target is goes through
/// [`target_aliases`].
fn aliases_arguments(p: &Program, f: &Function) -> bool {
    let mut found = false;
    for_each_expr(&f.body, &mut |e| found |= alias_expr(e, p, f));
    found || stores_parameter(p, f)
}

fn is_arguments(e: &Expr) -> bool {
    matches!(&e.kind, ExprKind::Ident(n) if &**n == "arguments")
}

/// An assignment's (or a binding's) target, for [`target_aliases`].
#[derive(Clone, Copy)]
enum StoreTarget<'e, 'a> {
    /// A name bound or assigned.
    Name(&'e str),
    /// An expression assigned: a name, a member.
    Expr(&'e Expr<'a>),
    /// A pattern: its targets, defaults and computed keys.
    Pattern(&'e Pattern<'a>),
}

/// Whether storing to target `t` in function `f` (or an arrow in it) may
/// alias its `arguments` and parameters: a parameter's name, a member of
/// `arguments` (any key: an element, maybe), a pattern with one of those
/// at any depth; or an expression in the target that does
/// ([`alias_expr`]: a key, a default, a member's object).
fn target_aliases(t: StoreTarget, p: &Program, f: &Function) -> bool {
    let param = |n: &str| f.params.iter().any(|q| &**q == n);
    match t {
        StoreTarget::Name(n) => param(n),
        StoreTarget::Expr(e) => {
            let direct = match &e.kind {
                ExprKind::Ident(n) => param(n),
                ExprKind::Member(o, _) | ExprKind::Index(o, _) => is_arguments(o),
                // (A member of `arguments` in parentheses or a chain is
                // the parser's member still; anything else assigns no
                // binding, an error at run time.)
                _ => false,
            };
            direct || alias_expr(e, p, f)
        }
        StoreTarget::Pattern(pat) => match pat {
            Pattern::Name(n) => param(n),
            Pattern::Target(e) => target_aliases(StoreTarget::Expr(e), p, f),
            Pattern::Array(es, rest) => {
                es.iter().flatten().any(|(q, d)| {
                    target_aliases(StoreTarget::Pattern(q), p, f) || d.is_some_and(|d| alias_expr(d, p, f))
                }) || rest.as_ref().is_some_and(|r| target_aliases(StoreTarget::Pattern(r), p, f))
            }
            Pattern::Object(ps, rest) => {
                ps.iter().any(|(k, q, d)| {
                    matches!(k, PatKey::Computed(k) if alias_expr(k, p, f))
                        || target_aliases(StoreTarget::Pattern(q), p, f)
                        || d.is_some_and(|d| alias_expr(d, p, f))
                }) || rest.as_ref().is_some_and(|r| target_aliases(StoreTarget::Pattern(r), p, f))
            }
        },
    }
}

/// [`aliases_arguments`] of expression `e`: its targets through
/// [`target_aliases`], the rest read.
fn alias_expr(e: &Expr, p: &Program, f: &Function) -> bool {
    use ExprKind::*;
    let element = |t: &Expr| matches!(&t.kind, Index(o, _) | Member(o, _) if is_arguments(o));
    let sub = || {
        let mut sub = Vec::new();
        children(e, &mut sub);
        sub.into_iter().any(|x| alias_expr(x, p, f))
    };
    // (Every form named: a new one that stores must be seen here.)
    match &e.kind {
        // (`=`, compound `op=`, `||=`, `&&=`, `??=`; `++`, `--`.)
        Assign(_, t, v) | LogicalAssign(_, t, v) => target_aliases(StoreTarget::Expr(t), p, f) || alias_expr(v, p, f),
        Update(t, ..) => target_aliases(StoreTarget::Expr(t), p, f),
        Destructure(pat, v, _) => target_aliases(StoreTarget::Pattern(pat), p, f) || alias_expr(v, p, f),
        Unary(UnOp::Delete, t) if element(t) => true,
        Call(c, args)
            if args.first().is_some_and(is_arguments) && matches!(&c.kind, Member(_, m) if m.starts_with("define")) =>
        {
            true
        }
        // (Class bodies, whose computed keys aren't children: taken to
        // store.)
        Class(_) => true,
        // (Reading it, or its elements, aliases nothing.)
        Index(o, k) if is_arguments(o) => alias_expr(k, p, f),
        Member(o, _) if is_arguments(o) => false,
        Ident(n) => &**n == "arguments",
        Function(i) if p.functions[*i].arrow => {
            let mut found = false;
            for_each_expr(&p.functions[*i].body, &mut |e| found |= alias_expr(e, p, f));
            found || stores_parameter_in(p, &p.functions[*i].body, f)
        }
        // (Another function's code: a closure's stores are seen as
        // captures, `Gen::maps_arguments`.)
        Function(_) | Accessor(..) => false,
        Num(_) | Str(_) | Bool(_) | Null | This | Hole | TemplateObject(_) | RegExp(_) | Bound => false,
        Array(_) | Object(..) | Spread(_) | Template(..) | Await(_) | Yield(..) | SuperCall(..) | SuperMember(..)
        | Intrinsic(..) | Member(..) | Index(..) | Call(..) | New(..) | Unary(..) | Binary(..) | Logical(..)
        | Nullish(..) | Cond(..) | Chain(_) | Optional(_) | Comma(..) => sub(),
    }
}

/// Whether a statement of function `f` (not of one nested in it) stores
/// a parameter or an element of `arguments` as no expression does: a
/// `var` of its name with an initializer, a `for`-`in` or `for`-`of`
/// target (through [`target_aliases`]), or a function declaration in its
/// body by that name, which FunctionDeclarationInstantiation stores in
/// the parameter's binding (ECMA-262 10.2.11 steps 28 and 36: no
/// parameter expressions, so one environment). (One in a block isn't
/// Annex B's for a parameter's name, B.3.2.1.)
fn stores_parameter(p: &Program, f: &Function) -> bool {
    let mut fns = Vec::new();
    f.body.iter().for_each(|s| hoisted(s, &mut fns));
    fns.iter().any(|&i| p.functions[i].name.as_deref().is_some_and(|n| f.params.iter().any(|q| &**q == n)))
        || stores_parameter_in(p, &f.body, f)
}

/// [`stores_parameter`]'s statements of `body` (`f`'s, or an arrow's in
/// it), function declarations aside. Every statement form named.
fn stores_parameter_in(p: &Program, body: &[Stmt], f: &Function) -> bool {
    fn stmt(s: &Stmt, p: &Program, f: &Function) -> bool {
        let here = match &s.kind {
            StmtKind::Var(ds) | StmtKind::For { init: Some(ForInit::Var(ds)), .. } => {
                ds.iter().any(|(n, e)| e.is_some() && target_aliases(StoreTarget::Name(n), p, f))
            }
            // (A target other than a name is an assignment in the body:
            // `Parser::for_in_target`.)
            StmtKind::ForIn { fresh: false, name, .. } => target_aliases(StoreTarget::Name(name), p, f),
            StmtKind::ForOf { pattern: Some(pat), .. } => target_aliases(StoreTarget::Pattern(pat), p, f),
            StmtKind::ForOf { kind: 0 | 1, target, .. } => target_aliases(StoreTarget::Expr(target), p, f),
            _ => false,
        };
        here || match &s.kind {
            StmtKind::If(_, a, b) => stmt(a, p, f) || b.is_some_and(|b| stmt(b, p, f)),
            StmtKind::For { body, .. }
            | StmtKind::ForIn { body, .. }
            | StmtKind::ForOf { body, .. }
            | StmtKind::While(_, body)
            | StmtKind::DoWhile(body, _)
            | StmtKind::With(_, _, body)
            | StmtKind::Labeled(_, body) => stmt(body, p, f),
            StmtKind::Block(b) => b.iter().any(|s| stmt(s, p, f)),
            StmtKind::Switch(_, cases) => cases.iter().flat_map(|(_, b)| b).any(|s| stmt(s, p, f)),
            StmtKind::Try(b, c, fin) => try_blocks(b, c, fin).any(|s| stmt(s, p, f)),
            // (Their expressions are `alias_expr`'s.)
            StmtKind::Var(_)
            | StmtKind::Lexical(..)
            | StmtKind::Function(_)
            | StmtKind::Expr(_)
            | StmtKind::Return(_)
            | StmtKind::Break(_)
            | StmtKind::Continue(_)
            | StmtKind::Throw(_)
            | StmtKind::Empty => false,
        }
    }
    body.iter().any(|s| stmt(s, p, f))
}

/// Whether function `f`'s `arguments` object may be reachable once it
/// has returned: it lets the object go anywhere but to a read of its
/// `length` or `callee` (its own data properties), a read, store, update
/// or delete of an element (not a call of one, which gets it as `this`);
/// or an arrow in it reads `arguments`, or a direct `eval` in either may.
/// (Passing it to `apply` lets it go too: `apply` may be any function's
/// own, which keeps it.) Else its parameters a closure captured
/// can't be seen through it after the return (see `Vm::release_mapped`).
/// (A prototype's getter or setter for an element, which gets it as
/// `this`, is the runtime's to see: `Vm::call_getter`.)
fn arguments_escape(p: &Program, f: &Function) -> bool {
    fn is_args(e: &Expr) -> bool {
        matches!(&e.kind, ExprKind::Ident(n) if &**n == "arguments")
    }
    fn element_of_args<'a>(e: &'a Expr<'a>) -> Option<&'a Expr<'a>> {
        match &e.kind {
            ExprKind::Index(o, k) if is_args(o) => Some(k),
            _ => None,
        }
    }
    // (An arrow's, or one's in it: the enclosing function's.)
    fn arrow_reads(p: &Program, a: &Function) -> bool {
        let mut found = a.has_eval;
        for_each_expr(&a.body, &mut |e| found |= reads(e, p));
        found
    }
    fn reads(e: &Expr, p: &Program) -> bool {
        match &e.kind {
            ExprKind::Ident(n) => &**n == "arguments",
            ExprKind::Function(i) if p.functions[*i].arrow => arrow_reads(p, &p.functions[*i]),
            // (Patterns and class bodies aren't children: taken to.)
            ExprKind::Destructure(..) | ExprKind::Class(_) => true,
            _ => {
                let mut sub = Vec::new();
                children(e, &mut sub);
                sub.into_iter().any(|x| reads(x, p))
            }
        }
    }
    fn expr(e: &Expr, p: &Program) -> bool {
        use ExprKind::*;
        match &e.kind {
            Ident(n) => &**n == "arguments",
            Member(o, m) if is_args(o) => !matches!(&**m, "length" | "callee"),
            Index(o, k) if is_args(o) => expr(k, p),
            Assign(_, t, v) | LogicalAssign(_, t, v) if element_of_args(t).is_some() => {
                expr(element_of_args(t).unwrap(), p) || expr(v, p)
            }
            Update(t, ..) | Unary(UnOp::Delete, t) if element_of_args(t).is_some() => {
                expr(element_of_args(t).unwrap(), p)
            }
            // (A method of it, a tagged template's tag: `this` is it.)
            Call(c, _) | New(c, _) if matches!(&c.kind, Member(o, _) | Index(o, _) if is_args(o)) => true,
            Function(i) if p.functions[*i].arrow => arrow_reads(p, &p.functions[*i]),
            // (An optional chain may call a method of it: `arguments?.[0]()`.)
            Destructure(..) | Class(_) | Chain(_) | Optional(_) => reads(e, p),
            _ => {
                let mut sub = Vec::new();
                children(e, &mut sub);
                sub.into_iter().any(|x| expr(x, p))
            }
        }
    }
    let mut found = f.has_eval;
    for_each_expr(&f.body, &mut |e| found |= expr(e, p));
    found
}

/// The expressions directly in `e`.
fn children<'a>(e: &'a Expr<'a>, out: &mut Vec<&'a Expr<'a>>) {
    use ExprKind::*;
    match &e.kind {
        Array(es) | Template(_, es) | Intrinsic(_, es) | SuperCall(_, es) => out.extend(es.iter()),
        Object(ps, _) => {
            for (k, v) in ps {
                if let PropKey::Computed(k) = k {
                    out.push(k);
                }
                out.push(v);
            }
        }
        Member(o, _) | Unary(_, o) | Update(o, ..) | Spread(o) | Chain(o) | Optional(o) | Await(o) => out.push(o),
        Index(a, b)
        | Binary(_, a, b)
        | Logical(_, a, b)
        | Nullish(a, b)
        | Comma(a, b)
        | Assign(_, a, b)
        | LogicalAssign(_, a, b) => {
            out.push(a);
            out.push(b);
        }
        Call(c, args) | New(c, args) => {
            out.push(c);
            out.extend(args.iter());
        }
        Cond(a, b, c) => out.extend([*a, *b, *c]),
        SuperMember(_, k, t) => out.extend([*k, *t]),
        Yield(Some(x), _) => out.push(x),
        Destructure(_, v, _) => out.push(v),
        Class(c) => {
            out.extend(c.decorators.iter());
            out.extend(c.heritage.iter());
            c.members.iter().for_each(|m| out.extend(m.decorators.iter()));
        }
        _ => {}
    }
}

/// `f` on each expression statement's, condition's, … expression in
/// `body` (not nested functions').
fn for_each_expr<'a>(body: &'a [Stmt<'a>], f: &mut dyn FnMut(&'a Expr<'a>)) {
    fn stmt<'a>(s: &'a Stmt<'a>, f: &mut dyn FnMut(&'a Expr<'a>)) {
        match &s.kind {
            StmtKind::Var(ds) | StmtKind::Lexical(_, ds) => ds.iter().flat_map(|(_, e)| e).for_each(&mut *f),
            StmtKind::Expr(e) | StmtKind::Throw(e) => f(e),
            StmtKind::Return(e) => e.iter().for_each(&mut *f),
            StmtKind::If(c, a, b) => {
                f(c);
                stmt(a, f);
                b.iter().for_each(|b| stmt(b, f));
            }
            StmtKind::For { init, test, update, body } => {
                match init {
                    Some(ForInit::Var(ds) | ForInit::Lexical(_, ds)) => {
                        ds.iter().flat_map(|(_, e)| e).for_each(&mut *f)
                    }
                    Some(ForInit::Expr(e)) => f(e),
                    None => {}
                }
                test.iter().chain(update).copied().for_each(&mut *f);
                stmt(body, f);
            }
            StmtKind::ForIn { object, body, .. } => {
                f(object);
                stmt(body, f);
            }
            StmtKind::ForOf { target, iterable, body, .. } => {
                f(target);
                f(iterable);
                stmt(body, f);
            }
            StmtKind::While(c, body) | StmtKind::DoWhile(body, c) | StmtKind::With(c, _, body) => {
                f(c);
                stmt(body, f);
            }
            StmtKind::Block(b) => b.iter().for_each(|s| stmt(s, f)),
            StmtKind::Switch(d, cases) => {
                f(d);
                for (t, b) in cases {
                    t.iter().for_each(&mut *f);
                    b.iter().for_each(|s| stmt(s, f));
                }
            }
            StmtKind::Labeled(_, body) => stmt(body, f),
            StmtKind::Try(b, c, fin) => try_blocks(b, c, fin).for_each(|s| stmt(s, f)),
            _ => {}
        }
    }
    body.iter().for_each(|s| stmt(s, f));
}

/// Whether function `f` gets an `arguments` object: it reads `arguments`,
/// no parameter has that name, and it doesn't just pass them on (see
/// [`forwards_arguments`]).
fn arguments_object(p: &Program, f: usize) -> bool {
    let func = &p.functions[f];
    func.uses_arguments
        && func.parent.is_some()
        && !func.params.iter().any(|n| &**n == "arguments")
        && !forwards_arguments(p, f)
}

/// Whether function `f`'s `arguments` object would be mapped to its
/// parameters if aliasing could show (see `Gen::maps_arguments`): a
/// sloppy function's with simple parameters.
fn may_map_arguments(f: &Function) -> bool {
    !f.strict && !f.arrow && !f.params.is_empty() && simple_parameters(f)
}

/// Whether function `f`'s parameter list is simple (IsSimpleParameterList):
/// no default, rest parameter or pattern. An empty one is.
fn simple_parameters(f: &Function) -> bool {
    !f.rest && f.param_stmts == 0 && f.params.iter().all(|p| !p.starts_with('%'))
}

/// Whether function `f` reads `arguments` only to pass them on, as
/// `g.apply(x, arguments)` (a class's constructor calling its
/// `initialize`, in Prototype's style), and declares no variable of the
/// name: then it makes no `arguments` object, and those calls are
/// `CallApplyArguments`, which pass the frame's arguments themselves
/// (the JIT compiles them; it doesn't compile `CreateArguments`).
fn forwards_arguments(p: &Program, f: usize) -> bool {
    let func = &p.functions[f];
    let count = |forwarded| names(func, forwarded).iter().filter(|&&n| n == "arguments").count();
    func.uses_arguments
        && func.parent.is_some()
        // (Nor a generator's or an async function's: the frame that
        // resumes them is the runtime's, with no caller's arguments.)
        && !func.generator
        && !func.is_async
        && !explicit_declarations(p, f).contains(&"arguments")
        // (Nor if an arrow in it, or a direct `eval`'s code, reads them:
        // only its own reads are counted below.)
        && !func.hidden_arguments
        && count(false) > 0
        // (Nor mapped: `apply` may be any function's own, which keeps the
        // object, or writes its elements.)
        && !may_map_arguments(func)
        && count(true) == count(false)
}

/// The function declarations directly in a function's body (hoisted to
/// its start), in order. One nested in a block is Annex B's: its `var`
/// binding is assigned where the declaration is (see `Gen::stmt`).
fn hoisted(s: &Stmt, out: &mut Vec<usize>) {
    if let StmtKind::Function(i) = &s.kind {
        out.push(*i);
    }
}

/// [`hoisted`]'s, but those with a binding of their own (made by
/// `Gen::enter_scope`).
fn hoisted_vars(p: &Program, s: &Stmt, out: &mut Vec<usize>) {
    if let StmtKind::Function(i) = &s.kind
        && p.functions[*i].binding.is_none()
    {
        out.push(*i);
    }
}

/// The statements of a `try`'s blocks.
fn try_blocks<'a>(
    b: &'a [Stmt],
    c: &'a Option<(Name, Vec<Stmt>)>,
    f: &'a Option<Vec<Stmt>>,
) -> impl Iterator<Item = &'a Stmt<'a>> {
    b.iter().chain(c.iter().flat_map(|(_, c)| c)).chain(f.iter().flatten())
}

/// An int32 literal (`-0` is not one), or an int32 an expression of them
/// and integer operators makes (`(1 << 16) - 1`: folded, not computed at
/// each run, as PdfJS's `decrypt` did in its loop).
fn smi(e: &Expr) -> Option<i32> {
    let v = num_const(e)?;
    let i = v as i32;
    (i as f64 == v && !(v == 0.0 && v.is_sign_negative())).then_some(i)
}

/// The number `e` is, if it is made of number literals and arithmetic
/// operators alone (`2 ** 31 - 1`, `-0.5`, `1 << 20`), computed as the
/// operators compute it at run time: folded.
fn num_const(e: &Expr) -> Option<f64> {
    num_const_within(e, NUM_CONST_DEPTH)
}

/// How deep [`num_const`] looks. Every operator's operands are tried as
/// they are compiled: unbounded, `x + 1 + 1 + …` would take time square
/// in its length, and recurse past the stack before `deep` stops it.
const NUM_CONST_DEPTH: u32 = 32;

fn num_const_within(e: &Expr, depth: u32) -> Option<f64> {
    use crate::interp::to_int32;
    let depth = depth.checked_sub(1)?;
    match &e.kind {
        ExprKind::Num(v) => Some(*v),
        ExprKind::Unary(UnOp::Neg, x) => Some(-num_const_within(x, depth)?),
        ExprKind::Binary(op, l, r) => {
            let (a, b) = (num_const_within(l, depth)?, num_const_within(r, depth)?);
            let k = to_int32(b) as u32 & 31;
            Some(match op {
                BinOp::Add => a + b,
                BinOp::Sub => a - b,
                BinOp::Mul => a * b,
                BinOp::Div => a / b,
                BinOp::Mod => a % b,
                BinOp::Exp => crate::math::pow(a, b),
                BinOp::Shl => to_int32(a).wrapping_shl(k) as f64,
                BinOp::Sar => (to_int32(a) >> k) as f64,
                BinOp::Shr => ((to_int32(a) as u32) >> k) as f64,
                BinOp::BitAnd => (to_int32(a) & to_int32(b)) as f64,
                BinOp::BitOr => (to_int32(a) | to_int32(b)) as f64,
                BinOp::BitXor => (to_int32(a) ^ to_int32(b)) as f64,
                _ => return None,
            })
        }
        _ => None,
    }
}

/// Whether evaluating `e` may assign the variable `name`.
fn assigns(e: &Expr, name: &str) -> bool {
    use ExprKind::*;
    match &e.kind {
        Assign(_, t, v) | LogicalAssign(_, t, v) => {
            matches!(&t.kind, Ident(n) if &**n == name) || assigns(t, name) || assigns(v, name)
        }
        Update(t, ..) => matches!(&t.kind, Ident(n) if &**n == name) || assigns(t, name),
        Num(_) | Str(_) | Bool(_) | Null | Ident(_) | This | Function(_) | Accessor(..) | RegExp(..) | Hole
        | TemplateObject(_) => false,
        // (A direct `eval` may assign the bindings it sees.)
        Intrinsic("%eval_scope", es) => es.iter().any(|e| matches!(&e.kind, Ident(n) if &**n == name)),
        Array(es) | Template(_, es) | Intrinsic(_, es) | SuperCall(_, es) => es.iter().any(|e| assigns(e, name)),
        Class(c) => {
            c.decorators.iter().any(|e| assigns(e, name))
                || c.heritage.as_ref().is_some_and(|e| assigns(e, name))
                || c.members.iter().any(|m| {
                    m.decorators.iter().any(|e| assigns(e, name))
                        || matches!(&m.key, PropKey::Computed(k) if assigns(k, name))
                })
        }
        SuperMember(_, k, t) => assigns(k, name) || assigns(t, name),
        Bound => false,
        Yield(x, _) => x.is_some_and(|x| assigns(x, name)),
        Await(x) => assigns(x, name),
        Destructure(p, v, _) => {
            let mut ns = Vec::new();
            p.names(&mut ns);
            ns.iter().any(|n| &**n == name) || assigns(v, name) || pattern_assigns(p, name)
        }
        Object(ps, _) => {
            ps.iter().any(|(k, e)| matches!(k, PropKey::Computed(k) if assigns(k, name)) || assigns(e, name))
        }
        Member(o, _) | Spread(o) | Chain(o) | Optional(o) => assigns(o, name),
        Unary(_, x) => assigns(x, name),
        Index(a, b) | Binary(_, a, b) | Logical(_, a, b) | Nullish(a, b) | Comma(a, b) => {
            assigns(a, name) || assigns(b, name)
        }
        Call(f, args) | New(f, args) => assigns(f, name) || args.iter().any(|e| assigns(e, name)),
        Cond(a, b, c) => assigns(a, name) || assigns(b, name) || assigns(c, name),
    }
}

/// Whether `e`'s value is always a boolean.
fn is_boolean(e: &Expr) -> bool {
    use BinOp::*;
    match &e.kind {
        ExprKind::Bool(_) | ExprKind::Unary(UnOp::Not, _) => true,
        ExprKind::Binary(op, ..) => matches!(op, Lt | Gt | Le | Ge | Eq | Ne | StrictEq | StrictNe | In | Instanceof),
        _ => false,
    }
}

/// Whether `s` always ends in a `return` and has no `break` or `continue`
/// (so it can be compiled anywhere in the function).
fn returns(s: &Stmt) -> bool {
    fn jumps(s: &Stmt) -> bool {
        match &s.kind {
            StmtKind::Break(_) | StmtKind::Continue(_) => true,
            StmtKind::If(_, a, b) => jumps(a) || b.as_deref().is_some_and(jumps),
            StmtKind::For { body, .. }
            | StmtKind::ForIn { body, .. }
            | StmtKind::ForOf { body, .. }
            | StmtKind::While(_, body)
            | StmtKind::DoWhile(body, _)
            | StmtKind::With(_, _, body)
            | StmtKind::Labeled(_, body) => jumps(body),
            StmtKind::Block(b) => b.iter().any(jumps),
            StmtKind::Switch(_, cases) => cases.iter().flat_map(|(_, b)| b).any(jumps),
            StmtKind::Try(b, c, f) => try_blocks(b, c, f).any(jumps),
            _ => false,
        }
    }
    let last = match &s.kind {
        StmtKind::Block(b) => match b.last() {
            Some(l) => matches!(l.kind, StmtKind::Return(_)),
            None => false,
        },
        k => matches!(k, StmtKind::Return(_)),
    };
    last && !jumps(s)
}

/// A destructuring target evaluated before its value (see
/// `Gen::target_ref`): `o.name`'s object, `o[k]`'s object and key, or a
/// super property's three registers (see `Gen::super_ref`).
enum TargetRef {
    Named(u8, Name),
    Keyed(u8, u8),
    Super(u8),
    /// An identifier inside `with` statements: the register
    /// `Gen::with_ref` resolved it into.
    With(u8, Name),
    /// A global strict code stores to, checked: the registers
    /// `Gen::global_ref` resolved it into.
    Global(u8, Name),
    /// A global resolved before its RHS (`Op::ResolveGlobal`), stored via
    /// `Op::StaGlobalResolved`.
    GlobalResolved(u8, Name),
}

/// Where a name refers to.
enum Var {
    Reg(u8),
    /// A property of the scope object in this register.
    Scope(u8),
    /// A property of an enclosing function's scope object, that object
    /// this function's upvalue.
    ScopeUpvalue(u32),
    /// An enclosing function's variable: upvalue `k` of this one's.
    Upvalue(u32),
    /// A direct `eval`'s site's binding (`Program::eval_upvalues`), upvalue
    /// `k`: not initialized yet a ReferenceError, a constant's store a
    /// TypeError (as `intrinsics::binding_get` and `binding_set`).
    Bound(u32),
    /// As `Bound`, a binding in a box (a generator's block-scoped variable
    /// a nested function uses: see `boxed_lexicals`), upvalue `k` the box:
    /// the variable its property `bound_box_key`.
    BoundBox(u32),
    Global,
    Undefined,
    /// A module's imported binding (see `ast::Import`).
    Import,
}

/// Which outcome of a test falls through to the next instruction (the
/// other one jumps).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fall {
    True,
    False,
}

impl Fall {
    fn flip(self) -> Fall {
        match self {
            Fall::True => Fall::False,
            Fall::False => Fall::True,
        }
    }
}

/// A conditional jump that has a negation.
#[derive(Clone, Copy)]
enum Jmp {
    True,
    False,
    ToBooleanTrue,
    ToBooleanFalse,
}

impl Jmp {
    fn op(self) -> Op {
        match self {
            Jmp::True => Op::JumpIfTrue,
            Jmp::False => Op::JumpIfFalse,
            Jmp::ToBooleanTrue => Op::JumpIfToBooleanTrue,
            Jmp::ToBooleanFalse => Op::JumpIfToBooleanFalse,
        }
    }

    fn not(self) -> Jmp {
        match self {
            Jmp::True => Jmp::False,
            Jmp::False => Jmp::True,
            Jmp::ToBooleanTrue => Jmp::ToBooleanFalse,
            Jmp::ToBooleanFalse => Jmp::ToBooleanTrue,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct L(usize);

struct LabelInfo {
    label: Label,
    /// A jump to it has been emitted.
    used: bool,
    bound: bool,
    /// Bound before the jumps to it (a loop header).
    backward: bool,
}

/// A statement `break` or `continue` can leave.
struct Target {
    labels: Vec<Name>,
    brk: L,
    /// For loops.
    cont: Option<L>,
    /// A loop or a `switch`: an unlabeled `break` leaves it.
    breakable: bool,
    /// A `for (… of …)` loop: its `try` (see `TryCtx::close`).
    inner_try: Option<usize>,
}

/// A set of registers.
#[derive(Default, Clone, Copy)]
struct RegBits([u64; 4]);

impl RegBits {
    fn one(r: u8) -> RegBits {
        let mut s = RegBits::default();
        s.insert(r);
        s
    }
    fn insert(&mut self, r: u8) {
        self.0[r as usize / 64] |= 1 << (r % 64);
    }
    fn remove(&mut self, r: u8) {
        self.0[r as usize / 64] &= !(1 << (r % 64));
    }
    fn contains(&self, r: u8) -> bool {
        self.0[r as usize / 64] & 1 << (r % 64) != 0
    }
}

/// What the accumulator is known to hold, within a basic block.
#[derive(Default, Clone)]
struct Acc {
    /// Registers holding the same value.
    regs: RegBits,
    smi: Option<i32>,
}

struct Gen<'a> {
    p: &'a Program<'a>,
    decls: &'a [Decls<'a>],
    scopes: &'a Scopes<'a>,
    index: usize,
    f: &'a Function<'a>,
    asm: Assembler,
    labels: Vec<LabelInfo>,
    ics: Vec<Name>,
    /// The slots of `ics` that define properties (see `FunctionDef::defines`).
    defines: Vec<u32>,
    /// The optional chains being compiled: where each one's evaluation
    /// goes once a part of it is null or undefined.
    chains: Vec<L>,
    /// The names of the module's caches, each once (see [`Gen::ic`]).
    names: &'a std::cell::RefCell<HashSet<Name>>,
    closures: Vec<usize>,
    constants: Vec<Constant>,
    nregs: usize,
    locals: HashMap<&'a str, u8>,
    /// Shared inline-cache slots (see [`Gen::ic`]), by kind and name.
    shared_ics: HashMap<String, u32>,
    /// The indexes of `constants`, by string and by number's bits (a
    /// generated script may have tens of thousands).
    string_ids: HashMap<String, u32>,
    number_ids: HashMap<u64, u32>,
    /// The indexes of `closures`, by module function index.
    closure_ids: HashMap<usize, u32>,
    /// Variables in the scope object (see [`generate`]).
    overflow: &'a [&'a str],
    /// Every function's.
    overflows: &'a [Vec<&'a str>],
    /// Every function's variables in boxes (see [`boxed_lexicals`]).
    boxed: &'a [Vec<&'a str>],
    /// The function's loops with a scope object (see [`LoopBoxes`]).
    loop_boxes: &'a LoopBoxes<'a>,
    /// The next free temporary.
    temp: usize,
    acc: Acc,
    reachable: bool,
    targets: Vec<Target>,
    /// Active exceptional `finally` blocks being compiled: `(targets_depth, handler_pc)`.
    cleanup_frames: Vec<(usize, u32)>,
    /// Labels for the statement being compiled (`a: for …`).
    pending_labels: Vec<Name>,
    /// Statements compiled at the end of the function: the `then` branches
    /// of `if`s whose condition can only jump when true.
    deferred: Vec<(L, &'a Stmt<'a>)>,
    /// Exception handlers: (start, end, handler) bytecode offsets, inner
    /// ones first (see `FunctionDef::handlers`).
    handlers: Vec<(u32, u32, u32)>,
    /// See `FunctionDef::compound_keys`.
    compound_keys: Vec<(u32, u32)>,
    /// `try` blocks being compiled: none of their statements goes out of
    /// line, outside the handler's range.
    in_try: u32,
    /// The `try` statements being compiled, outermost first.
    trys: Vec<TryCtx<'a>>,
    /// The callees (by address) of the calls in tail position in the
    /// `return` statement being compiled, which are tail calls (see
    /// [`Gen::tail_position`]).
    tail: Vec<usize>,
    /// The variables holding the objects of the `with` statements
    /// enclosing the code being compiled, outermost first: names are
    /// looked up in them first (see [`Gen::with_lookup`]).
    withs: Vec<Name>,
    /// In [`Gen::with_lookup`]'s `found`: the object that has the name is
    /// a scope's (a direct `eval`'s or its function's), not a `with`'s.
    found_scope: bool,
    /// Compiling `eval`'s or `Function`'s code (see [`generate_lazy`]).
    eval: bool,
    /// The script's completion value (`eval`'s result): a register,
    /// in the script only.
    completion: Option<u8>,
    /// Per-declaration skip record (`intrinsics::annex_b_start`): a register,
    /// in a script or global eval whose functions in blocks set globals.
    annex_b_skipped: Option<u8>,
    /// Map from function index in `Program::functions` to its source-order
    /// declaration slot in `annex_b_skipped`.
    annex_b_slots: HashMap<usize, u32>,
    /// The statement that has cleared the completion value (so its own
    /// match arm doesn't again; nested ones do, each completing as
    /// `undefined` unless something in it says otherwise).
    cleared: *const Stmt<'a>,
    /// How many statements enclose the one being compiled: 1 for the
    /// function body's own.
    depth: u32,
    /// A `for (let …)` loop's captured variables, for [`Gen::looping`] to
    /// give each iteration its own.
    fresh: Vec<&'a str>,
    /// The scope object of the loop about to be compiled, for its code to
    /// make each iteration's, and those of its variables each takes over
    /// (a `for (let …)` head's).
    fresh_box: Option<(&'a LoopBox<'a>, Vec<&'a str>)>,
    /// Compiling the function's entry (see [`Gen::fresh_binding`]).
    entering: bool,
    /// Compiling its parameters' defaults (a direct `eval` there may not
    /// declare `arguments`).
    in_params: bool,
    /// It or an enclosing function holds parameters uninitialized (see
    /// [`Gen::param_tdz`]).
    param_tdz_near: bool,
}

/// A `try` being compiled: the bytecode ranges it covers (closed around
/// the copies of `finally` blocks that jumps out of it run), its
/// `finally` block, and how many jump targets enclose it.
struct TryCtx<'a> {
    start: u32,
    ranges: Vec<(u32, u32)>,
    finally: Option<&'a [Stmt<'a>]>,
    targets: usize,
    /// A `for (… of …)` loop's: the register of the iterator to close when
    /// a jump leaves it (its "finally").
    close: Option<u8>,
    /// A `for await` loop's: the close awaited, and the register of
    /// whether its iterator is a sync one.
    close_async: Option<u8>,
}

impl<'a> Gen<'a> {
    fn new(
        p: &'a Program<'a>,
        decls: &'a [Decls<'a>],
        overflow: &'a [&'a str],
        overflows: &'a [Vec<&'a str>],
        boxed: &'a [Vec<&'a str>],
        loop_boxes: &'a LoopBoxes<'a>,
        scopes: &'a Scopes<'a>,
        names: &'a std::cell::RefCell<HashSet<Name>>,
        index: usize,
        eval: bool,
    ) -> Self {
        let f = &p.functions[index];
        // (The script's `var`s are globals. A register past 255 wraps:
        // such a function is refused, see `Gen::function`.)
        let mut locals: HashMap<&str, u8> = decls[index]
            .iter()
            .enumerate()
            .filter(|(_, n)| !overflow.contains(n))
            .map(|(i, &n)| (n, (i + 1) as u8))
            .collect();
        // (Not a loop's scope object's: no register is the variable.)
        for &(n, with) in decls[index].shared.iter().filter(|s| !loop_boxes.vars.contains_key(s.0)) {
            locals.insert(n, locals[with]);
        }
        // (Past the registers of the variables: some of the scope object's
        // may be parameters, at the start.)
        // (A name may be declared twice, as a hidden variable and as what
        // binds it, a `catch`'s: its registers are counted, not the names.)
        let temp = 1 + decls[index].iter().rposition(|n| !overflow.contains(n)).map_or(0, |k| k + 1);
        Gen {
            p,
            decls,
            scopes,
            index,
            f,
            asm: Assembler::new(),
            labels: Vec::new(),
            ics: Vec::new(),
            defines: Vec::new(),
            chains: Vec::new(),
            names,
            closures: Vec::new(),
            constants: Vec::new(),
            // (Each variable's register, used or not: a closure's upvalue
            // may point to one the function itself never names, which the
            // call must still clear.)
            nregs: temp.max(1 + f.params.len()),
            locals,
            overflow,
            overflows,
            boxed,
            loop_boxes,
            shared_ics: HashMap::default(),
            string_ids: HashMap::default(),
            number_ids: HashMap::default(),
            closure_ids: HashMap::default(),
            temp,
            acc: Acc::default(),
            reachable: true,
            targets: Vec::new(),
            cleanup_frames: Vec::new(),
            pending_labels: Vec::new(),
            deferred: Vec::new(),
            handlers: Vec::new(),
            compound_keys: Vec::new(),
            in_try: 0,
            tail: Vec::new(),
            // (A direct `eval`'s function: its scope object first, as a
            // `with`'s, for the names the eval'd code may declare; those of
            // each enclosing one, where it is among the `with`s: see
            // `eval_scopes`. Its body's inside, from its body: see
            // `split_env`. Its own body's code pushes it at its start.)
            withs: {
                let mut w = f.withs.clone();
                let mut added = 0;
                for (k, scope, body) in eval_scopes(p, index) {
                    let at = (p.functions[k].withs.len() + added).min(w.len());
                    w.insert(at, scope.into());
                    if let Some(body) = body {
                        w.insert(at + 1, body.into());
                    }
                    added += 1 + usize::from(body.is_some());
                }
                if f.has_eval && index != 0 {
                    w.push(EVAL_SCOPE.into());
                }
                w
            },
            found_scope: false,
            eval,
            completion: None,
            annex_b_skipped: None,
            annex_b_slots: HashMap::default(),
            cleared: std::ptr::null(),
            depth: 0,
            fresh: Vec::new(),
            fresh_box: None,
            entering: false,
            in_params: false,
            param_tdz_near: {
                let mut j = Some(index);
                std::iter::from_fn(|| {
                    let k = j?;
                    j = p.functions[k].parent;
                    Some(k)
                })
                .any(|k| !p.functions[k].tdz_params.is_empty())
            },
            trys: Vec::new(),
        }
    }

    /// Before its parameters' statements: those of `tdz_params` held
    /// uninitialized (a hole) until their turn, a parameter's argument kept
    /// in a register meanwhile: `(name, parameter, register)` for each.
    fn hold_params(&mut self) -> R<Vec<(&'a str, usize, u8)>> {
        let f = self.f;
        let mut held = Vec::new();
        for (n, j) in &f.tdz_params {
            if f.params[*j] == *n {
                let r = self.alloc(f.pos)?;
                self.load_raw(n, f.pos)?;
                self.star(r);
                held.push((&**n, *j, r));
            }
            self.emit(Op::LdaHole, &[]);
            self.init_var(n, f.pos)?;
        }
        Ok(held)
    }

    /// The held parameters before parameter `upto` initialized to their
    /// arguments (those with no default, whose turn passed).
    fn release_params(&mut self, held: &mut Vec<(&'a str, usize, u8)>, upto: usize) -> R<()> {
        for &(n, _, r) in held.iter().filter(|&&(_, j, _)| j < upto) {
            self.ldar(r);
            self.init_var(n, self.f.pos)?;
        }
        held.retain(|&(_, j, _)| j >= upto);
        Ok(())
    }

    /// A held parameter's default (`if (p === void 0) p = e;`): its
    /// argument in `r`, the default evaluated with it still uninitialized.
    fn held_default(&mut self, n: &str, r: u8, e: &'a Expr, pos: Pos) -> R<()> {
        let (given, end) = (self.label(), self.label());
        self.ldar(r);
        self.emit(Op::TestUndefined, &[]);
        self.jump_if(Jmp::False, given);
        self.value(e)?;
        self.init_var(n, pos)?;
        self.jump(end);
        self.bind(given);
        self.ldar(r);
        self.init_var(n, pos)?;
        self.bind(end);
        Ok(())
    }

    fn function(mut self) -> R<FunctionDef> {
        if self.f.params.len() + 1 > LOCAL_REGS {
            return unsupported(self.f.pos, "more parameters than registers");
        }
        if self.temp > 256 {
            return unsupported(self.f.pos, VARIABLES_PAST_REGISTERS);
        }
        // `new.target` first (see `Op::LdaNewTarget`).
        if self.index == 0 && self.p.direct_eval {
            // (`%e1`, `%e2`, then the scopes around it, `%w0`, `%s1`…: see
            // `intrinsics::direct_eval`.)
            // (A script's `eval`'s `%e2`, the global object, not looked in,
            // still the declarations' of an `eval` in its code.)
            let f = self.f;
            let global: Name = "%e2".into();
            let global = self.p.eval_global.then_some(&global).filter(|g| !f.withs.contains(g));
            for e in f.withs.iter().chain(global) {
                let k = match &**e {
                    "%e1" => 1,
                    "%e2" => 2,
                    w => 3 + w[2..].parse::<i32>().unwrap_or(0),
                };
                let mark = self.temp;
                let t = self.alloc(self.f.pos)?;
                self.lda_smi(k);
                self.star(t);
                self.intrinsic("eval_env", t, 1);
                self.temp = mark;
                self.init_var(e, self.f.pos)?;
            }
        }
        // (In a register until the scope object is made, if it's one of
        // its variables: a generator's, or past the registers.)
        let mut new_target = None;
        if self.f.uses_new_target {
            let r = match self.resolve("%newtarget", self.f.pos)? {
                Var::Reg(r) => r,
                _ => {
                    let mark = self.temp;
                    let t = self.alloc(self.f.pos)?;
                    new_target = Some((t, mark));
                    t
                }
            };
            self.emit(Op::LdaNewTarget, &[]);
            self.star(r);
            // A class constructor called without `new` throws: the check
            // (which throws) only then, behind a test both tiers make
            // inline.
            if self.f.class_kind != 0 {
                let ok = self.label();
                self.emit(Op::TestUndefined, &[]);
                self.jump_if(Jmp::False, ok);
                self.intrinsic("class_call_check", r, 1);
                self.bind(ok);
            }
        }
        // A base class's fields, defined on `this` first.
        if self.f.class_kind == 2
            && let Some(v) = &self.f.fields
        {
            self.init_fields(v, 0, self.f.pos)?;
        }
        // The scope object, with each of its variables (`undefined`, in
        // order: one shape). (A generator's or an async function's too only
        // if it has some: one for each pending `async` call, cloison-fuzz's
        // C09.)
        let has_eval = self.f.has_eval && self.index != 0;
        if !self.overflow.is_empty() || has_eval {
            let env = self.locals[ENV];
            if self.f.module {
                // (A module's: its loader's, which other modules read.)
                self.ldar(self.locals[MODULE_ENV]);
            } else if has_eval {
                // (No prototype: no `toString` and such for names to find
                // in it.)
                let cap = self.overflow.len().min(crate::vm::MAX_INLINE_CAPACITY as usize) as i32;
                self.lda_smi(cap);
                self.star(env);
                self.intrinsic("null_object", env, 1);
            } else {
                let cap = self.overflow.len().min(crate::vm::MAX_INLINE_CAPACITY as usize) as u8;
                let ic = self.auto_ic(&format!("[]{}", cap));
                self.emit(Op::CreateObject, &[Arg::Count(cap), ic]);
            }
            self.star(env);
            // (Its body's, apart: see `split_env`.)
            let body_env = split_env(self.p, self.index).then(|| self.locals[BODY_ENV]);
            if let Some(b) = body_env {
                let cap = self.overflow.iter().filter(|n| in_body_env(self.p, self.index, n)).count();
                self.lda_smi(cap.min(crate::vm::MAX_INLINE_CAPACITY as usize) as i32);
                self.star(b);
                self.intrinsic("null_object", b, 1);
                self.star(b);
            }
            if has_eval {
                let withs = std::mem::take(&mut self.withs);
                self.ldar(env);
                let mut r = self.store_raw(EVAL_SCOPE, self.f.pos);
                if let (Some(b), true) = (body_env, r.is_ok()) {
                    self.ldar(b);
                    r = self.store_raw(EVAL_BODY, self.f.pos);
                }
                self.withs = withs;
                r?;
                // (Its `new.target`, which the `eval`'s code reads there:
                // see `Parser::new_expr`.)
                if self.f.uses_new_target && !self.f.arrow {
                    self.load_raw("%newtarget", self.f.pos)?;
                    self.scope_var(env, "%newtarget")?;
                }
            }
            for &n in self.overflow {
                // A parameter's value is in its register (the last's of
                // its name: see `Decls`).
                match self.f.params.iter().rposition(|p| &**p == n) {
                    Some(k) => self.ldar(k as u8 + 1),
                    None => self.emit(Op::LdaUndefined, &[]),
                }
                if has_eval {
                    let env = match body_env {
                        Some(b) if in_body_env(self.p, self.index, n) => b,
                        _ => env,
                    };
                    self.scope_var(env, n)?;
                } else {
                    self.named(Op::SetNamed, env, &self.env_key(n));
                }
            }
        }
        if let Some((t, mark)) = new_target {
            self.ldar(t);
            self.init_var("%newtarget", self.f.pos)?;
            self.temp = mark;
        }
        // Each boxed variable's first box (see `boxed_lexicals`).
        // (Not those of a loop's scope object, which the loop makes.)
        let boxed = self.boxed;
        for &n in boxed[self.index].iter().filter(|n| !self.loop_boxes.vars.contains_key(*n)) {
            let mark = self.temp;
            let t = self.alloc(self.f.pos)?;
            self.emit(Op::LdaUndefined, &[]);
            self.star(t);
            self.new_box(self.locals[n], t, n);
            self.temp = mark;
        }
        if arguments_object(self.p, self.index) {
            let f = self.f;
            let mapped = self.maps_arguments();
            let mark = self.temp;
            let t = match self.locals.get("arguments") {
                Some(&r) => r,
                None => self.alloc(self.f.pos)?,
            };
            self.emit(if mapped { Op::CreateMappedArguments } else { Op::CreateArguments }, &[Arg::Reg(t)]);
            // (With a direct `eval`, or in a generator or an async
            // function, mapped to the scope object's properties:
            // `[arguments, scope, names…]`, see
            // `intrinsics::map_arguments_to_scope`.)
            if mapped && self.scope_keeps_params() {
                let a = self.alloc(self.f.pos)?;
                self.mov(t, a);
                let e = self.alloc(self.f.pos)?;
                self.mov(self.locals[ENV], e);
                // (The names in one string, each ended by a NUL, which no
                // name has: three registers however many parameters. An
                // empty one for a parameter a later one of its name
                // shadows, which is not mapped: ECMA-262
                // CreateMappedArgumentsObject.)
                let mut names = String::new();
                for (j, p) in f.params.iter().enumerate() {
                    if !f.params[j + 1..].contains(p) {
                        names.push_str(&self.env_key(p));
                    }
                    names.push('\0');
                }
                let k = self.alloc(self.f.pos)?;
                self.string(&names);
                self.star(k);
                self.intrinsic("map_arguments_to_scope", a, 3);
            }
            if !self.locals.contains_key("arguments") {
                self.ldar(t);
                self.store_var("arguments", self.f.pos)?;
            }
            self.temp = mark;
        }
        if self.f.rest {
            let k = self.f.params.len() - 1;
            self.emit(Op::CreateRest, &[Arg::Count(k as u8)]);
            self.store_var(&self.f.params[k], self.f.pos)?;
        }
        if self.f.uses_this {
            self.ldar(0);
            self.store_var("%this", self.f.pos)?;
        }
        // (Not if a parameter or variable of the function has the name.)
        if let Some(n) = own_name(self.p, self.index)
            && !self.f.params.iter().any(|p| &**p == n)
            && !explicit_declarations(self.p, self.index).contains(&n)
            && self.locals.contains_key(n)
        {
            self.emit(Op::LdaCallee, &[]);
            self.star(self.locals[n]);
        } else if let Some(n) = own_name(self.p, self.index)
            && self.overflow.contains(&n)
            && !self.f.params.iter().any(|p| &**p == n)
            && !explicit_declarations(self.p, self.index).contains(&n)
        {
            self.emit(Op::LdaCallee, &[]);
            self.init_var(n, self.f.pos)?;
        }
        // (A new frame's: no upvalues of its registers to close yet.)
        self.entering = true;
        self.enter_scope(&self.f.body, self.f.pos)?;
        self.entering = false;
        let global_decl = self.index == 0
            && !self.f.module
            && !self.p.eval_locals
            && (!self.p.direct_eval || (self.p.eval_global && !self.f.strict));
        let configurable = u8::from(!self.p.script);
        let mut fns = Vec::new();
        self.f.body.iter().for_each(|s| hoisted_vars(self.p, s, &mut fns));
        if global_decl {
            // Keep only the last declaration of each top-level function name,
            // preserving the relative order of surviving declarations
            // (ECMA-262 §16.1.7 step 5.c / §19.2.1.3 step 5.c).
            let mut seen = HashSet::default();
            let mut dedup = Vec::new();
            for &i in fns.iter().rev() {
                let name = original(self.p.functions[i].name.as_deref().unwrap());
                if seen.insert(name) {
                    dedup.push(i);
                }
            }
            dedup.reverse();
            fns = dedup;
        }
        let plain_global_decls = if global_decl { declarations_with(self.p, 0, false) } else { Vec::new() };
        if self.index == 0 {
            // Capture per-declaration Annex B skip flags (computed during
            // declaration instantiation before lexical bindings are installed
            // on exotic globals, or from ordinary global state otherwise).
            let global_annex_b = !self.p.direct_eval || self.p.eval_global;
            let annex_b_fns: Vec<(usize, &str)> = if global_annex_b {
                self.p
                    .functions
                    .iter()
                    .enumerate()
                    .filter(|(_, f)| f.annex_b && f.parent == Some(0))
                    .map(|(i, f)| (i, original(f.name.as_deref().unwrap())))
                    .collect()
            } else {
                Vec::new()
            };
            if !annex_b_fns.is_empty() {
                for (slot, &(fn_idx, _)) in annex_b_fns.iter().enumerate() {
                    self.annex_b_slots.insert(fn_idx, slot as u32);
                }
                let decls_str = annex_b_fns.iter().map(|&(_, n)| n).collect::<Vec<_>>().join(" ");
                let r = self.alloc(self.f.pos)?;
                self.string(&decls_str);
                self.star(r);
                self.intrinsic("annex_b_start", r, 1);
                self.star(r);
                self.annex_b_skipped = Some(r);
            }
        }
        // (Sloppy direct `eval` code's in its caller's variable scope
        // itself, `%e2` or the global object, not the binding its chain
        // finds first, a catch parameter's by the name (EvalDeclaration-
        // Instantiation step 17: varEnv.SetMutableBinding, or
        // CreateGlobalFunctionBinding).)
        let var_env = self.index == 0 && self.p.direct_eval && !self.f.strict && !self.p.eval_locals;
        let mut global_fn_names: HashSet<&str> = HashSet::default();
        for i in fns {
            let name = self.p.functions[i].name.as_deref().unwrap();
            if global_decl {
                global_fn_names.insert(original(name));
                self.closure(i);
                self.global_flag(Op::CreateGlobalFunctionBinding, name, configurable);
            } else if var_env {
                let mark = self.temp;
                let env = self.alloc(self.f.pos)?;
                self.load_raw("%e2", self.f.pos)?;
                self.star(env);
                self.closure(i);
                self.named(Op::SetNamed, env, name);
                self.temp = mark;
            } else {
                self.closure(i);
                self.store_var(name, self.f.pos)?;
            }
        }
        let body = &self.f.body;
        if self.index == 0 {
            // CreateGlobalVarBinding (ES2026 §9.1.1.4.17) for declared
            // non-function global `var`s, emitted in declaration order AFTER
            // global function bindings.
            if global_decl {
                for name in &plain_global_decls {
                    if !self.p.lexicals.contains_key(*name) && !global_fn_names.contains(original(name)) {
                        self.global_flag(Op::CreateGlobalVarBinding, name, configurable);
                    }
                }
            }
            if self.eval {
                // `eval`'s result is the script's completion value: each
                // expression statement's value, as the spec's completion
                // records have it (see `Gen::completion`).
                let cv = self.alloc(self.f.pos)?;
                self.completion = Some(cv);
                self.emit(Op::LdaUndefined, &[]);
                self.star(cv);
                for s in body {
                    self.stmt(s)?;
                }
                self.ldar(cv);
                self.emit(Op::Return, &[]);
            } else {
                // The script's completion value (printed by `cloison`) is its
                // last expression statement's.
                match body.split_last() {
                    Some((Stmt { kind: StmtKind::Expr(e), .. }, rest)) => {
                        for s in rest {
                            self.stmt(s)?;
                        }
                        self.value(e)?;
                        self.emit(Op::Return, &[]);
                    }
                    _ => {
                        for s in body {
                            self.stmt(s)?;
                        }
                    }
                }
            }
        } else {
            // A generator starts once its parameters are set; an async
            // function before (what they throw rejects its promise).
            let start = if self.f.is_async && !self.f.generator { 0 } else { self.f.param_stmts };
            let mut held = Vec::new();
            for (k, s) in body.iter().enumerate() {
                if (self.f.generator || self.f.is_async) && k == start {
                    self.initial_yield()?;
                }
                // (Its parameters' defaults first: see `Gen::in_params`.)
                self.in_params = k < self.f.param_stmts;
                if self.in_params && !self.f.tdz_params.is_empty() {
                    if k == 0 {
                        held = self.hold_params()?;
                    }
                    // (A statement is its parameter's: the first ending past it.)
                    let j = self.f.param_ends.partition_point(|&end| end <= s.pos);
                    self.release_params(&mut held, j)?;
                    if let Some(&(n, _, r)) = held.iter().find(|&&(_, i, _)| i == j)
                        && let StmtKind::If(_, then, None) = &s.kind
                        && let StmtKind::Expr(Expr { kind: ExprKind::Assign(None, _, e), .. }) = &then.kind
                    {
                        held.retain(|&(_, i, _)| i != j);
                        self.held_default(n, r, e, s.pos)?;
                        continue;
                    }
                }
                if k == self.f.param_stmts && !held.is_empty() {
                    self.release_params(&mut held, usize::MAX)?;
                }
                // (The body's code looks in its own scope object first, if
                // apart: see `split_env`.)
                if k == self.f.param_stmts && split_env(self.p, self.index) {
                    let at = self.withs.iter().position(|w| &**w == EVAL_SCOPE).map_or(self.withs.len(), |k| k + 1);
                    self.withs.insert(at, EVAL_BODY.into());
                }
                self.stmt(s)?;
            }
            if !held.is_empty() {
                self.release_params(&mut held, usize::MAX)?;
            }
            if (self.f.generator || self.f.is_async) && body.len() <= start {
                self.initial_yield()?;
            }
            self.in_params = false;
        }
        self.emit(Op::LdaUndefined, &[]);
        self.derived_return(self.f.pos, true)?;
        self.emit(Op::Return, &[]);
        while !self.deferred.is_empty() {
            let (l, s) = self.deferred.remove(0);
            self.bind(l);
            // (A deferred `then` branch is nested in its `if`.)
            self.depth = 1;
            self.stmt(s)?;
            self.depth = 0;
        }
        if self.nregs > 256 {
            return unsupported(self.f.pos, "more than 256 registers");
        }
        let name = function_name(self.p, self.index);
        let upvalues = upvalue_sources(self.p, self.decls, self.scopes, self.index)?;
        let captures = !self.scopes.captured[self.index].is_empty();
        Ok(FunctionDef {
            name,
            strict: self.f.strict,
            simple_parameters: simple_parameters(self.f),
            nparams: self.f.params.len() as u32,
            nregs: self.nregs as u32,
            code: self.asm.finish(),
            ics: self.ics,
            defines: self.defines,
            closures: self.closures,
            constants: self.constants,
            handlers: self.handlers,
            compound_keys: self.compound_keys,
            upvalues,
            captures,
            // (A generator's or an async function's frame ends at each
            // `yield` or `await`, its `arguments` kept.)
            arguments_escape: self.index != 0
                && (self.f.generator || self.f.is_async || arguments_escape(self.p, self.f)),
            line: 0,
            col: 0,
            lazy: None,
            kind: function_kind(self.f),
            length: if self.index == 0 { 0 } else { self.f.length as u32 },
            text: None,
        })
    }

    // ---- Emission ----

    fn emit(&mut self, op: Op, args: &[Arg]) {
        if !self.reachable {
            return;
        }
        for a in args {
            if let Arg::Reg(r) = *a {
                self.nregs = self.nregs.max(r as usize + 1);
            }
        }
        // A call's argument window counts as used registers.
        if let [_, Arg::Reg(w), Arg::Count(c), ..] = args[..] {
            let extra = usize::from(matches!(op.plain(), Op::Call | Op::CallApplyArguments));
            self.nregs = self.nregs.max(w as usize + c as usize + extra);
        }
        self.asm.emit(op, args);
        match (op, args) {
            (Op::Ldar, &[Arg::Reg(r)]) => self.acc = Acc { regs: RegBits::one(r), smi: None },
            (Op::LdaSmi, &[Arg::Imm(k)]) => self.acc = Acc { regs: RegBits::default(), smi: Some(k) },
            (Op::Star, &[Arg::Reg(r)]) => self.acc.regs.insert(r),
            (Op::Mov, &[Arg::Reg(a), Arg::Reg(b)]) => {
                self.acc.regs.remove(b);
                if self.acc.regs.contains(a) {
                    self.acc.regs.insert(b);
                }
            }
            (Op::Jump | Op::Return | Op::Throw, _) => self.reachable = false,
            (
                Op::StaGlobal
                | Op::SetNamed
                | Op::SetKeyed
                | Op::JumpIfTrue
                | Op::JumpIfFalse
                | Op::JumpIfToBooleanTrue
                | Op::JumpIfToBooleanFalse
                | Op::JumpIfLess
                | Op::JumpIfLessSmi
                | Op::JumpIfLessEqual
                | Op::JumpIfGreater
                | Op::JumpIfGreaterEqual
                | Op::JumpIfLessEqualSmi
                | Op::JumpIfGreaterSmi
                | Op::JumpIfGreaterEqualSmi
                | Op::JumpIfStrictEqualSmi,
                _,
            ) => {}
            _ => self.acc = Acc::default(),
        }
    }

    fn ldar(&mut self, r: u8) {
        if !self.acc.regs.contains(r) {
            self.emit(Op::Ldar, &[Arg::Reg(r)]);
        }
    }

    fn star(&mut self, r: u8) {
        if !self.acc.regs.contains(r) {
            // `r` changes: the accumulator holds its new value.
            self.acc.regs.remove(r);
            self.emit(Op::Star, &[Arg::Reg(r)]);
        }
    }

    fn lda_smi(&mut self, k: i32) {
        if self.acc.smi != Some(k) {
            self.emit(Op::LdaSmi, &[Arg::Imm(k)]);
        }
    }

    fn mov(&mut self, from: u8, to: u8) {
        if from == to {
        } else if self.acc.regs.contains(from) {
            self.star(to);
        } else {
            self.emit(Op::Mov, &[Arg::Reg(from), Arg::Reg(to)]);
        }
    }

    /// An inline-cache slot for property `name`: one per instruction, but
    /// past [`SHARED_ICS`] slots instructions of the same `kind` (opcode,
    /// and what else their caches depend on) share one.
    fn ic(&mut self, kind: &str, name: &str) -> Arg {
        if self.ics.len() >= SHARED_ICS {
            let key = format!("{kind}\0{name}");
            if let Some(&k) = self.shared_ics.get(&key) {
                return Arg::Index(k);
            }
            self.shared_ics.insert(key, index(self.ics.len()));
        }
        let name = {
            let mut names = self.names.borrow_mut();
            match names.get(name) {
                Some(n) => n.clone(),
                None => {
                    let n: Name = name.into();
                    names.insert(n.clone());
                    n
                }
            }
        };
        self.ics.push(name);
        Arg::Index(index(self.ics.len() - 1))
    }

    /// The `GetKeyed` of `ro[acc]` that a read-modify-write's `SetKeyed`
    /// (`keyed_write`) stores back to: its offset.
    fn keyed_read(&mut self, ro: u8) -> u32 {
        let at = self.asm.offset() as u32;
        let ic = self.auto_ic("[]keyed");
        self.emit(Op::GetKeyed, &[Arg::Reg(ro), ic]);
        at
    }

    /// `ro[rk] = acc`, storing back what the `GetKeyed` at `read` read:
    /// an object key converted once for both (`FunctionDef::compound_keys`).
    fn keyed_write(&mut self, ro: u8, rk: u8, read: u32) {
        let at = self.asm.offset() as u32;
        let ic = self.auto_ic("[]keyed");
        self.emit(Op::SetKeyed, &[Arg::Reg(ro), Arg::Reg(rk), ic]);
        if self.reachable {
            self.compound_keys.push((read, at));
        }
    }

    /// A slot for an instruction with an implicit inline cache, of `kind`.
    fn auto_ic(&mut self, kind: &str) -> Arg {
        self.ic(kind, "[]")
    }

    fn global(&mut self, op: Op, name: &str) {
        // (The global scope's binding by its name as written: see
        // `global_lexical`.)
        let ic = self.ic(op.name(), original(name));
        self.emit(op, &[ic]);
    }

    fn global_flag(&mut self, op: Op, name: &str, flag: u8) {
        let ic = self.ic(op.name(), original(name));
        self.emit(op, &[ic, Arg::Count(flag)]);
    }

    fn global_reg(&mut self, op: Op, reg: u8, name: &str) {
        let ic = self.ic(op.name(), original(name));
        self.emit(op, &[Arg::Reg(reg), ic]);
    }

    /// The property of a scope object that is variable `name`: a renamed
    /// body `var`'s by its name (see `Program::body_vars`), a parameter
    /// whose name the body declares again by one of its own (see
    /// `Program::shadowed_params`).
    fn env_key<'n>(&self, name: &'n str) -> std::borrow::Cow<'n, str>
    where
        'a: 'n,
    {
        if let Some(n) = self.p.body_vars.get(name) {
            return std::borrow::Cow::Borrowed(n);
        }
        if !self.p.shadowed_params.is_empty() {
            let mut k = Some(self.index);
            while let Some(i) = k {
                if self.decls[i].contains(&name) {
                    // (Not in a scope object apart from its body's `var`
                    // of the name: see `split_env`.)
                    if self.p.shadowed_params.contains(&(i, name.into())) && !split_env(self.p, i) {
                        return std::borrow::Cow::Owned(format!("{name}%param"));
                    }
                    break;
                }
                k = self.p.functions[i].parent;
            }
        }
        std::borrow::Cow::Borrowed(name)
    }

    fn named(&mut self, op: Op, obj: u8, name: &str) {
        let ic = self.ic(op.name(), name);
        self.emit(op, &[Arg::Reg(obj), ic]);
    }

    /// `GetNamed`/`SetNamed` of property `name` of a member expression
    /// (`o.name`): a private name's (see `Parser::private_ref`) through
    /// the runtime, with its variable's symbol (in a direct `eval`'s code,
    /// its caller's found as its names are: see `parse::EVAL_PRIVATES`).
    fn member(&mut self, op: Op, obj: u8, name: &str) -> R<()> {
        if !name.starts_with('#') {
            self.named(op, obj, name);
            return Ok(());
        }
        let mark = self.temp;
        let pos = self.f.pos;
        let o = self.alloc(pos)?;
        let k = self.alloc(pos)?;
        if op == Op::SetNamed {
            let v = self.alloc(pos)?;
            self.star(v);
            self.mov(obj, o);
            self.value_inner(&Expr { kind: ExprKind::Ident(name.into()), pos })?;
            self.star(k);
            self.intrinsic("private_set", o, 3);
        } else {
            self.mov(obj, o);
            self.value_inner(&Expr { kind: ExprKind::Ident(name.into()), pos })?;
            self.star(k);
            self.intrinsic("private_get", o, 2);
        }
        self.temp = mark;
        Ok(())
    }

    /// `LdaConstant` of `c`, one slot per distinct constant.
    fn constant(&mut self, c: Constant) {
        let i = self.const_index(c);
        self.emit(Op::LdaConstant, &[Arg::Index(i)]);
    }

    /// `LdaConstant` of string `s`.
    fn string(&mut self, s: &str) {
        let i = self.const_str(s);
        self.emit(Op::LdaConstant, &[Arg::Index(i)]);
    }

    /// The index of string constant `s` (made only if new).
    fn const_str(&mut self, s: &str) -> u32 {
        if let Some(&i) = self.string_ids.get(s) {
            return i;
        }
        let i = index(self.constants.len());
        self.constants.push(Constant::String(s.to_string()));
        self.string_ids.insert(s.to_string(), i);
        i
    }

    /// The index of constant `c` (equal ones shared).
    fn const_index(&mut self, c: Constant) -> u32 {
        let d = match c {
            Constant::String(s) => return self.const_str(&s),
            Constant::Number(d) => d,
        };
        let i = index(self.constants.len());
        let i = *self.number_ids.entry(d.to_bits()).or_insert(i);
        if i as usize == self.constants.len() {
            self.constants.push(Constant::Number(d));
        }
        i
    }

    /// Whether `name` is looked up in `with` objects first: some enclose
    /// the code, and not its block-scoped binding's declaration.
    fn in_with(&self, name: &str) -> bool {
        if self.withs.is_empty() {
            return false;
        }
        let skip = self.with_skip(name);
        if internal_name(name) {
            return self.withs[skip.min(self.withs.len())..].iter().any(|w| !w.starts_with("%w"));
        }
        self.withs.len() > skip
    }

    /// The enclosing `with`s that don't shadow `name`: those outside its
    /// block-scoped binding's declaration (counting a direct `eval`'s
    /// function's scope object, see `Gen::new`).
    fn with_skip(&self, name: &str) -> usize {
        // (No more than there are: a name declared inside them all.)
        self.with_skip_raw(name).min(self.withs.len())
    }

    /// How many scope objects of the direct `eval`s of the functions
    /// enclosing function `i` (not its own) code of function `i` and those
    /// in it sees (as its `withs`, see `Gen::new`): the parameters' of
    /// each, and its body's if apart and `i` is made in its body.
    fn outer_eval_scopes(&self, i: usize) -> usize {
        eval_scopes(self.p, i).iter().map(|e| 1 + usize::from(e.2.is_some())).sum()
    }

    fn with_skip_raw(&self, name: &str) -> usize {
        let Some(l) = self.p.lexicals.get(name) else {
            // A function's own variable is closer than the `with`s around
            // the function: those inside it may shadow it. (From its
            // parameter list, its eval scope object too, the body's, where
            // its own variable is found as the body's: see `in_param_list`.)
            // (A function's inside a direct `eval`'s function, outside the
            // scope object too: the `eval`'s code declares none of its.)
            // (A parameter the body declares again, from the function's
            // own code, too: the body's `var` has its name in the scope
            // object, and an `eval` can't declare it, being a parameter's:
            // see `Program::shadowed_params`.)
            // (From the code of a function whose body's `var`s are apart,
            // see `split_env`, or of one in it: such a `var`, or a
            // parameter the body declares again, is outside both objects;
            // a parameter, between them: an `eval` of the body may declare
            // the name. From its parameter list, only the parameters'
            // object is around.)
            // (Past the scope objects of the `eval`s of the functions
            // enclosing the declaring one: see `eval_scopes`.)
            let (mut child, mut k) = (self.index, Some(self.index));
            while let Some(j) = k.filter(|&j| j != 0) {
                if self.decls[j].contains(&name) {
                    let f = &self.p.functions[j];
                    let outer = self.outer_eval_scopes(j);
                    if f.has_eval && split_env(self.p, j) {
                        let apart = (in_body_env(self.p, j, name)
                            || self.p.shadowed_params.contains(&(j, name.into())))
                            && (child == j || !in_param_list(self.p, child, j));
                        return f.withs.len() + outer + 1 + usize::from(apart);
                    }
                    let param = f.has_eval
                        && if child == j {
                            self.p.shadowed_params.contains(&(j, name.into()))
                        } else {
                            in_param_list(self.p, child, j)
                        };
                    return f.withs.len() + outer + usize::from(param);
                }
                (child, k) = (j, self.p.functions[j].parent);
            }
            // (A direct `eval`'s site's binding: where it is among the
            // scopes around the `eval`, its code's first `with`s.)
            return self.p.eval_upvalues.iter().find(|(n, ..)| &**n == name).map_or(0, |b| b.3);
        };
        // (The eval scope objects are outside the block-scoped bindings
        // declared in their function: its body's too, if apart.)
        let f = &self.p.functions[l.func];
        let own = if f.has_eval && l.func != 0 { 1 + usize::from(split_env(self.p, l.func)) } else { 0 };
        let inside = self.outer_eval_scopes(l.func) + own;
        l.withs + inside
    }

    /// Entering a scope of statements `stmts`: its block-scoped variables
    /// not initialized (each entry a new binding: the upvalues closures
    /// made of their registers closed first), its functions made.
    fn enter_scope(&mut self, stmts: &'a [Stmt<'a>], pos: Pos) -> R<()> {
        for s in stmts {
            if let StmtKind::Lexical(_, ds) = &s.kind {
                for (n, _) in ds.iter().filter(|(n, _)| !n.is_empty()) {
                    self.fresh_binding(n, true, pos)?;
                }
            }
        }
        for s in stmts {
            if let StmtKind::Function(i) = &s.kind
                && let Some(b) = &self.p.functions[*i].binding
            {
                self.fresh_binding(b, false, pos)?;
                self.closure(*i);
                self.init_var(b, pos)?;
            }
        }
        Ok(())
    }

    /// A new binding for block-scoped `n`: its register's upvalue closed,
    /// and (`hole`) the register not initialized.
    fn fresh_binding(&mut self, n: &str, hole: bool, pos: Pos) -> R<()> {
        // (In its loop's scope object, new at each iteration: the
        // binding is new with it.)
        if self.loop_boxes.vars.contains_key(n) {
            if hole {
                self.emit(Op::LdaHole, &[]);
                self.init_var(n, pos)?;
            }
            return Ok(());
        }
        if self.boxed[self.index].contains(&n) {
            return self.fresh_box(n, hole, pos);
        }
        match self.resolve(n, pos)? {
            Var::Reg(r) => {
                if !self.entering && self.scopes.captured[self.index].contains(&n) {
                    self.emit(Op::CloseUpvalue, &[Arg::Reg(r)]);
                }
                if hole {
                    self.emit(Op::LdaHole, &[]);
                    self.star(r);
                }
            }
            Var::Scope(_) if hole => {
                self.emit(Op::LdaHole, &[]);
                self.init_var(n, pos)?;
            }
            _ => {}
        }
        Ok(())
    }

    /// A new box for boxed variable `n` (see [`boxed_lexicals`]): its
    /// register's upvalue closed (closures so far keep the old box), and
    /// the variable `undefined` (`hole`) or its value so far.
    fn fresh_box(&mut self, n: &str, hole: bool, pos: Pos) -> R<()> {
        let r = self.locals[n];
        let mark = self.temp;
        let t = self.alloc(pos)?;
        if hole {
            self.emit(Op::LdaHole, &[]);
        } else {
            self.named(Op::GetNamed, r, n);
        }
        self.star(t);
        if !self.entering {
            self.emit(Op::CloseUpvalue, &[Arg::Reg(r)]);
        }
        self.new_box(r, t, n);
        self.temp = mark;
        Ok(())
    }

    /// A new scope object for loop `b` (see [`LoopBoxes`]): its register's
    /// upvalue closed (closures so far keep the old object), its
    /// variables not initialized, but `copy`, which keep their values
    /// (ECMA-262 CreatePerIterationEnvironment).
    fn fresh_loop_box(&mut self, b: &LoopBox<'a>, copy: &[&str], pos: Pos) -> R<()> {
        let r = self.locals[b.reg];
        let mark = self.temp;
        let t = self.alloc(pos)?;
        let cap = b.vars.len().min(crate::vm::MAX_INLINE_CAPACITY as usize) as u8;
        let ic = self.auto_ic(&format!("[]{cap}"));
        self.emit(Op::CreateObject, &[Arg::Count(cap), ic]);
        self.star(t);
        // (A store leaves the value in `acc`, for the next one.)
        let mut last = None;
        for &n in &b.vars {
            if copy.contains(&n) {
                self.named(Op::GetNamed, r, &self.env_key(n));
                last = None;
            } else {
                // (One never read before it is set: a function's, the
                // parser's own.)
                let op = match self.p.lexicals.get(n) {
                    Some(l) if l.hoisted => Op::LdaUndefined,
                    _ => Op::LdaHole,
                };
                if last != Some(op) {
                    self.emit(op, &[]);
                    last = Some(op);
                }
            }
            self.named(Op::SetNamed, t, &self.env_key(n));
        }
        self.emit(Op::CloseUpvalue, &[Arg::Reg(r)]);
        self.mov(t, r);
        self.temp = mark;
        Ok(())
    }

    /// The scope object of loop `s`, if it has one, made (its first).
    fn enter_loop(&mut self, s: &Stmt) -> R<Option<&'a LoopBox<'a>>> {
        let boxes = self.loop_boxes;
        let b = boxes.loops.get(&(s as *const Stmt as usize));
        if let Some(b) = b {
            self.fresh_loop_box(b, &[], s.pos)?;
        }
        Ok(b)
    }

    /// A box into register `r` whose variable `n` is register `v`'s value.
    fn new_box(&mut self, r: u8, v: u8, n: &str) {
        let ic = self.auto_ic("[]1");
        self.emit(Op::CreateObject, &[Arg::Count(1), ic]);
        self.star(r);
        self.ldar(v);
        self.named(Op::SetNamed, r, n);
    }

    /// Initialize variable `n` with the accumulator (no `with` object's).
    fn init_var(&mut self, n: &str, pos: Pos) -> R<()> {
        if global_lexical(self.p, n) {
            self.global(Op::InitGlobal, n);
            return Ok(());
        }
        let withs = std::mem::take(&mut self.withs);
        let r = self.store_raw(n, pos);
        self.withs = withs;
        r
    }

    /// Strict code's `delete` that failed (`acc` false) throws.
    /// `delete x`: a property or element (the key in `acc`), a global
    /// (its name in `acc`); a variable isn't deleted (false), and anything
    /// else is just evaluated (true).
    fn delete(&mut self, x: &Expr, pos: Pos) -> R<()> {
        use ExprKind::*;
        match &x.kind {
            Member(o, name) => {
                let mark = self.temp;
                let r = self.reg(o, &[])?;
                self.string(name);
                self.emit(Op::DeleteProperty, &[Arg::Reg(r)]);
                self.strict_delete_check(pos)?;
                self.temp = mark;
            }
            Index(o, k) => {
                let mark = self.temp;
                let r = self.reg(o, &[k])?;
                self.value(k)?;
                self.emit(Op::DeleteProperty, &[Arg::Reg(r)]);
                self.strict_delete_check(pos)?;
                self.temp = mark;
            }
            // `delete super.x`: a ReferenceError (13.5.1.2), once `this`
            // (which may not be bound yet) and the key's expression are
            // evaluated (13.3.7.1), the key not made a property key.
            SuperMember(_, k, this) => {
                let mark = self.temp;
                let t = self.alloc(pos)?;
                self.into(this, t)?;
                self.effect(k)?;
                self.intrinsic("throw_super_delete", t, 0);
                self.temp = mark;
            }
            Ident(n) if self.in_with(n) => self.with_delete(n, x.pos)?,
            Ident(n) => match self.resolve(n, x.pos)? {
                Var::Global => {
                    self.string(original(n));
                    self.emit(Op::DeleteGlobal, &[]);
                }
                _ => self.emit(Op::LdaFalse, &[]),
            },
            // `delete a?.b`: true if the chain ends early.
            Chain(c) => {
                let (nil, end) = (self.label(), self.label());
                self.chains.push(nil);
                let r = self.delete(c, pos);
                self.chains.pop();
                r?;
                self.jump(end);
                self.bind(nil);
                self.emit(Op::LdaTrue, &[]);
                self.bind(end);
            }
            _ => {
                self.effect(x)?;
                self.emit(Op::LdaTrue, &[]);
            }
        }
        Ok(())
    }

    /// Call the function in variable `v` (a class's fields' function: see
    /// `Class::fields`) with register `this` as `this`.
    fn init_fields(&mut self, v: &str, this: u8, pos: Pos) -> R<()> {
        let mark = self.temp;
        let f = self.alloc(pos)?;
        self.load_super_var(v, EVAL_FIELDS_BINDING, pos)?;
        self.star(f);
        let t = self.alloc(pos)?;
        self.mov(this, t);
        let ic = self.auto_ic(Op::Call.name());
        self.emit(Op::Call, &[Arg::Reg(f), Arg::Reg(t), Arg::Count(0), ic]);
        self.temp = mark;
        Ok(())
    }

    /// In an optional chain, the value in `acc` (kept) ending it if null
    /// or undefined.
    fn chain_check(&mut self, pos: Pos) -> R<()> {
        let mark = self.temp;
        let t = self.alloc(pos)?;
        self.star(t);
        self.emit(Op::TestNullish, &[]);
        let nil = *self.chains.last().expect("an optional part outside a chain");
        self.jump_if(Jmp::True, nil);
        self.ldar(t);
        self.temp = mark;
        Ok(())
    }

    /// `o`'s value into register `r`; in a callee's `(o?.m)`, `o` the
    /// part of the chain ending at `nil`.
    fn chain_into(&mut self, o: &Expr, r: u8, nil: Option<L>) -> R<()> {
        let Some(nil) = nil else {
            return self.into(o, r);
        };
        self.chains.push(nil);
        let res = self.into(o, r);
        self.chains.pop();
        res
    }

    /// After a callee's `(o?.m)`, the method in `acc`, or if its chain
    /// ended early (at `nil`), `undefined` in `acc` and in register `this`.
    fn chain_end(&mut self, nil: L, this: u8) {
        let end = self.label();
        self.jump(end);
        self.bind(nil);
        self.emit(Op::LdaUndefined, &[]);
        self.star(this);
        self.bind(end);
    }

    /// `t &&= v` (`kind` 0), `t ||= v` (1) or `t ??= v` (2): `v` assigned
    /// unless `t`'s value decides the result, which is then that value.
    fn logical_assign(&mut self, kind: u8, t: &Expr, v: &Expr, pos: Pos) -> R<()> {
        let mark = self.temp;
        let end = self.label();
        // (The target's value in `acc`.)
        let decide = |g: &mut Self| -> R<()> {
            match kind {
                0 => g.jump_if(Jmp::ToBooleanFalse, end),
                1 => g.jump_if(Jmp::ToBooleanTrue, end),
                _ => {
                    let old = g.alloc(pos)?;
                    g.star(old);
                    g.emit(Op::TestNullish, &[]);
                    let set = g.label();
                    g.jump_if(Jmp::True, set);
                    g.ldar(old);
                    g.jump(end);
                    g.bind(set);
                }
            }
            Ok(())
        };
        match &t.kind {
            ExprKind::Member(o, name) => {
                let ro = self.reg(o, &[v])?;
                self.member(Op::GetNamed, ro, name)?;
                decide(self)?;
                self.value(v)?;
                self.member(Op::SetNamed, ro, name)?;
            }
            ExprKind::Index(o, k) => {
                let ro = self.reg(o, &[k, v])?;
                let rk = self.reg(k, &[v])?;
                self.ldar(rk);
                let read = self.keyed_read(ro);
                decide(self)?;
                self.value(v)?;
                self.keyed_write(ro, rk, read);
            }
            // (The key evaluated and converted once.)
            ExprKind::SuperMember(..) => {
                let h = self.super_ref(t, pos)?;
                self.super_ref_get(h);
                decide(self)?;
                self.value(v)?;
                self.super_store(h, pos)?;
            }
            _ => {
                self.value(t)?;
                decide(self)?;
                self.assign(None, t, v, pos)?;
            }
        }
        self.bind(end);
        self.temp = mark;
        Ok(())
    }

    fn strict_delete_check(&mut self, pos: Pos) -> R<()> {
        if !self.f.strict {
            return Ok(());
        }
        let ok = self.label();
        self.jump_if(Jmp::True, ok);
        let mark = self.temp;
        let t = self.alloc(pos)?;
        self.intrinsic("throw_delete", t, 0);
        self.temp = mark;
        self.bind(ok);
        self.emit(Op::LdaTrue, &[]);
        Ok(())
    }

    /// `acc` = intrinsic `name` of registers `first..first + n` (see
    /// `crate::intrinsics`).
    /// `v`, the value of a property whose key is in register `k`: an
    /// anonymous function or class named after the key once made
    /// (ECMA-262 NamedEvaluation, as 13.2.5.5 PropertyDefinitionEvaluation
    /// and 15.7.10 ClassFieldDefinitionEvaluation use it); in `acc`.
    fn named_value(&mut self, v: &Expr, k: u8) -> R<()> {
        match &v.kind {
            ExprKind::Function(f) if self.p.functions[*f].name.is_none() => {
                let mark = self.temp;
                let r = self.alloc(v.pos)?;
                self.closure(*f);
                self.star(r);
                self.name_function(r, k, v.pos)?;
                self.ldar(r);
                self.temp = mark;
            }
            ExprKind::Class(c) if self.p.functions[c.constructor].name.is_none() => self.class(c, Some(k), v.pos)?,
            _ => self.value(v)?,
        }
        Ok(())
    }

    /// Function `f` named after the property key in register `k`.
    fn name_function(&mut self, f: u8, k: u8, pos: Pos) -> R<()> {
        let mark = self.temp;
        let t = self.alloc(pos)?;
        self.mov(f, t);
        let kr = self.alloc(pos)?;
        self.mov(k, kr);
        self.intrinsic("name_function", t, 2);
        self.temp = mark;
        Ok(())
    }

    fn intrinsic(&mut self, name: &str, first: u8, n: u8) {
        let id = crate::intrinsics::id(name);
        self.emit(Op::Intrinsic, &[Arg::Count(id), Arg::Reg(first), Arg::Count(n)]);
    }

    fn closure(&mut self, f: usize) {
        let i = index(self.closures.len());
        let i = *self.closure_ids.entry(f).or_insert(i);
        if i as usize == self.closures.len() {
            self.closures.push(f);
        }
        self.emit(Op::CreateClosure, &[Arg::Index(i)]);
    }

    /// The accumulator stored to variable `name` of scope object `env`, a
    /// direct `eval`'s function's: its own bindings can't be deleted from
    /// an `eval` in it (those an `eval` declares can).
    fn scope_var(&mut self, env: u8, name: &str) -> R<()> {
        let name = self.env_key(name);
        let (m, pos) = (self.temp, self.f.pos);
        let a = self.alloc(pos)?;
        let k = self.alloc(pos)?;
        let v = self.alloc(pos)?;
        self.star(v);
        self.mov(env, a);
        self.string(&name);
        self.star(k);
        self.intrinsic("scope_var", a, 3);
        self.temp = m;
        Ok(())
    }

    fn alloc(&mut self, pos: Pos) -> R<u8> {
        if self.temp > 255 {
            return unsupported(pos, EXPRESSION_PAST_REGISTERS);
        }
        self.temp += 1;
        self.nregs = self.nregs.max(self.temp);
        Ok((self.temp - 1) as u8)
    }

    // ---- Labels and jumps ----

    fn label(&mut self) -> L {
        let label = self.asm.label();
        self.labels.push(LabelInfo { label, used: false, bound: false, backward: false });
        L(self.labels.len() - 1)
    }

    /// A label to bind before the jumps to it.
    fn loop_label(&mut self) -> L {
        let l = self.label();
        self.labels[l.0].backward = true;
        l
    }

    fn bind(&mut self, l: L) {
        let info = &mut self.labels[l.0];
        info.bound = true;
        self.asm.bind(info.label);
        if info.used || info.backward {
            self.reachable = true;
            self.acc = Acc::default();
        }
    }

    /// `l` as a jump's operand.
    fn target(&mut self, l: L) -> Arg {
        let info = &mut self.labels[l.0];
        info.used |= self.reachable;
        Arg::Label(info.label)
    }

    fn jump(&mut self, l: L) {
        let t = self.target(l);
        self.emit(Op::Jump, &[t]);
    }

    /// A conditional jump; backwards, as its negation over a `JumpLoop`.
    fn jump_if(&mut self, c: Jmp, l: L) {
        if self.labels[l.0].bound {
            let skip = self.label();
            self.jump_if(c.not(), skip);
            self.jump(l);
            self.bind(skip);
        } else {
            let t = self.target(l);
            self.emit(c.op(), &[t]);
        }
    }

    // ---- try / catch / finally ----

    /// `try block catch (name) body finally f`. The block (and the catch
    /// clause, if there is a `finally`) is covered by handler ranges; an
    /// exception there lands in the handler with its value in `acc`. A
    /// `finally` block runs on every way out: after the statement
    /// completes, in the exception handler (which then throws again), and
    /// copied before each `return`, `break` or `continue` leaving it (see
    /// [`Gen::leave_trys`]).
    fn try_stmt(
        &mut self,
        block: &'a [Stmt],
        catch: &'a Option<(Name, Vec<Stmt>)>,
        finally: &'a Option<Vec<Stmt>>,
        pos: Pos,
    ) -> R<()> {
        let Some(f) = finally else {
            let (name, body) = catch.as_ref().expect("the parser requires `catch` or `finally`");
            return self.try_catch(block, name, body, pos);
        };
        let after = self.label();
        self.open_try(Some(f));
        self.in_try += 1;
        match catch {
            Some((name, body)) => self.try_catch(block, name, body, pos)?,
            None => {
                self.enter_scope(block, pos)?;
                for s in block {
                    self.stmt(s)?;
                }
            }
        }
        self.in_try -= 1;
        let ranges = self.close_try();
        if self.reachable {
            // (A `finally` block completing normally leaves the
            // statement's completion value as it was.)
            // (One leaving it abruptly, its own: `undefined` unless it says
            // otherwise.)
            let saved = match self.completion {
                Some(cv) => {
                    let r = self.alloc(pos)?;
                    self.mov(cv, r);
                    self.emit(Op::LdaUndefined, &[]);
                    self.star(cv);
                    Some((cv, r))
                }
                None => None,
            };
            self.enter_scope(f, pos)?;
            for s in f {
                self.stmt(s)?;
            }
            if let Some((cv, r)) = saved
                && self.reachable
            {
                self.mov(r, cv);
            }
            if self.reachable {
                self.jump(after);
            }
        }
        // The exception path: the `finally` block, then throw it again.
        let handler = self.label();
        self.labels[handler.0].used = true;
        self.reachable = false;
        self.bind(handler);
        let at = self.asm.offset() as u32;
        debug_assert!(at < crate::asm::FINALLY);
        self.handlers.extend(ranges.iter().map(|&(s, e)| (s, e, at | crate::asm::FINALLY)));
        let mark = self.temp;
        let r = self.alloc(pos)?;
        self.star(r);
        if let Some(cv) = self.completion {
            self.emit(Op::LdaUndefined, &[]);
            self.star(cv);
        }
        self.cleanup_frames.push((self.targets.len(), at));
        self.enter_scope(f, pos)?;
        for s in f {
            self.stmt(s)?;
        }
        self.cleanup_frames.pop();
        if self.reachable {
            self.ldar(r);
            self.emit(Op::Throw, &[]);
        }
        self.temp = mark;
        self.bind(after);
        Ok(())
    }

    /// `try block catch (name) body`: the block, then past the handler,
    /// which puts the exception in the catch parameter's own register.
    fn try_catch(&mut self, block: &'a [Stmt], name: &'a str, body: &'a [Stmt], pos: Pos) -> R<()> {
        self.open_try(None);
        self.in_try += 1;
        self.enter_scope(block, pos)?;
        for s in block {
            self.stmt(s)?;
        }
        self.in_try -= 1;
        let ranges = self.close_try();
        let after = self.label();
        if self.reachable {
            self.jump(after);
        }
        let handler = self.label();
        self.labels[handler.0].used = true;
        self.reachable = false;
        self.bind(handler);
        let at = self.asm.offset() as u32;
        self.handlers.extend(ranges.iter().map(|&(s, e)| (s, e, at)));
        if self.p.lexicals.contains_key(name) {
            // (A block-scoped binding of its own.)
            let mark = self.temp;
            let t = self.alloc(pos)?;
            self.star(t);
            self.fresh_binding(name, false, pos)?;
            self.ldar(t);
            self.init_var(name, pos)?;
            self.temp = mark;
            self.enter_scope(body, pos)?;
            for s in body {
                self.stmt(s)?;
            }
            self.bind(after);
            return Ok(());
        }
        let r = self.alloc(pos)?;
        self.star(r);
        let outer = self.locals.insert(name, r);
        self.enter_scope(body, pos)?;
        for s in body {
            self.stmt(s)?;
        }
        match outer {
            Some(o) => self.locals.insert(name, o),
            None => self.locals.remove(name),
        };
        self.bind(after);
        Ok(())
    }

    fn open_try(&mut self, finally: Option<&'a [Stmt]>) {
        self.trys.push(TryCtx {
            start: self.asm.offset() as u32,
            ranges: Vec::new(),
            finally,
            targets: self.targets.len(),
            close: None,
            close_async: None,
        });
    }

    /// The innermost `try`'s range ends here, for what follows until
    /// [`Self::resume_try`] to be outside it.
    fn pause_try(&mut self) {
        let end = self.asm.offset() as u32;
        let t = self.trys.last_mut().expect("a try");
        if end > t.start {
            t.ranges.push((t.start, end));
        }
    }

    /// The innermost `try`'s range goes on from here.
    fn resume_try(&mut self) {
        self.trys.last_mut().expect("a try").start = self.asm.offset() as u32;
    }

    /// The innermost `try`'s ranges, closed (empty ones dropped).
    fn close_try(&mut self) -> Vec<(u32, u32)> {
        let mut t = self.trys.pop().expect("a try");
        let end = self.asm.offset() as u32;
        if end > t.start {
            t.ranges.push((t.start, end));
        }
        t.ranges
    }

    /// Before a jump out of the `try` statements from `depth` on: from the
    /// innermost out, close each one's range and copy its `finally` block,
    /// compiled as outside it (still inside the ones further out, whose
    /// handlers cover it).
    fn leave_trys(&mut self, depth: usize) -> R<()> {
        for i in (depth..self.trys.len()).rev() {
            let end = self.asm.offset() as u32;
            let t = &mut self.trys[i];
            if end > t.start {
                t.ranges.push((t.start, end));
            }
            t.start = end;
            let (close, finally, close_async) = (t.close, t.finally, t.close_async);
            if let Some(r) = close {
                if let Some(sync) = close_async {
                    // (Compiled as outside the loop: the `await` may return.)
                    let inner = self.trys.split_off(i);
                    let r = self.async_close(r, sync);
                    self.trys.extend(inner);
                    r?;
                } else {
                    // (`IteratorOpen`'s state, two registers.)
                    self.intrinsic("iterator_close", r, 2);
                }
            }
            if let Some(f) = finally {
                // Compiled where the `try` is: a `break` or `continue` in it
                // sees the loops around the `try`, not those inside it that
                // the jump leaves.
                let targets = self.trys[i].targets;
                let inner = self.trys.split_off(i);
                let inner_targets = self.targets.split_off(targets);
                // (Its scope entered as in `try_stmt`: new bindings.)
                let r = match f.first() {
                    Some(s) => self.enter_scope(f, s.pos).and_then(|()| f.iter().try_for_each(|s| self.stmt(s))),
                    None => Ok(()),
                };
                self.targets.extend(inner_targets);
                self.trys.extend(inner);
                r?;
                if !self.reachable {
                    // (Nothing more to copy, but the `try`s further out
                    // still cover the code up to here: `reenter_trys`
                    // moves their starts past it.)
                    let end = self.asm.offset() as u32;
                    for t in &mut self.trys[depth..i] {
                        if end > t.start {
                            t.ranges.push((t.start, end));
                        }
                        t.start = end;
                    }
                    break;
                }
            }
        }
        Ok(())
    }

    /// A `for await` left early: its iterator `r`'s `return()` called
    /// (`sync` telling a sync one's) and what it gives awaited, which must
    /// be an object (nothing awaited without a `return()`).
    fn async_close(&mut self, r: u8, sync: u8) -> R<()> {
        let pos = self.f.pos;
        let mark = self.temp;
        let (t, s, hole) = (self.alloc(pos)?, self.alloc(pos)?, self.alloc(pos)?);
        let closed = self.label();
        self.emit(Op::LdaHole, &[]);
        self.star(hole);
        self.mov(r, t);
        self.mov(sync, s);
        self.intrinsic("async_iterator_close", t, 2);
        self.star(t);
        self.emit(Op::TestStrictEqual, &[Arg::Reg(hole)]);
        self.jump_if(Jmp::True, closed);
        self.ldar(t);
        self.yield_acc(pos)?;
        self.star(t);
        self.mov(r, hole);
        self.intrinsic("async_iterator_closed", t, 3);
        self.bind(closed);
        self.temp = mark;
        Ok(())
    }

    /// After that jump: the ranges reopen.
    fn reenter_trys(&mut self, depth: usize) {
        let at = self.asm.offset() as u32;
        for t in &mut self.trys[depth..] {
            t.start = at;
        }
    }

    /// A compare-and-jump (`JumpIfLessSmi k`, `JumpIfGreater r`, …): it
    /// has a loop form, but no negation.
    fn compare_jump(&mut self, op: Op, x: Arg, l: L) {
        let t = self.target(l);
        self.emit(op, &[x, t]);
    }

    // ---- Names ----

    fn resolve(&self, name: &str, pos: Pos) -> R<Var> {
        if !self.p.imports.is_empty() && self.p.imports.contains_key(name) {
            return Ok(Var::Import);
        }
        if let Some(&r) = self.locals.get(name) {
            // (A box's property: see `boxed_lexicals`.)
            if self.boxed[self.index].contains(&name) {
                return Ok(Var::Scope(r));
            }
            return Ok(Var::Reg(r));
        }
        // (Its loop's scope object's.)
        if let Some(b) = self.loop_boxes.vars.get(name) {
            return Ok(Var::Scope(self.locals[b]));
        }
        if self.overflow.contains(&name) {
            let env = if in_body_env(self.p, self.index, name) { BODY_ENV } else { ENV };
            return Ok(Var::Scope(self.locals[env]));
        }
        // An enclosing function's variable in its scope object, through
        // that object's register (an upvalue).
        let mut f = self.f.parent;
        // (The script's variables too, if a loop's scope object has some.)
        while let Some(k) = f.filter(|&k| k != 0 || !self.boxed[0].is_empty() || !self.overflows[0].is_empty()) {
            if self.decls[k].position(name).is_some() {
                // (In its scope object: see `generate`.)
                if self.overflows[k].contains(&name) {
                    let ups = &self.scopes.upvalues[self.index];
                    let body = in_body_env(self.p, k, name);
                    let outer = outer_name(depth(self.p, k), body);
                    let env = if body { BODY_ENV } else { ENV };
                    if let Some(u) = ups.iter().position(|&n| n == outer).or_else(|| ups.iter().position(|&n| n == env))
                    {
                        return Ok(Var::ScopeUpvalue(upvalue(u)));
                    }
                }
                // (In its box, the upvalue.)
                if self.boxed[k].contains(&name)
                    && let Some(u) = self.scopes.upvalues[self.index].iter().position(|&n| n == name)
                {
                    return Ok(Var::ScopeUpvalue(upvalue(u)));
                }
                break;
            }
            f = self.p.functions[k].parent;
        }
        if let Some(k) = self.scopes.upvalues[self.index].iter().position(|&n| n == name) {
            let k = upvalue(k);
            if let Some(kind) = bound_kind(self.p, name) {
                return Ok(if kind & EVAL_BOXED != 0 { Var::BoundBox(k) } else { Var::Bound(k) });
            }
            return Ok(Var::Upvalue(k));
        }
        let mut f = Some(self.index);
        while let Some(i) = f {
            if i == 0 {
                break;
            }
            let func = &self.p.functions[i];
            if func.binds_name && func.name.as_deref() == Some(name) && !self.decls[i].contains(&name) {
                return unsupported(pos, format!("`{name}`, a function expression's own name"));
            }
            if i != self.index && self.decls[i].contains(&name) {
                return unsupported(pos, format!("`{name}` captured from an enclosing function (closures)"));
            }
            f = self.p.functions[i].parent;
        }
        Ok(if name == "undefined" { Var::Undefined } else { Var::Global })
    }

    /// The register of a local variable, or of `this`.
    fn local(&self, e: &Expr) -> Option<u8> {
        match &e.kind {
            ExprKind::This if self.f.class_kind != 3 && !self.eval_this() => Some(0),
            // (In a `with`, a name may be the object's.)
            ExprKind::Ident(n)
                if !self.in_with(n) && !self.needs_check(n, e.pos) && !self.boxed[self.index].contains(&&**n) =>
            {
                self.locals.get(&**n).copied()
            }
            _ => None,
        }
    }

    // ---- `with` ----

    /// Inside `with` statements: for each of their objects, innermost
    /// first, `found(r)` where `r` holds the object, reached when the
    /// object has property `name`; then `other()` for the name's own
    /// binding. Every path ends at the returned label, to bind.
    fn with_lookup(
        &mut self,
        name: &str,
        pos: Pos,
        found: &mut dyn FnMut(&mut Self, u8) -> R<()>,
        other: &mut dyn FnMut(&mut Self) -> R<()>,
    ) -> R<L> {
        let end = self.label();
        let skip = self.with_skip(name);
        let withs = std::mem::take(&mut self.withs);
        let mark = self.temp;
        let k = self.alloc(pos)?;
        self.string(original(name));
        self.star(k);
        let r = self.alloc(pos)?;
        // (Not a `with` statement's object for a name of the front end's
        // own, which the program's objects can't have or see: only a
        // direct `eval`'s scopes.)
        let internal = internal_name(name);
        for (i, w) in withs.iter().enumerate().rev().filter(|&(i, w)| i >= skip && !(internal && w.starts_with("%w"))) {
            let next = self.label();
            self.value_inner(&Expr { kind: ExprKind::Ident(w.clone()), pos })?;
            self.star(r);
            // (A `with`'s object, unlike an `eval`'s scope, leaves out what
            // its `Symbol.unscopables` names: `[k, r]`.)
            if w.starts_with("%w") {
                self.intrinsic("with_has", k, 2);
            } else {
                self.emit(Op::TestIn, &[Arg::Reg(k)]);
            }
            self.jump_if(Jmp::False, next);
            // (The lookup continues in the enclosing `with`s only.)
            self.withs = withs[..i].to_vec();
            self.found_scope = !w.starts_with("%w");
            found(self, r)?;
            self.jump(end);
            self.bind(next);
        }
        self.withs = Vec::new();
        other(self)?;
        self.withs = withs;
        self.temp = mark;
        Ok(end)
    }

    /// Property `name` of the `with` object or scope object in `r`, into
    /// the accumulator: a scope object's binding not initialized yet (a
    /// parameter held by `Gen::hold_params`) a ReferenceError. A `with`
    /// object is asked again whether it has `name` (GetBindingValue,
    /// ES2025 9.1.1.2.6): if not any more, `undefined`, or in strict code
    /// a ReferenceError. The accumulator holds what `with_has` found (see
    /// it): `true` where the second question can't be seen in sloppy code,
    /// and is skipped.
    fn with_get(&mut self, r: u8, name: &str, pos: Pos) -> R<()> {
        if self.found_scope {
            self.named(Op::GetNamed, r, original(name));
            let k = self.const_str(original(name));
            self.emit(Op::CheckHole, &[Arg::Index(k)]);
            return Ok(());
        }
        let (gone, get, done) = (self.label(), self.label(), self.label());
        if !self.f.strict {
            self.jump_if(Jmp::True, get);
        }
        self.with_still_has(r, name, pos)?;
        self.jump_if(Jmp::False, gone);
        self.bind(get);
        self.named(Op::GetNamed, r, original(name));
        self.jump(done);
        self.bind(gone);
        if self.f.strict {
            let m = self.temp;
            let k = self.alloc(pos)?;
            self.string(original(name));
            self.star(k);
            self.intrinsic("throw_not_defined", k, 1);
            self.temp = m;
        } else {
            self.emit(Op::LdaUndefined, &[]);
        }
        self.bind(done);
        Ok(())
    }

    /// Whether the object in `r` still has property `name`, into the
    /// accumulator: an Object Environment Record's second HasProperty,
    /// before the Get or the Set (ES2025 9.1.1.2.5, 9.1.1.2.6), which a
    /// proxy's `has` trap sees.
    fn with_still_has(&mut self, r: u8, name: &str, pos: Pos) -> R<()> {
        let m = self.temp;
        let k = self.alloc(pos)?;
        self.string(original(name));
        self.star(k);
        self.ldar(r);
        self.emit(Op::TestIn, &[Arg::Reg(k)]);
        self.temp = m;
        Ok(())
    }

    /// Store the accumulator in property `name` of the object in `r`, in
    /// sloppy code (SetMutableBinding: whether it still has `name` asked
    /// first, then the Set whatever the answer), unless `found`, what
    /// `with_has` found, says nothing can see the question; the
    /// accumulator keeps the value. `found` is `None` where code ran since
    /// `with_has` (a right-hand side, a Get's getter, a conversion), which
    /// may have put a proxy on the chain: the chain is checked again then
    /// (`with_has_again`).
    fn with_set_sloppy(&mut self, r: u8, name: &str, found: Option<u8>, pos: Pos) -> R<()> {
        let m = self.temp;
        let v = self.alloc(pos)?;
        self.star(v);
        if let Some(found) = found {
            let set = self.label();
            self.ldar(found);
            self.jump_if(Jmp::True, set);
            self.with_still_has(r, name, pos)?;
            self.bind(set);
        } else {
            let k = self.alloc(pos)?;
            self.string(original(name));
            self.star(k);
            let o = self.alloc(pos)?;
            self.mov(r, o);
            self.intrinsic("with_has_again", k, 2);
        }
        self.ldar(v);
        self.named(Op::SetNamed, r, original(name));
        self.ldar(v);
        self.temp = m;
        Ok(())
    }

    /// In a direct `eval`'s code, `super()`'s result (in the accumulator,
    /// kept) bound as its caller's `this`, the binding `%this` it sees (a
    /// constant: see `Parser::super_expr`): a ReferenceError if already
    /// bound (ECMA-262 BindThisValue, step 2). Through the scope object's
    /// accessor (see `intrinsics::binding_set`), or the site's binding
    /// directly.
    fn bind_eval_this(&mut self, pos: Pos) -> R<()> {
        let mark = self.temp;
        let v = self.alloc(pos)?;
        self.star(v);
        let mut bound = |g: &mut Self| -> R<()> {
            match g.resolve("%this", pos)? {
                Var::Bound(k) => {
                    let old = g.alloc(pos)?;
                    let new = g.alloc(pos)?;
                    g.mov(v, new);
                    g.emit(Op::LdaUpvalue, &[Arg::Index(k)]);
                    g.star(old);
                    g.intrinsic("bind_this", old, 2);
                    g.emit(Op::StaUpvalue, &[Arg::Index(k)]);
                    Ok(())
                }
                // (Not reached: the binding is found among the scopes.)
                _ => {
                    g.emit(Op::LdaHole, &[]);
                    let c = g.const_str("this");
                    g.emit(Op::CheckHole, &[Arg::Index(c)]);
                    Ok(())
                }
            }
        };
        if self.in_with("%this") {
            let end = self.with_lookup(
                "%this",
                pos,
                &mut |g, r| {
                    g.ldar(v);
                    g.named(Op::SetNamed, r, "%this");
                    Ok(())
                },
                &mut bound,
            )?;
            self.bind(end);
        } else {
            bound(self)?;
        }
        self.ldar(v);
        self.temp = mark;
        Ok(())
    }

    /// `name` inside `with` statements, into the accumulator (`typeof`:
    /// for `typeof name`, where an undeclared global is `undefined`).
    fn with_load(&mut self, name: &str, pos: Pos, type_of: bool) -> R<()> {
        let end = self.with_lookup(name, pos, &mut |g, r| g.with_get(r, name, pos), &mut |g| {
            if type_of && matches!(g.resolve(name, pos)?, Var::Global) {
                g.global(Op::LdaGlobalInsideTypeof, name);
                return Ok(());
            }
            g.value_inner(&Expr { kind: ExprKind::Ident(name.into()), pos })
        })?;
        self.bind(end);
        Ok(())
    }

    /// Store the accumulator in `name` inside `with` statements (the
    /// accumulator keeps the value).
    fn with_store(&mut self, name: &str, pos: Pos) -> R<()> {
        let mark = self.temp;
        let v = self.alloc(pos)?;
        self.star(v);
        let end = self.with_lookup(
            name,
            pos,
            &mut |g, r| {
                if g.found_scope {
                    g.ldar(v);
                    g.named(Op::SetNamed, r, original(name));
                    return Ok(());
                }
                let m = g.temp;
                let found = g.alloc(pos)?;
                g.star(found);
                g.ldar(v);
                if g.f.strict {
                    // (Strict code: the property gone meanwhile is an error.)
                    let m = g.temp;
                    let a = g.alloc(pos)?;
                    g.mov(r, a);
                    let k = g.alloc(pos)?;
                    g.string(original(name));
                    g.star(k);
                    let v2 = g.alloc(pos)?;
                    g.mov(v, v2);
                    g.intrinsic("with_set_strict", a, 3);
                    g.temp = m;
                    return Ok(());
                }
                g.with_set_sloppy(r, name, Some(found), pos)?;
                g.temp = m;
                Ok(())
            },
            &mut |g| {
                g.ldar(v);
                g.store_var(name, pos)
            },
        )?;
        self.bind(end);
        self.ldar(v);
        self.temp = mark;
        Ok(())
    }

    /// `name = v` inside `with` statements: the reference resolved first
    /// (the object that has `name`, or `HOLE` for its own binding), then
    /// `v`, then the store there.
    fn with_assign(&mut self, name: &str, v: &Expr, pos: Pos) -> R<()> {
        let mark = self.temp;
        let target = self.with_ref(name, pos)?;
        let val = self.alloc(pos)?;
        self.value(v)?;
        self.star(val);
        self.with_put(name, target, val, pos)?;
        self.temp = mark;
        Ok(())
    }

    /// Identifier `name`'s reference inside `with` statements, resolved
    /// (ResolveBinding) into a new register: the object that has `name`,
    /// or `HOLE` for its own binding (see [`Self::with_put`]).
    fn with_ref(&mut self, name: &str, pos: Pos) -> R<u8> {
        let target = self.alloc(pos)?;
        let end = self.with_lookup(
            name,
            pos,
            &mut |g, r| {
                g.mov(r, target);
                Ok(())
            },
            &mut |g| {
                g.emit(Op::LdaHole, &[]);
                g.star(target);
                Ok(())
            },
        )?;
        self.bind(end);
        Ok(target)
    }

    /// PutValue of register `val` to the reference [`Self::with_ref`]
    /// resolved into `target`; the accumulator the value.
    fn with_put(&mut self, name: &str, target: u8, val: u8, pos: Pos) -> R<()> {
        let mark = self.temp;
        let hole = self.alloc(pos)?;
        self.emit(Op::LdaHole, &[]);
        self.star(hole);
        let (own, done) = (self.label(), self.label());
        self.ldar(target);
        self.emit(Op::TestStrictEqual, &[Arg::Reg(hole)]);
        self.jump_if(Jmp::True, own);
        if self.f.strict {
            // (Strict code: the property gone meanwhile is an error.)
            let m = self.temp;
            let a = self.alloc(pos)?;
            self.mov(target, a);
            let k = self.alloc(pos)?;
            self.string(original(name));
            self.star(k);
            let v = self.alloc(pos)?;
            self.mov(val, v);
            self.intrinsic("with_set_strict", a, 3);
            self.temp = m;
        } else {
            self.ldar(val);
            self.with_set_sloppy(target, name, None, pos)?;
        }
        self.jump(done);
        self.bind(own);
        self.ldar(val);
        let withs = std::mem::take(&mut self.withs);
        let r = self.store_var(name, pos);
        self.withs = withs;
        r?;
        self.bind(done);
        self.ldar(val);
        self.temp = mark;
        Ok(())
    }

    /// `name op= v` inside `with` statements: the reference resolved once,
    /// read and written in the object that has `name`.
    fn with_compound(&mut self, name: &str, op: BinOp, v: &Expr, pos: Pos) -> R<()> {
        // (`v` is evaluated inside all the `with`s, wherever `name` is.)
        let full = self.withs.clone();
        let apply = |g: &mut Self| -> R<()> {
            let inner = std::mem::replace(&mut g.withs, full.clone());
            let r = g.apply(op, v, pos);
            g.withs = inner;
            r
        };
        let end = self.with_lookup(
            name,
            pos,
            &mut |g, r| {
                let m0 = g.temp;
                g.with_get(r, name, pos)?;
                apply(g)?;
                if g.f.strict {
                    // (Strict code: the property gone meanwhile is an error.)
                    let m = g.temp;
                    let val = g.alloc(pos)?;
                    g.star(val);
                    let a = g.alloc(pos)?;
                    g.mov(r, a);
                    let k = g.alloc(pos)?;
                    g.string(original(name));
                    g.star(k);
                    let v2 = g.alloc(pos)?;
                    g.mov(val, v2);
                    g.intrinsic("with_set_strict", a, 3);
                    g.temp = m;
                } else if g.found_scope {
                    g.named(Op::SetNamed, r, original(name));
                } else {
                    g.with_set_sloppy(r, name, None, pos)?;
                }
                g.temp = m0;
                Ok(())
            },
            &mut |g| {
                g.value_inner(&Expr { kind: ExprKind::Ident(name.into()), pos })?;
                apply(g)?;
                g.store_var(name, pos)
            },
        )?;
        self.bind(end);
        Ok(())
    }

    /// `delete name` inside `with` statements.
    fn with_delete(&mut self, name: &str, pos: Pos) -> R<()> {
        let end = self.with_lookup(
            name,
            pos,
            &mut |g, r| {
                // (A scope object's binding is deleted where it is, not
                // from an eval's scope object inheriting it: `delete` of
                // the function's `var` is false.)
                if g.found_scope {
                    let m = g.temp;
                    let k = g.alloc(pos)?;
                    g.string(original(name));
                    g.star(k);
                    let o = g.alloc(pos)?;
                    g.mov(r, o);
                    g.intrinsic("scope_delete", k, 2);
                    g.temp = m;
                } else {
                    g.string(original(name));
                    g.emit(Op::DeleteProperty, &[Arg::Reg(r)]);
                }
                Ok(())
            },
            &mut |g| {
                match g.resolve(name, pos)? {
                    Var::Global => {
                        g.string(original(name));
                        g.emit(Op::DeleteGlobal, &[]);
                    }
                    _ => g.emit(Op::LdaFalse, &[]),
                }
                Ok(())
            },
        )?;
        self.bind(end);
        Ok(())
    }

    /// `name(args)` inside `with` statements: a method call on the object
    /// that has `name`, else an ordinary call.
    /// With `tail`, a tail call (see [`Gen::tail_position`]).
    fn with_call(&mut self, name: &str, args: &[Expr], tail: bool, pos: Pos) -> R<()> {
        let n = u8::try_from(args.len()).or_else(|_| unsupported(pos, "more than 255 arguments"));
        let spread = self.args_array_needed(args);
        // (Only a `with`'s object is the call's `this`: with none, only
        // `eval`s' scope objects, an ordinary call.)
        let objects = self.withs[self.with_skip(name)..].iter().any(|w| w.starts_with("%w"));
        let mark = self.temp;
        // Whether it's a method call (unless `this` goes in the array).
        let method = if objects && !spread { Some(self.alloc(pos)?) } else { None };
        let c = self.alloc(pos)?;
        // `this` (if any).
        let w = if objects || spread { Some(self.alloc(pos)?) } else { None };
        let end = self.with_lookup(
            name,
            pos,
            &mut |g, r| {
                g.with_get(r, name, pos)?;
                g.star(c);
                // (An `eval`'s scope object's binding: a plain call's, no
                // `this`.)
                if !g.found_scope {
                    g.mov(r, w.unwrap());
                    if let Some(m) = method {
                        g.emit(Op::LdaTrue, &[]);
                        g.star(m);
                    }
                } else {
                    g.plain_with_call(spread, method, w);
                }
                Ok(())
            },
            &mut |g| {
                g.value_inner(&Expr { kind: ExprKind::Ident(name.into()), pos })?;
                g.star(c);
                g.plain_with_call(spread, method, w);
                Ok(())
            },
        )?;
        self.bind(end);
        if spread {
            // (`[f, this, args]`, `this` the object or `undefined`.)
            let a = self.alloc(pos)?;
            self.args_array(args, a, pos)?;
            self.intrinsic("call_spread", c, 3);
            self.temp = mark;
            return Ok(());
        }
        let n = n?;
        let first = self.temp as u8;
        for _ in 0..n {
            self.alloc(pos)?;
        }
        for (i, a) in args.iter().enumerate() {
            self.into(a, first + i as u8)?;
        }
        let (call, call_undefined) =
            if tail { (Op::TailCall, Op::TailCallUndefined) } else { (Op::Call, Op::CallUndefined) };
        let Some(m) = method else {
            let ic = self.auto_ic(Op::CallUndefined.name());
            self.emit(call_undefined, &[Arg::Reg(c), Arg::Reg(first), Arg::Count(n), ic]);
            return Ok(());
        };
        let (plain, done) = (self.label(), self.label());
        self.ldar(m);
        self.jump_if(Jmp::False, plain);
        let ic = self.auto_ic(Op::Call.name());
        self.emit(call, &[Arg::Reg(c), Arg::Reg(w.unwrap()), Arg::Count(n), ic]);
        self.jump(done);
        self.bind(plain);
        let ic = self.auto_ic(Op::CallUndefined.name());
        self.emit(call_undefined, &[Arg::Reg(c), Arg::Reg(first), Arg::Count(n), ic]);
        self.bind(done);
        Ok(())
    }

    /// For `with_call`: the callee found outside the `with` objects, or
    /// in an `eval`'s scope object, called with no `this`.
    fn plain_with_call(&mut self, spread: bool, method: Option<u8>, w: Option<u8>) {
        if spread {
            self.emit(Op::LdaUndefined, &[]);
            self.star(w.unwrap());
        }
        if let Some(m) = method {
            self.emit(Op::LdaFalse, &[]);
            self.star(m);
        }
    }

    fn own_name_binding(&self, name: &str) -> bool {
        // (Not a catch parameter of the name, in a register of its own
        // while its clause is compiled, see `try_catch`: the parser renames
        // one apart from a function's name only where it sees the function,
        // not in a direct `eval`'s code or a lazily compiled function.)
        own_name_binding(self.p, self.index, name)
            && !(self.locals.contains_key(name) && !self.decls[self.index].contains(&name))
    }

    /// Store the accumulator in variable `name`: a `const` throws, a
    /// block-scoped one not initialized yet too.
    fn store_var(&mut self, name: &str, pos: Pos) -> R<()> {
        if self.in_with(name) {
            return self.with_store(name, pos);
        }
        // A function expression's own name is immutable: a store does
        // nothing, in strict code throws.
        if self.own_name_binding(name) {
            if self.f.strict {
                let mark = self.temp;
                let r = self.alloc(pos)?;
                self.string(name);
                self.star(r);
                self.intrinsic("throw_const", r, 1);
                self.temp = mark;
            }
            return Ok(());
        }
        if !self.p.lexicals.is_empty()
            && let Some(l) = self.p.lexicals.get(name)
        {
            if l.constant {
                // (The global scope's checks at its load: see
                // `needs_check`.)
                if self.needs_check(name, pos) || global_lexical(self.p, name) {
                    self.load_var(name, pos)?;
                }
                let mark = self.temp;
                let r = self.alloc(pos)?;
                self.string(&l.original.clone());
                self.star(r);
                self.intrinsic("throw_const", r, 1);
                self.temp = mark;
                return Ok(());
            }
            if self.needs_check(name, pos) {
                let mark = self.temp;
                let v = self.alloc(pos)?;
                self.star(v);
                self.load_var(name, pos)?;
                self.ldar(v);
                self.temp = mark;
            }
        } else if self.param_tdz_near && self.param_tdz(name, pos) {
            // (A parameter not yet initialized: see `Gen::param_tdz`.)
            let mark = self.temp;
            let v = self.alloc(pos)?;
            self.star(v);
            self.load_var(name, pos)?;
            self.ldar(v);
            self.temp = mark;
        }
        self.store_raw(name, pos)
    }

    /// Initialize (or store, unchecked) variable `name` with the
    /// accumulator.
    fn store_raw(&mut self, name: &str, pos: Pos) -> R<()> {
        if self.in_with(name) {
            return self.with_store(name, pos);
        }
        match self.resolve(name, pos)? {
            Var::Reg(r) => self.star(r),
            Var::Upvalue(k) => {
                self.emit(Op::StaUpvalue, &[Arg::Index(k)]);
            }
            Var::Bound(k) => {
                // (`acc` stays the value.)
                let mark = self.temp;
                let v = self.alloc(pos)?;
                self.star(v);
                self.emit(Op::LdaUpvalue, &[Arg::Index(k)]);
                let c = self.const_str(original(name));
                self.emit(Op::CheckHole, &[Arg::Index(c)]);
                if bound_kind(self.p, name).is_some_and(|k| k & EVAL_CONST != 0) {
                    self.string(original(name));
                    self.star(v);
                    self.intrinsic("throw_const", v, 1);
                } else {
                    self.ldar(v);
                    self.emit(Op::StaUpvalue, &[Arg::Index(k)]);
                }
                self.temp = mark;
            }
            Var::BoundBox(k) => {
                // (`acc` stays the value.)
                let mark = self.temp;
                let v = self.alloc(pos)?;
                self.star(v);
                let b = self.alloc(pos)?;
                self.emit(Op::LdaUpvalue, &[Arg::Index(k)]);
                self.star(b);
                let key = bound_box_key(self.p, name);
                self.named(Op::GetNamed, b, key);
                let c = self.const_str(original(name));
                self.emit(Op::CheckHole, &[Arg::Index(c)]);
                if bound_kind(self.p, name).is_some_and(|k| k & EVAL_CONST != 0) {
                    self.string(original(name));
                    self.star(v);
                    self.intrinsic("throw_const", v, 1);
                } else {
                    self.ldar(v);
                    self.named(Op::SetNamed, b, key);
                }
                self.temp = mark;
            }
            Var::Scope(env) => self.named(Op::SetNamed, env, &self.env_key(name)),
            Var::ScopeUpvalue(k) => {
                // (`acc` stays the value.)
                let mark = self.temp;
                let v = self.alloc(pos)?;
                self.star(v);
                let env = self.alloc(pos)?;
                self.emit(Op::LdaUpvalue, &[Arg::Index(k)]);
                self.star(env);
                self.ldar(v);
                self.named(Op::SetNamed, env, &self.env_key(name));
                self.temp = mark;
            }
            Var::Global | Var::Undefined => self.global(Op::StaGlobal, name),
            // (A constant: see `Parser::import_declaration`.)
            Var::Import => {
                let mark = self.temp;
                let r = self.alloc(pos)?;
                self.string(&self.p.imports[name].original.clone());
                self.star(r);
                self.intrinsic("throw_const", r, 1);
                self.temp = mark;
            }
        }
        Ok(())
    }

    // ---- Expressions ----

    /// `e` into a register: a local variable's own one if nothing in
    /// `later` (evaluated after it, before its use) may assign it, or a new
    /// temporary, which the caller frees.
    fn reg(&mut self, e: &Expr, later: &[&Expr]) -> R<u8> {
        match &e.kind {
            ExprKind::This if self.f.class_kind != 3 && !self.eval_this() => return Ok(0),
            ExprKind::Ident(n) => {
                // (A captured one may change in any call, through a closure.)
                if let Some(&r) = self.locals.get(&**n)
                    && !self.in_with(n)
                    && !self.needs_check(n, e.pos)
                    && !later.iter().any(|l| assigns(l, n))
                    && !self.scopes.captured[self.index].contains(&&**n)
                {
                    return Ok(r);
                }
            }
            _ => {}
        }
        self.value(e)?;
        let t = self.alloc(e.pos)?;
        self.star(t);
        Ok(t)
    }

    /// `e` into register `r`.
    fn into(&mut self, e: &Expr, r: u8) -> R<()> {
        match self.local(e) {
            Some(from) => self.mov(from, r),
            None => {
                self.value(e)?;
                self.star(r);
            }
        }
        Ok(())
    }

    /// `e` for its side effects only.
    fn effect(&mut self, e: &Expr) -> R<()> {
        match &e.kind {
            ExprKind::Update(t, d, _) => self.update(t, *d, false, e.pos),
            _ => self.value(e),
        }
    }

    /// `e` into the accumulator.
    fn value(&mut self, e: &Expr) -> R<()> {
        let mark = self.temp;
        self.value_inner(e)?;
        self.temp = mark;
        Ok(())
    }

    fn value_inner(&mut self, e: &Expr) -> R<()> {
        deep(e.pos)?;
        use ExprKind::*;
        match &e.kind {
            Num(_) | Unary(UnOp::Neg, _) | Binary(..) if smi(e).is_some() => self.lda_smi(smi(e).unwrap()),
            Num(v) => self.constant(Constant::Number(*v)),
            Unary(UnOp::Neg, x) if matches!(x.kind, Num(_)) => {
                let Num(v) = x.kind else { unreachable!() };
                self.constant(Constant::Number(-v))
            }
            Binary(..) if let Some(v) = num_const(e) => self.constant(Constant::Number(v)),
            Str(s) => self.string(s),
            Bool(true) => self.emit(Op::LdaTrue, &[]),
            Bool(false) => self.emit(Op::LdaFalse, &[]),
            Null => self.emit(Op::LdaNull, &[]),
            This if self.f.class_kind == 3 && self.f.uses_this => self.load_var("%this", e.pos)?,
            This if self.f.class_kind == 3 => {
                self.ldar(0);
                let k = self.const_str("this");
                self.emit(Op::CheckHole, &[Arg::Index(k)]);
            }
            // (A direct `eval`'s in a function: maybe a derived class's
            // constructor's before `super()`, its `this` not yet bound.)
            This if self.eval_this() => {
                self.ldar(0);
                let k = self.const_str("this");
                self.emit(Op::CheckHole, &[Arg::Index(k)]);
            }
            This => self.ldar(0),
            Ident(n) if self.in_with(n) => self.with_load(n, e.pos, false)?,
            Ident(n) => self.load_var(n, e.pos)?,
            Hole | Spread(_) => unreachable!("the parser makes them array elements and arguments only"),
            Template(strings, subs) => {
                let mark = self.temp;
                let first = self.temp as u8;
                for (i, s) in strings.iter().enumerate() {
                    let r = self.alloc(e.pos)?;
                    self.string(s);
                    self.star(r);
                    // A long one in parts: those so far joined into the
                    // first (after a string, keeping them alternate).
                    // (Not the first string alone, nor all of them, which
                    // the last `template` joins.)
                    if i > 0 && i < subs.len() && self.temp + 2 + SPARE_REGS > 256 {
                        self.intrinsic("template", first, (self.temp - mark) as u8);
                        self.star(first);
                        self.temp = mark + 1;
                    }
                    if let Some(x) = subs.get(i) {
                        let r = self.alloc(e.pos)?;
                        self.into(x, r)?;
                        // Its ToString before the next substitution's
                        // evaluation, which may observe it: unless what
                        // follows is literals and initialized locals no
                        // conversion can change.
                        if !subs[i + 1..].iter().all(|x| self.unobservable(x)) {
                            self.intrinsic("template_part", r, 1);
                            self.star(r);
                        }
                    }
                }
                let n = (self.temp - mark) as u8;
                self.intrinsic("template", first, n);
                self.temp = mark;
            }
            _ => self.value_rest(e)?,
        }
        Ok(())
    }

    /// Variable `name` into the accumulator (checked if block-scoped and
    /// maybe not initialized: see [`Gen::needs_check`]).
    /// Whether a function's direct `eval` has it keep its parameters in
    /// its scope object (`%env`), by name.
    fn eval_keeps_params(&self) -> bool {
        self.f.has_eval && self.index != 0
    }

    /// Whether the function keeps its parameters in its scope object:
    /// with a direct `eval`, or a generator's or an async function's,
    /// whose frame leaves the stack (see `generate_from`'s `overflow`).
    fn scope_keeps_params(&self) -> bool {
        self.index != 0 && (self.f.has_eval || self.f.generator || self.f.is_async)
    }

    /// Whether the function's `arguments` object is mapped to its
    /// parameters: a sloppy one's with simple parameters (in registers,
    /// or with a direct `eval` in its scope object), when something may
    /// assign either.
    fn maps_arguments(&self) -> bool {
        let f = self.f;
        arguments_object(self.p, self.index)
            && may_map_arguments(f)
            // (A closure may assign a parameter it captures, a direct
            // `eval`'s code any: the function keeps them in its scope
            // object then.)
            && (self.eval_keeps_params()
                || aliases_arguments(self.p, f)
                || f.params.iter().any(|p| self.scopes.captured[self.index].contains(&&**p)))
    }

    /// Whether evaluating `e` can't observe what ran before it, or throw:
    /// a literal, or an initialized variable in a register that no closure
    /// captures (as `reg`'s) and no mapped `arguments` aliases, which no
    /// call can set.
    fn unobservable(&self, e: &Expr) -> bool {
        match &e.kind {
            ExprKind::Num(_) | ExprKind::Str(_) | ExprKind::Bool(_) | ExprKind::Null => true,
            ExprKind::Ident(n) => {
                !self.in_with(n)
                    && !self.needs_check(n, e.pos)
                    && !self.p.imports.contains_key(&**n)
                    && !self.scopes.captured[self.index].contains(&&**n)
                    && !(self.f.params.contains(n) && self.maps_arguments())
                    && matches!(self.resolve(n, e.pos), Ok(Var::Reg(_)))
            }
            _ => false,
        }
    }

    fn load_var(&mut self, n: &str, pos: Pos) -> R<()> {
        self.load_raw(n, pos)?;
        if n == "%this" && self.derived_this() {
            let k = self.const_str("this");
            self.emit(Op::CheckHole, &[Arg::Index(k)]);
        }
        if self.needs_check(n, pos) {
            let k = self.const_str(&self.p.lexicals.get(n).map_or(n.into(), |l| l.original.clone()));
            self.emit(Op::CheckHole, &[Arg::Index(k)]);
        }
        if let Some(imp) = self.p.imports.get(n).filter(|imp| imp.prop.is_some()) {
            let k = self.const_str(&imp.original.clone());
            self.emit(Op::CheckHole, &[Arg::Index(k)]);
        }
        Ok(())
    }

    /// `super`'s home object, variable `home`: in a direct `eval`'s code,
    /// the caller's (`EVAL_HOME_BINDING`), found as its names are.
    fn load_home(&mut self, home: &str, pos: Pos) -> R<()> {
        self.load_super_var(home, EVAL_HOME_BINDING, pos)
    }

    /// Variable `n` of `super`'s (the home object, `super()`'s
    /// constructor, its `new.target` or `this`, its class's fields'
    /// function): in a direct `eval`'s code, the caller's (`eval_name`
    /// among the bindings it sees), found as its names are.
    fn load_super_var(&mut self, n: &str, eval_name: &str, pos: Pos) -> R<()> {
        // (Not in a `with` statement's object: see `with_lookup`.)
        if n == eval_name && self.in_with(n) {
            return self.with_load(n, pos, false);
        }
        self.load_var(n, pos)
    }

    /// Whether a reference to `name` at `pos` may find it not initialized:
    /// a block-scoped variable referred to before its declaration's end, or
    /// from a function that may run before it (a declaration, or one made
    /// before it), or in a `switch` (which may jump past it).
    fn needs_check(&self, name: &str, pos: Pos) -> bool {
        if self.param_tdz_near && self.param_tdz(name, pos) {
            return true;
        }
        if self.p.lexicals.is_empty() {
            return false;
        }
        let Some(l) = self.p.lexicals.get(name) else {
            return false;
        };
        // (The global scope's: its global's accesses check, see
        // `Vm::get_global_lexical`.)
        if l.hoisted || global_lexical(self.p, name) {
            return false;
        }
        if l.switch {
            return true;
        }
        if self.index == l.func {
            return pos < l.end;
        }
        self.f.declaration || self.f.pos < l.end
    }

    /// Whether a reference to `name` at `pos` may find a parameter not yet
    /// initialized (see `Function::tdz_params`): in the function's own
    /// parameter list, before that parameter's end; from a function made
    /// in one (which may run before), always.
    fn param_tdz(&self, name: &str, pos: Pos) -> bool {
        let fs = &self.p.functions;
        let tdz = |k: usize| fs[k].tdz_params.iter().find(|(n, _)| &**n == name).map(|&(_, j)| j);
        if self.decls[self.index].contains(&name) {
            return self.in_params && tdz(self.index).is_some_and(|j| pos < self.f.param_ends[j]);
        }
        let mut child = self.index;
        while let Some(k) = fs[child].parent {
            if self.decls[k].contains(&name) {
                return tdz(k).is_some() && fs[k].param_ends.last().is_some_and(|&end| fs[child].pos < end);
            }
            child = k;
        }
        false
    }

    fn load_raw(&mut self, n: &str, pos: Pos) -> R<()> {
        let e = &Expr { kind: ExprKind::Null, pos };
        match self.resolve(n, e.pos)? {
            Var::Reg(r) => self.ldar(r),
            Var::Upvalue(k) => {
                self.emit(Op::LdaUpvalue, &[Arg::Index(k)]);
            }
            Var::Bound(k) => {
                self.emit(Op::LdaUpvalue, &[Arg::Index(k)]);
                let c = self.const_str(original(n));
                self.emit(Op::CheckHole, &[Arg::Index(c)]);
            }
            Var::BoundBox(k) => {
                let mark = self.temp;
                let b = self.alloc(e.pos)?;
                self.emit(Op::LdaUpvalue, &[Arg::Index(k)]);
                self.star(b);
                self.named(Op::GetNamed, b, bound_box_key(self.p, n));
                let c = self.const_str(original(n));
                self.emit(Op::CheckHole, &[Arg::Index(c)]);
                self.temp = mark;
            }
            Var::Scope(env) => self.named(Op::GetNamed, env, &self.env_key(n)),
            Var::ScopeUpvalue(k) => {
                let mark = self.temp;
                let env = self.alloc(e.pos)?;
                self.emit(Op::LdaUpvalue, &[Arg::Index(k)]);
                self.star(env);
                self.named(Op::GetNamed, env, &self.env_key(n));
                self.temp = mark;
            }
            Var::Undefined => self.emit(Op::LdaUndefined, &[]),
            Var::Global => self.global(Op::LdaGlobal, n),
            // Its holder's property, live (a hole until its module
            // sets it: `load_var` checks), or the holder itself (a
            // namespace). (Past `IMPORT_PARAMS`, the holder is an
            // element of the array that parameter is.)
            Var::Import => {
                let imp = &self.p.imports[n];
                let (holder, slot, prop) = (imp.holder.clone(), imp.slot, imp.prop.clone());
                self.load_raw(&holder, pos)?;
                if let Some(slot) = slot {
                    let mark = self.temp;
                    let a = self.alloc(pos)?;
                    self.star(a);
                    self.lda_smi(slot as i32);
                    let ic = self.auto_ic("[]keyed");
                    self.emit(Op::GetKeyed, &[Arg::Reg(a), ic]);
                    self.temp = mark;
                }
                if let Some(prop) = prop {
                    let mark = self.temp;
                    let env = self.alloc(pos)?;
                    self.star(env);
                    self.named(Op::GetNamed, env, &prop);
                    self.temp = mark;
                }
            }
        }
        Ok(())
    }

    fn value_rest(&mut self, e: &Expr) -> R<()> {
        use ExprKind::*;
        match &e.kind {
            // An array with room for its elements, each appended. (Stored
            // by index, Splay's `[0, 1, …, 9]` went through the runtime at
            // the first and grew twice: 17% of its time.)
            Array(elems) => {
                let n = elems.len().min(u8::MAX as usize) as u8;
                self.emit(Op::CreateArray, &[Arg::Count(n)]);
                if !elems.is_empty() {
                    let a = self.alloc(e.pos)?;
                    self.star(a);
                    for el in elems {
                        match &el.kind {
                            Hole => self.intrinsic("hole", a, 1),
                            Spread(x) => {
                                let mark = self.temp;
                                let t = self.alloc(e.pos)?;
                                self.into(x, t)?;
                                self.intrinsic("spread", a, 2);
                                self.temp = mark;
                            }
                            _ => {
                                self.value(el)?;
                                self.emit(Op::PushLiteral, &[Arg::Reg(a)]);
                            }
                        }
                    }
                    self.ldar(a);
                }
            }
            TemplateObject(parts) => {
                static SITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
                let site = SITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let mark = self.temp;
                let first = self.alloc(e.pos)?;
                self.constant(Constant::Number(site as f64));
                self.star(first);
                let long = self.temp + 2 * parts.len() + SPARE_REGS > 256;
                let done = long.then(|| self.label());
                if let Some(done) = done {
                    // (A long one's strings in arrays, `[site, cooked, raw]`,
                    // made only the first time: `[site]` gets the cached
                    // array, else `undefined`.)
                    self.intrinsic("template_object", first, 1);
                    self.jump_if(Jmp::ToBooleanTrue, done);
                    let (c, r) = (self.alloc(e.pos)?, self.alloc(e.pos)?);
                    for a in [c, r] {
                        self.emit(Op::CreateArray, &[Arg::Count(parts.len().min(255) as u8)]);
                        self.star(a);
                    }
                    for (cooked, raw) in parts {
                        match cooked {
                            Some(c) => self.string(c),
                            None => self.emit(Op::LdaUndefined, &[]),
                        }
                        self.emit(Op::PushLiteral, &[Arg::Reg(c)]);
                        self.string(raw);
                        self.emit(Op::PushLiteral, &[Arg::Reg(r)]);
                    }
                } else {
                    for (cooked, raw) in parts {
                        let r = self.alloc(e.pos)?;
                        match cooked {
                            Some(c) => self.string(c),
                            None => self.emit(Op::LdaUndefined, &[]),
                        }
                        self.star(r);
                        let r = self.alloc(e.pos)?;
                        self.string(raw);
                        self.star(r);
                    }
                }
                let n = (self.temp - mark) as u8;
                self.intrinsic("template_object", first, n);
                if let Some(done) = done {
                    self.bind(done);
                }
                self.temp = mark;
            }
            Class(c) => self.class(c, None, e.pos)?,
            Yield(Some(x), true) if self.f.is_async => self.async_yield_star(x, e.pos)?,
            Yield(Some(x), true) => self.yield_star(x, e.pos)?,
            // An `await`: a `yield` the promises the coroutine waits on
            // resume (see `generator::async_step`).
            Await(x) => {
                self.value(x)?;
                self.yield_acc(e.pos)?;
            }
            Yield(x, _) => {
                match x {
                    Some(x) => self.value(x)?,
                    None => self.emit(Op::LdaUndefined, &[]),
                }
                if self.f.is_async {
                    // An async generator's: the value awaited, then yielded
                    // as one (see `generator::async_gen_step`).
                    self.yield_acc(e.pos)?;
                    let mark = self.temp;
                    let t = self.alloc(e.pos)?;
                    self.star(t);
                    let g = self.alloc(e.pos)?;
                    self.load_var(GEN, e.pos)?;
                    self.star(g);
                    self.intrinsic("async_gen_yield", g, 1);
                    self.ldar(t);
                    self.temp = mark;
                }
                self.suspend(e.pos, self.f.is_async)?;
            }
            Bound => unreachable!("a declaration's marker"),
            Destructure(p, v, mode) => {
                let mark = self.temp;
                let r = self.alloc(e.pos)?;
                self.into(v, r)?;
                self.destructure(p, r, *mode, e.pos)?;
                self.ldar(r);
                self.temp = mark;
            }
            SuperCall(ctor, args) => {
                let mark = self.temp;
                let c = self.alloc(e.pos)?;
                // (In a direct `eval`'s code, those the caller's: see
                // `Parser::super_expr`.)
                self.load_super_var(ctor, EVAL_CTOR_BINDING, e.pos)?;
                // The parent constructor, read before the arguments run
                // (13.3.7.1: GetSuperConstructor, then the arguments).
                self.emit(Op::SuperConstructor, &[]);
                self.star(c);
                let nt = self.alloc(e.pos)?;
                self.load_super_var("%newtarget", "%newtarget", e.pos)?;
                self.star(nt);
                let eval = &**ctor == EVAL_CTOR_BINDING;
                // None spread: the arguments in registers after `this`
                // (`super_call_n`), no array made.
                if !eval && !self.args_array_needed(args) {
                    let t = self.alloc(e.pos)?;
                    for x in args {
                        let r = self.alloc(e.pos)?;
                        self.into(x, r)?;
                    }
                    // (`%this` after the arguments: one of them may have
                    // bound it, which the call then checks. One bound
                    // while the parent runs, by an arrow it calls, is not
                    // seen: the spec throws there, this overwrites it.)
                    self.load_raw("%this", e.pos)?;
                    self.star(t);
                    self.intrinsic("super_call_n", c, 3 + args.len() as u8);
                    if !self.f.arrow {
                        self.star(0);
                    }
                    self.store_var("%this", e.pos)?;
                    if let Some(v) = &self.f.fields {
                        self.star(t);
                        self.init_fields(v, t, e.pos)?;
                        self.ldar(t);
                    }
                    self.temp = mark;
                    return Ok(());
                }
                let a = self.alloc(e.pos)?;
                match &args[..] {
                    // (An implicit constructor's: its rest parameter's
                    // array, not iterated.)
                    [Expr { kind: Spread(x), .. }] if matches!(&x.kind, Ident(n) if &**n == DEFAULT_ARGS) => {
                        self.into(x, a)?
                    }
                    _ => self.args_array(args, a, e.pos)?,
                }
                // (`this` the constructor's `%this`, an arrow's too. In an
                // `eval`'s code, bound after the call, which checks it.)
                let t = self.alloc(e.pos)?;
                if eval {
                    self.emit(Op::LdaHole, &[]);
                } else {
                    self.load_raw("%this", e.pos)?;
                }
                self.star(t);
                self.intrinsic("super_call", c, 4);
                if eval {
                    self.bind_eval_this(e.pos)?;
                } else {
                    if !self.f.arrow {
                        self.star(0);
                    }
                    self.store_var("%this", e.pos)?;
                }
                // The class's fields, defined on the new `this`.
                if let Some(v) = &self.f.fields {
                    self.star(t);
                    self.init_fields(v, t, e.pos)?;
                    self.ldar(t);
                }
                self.temp = mark;
            }
            SuperMember(home, k, this) => {
                let mark = self.temp;
                let h = self.alloc(e.pos)?;
                self.load_home(home, e.pos)?;
                self.star(h);
                let kr = self.alloc(e.pos)?;
                let t = self.alloc(e.pos)?;
                // (`this` resolved before the key is evaluated.)
                self.into(this, t)?;
                self.into(k, kr)?;
                self.intrinsic("super_get", h, 3);
                self.temp = mark;
            }
            // A class field with a computed key, `[this, k, v]`: `v` named
            // after the key `k` if an anonymous function or class.
            Intrinsic(NAMED_FIELD, args) => {
                let mark = self.temp;
                let first = self.temp as u8;
                let [this, k, v] = &args[..] else { unreachable!() };
                for a in [this, k] {
                    let r = self.alloc(e.pos)?;
                    self.into(a, r)?;
                }
                let r = self.alloc(e.pos)?;
                self.named_value(v, first + 1)?;
                self.star(r);
                self.intrinsic("define_field", first, 3);
                self.temp = mark;
            }
            // A decorated field's or an auto-accessor's value under a
            // computed key, `[v, k]`: as a field's above, `v` alone.
            Intrinsic(NAMED_VALUE, args) => {
                let mark = self.temp;
                let [v, k] = &args[..] else { unreachable!() };
                let r = self.alloc(e.pos)?;
                self.into(k, r)?;
                self.named_value(v, r)?;
                self.temp = mark;
            }
            Intrinsic(name, args) => {
                let mark = self.temp;
                let first = self.temp as u8;
                for a in args {
                    let r = self.alloc(e.pos)?;
                    self.into(a, r)?;
                }
                self.intrinsic(name, first, args.len() as u8);
                self.temp = mark;
            }
            // A plain object with room for the properties, then each one
            // stored in order (a later duplicate wins).
            Object(props, home) => {
                // (`__proto__: v` sets the prototype: the store reaches
                // `Object.prototype`'s accessor.)
                // An index key is an element (`o[1]` reads it), defined
                // like a computed key's (not `o[k] = v`, which reaches a
                // prototype's setter for it).
                let index = |k: &str| k.parse::<u32>().ok().filter(|&i| i != u32::MAX && i.to_string() == k);
                let named = props.iter().filter(|(k, _)| matches!(k, PropKey::Name(k) if index(k).is_none())).count();
                let cap = named.min(crate::vm::MAX_INLINE_CAPACITY as usize) as u8;
                let ic = self.auto_ic(&format!("[]{}", cap));
                self.emit(Op::CreateObject, &[Arg::Count(cap), ic]);
                if let Some(h) = home {
                    // (Its methods' `super`: see `Gen::class`.)
                    let mark = self.temp;
                    let o = self.alloc(e.pos)?;
                    self.star(o);
                    self.fresh_binding(h, false, e.pos)?;
                    self.ldar(o);
                    self.init_var(h, e.pos)?;
                    self.ldar(o);
                    self.temp = mark;
                }
                if !props.is_empty() {
                    let mark = self.temp;
                    let o = self.alloc(e.pos)?;
                    self.star(o);
                    for (key, v) in props {
                        if let Spread(x) = &v.kind {
                            // `[o, source]` for the runtime.
                            let mark = self.temp;
                            let t = self.alloc(e.pos)?;
                            self.mov(o, t);
                            let sr = self.alloc(e.pos)?;
                            self.into(x, sr)?;
                            self.intrinsic("copy_data_properties", t, 2);
                            self.temp = mark;
                            continue;
                        }
                        let name = match key {
                            PropKey::Name(n) => n,
                            PropKey::Computed(k) => {
                                // `[o, k, v]` for the runtime.
                                let mark = self.temp;
                                let t = self.alloc(e.pos)?;
                                self.mov(o, t);
                                let kr = self.alloc(e.pos)?;
                                self.into(k, kr)?;
                                // (ToPropertyKey before the value.)
                                self.intrinsic("property_key", kr, 1);
                                self.star(kr);
                                let vr = self.alloc(e.pos)?;
                                let which = match v.kind {
                                    Accessor(set, f) => {
                                        self.closure(f);
                                        if set { "define_setter" } else { "define_getter" }
                                    }
                                    // (An anonymous function or class named
                                    // after the key.)
                                    _ => {
                                        self.named_value(v, kr)?;
                                        "define_field"
                                    }
                                };
                                self.star(vr);
                                self.intrinsic(which, t, 3);
                                self.temp = mark;
                                continue;
                            }
                        };
                        if let Accessor(set, f) = v.kind {
                            self.closure(f);
                            let k = self.const_str(name);
                            let kind = u8::from(set);
                            self.emit(Op::DefineAccessor, &[Arg::Reg(o), Arg::Index(k), Arg::Count(kind)]);
                            continue;
                        }
                        match index(name) {
                            Some(i) => {
                                // `[o, k, v]` for the runtime.
                                let mark = self.temp;
                                let t = self.alloc(e.pos)?;
                                self.mov(o, t);
                                let kr = self.alloc(e.pos)?;
                                match i32::try_from(i) {
                                    Ok(i) => self.emit(Op::LdaSmi, &[Arg::Imm(i)]),
                                    Err(_) => self.constant(Constant::Number(i as f64)),
                                }
                                self.star(kr);
                                let vr = self.alloc(e.pos)?;
                                self.named_value(v, kr)?;
                                self.star(vr);
                                self.intrinsic("define_field", t, 3);
                                self.temp = mark;
                            }
                            // `__proto__: v`: the prototype set (not
                            // through `Object.prototype`'s accessor).
                            None if &**name == "__proto__" => {
                                let mark = self.temp;
                                let t = self.alloc(e.pos)?;
                                self.mov(o, t);
                                let vr = self.alloc(e.pos)?;
                                self.into(v, vr)?;
                                self.intrinsic("literal_proto", t, 2);
                                self.temp = mark;
                            }
                            // (Defined: not through a prototype's setter.)
                            None => {
                                self.value(v)?;
                                let ic = self.ic("SetNamed define", name);
                                if let Arg::Index(k) = ic {
                                    self.defines.push(k);
                                }
                                self.emit(Op::SetNamed, &[Arg::Reg(o), ic]);
                            }
                        }
                    }
                    self.ldar(o);
                    self.temp = mark;
                }
            }
            Function(i) => self.closure(*i),
            Accessor(..) => unreachable!("the parser makes them object literal values only"),
            RegExp(r) => {
                let (p, f) = &**r;
                let p = self.const_str(p);
                let f = self.const_str(f);
                self.emit(Op::CreateRegExp, &[Arg::Index(p), Arg::Index(f)]);
            }
            Member(o, name) => {
                let r = self.reg(o, &[])?;
                self.member(Op::GetNamed, r, name)?;
            }
            Index(o, k) => {
                let r = self.reg(o, &[k])?;
                self.value(k)?;
                let ic = self.auto_ic("[]keyed");
                self.emit(Op::GetKeyed, &[Arg::Reg(r), ic]);
            }
            Call(f, args) => self.call(f, args, false, e.pos)?,
            New(f, args) => self.call(f, args, true, e.pos)?,
            Unary(UnOp::Not, _) => self.boolean(e)?,
            Unary(UnOp::Void, x) => {
                self.effect(x)?;
                self.emit(Op::LdaUndefined, &[]);
            }
            Unary(UnOp::Delete, x) => self.delete(x, e.pos)?,
            Unary(UnOp::Typeof, x) => {
                // An undeclared global is "undefined", not a ReferenceError.
                match &x.kind {
                    Ident(n) if self.in_with(n) => self.with_load(n, x.pos, true)?,
                    Ident(n) if matches!(self.resolve(n, x.pos)?, Var::Global) => {
                        self.global(Op::LdaGlobalInsideTypeof, n)
                    }
                    _ => self.value(x)?,
                }
                self.emit(Op::TypeOf, &[]);
            }
            Unary(op @ (UnOp::Plus | UnOp::Neg | UnOp::BitNot), x) => {
                self.value(x)?;
                let op = match op {
                    UnOp::Plus => Op::ToNumber,
                    UnOp::Neg => Op::Negate,
                    _ => Op::BitNot,
                };
                self.emit(op, &[]);
            }
            Update(t, d, prefix) => self.update(t, *d, !*prefix, e.pos)?,
            Binary(op, l, r) => self.binary(*op, l, r, e.pos)?,
            Logical(and, l, r) => {
                let end = self.label();
                self.value(l)?;
                let c = match (and, is_boolean(l)) {
                    (true, true) => Jmp::False,
                    (true, false) => Jmp::ToBooleanFalse,
                    (false, true) => Jmp::True,
                    (false, false) => Jmp::ToBooleanTrue,
                };
                self.jump_if(c, end);
                self.value(r)?;
                self.bind(end);
            }
            Nullish(l, r) => {
                let mark = self.temp;
                let (rhs, end) = (self.label(), self.label());
                self.value(l)?;
                let t = self.alloc(e.pos)?;
                self.star(t);
                self.emit(Op::TestNullish, &[]);
                self.jump_if(Jmp::True, rhs);
                self.ldar(t);
                self.jump(end);
                self.bind(rhs);
                self.temp = mark;
                self.value(r)?;
                self.bind(end);
            }
            LogicalAssign(kind, t, v) => self.logical_assign(*kind, t, v, e.pos)?,
            Chain(x) => {
                let (nil, end) = (self.label(), self.label());
                self.chains.push(nil);
                let r = self.value(x);
                self.chains.pop();
                r?;
                self.jump(end);
                self.bind(nil);
                self.emit(Op::LdaUndefined, &[]);
                self.bind(end);
            }
            Optional(x) => {
                self.value(x)?;
                self.chain_check(e.pos)?;
            }
            Cond(c, a, b) => {
                let (lt, lf, end) = (self.label(), self.label(), self.label());
                self.test(c, lt, lf, Fall::True)?;
                self.bind(lt);
                self.value(a)?;
                self.jump(end);
                self.bind(lf);
                self.value(b)?;
                self.bind(end);
            }
            Assign(op, t, v) => self.assign(*op, t, v, e.pos)?,
            Comma(a, b) => {
                self.effect(a)?;
                self.value(b)?;
            }
            _ => unreachable!("value_inner's"),
        }
        Ok(())
    }

    /// A boolean-valued `e` the instruction set has no single opcode for,
    /// by branching.
    fn boolean(&mut self, e: &Expr) -> R<()> {
        let (lt, lf, end) = (self.label(), self.label(), self.label());
        self.test(e, lt, lf, Fall::True)?;
        self.bind(lt);
        self.emit(Op::LdaTrue, &[]);
        self.jump(end);
        self.bind(lf);
        self.emit(Op::LdaFalse, &[]);
        self.bind(end);
        Ok(())
    }

    /// The `…Smi` form of `op` with a literal right operand `k`, as the
    /// opcode and its immediate.
    fn smi_form(op: BinOp, k: i32) -> Option<(Op, i32)> {
        Some(match op {
            BinOp::Add => (Op::AddSmi, k),
            BinOp::Sub => (Op::SubSmi, k),
            BinOp::Mul => (Op::MulSmi, k),
            BinOp::Div => (Op::DivSmi, k),
            BinOp::Shl => (Op::ShiftLeftSmi, k),
            BinOp::Sar => (Op::ShiftRightSmi, k),
            BinOp::Shr => (Op::ShiftRightLogicalSmi, k),
            BinOp::Mod => (Op::ModSmi, k),
            BinOp::BitAnd => (Op::BitAndSmi, k),
            BinOp::BitOr => (Op::BitOrSmi, k),
            BinOp::Eq => (Op::TestEqualSmi, k),
            _ => return None,
        })
    }

    /// For `x === undefined`, `null === x`, `x == null`, … (`op` `==` or
    /// `===`): `x` and the test of it.
    fn nullish_test<'e, 'x>(op: BinOp, l: &'e Expr<'x>, r: &'e Expr<'x>) -> Option<(&'e Expr<'x>, Op)> {
        let constant = |e: &Expr| match &e.kind {
            ExprKind::Null => Some(Op::TestNull),
            // `undefined` names the global (it can't be reassigned, but a
            // local may shadow it).
            ExprKind::Ident(n) if &**n == "undefined" => Some(Op::TestUndefined),
            _ => None,
        };
        let (x, c) = match (constant(l), constant(r)) {
            (_, Some(c)) => (l, c),
            (Some(c), None) => (r, c),
            _ => return None,
        };
        match op {
            BinOp::StrictEq => Some((x, c)),
            // (Not with an [[IsHTMLDDA]] object about, which `==` finds
            // equal to both and `TestNullish` doesn't: see
            // `super::set_html_dda`.)
            BinOp::Eq if !super::html_dda() => Some((x, Op::TestNullish)),
            _ => None,
        }
    }

    /// The register form of `op`: `r OP acc`.
    fn reg_form(op: BinOp) -> Option<Op> {
        Some(match op {
            BinOp::Add => Op::Add,
            BinOp::Sub => Op::Sub,
            BinOp::Mul => Op::Mul,
            BinOp::Div => Op::Div,
            BinOp::Lt => Op::TestLessThan,
            BinOp::Gt => Op::TestGreaterThan,
            BinOp::Le => Op::TestLessThanOrEqual,
            BinOp::Ge => Op::TestGreaterThanOrEqual,
            BinOp::Eq => Op::TestEqual,
            BinOp::StrictEq => Op::TestStrictEqual,
            BinOp::Mod => Op::Mod,
            BinOp::BitAnd => Op::BitAnd,
            BinOp::BitOr => Op::BitOr,
            BinOp::BitXor => Op::BitXor,
            BinOp::Shl => Op::ShiftLeft,
            BinOp::Sar => Op::ShiftRight,
            BinOp::Shr => Op::ShiftRightLogical,
            BinOp::Instanceof => Op::TestInstanceOf,
            BinOp::In => Op::TestIn,
            _ => return None,
        })
    }

    fn binary(&mut self, op: BinOp, l: &Expr, r: &Expr, pos: Pos) -> R<()> {
        if let Some((sop, k)) = smi(r).and_then(|k| Self::smi_form(op, k)) {
            self.value(l)?;
            self.emit(sop, &[Arg::Imm(k)]);
            return Ok(());
        }
        // `k * x` is `x * k`: multiplication of numbers commutes, and a
        // literal has no side effects to order.
        if op == BinOp::Mul
            && let Some(k) = smi(l)
        {
            self.value(r)?;
            self.emit(Op::MulSmi, &[Arg::Imm(k)]);
            return Ok(());
        }
        // `x === undefined`, `x == null`, …: a test of one value.
        if let Some((x, test)) = Self::nullish_test(op, l, r) {
            self.value(x)?;
            self.emit(test, &[]);
            return Ok(());
        }
        if matches!(op, BinOp::Ne | BinOp::StrictNe) {
            // `l != r` has no opcode: branch on `l == r`.
            let (lt, lf, end) = (self.label(), self.label(), self.label());
            self.test_binary(op, l, r, lt, lf, Fall::True, pos)?;
            self.bind(lt);
            self.emit(Op::LdaTrue, &[]);
            self.jump(end);
            self.bind(lf);
            self.emit(Op::LdaFalse, &[]);
            self.bind(end);
            return Ok(());
        }
        // (`**` has no opcode: a runtime helper's.)
        if op == BinOp::Exp {
            let mark = self.temp;
            let t = self.alloc(pos)?;
            self.into(l, t)?;
            let u = self.alloc(pos)?;
            self.into(r, u)?;
            self.intrinsic("exp", t, 2);
            self.temp = mark;
            return Ok(());
        }
        let Some(rop) = Self::reg_form(op) else {
            return unsupported(pos, format!("the operator `{}`", op.symbol()));
        };
        let lr = self.reg(l, &[r])?;
        self.value(r)?;
        self.emit(rop, &[Arg::Reg(lr)]);
        Ok(())
    }

    /// The accumulator `OP` `v`, where the accumulator holds the left
    /// operand (of a compound assignment).
    fn apply(&mut self, op: BinOp, v: &Expr, pos: Pos) -> R<()> {
        if let Some((sop, k)) = smi(v).and_then(|k| Self::smi_form(op, k)) {
            self.emit(sop, &[Arg::Imm(k)]);
            return Ok(());
        }
        if op == BinOp::Exp {
            let mark = self.temp;
            let t = self.alloc(pos)?;
            self.star(t);
            let u = self.alloc(pos)?;
            self.into(v, u)?;
            self.intrinsic("exp", t, 2);
            self.temp = mark;
            return Ok(());
        }
        let Some(rop) = Self::reg_form(op) else {
            return unsupported(pos, format!("the operator `{}=`", op.symbol()));
        };
        let t = self.alloc(pos)?;
        self.star(t);
        self.value(v)?;
        self.emit(rop, &[Arg::Reg(t)]);
        Ok(())
    }

    fn assign(&mut self, op: Option<BinOp>, t: &Expr, v: &Expr, pos: Pos) -> R<()> {
        match &t.kind {
            ExprKind::Ident(n) if op.is_some() && self.in_with(n) => self.with_compound(n, op.unwrap(), v, pos),
            ExprKind::Ident(n) if self.in_with(n) => self.with_assign(n, v, pos),
            ExprKind::Ident(n) if op.is_none() && !literal(v) && self.may_be_unresolvable(n, t.pos) => {
                // (Strict code's store to a global: resolved before `v`
                // runs, which may make it; unresolvable then, a
                // ReferenceError after `v` (ECMA-262 13.15.2: the
                // reference evaluated first; PutValue).)
                let mark = self.temp;
                let r = self.global_ref(n, pos)?;
                self.value(v)?;
                let val = self.alloc(pos)?;
                self.star(val);
                self.global_put(r, n, val, t.pos)?;
                self.temp = mark;
                Ok(())
            }
            ExprKind::Ident(n) if op.is_none() && literal(v) && self.is_global_binding(n, t.pos) => {
                self.value(v)?;
                self.global(Op::StaGlobalAssign, n);
                Ok(())
            }
            ExprKind::Ident(n) if op.is_none() && self.is_global_binding(n, t.pos) => {
                let mark = self.temp;
                let res = self.alloc(pos)?;
                self.global(Op::ResolveGlobal, n);
                self.star(res);
                self.value(v)?;
                self.global_reg(Op::StaGlobalResolved, res, n);
                self.temp = mark;
                Ok(())
            }
            ExprKind::Ident(n) => {
                match (op, self.resolve(n, t.pos)?) {
                    (None, _) => self.value(v)?,
                    // `x op= v` with `x` in a register: `v`, then `Op r_x`.
                    // (Not if `v` may change `x` first: a closure capturing
                    // it, or `arguments` aliasing it, in a call `v` makes.)
                    (Some(op), Var::Reg(r))
                        if smi(v).and_then(|k| Self::smi_form(op, k)).is_none()
                            && !self.needs_check(n, t.pos)
                            && Self::reg_form(op).is_some()
                            && !assigns(v, n)
                            && !self.scopes.captured[self.index].contains(&&**n)
                            && !(arguments_object(self.p, self.index) && self.f.params.iter().any(|p| **p == **n)) =>
                    {
                        self.value(v)?;
                        self.emit(Self::reg_form(op).unwrap(), &[Arg::Reg(r)]);
                    }
                    (Some(op), _) => {
                        self.value(t)?;
                        self.apply(op, v, pos)?;
                    }
                }
                self.store_var(n, t.pos)
            }
            ExprKind::SuperMember(home, k, this) => {
                let mark = self.temp;
                let h = self.alloc(pos)?;
                self.load_home(home, pos)?;
                self.star(h);
                let kr = self.alloc(pos)?;
                let vr = self.alloc(pos)?;
                let tr = self.alloc(pos)?;
                // (`this` resolved before the key is evaluated, the base
                // after: the reference's, which the value can't change.)
                self.into(this, tr)?;
                self.into(k, kr)?;
                self.intrinsic("super_ref_base", h, 1);
                self.star(h);
                match op {
                    None => self.value(v)?,
                    Some(op) => {
                        // (The key converted once, by GetValue.)
                        self.intrinsic("super_ref_key", h, 2);
                        self.star(kr);
                        let m2 = self.temp;
                        let g = self.alloc(pos)?;
                        self.mov(h, g);
                        let g2 = self.alloc(pos)?;
                        self.mov(kr, g2);
                        let g3 = self.alloc(pos)?;
                        self.mov(tr, g3);
                        self.intrinsic("super_get_at", g, 3);
                        self.temp = m2;
                        self.apply(op, v, pos)?;
                    }
                }
                self.star(vr);
                // `[base, key, value, this]`
                let order = self.alloc(pos)?;
                let o2 = self.alloc(pos)?;
                let o3 = self.alloc(pos)?;
                let o4 = self.alloc(pos)?;
                self.mov(h, order);
                self.mov(kr, o2);
                self.mov(vr, o3);
                self.mov(tr, o4);
                // (Sloppy code's failure silent.)
                let name = if self.f.strict { "super_set_at" } else { "super_set_at_sloppy" };
                self.intrinsic(name, order, 4);
                self.temp = mark;
                Ok(())
            }
            ExprKind::Member(o, name) => {
                let ro = self.reg(o, &[v])?;
                match op {
                    None => self.value(v)?,
                    Some(op) => {
                        self.member(Op::GetNamed, ro, name)?;
                        self.apply(op, v, pos)?;
                    }
                }
                self.member(Op::SetNamed, ro, name)?;
                Ok(())
            }
            ExprKind::Index(o, k) => {
                let ro = self.reg(o, &[k, v])?;
                let rk = self.reg(k, &[v])?;
                match op {
                    None => self.value(v)?,
                    Some(op) => {
                        self.ldar(rk);
                        let read = self.keyed_read(ro);
                        self.apply(op, v, pos)?;
                        self.keyed_write(ro, rk, read);
                        return Ok(());
                    }
                }
                let ic = self.auto_ic("[]keyed");
                self.emit(Op::SetKeyed, &[Arg::Reg(ro), Arg::Reg(rk), ic]);
                Ok(())
            }
            ExprKind::Call(..) => self.invalid_target(t),
            _ => unreachable!("the parser checks assignment targets"),
        }
    }

    /// Whether a store to `name` in strict code, its reference resolved
    /// before the value runs, may find the reference unresolvable when
    /// the value has made it resolvable (`--strict-global-check`, see
    /// `js::set_global_store_check`): a global property, but for the
    /// global scope's `let`s, `const`s and classes, which no code deletes.
    /// (A `var`'s or function's property may be configurable, so deleted:
    /// an `eval`'s, or a script's `var` over a configurable property that
    /// existed before, which CreateGlobalVarBinding leaves as it was.)
    fn may_be_unresolvable(&self, name: &str, pos: Pos) -> bool {
        super::global_store_check()
            && self.f.strict
            && !global_lexical(self.p, name)
            && matches!(self.resolve(name, pos), Ok(Var::Global))
    }

    /// Global `name` resolved (ResolveBinding, before the value to store
    /// runs: [`Self::may_be_unresolvable`]): its name and whether it was
    /// resolvable, in two registers from the one returned.
    fn global_ref(&mut self, name: &str, pos: Pos) -> R<u8> {
        let k = self.alloc(pos)?;
        self.string(original(name));
        self.star(k);
        let found = self.alloc(pos)?;
        self.intrinsic("global_resolvable", k, 1);
        self.star(found);
        Ok(k)
    }

    /// PutValue of `v` into global `name` resolved in `r` by
    /// [`Self::global_ref`]: a ReferenceError if it was unresolvable
    /// then (`acc` the value).
    fn global_put(&mut self, r: u8, name: &str, v: u8, pos: Pos) -> R<()> {
        let ok = self.label();
        self.ldar(r + 1);
        self.jump_if(Jmp::True, ok);
        self.intrinsic("throw_not_defined", r, 1);
        self.bind(ok);
        self.ldar(v);
        self.store_var(name, pos)
    }

    /// `++t` or `--t` (`d` = ±1), leaving the new value in the accumulator.
    /// `++t` / `--t`; with `postfix`, `t++` / `t--` whose value is used: the
    /// old value, as a number, ends in `acc`.
    /// A call as an assignment's target (sloppy code, Annex B): made,
    /// then a `ReferenceError`.
    fn invalid_target(&mut self, call: &Expr) -> R<()> {
        self.effect(call)?;
        let first = self.temp as u8;
        self.intrinsic("throw_invalid_target", first, 0);
        Ok(())
    }

    fn update(&mut self, t: &Expr, d: i8, postfix: bool, pos: Pos) -> R<()> {
        let mark = self.temp;
        let old = if postfix { Some(self.alloc(pos)?) } else { None };
        let step = |g: &mut Self| {
            if let Some(o) = old {
                g.emit(Op::ToNumeric, &[]);
                g.star(o);
            }
            g.emit(if d > 0 { Op::Inc } else { Op::Dec }, &[]);
        };
        match &t.kind {
            ExprKind::Ident(n) if self.in_with(n) => {
                // (The reference is resolved once: `name` in the object
                // that has it, read and written there.)
                let end = self.with_lookup(
                    n,
                    pos,
                    &mut |g, r| {
                        let m0 = g.temp;
                        g.with_get(r, n, pos)?;
                        step(g);
                        if g.f.strict {
                            // (Strict code: the property gone meanwhile is an
                            // error.)
                            let m = g.temp;
                            let val = g.alloc(pos)?;
                            g.star(val);
                            let a = g.alloc(pos)?;
                            g.mov(r, a);
                            let k = g.alloc(pos)?;
                            g.string(original(n));
                            g.star(k);
                            let v2 = g.alloc(pos)?;
                            g.mov(val, v2);
                            g.intrinsic("with_set_strict", a, 3);
                            g.temp = m;
                        } else if g.found_scope {
                            g.named(Op::SetNamed, r, original(n));
                        } else {
                            g.with_set_sloppy(r, n, None, pos)?;
                        }
                        g.temp = m0;
                        Ok(())
                    },
                    &mut |g| {
                        g.value_inner(&Expr { kind: ExprKind::Ident(n.clone()), pos })?;
                        step(g);
                        g.store_var(n, pos)
                    },
                )?;
                self.bind(end);
            }
            ExprKind::Ident(n) => {
                self.value(t)?;
                step(self);
                self.store_var(n, pos)?;
            }
            ExprKind::Member(o, name) => {
                let ro = self.reg(o, &[])?;
                self.member(Op::GetNamed, ro, name)?;
                step(self);
                self.member(Op::SetNamed, ro, name)?;
            }
            ExprKind::Index(o, k) => {
                let ro = self.reg(o, &[k])?;
                let rk = self.reg(k, &[])?;
                self.ldar(rk);
                let read = self.keyed_read(ro);
                step(self);
                self.keyed_write(ro, rk, read);
            }
            ExprKind::SuperMember(..) => {
                // `[base, key, this]` read (the key converted once), then
                // `[base, key, v, this]` set.
                let h = self.super_ref(t, pos)?;
                self.super_ref_get(h);
                step(self);
                self.super_store(h, pos)?;
            }
            ExprKind::Call(..) => self.invalid_target(t)?,
            _ => unreachable!("the parser checks increment targets"),
        }
        if let Some(o) = old {
            self.ldar(o);
        }
        self.temp = mark;
        Ok(())
    }

    /// A call, or with `new`, a construction. The callee goes in a
    /// temporary, the receiver (for a method call) and the arguments in
    /// consecutive ones after it; a single argument already in a register
    /// is passed in place.
    fn call(&mut self, f: &Expr, args: &[Expr], new: bool, pos: Pos) -> R<()> {
        let tail = !new && self.tail.contains(&(std::ptr::from_ref(f) as usize));
        // `o.m?.()`: the method (with `o` its `this`) checked.
        let (f, optional) = match &f.kind {
            ExprKind::Optional(m)
                if !new && (is_method(m) || matches!(&m.kind, ExprKind::Chain(m) if is_method(m))) =>
            {
                (&**m, true)
            }
            _ => (f, false),
        };
        // `(o?.m)()`: the method (with `o` its `this` too), undefined if
        // the chain ends early.
        let (f, chain) = match &f.kind {
            ExprKind::Chain(m) if !new && is_method(m) => (&**m, true),
            _ => (f, false),
        };
        // (A script's: where it sees lexical bindings, its own `let`s and
        // the like, which an ordinary call of the global `eval` wouldn't.)
        // (Not its top level's, the global scope's, which an indirect one
        // sees too.)
        let p = self.p;
        let in_with = self.withs.iter().any(|w| w.starts_with("%w"));
        let script_lexicals = || {
            matches!(args.last(), Some(Expr { kind: ExprKind::Intrinsic("%eval_scope", v), .. })
                if v.iter().any(|e| matches!(&e.kind, ExprKind::Ident(n) if !global_lexical(p, n))))
                // (Or in a `with`, whose object it sees.)
                || in_with
        };
        // (A sloppy script's own seeing none but those: an ordinary call,
        // without what the parser passes for them.)
        let args = match args.split_last() {
            Some((Expr { kind: ExprKind::Intrinsic("%eval_scope", _), .. }, rest))
                if self.index == 0 && !self.p.direct_eval && !self.f.strict && !script_lexicals() =>
            {
                rest
            }
            _ => args,
        };
        if let ExprKind::Ident(n) = &f.kind
            && &**n == "eval"
            && !new
            && self.f.has_eval
            // (A sloppy script's own, with no block-scoped names, an
            // indirect one's; a strict script's has its own `var`s.)
            && (self.index != 0 || self.p.direct_eval || self.f.strict || script_lexicals())
        {
            // Direct `eval`: `[eval, source, scope object, this, strict,
            // in parameters, scope for its declarations, (`EVAL_THIS`) the
            // receiver, with objects…]`.
            // The scope object it looks names up in: the function's (with
            // its parameters and `var`s), under one of the other bindings
            // it sees (block-scoped ones, enclosing functions' variables),
            // accessors of the variables themselves (or, for one the
            // bindings' function has no upvalue of, a copy whose value the
            // binding takes back after).
            let (args, visible): (&[Expr], &[Expr]) = match args.split_last() {
                Some((Expr { kind: ExprKind::Intrinsic("%eval_scope", v), .. }, rest)) => (rest, v),
                _ => (args, &[]),
            };
            // (Its bindings' function last: see `Parser::eval_bindings`.)
            let (carrier, visible) = match visible.split_last() {
                Some((Expr { kind: ExprKind::Function(f), .. }, rest)) => (Some(*f), rest),
                _ => (None, visible),
            };
            let mark = self.temp;
            // (In a `with`, the object `eval` is found on, else undefined:
            // the `this` of an `eval` not the builtin, `EVAL_THIS`, as for
            // `with_call`. Not an `eval`'s scope object's.)
            let receiver =
                if self.in_with("eval") && self.withs[self.with_skip("eval")..].iter().any(|w| w.starts_with("%w")) {
                    Some(self.alloc(pos)?)
                } else {
                    None
                };
            let fr = self.alloc(pos)?;
            match receiver {
                Some(rr) => {
                    self.emit(Op::LdaUndefined, &[]);
                    self.star(rr);
                    let end = self.with_lookup(
                        "eval",
                        pos,
                        &mut |g, r| {
                            g.with_get(r, "eval", pos)?;
                            g.star(fr);
                            if !g.found_scope {
                                g.mov(r, rr);
                            }
                            Ok(())
                        },
                        &mut |g| {
                            g.value_inner(f)?;
                            g.star(fr);
                            Ok(())
                        },
                    )?;
                    self.bind(end);
                }
                None => self.into(f, fr)?,
            }
            // (With a spread, or other than one: all of them in an array,
            // `EVAL_ARGS`, the source its first (undefined if none), or for
            // an `eval` not the builtin the call's arguments.)
            let src = self.alloc(pos)?;
            let packed = args.len() != 1 || args.iter().any(|a| matches!(a.kind, ExprKind::Spread(_)));
            if packed {
                self.args_array(args, src, pos)?;
            } else {
                self.into(&args[0], src)?;
            }
            // In tail position (with tail calls on), a call of what isn't
            // the builtin `eval`, which isn't a direct eval (ECMA-262
            // 13.3.6.1 steps 6.a, 9), is a tail call (EvaluateCall,
            // 13.3.6.2 step 7), with `this` as below (`EVAL_THIS`); its
            // result returned as the `return` would. (Not with the
            // arguments in an array.)
            if tail && !packed {
                let (direct, window) = (self.label(), self.temp);
                self.intrinsic("is_eval", fr, 1);
                self.jump_if(Jmp::True, direct);
                let ic = self.auto_ic(Op::Call.name());
                match receiver {
                    Some(rr) => {
                        let w = self.alloc(pos)?;
                        self.alloc(pos)?;
                        self.mov(rr, w);
                        self.mov(src, w + 1);
                        self.emit(Op::TailCall, &[Arg::Reg(fr), Arg::Reg(w), Arg::Count(1), ic]);
                    }
                    None => self.emit(Op::TailCallUndefined, &[Arg::Reg(fr), Arg::Reg(src), Arg::Count(1), ic]),
                }
                self.emit(Op::Return, &[]);
                self.bind(direct);
                // (The direct eval's operands follow `src`.)
                self.temp = window;
            }
            let packed = if packed { EVAL_ARGS } else { 0 };
            // A strict script's own: an indirect one's, strict (its
            // `var`s its own, no `new.target`, the global names).
            if self.index == 0 && !self.p.direct_eval && !script_lexicals() {
                let flags = self.alloc(pos)?;
                self.emit(Op::LdaSmi, &[Arg::Imm(packed as i32)]);
                self.star(flags);
                self.intrinsic("strict_eval", fr, 3);
                self.temp = mark;
                return Ok(());
            }
            // The bindings: the parser's, then the enclosing functions'
            // variables none of those shadows (none with no variable here).
            // (Block-scoped ones first, then the enclosing functions':
            // those a `var` of the function's by the name, which an `eval`
            // may declare, shadows.)
            // Each binding's: a kind (see `intrinsics::eval_scope`), and the
            // index of the upvalue of the bindings' function that is it (an
            // accessor of the scope object reads and writes it), if any.
            let mut bindings: Vec<(&str, &str, i32)> = visible
                .chunks(3)
                .filter_map(|t| match (&t[0].kind, &t[1].kind, &t[2].kind) {
                    // (An enclosing function's, past the function's own
                    // variables: to the `eval` as an enclosing function's
                    // variable, which a `var` it declares shadows.)
                    (ExprKind::Str(o), ExprKind::Ident(v), ExprKind::Num(k)) if *k as u8 & EVAL_OUTER != 0 => {
                        Some((o.as_str(), &**v, (*k as u8 & !EVAL_OUTER) as i32))
                    }
                    (ExprKind::Str(o), ExprKind::Ident(v), ExprKind::Num(k)) => {
                        Some((o.as_str(), &**v, *k as i32 | EVAL_BLOCK_SCOPED as i32))
                    }
                    _ => None,
                })
                .collect();
            // (Block-scoped first: an enclosing function's after.)
            bindings.sort_by_key(|b| b.2 & EVAL_BLOCK_SCOPED as i32 == 0);
            let lexical = bindings.iter().filter(|b| b.2 & EVAL_BLOCK_SCOPED as i32 != 0).count();
            // (A function expression's own name, the function's or an
            // enclosing one's, is funcEnv's binding, outside the function's
            // variables: as an enclosing function's, but immutable.)
            if let Some(n) = own_name(self.p, self.index)
                && !bindings.iter().any(|(o, ..)| *o == n)
            {
                bindings.push((n, n, EVAL_NAME as i32));
            }
            for (n, v) in eval_outer_names(self.p, self.decls, self.index) {
                if !bindings.iter().any(|(o, ..)| *o == n) {
                    let kind = if n == v && self.own_name_binding(n) { EVAL_NAME } else { 0 };
                    bindings.push((n, v, kind as i32));
                }
            }
            let mut kept: Vec<(&str, &str, i32, Option<usize>)> = Vec::new();
            let mut nlex = 0;
            for (i, b) in bindings.into_iter().enumerate() {
                let var = self.resolve(b.1, pos)?;
                if !matches!(var, Var::Global) {
                    let mut up = carrier.and_then(|f| self.scopes.upvalues[f].iter().position(|&u| u == b.1));
                    // (One in a box: see `boxed_lexicals`.)
                    let mut k = Some(self.index);
                    while let Some(j) = k.filter(|&j| !self.decls[j].contains(&b.1)) {
                        k = self.p.functions[j].parent;
                    }
                    // (Not one in the scope object of an enclosing
                    // function's `eval`s, which is on the chain (see
                    // `eval_scopes`): the code finds it there, live. A
                    // copy put back after would undo its writes, and a
                    // closure's it calls.)
                    if let Some(j) = k.filter(|&j| j != self.index && j != 0 && self.p.functions[j].has_eval)
                        && self.overflows[j].contains(&b.1)
                        && !self.p.lexicals.contains_key(b.1)
                        && (!in_body_env(self.p, j, b.1) || in_body(self.p, self.index, j))
                    {
                        continue;
                    }
                    let mut boxed = k.is_some_and(|j| self.boxed[j].contains(&b.1));
                    // (A module's own, in its scope object: that its box.
                    // So a script's block-scoped one past its registers,
                    // in its scope object (see `generate_with`): kept a
                    // binding with its kind, the `const`'s and the dead
                    // zone's checks.)
                    let script_spilled = k == Some(0) && self.overflows[0].contains(&b.1);
                    if script_spilled || self.p.lexicals.get(b.1).is_some_and(|l| l.module_top) {
                        let env = match var {
                            Var::Scope(_) => Some(ENV),
                            Var::ScopeUpvalue(u) => Some(self.scopes.upvalues[self.index][u as usize]),
                            _ => None,
                        };
                        if let Some(env) = env {
                            up = carrier.and_then(|f| self.scopes.upvalues[f].iter().position(|&u| u == env));
                            boxed = true;
                        }
                    }
                    kept.push((b.0, b.1, b.2 | if boxed { EVAL_BOXED as i32 } else { 0 }, up));
                    nlex += (i < lexical) as i32;
                }
            }
            // Each binding the bindings function's upvalue: its code is
            // compiled for them, its upvalues theirs (see
            // `intrinsics::direct_eval_bound`), no scope object made. (Not
            // with bindings in one box, a module's scope object: one
            // upvalue each.)
            let bound = carrier.filter(|_| {
                !kept.is_empty()
                    && self.index != 0
                    && kept.iter().enumerate().all(|(i, b)| b.3.is_some() && kept[..i].iter().all(|c| c.3 != b.3))
            });
            // The scopes around the call, outermost first, which its code
            // looks names up in as in `with`s' objects (see
            // `parse::parse_pass`): those of the `with` statements, the
            // function's scope object (`d`, where the `eval` declares its
            // `var`s), the scope objects of an enclosing `eval`'s code, as
            // they enclose it; and, but for bound ones, a scope object of
            // the bindings for each place among them that some are, inside
            // the scopes outside their declarations (see `with_skip`), so
            // that a `with`'s object outside a binding doesn't shadow it.
            // (A script's, a module's top level: the scope object first.)
            // (Not the eval's code's own scope object of sloppy code, which
            // its `var`s aren't in: empty.)
            let top = self.index == 0 && self.p.direct_eval;
            let own = self.p.direct_eval && self.p.functions[0].strict;
            // (From a body whose `var`s are apart, those its declarations',
            // the parameters' a scope around: see `split_env`.)
            let body = self.withs.iter().any(|w| &**w == EVAL_BODY);
            let mut entries: Vec<(char, Name)> = self
                .withs
                .iter()
                .filter(|w| own || &***w != "%e1")
                .map(|w| match &**w {
                    w if w == EVAL_SCOPE && body => ('s', w.into()),
                    w if w == EVAL_BODY || (w == EVAL_SCOPE && !body) || (top && w == "%e2") => ('d', Name::from("")),
                    w if w.starts_with("%w") => ('w', w.into()),
                    w => ('s', w.into()),
                })
                .collect();
            let lead = usize::from(!entries.iter().any(|e| e.0 == 'd'));
            if lead == 1 {
                entries.insert(0, ('d', Name::from("")));
            }
            // (Past the `with`s outside it, of those among them. The home
            // object's, a hidden variable's, inside those of the method:
            // an enclosing `eval`'s code's, in another method, outside.)
            let mut method = self.index;
            while self.p.functions[method].arrow && method != 0 {
                method = self.p.functions[method].parent.unwrap_or(0);
            }
            let at: Vec<usize> = kept
                .iter()
                .map(|b| {
                    let skip = if b.0 == EVAL_HOME_BINDING {
                        self.p.functions[method].withs.len()
                    } else {
                        self.with_skip(b.1)
                    };
                    let outside = &self.withs[..skip.min(self.withs.len())];
                    outside.iter().filter(|w| own || &***w != "%e1").count() + lead
                })
                .collect();
            let mut groups: Vec<usize> = if bound.is_some() { Vec::new() } else { at.clone() };
            groups.sort_unstable();
            groups.dedup();
            // (`Err(p)`: the scope object of the bindings at `p`.)
            let mut chain: Vec<Result<usize, usize>> = Vec::new();
            for i in 0..=entries.len() {
                if groups.contains(&i) {
                    chain.push(Err(i));
                }
                if i < entries.len() {
                    chain.push(Ok(i));
                }
            }
            let shape: String = chain.iter().map(|e| e.map_or('s', |i| entries[i].0)).collect();
            // (A short one as a number, two bits a scope after a leading
            // one: see `vm::EvalChain::of_number`.)
            let s = self.alloc(pos)?;
            if shape.len() <= 14 {
                let code = |k| match k {
                    'w' => 1,
                    's' => 2,
                    _ => 3,
                };
                self.lda_smi(shape.chars().fold(1, |n, k| n << 2 | code(k)));
            } else {
                self.string(&shape);
            }
            self.star(s);
            let this = self.alloc(pos)?;
            let mut method = self.index;
            while self.p.functions[method].arrow {
                method = self.p.functions[method].parent.unwrap();
            }
            if self.f.arrow && method == 0 && self.p.eval_live_this {
                // (An arrow's of an `eval`'s code reading its caller's
                // `this` binding, which the `eval`'s code reads too.)
                self.emit(Op::LdaUndefined, &[]);
            } else if self.f.arrow {
                // (Not checked: in a derived class's constructor before
                // `super()`, its code's `this` is, see `Gen::eval_this`.)
                self.load_raw("%this", pos)?;
            } else {
                self.ldar(0);
            }
            self.star(this);
            // Whether the caller is strict (`EVAL_STRICT`), and has a
            // `new.target` (`EVAL_NEW_TARGET`): a function's, not one of
            // a script's or a module's top level, for an arrow there.
            let mut k = self.index;
            while self.p.functions[k].arrow {
                k = self.p.functions[k].parent.unwrap();
            }
            let new_target =
                if k == 0 { self.p.direct_eval && self.p.eval_new_target } else { !self.p.functions[k].module };
            let strict = self.alloc(pos)?;
            // Whether the scope for the declarations, below, is the
            // global environment record (`EVAL_GLOBAL_DECL`): a script's
            // top level, which `!top` leaves of the code at index 0 (an
            // `eval`'s code's own scope object is `%e2`), less a module's,
            // whose `var`s are its own environment's.
            let global_decl = !top && self.index == 0 && !self.f.module;
            let flags = if self.f.strict { EVAL_STRICT } else { 0 }
                | if new_target { EVAL_NEW_TARGET } else { 0 }
                | packed
                | if receiver.is_some() { EVAL_THIS } else { 0 }
                | if self.p.functions[k].home.is_some() { EVAL_HOME } else { 0 }
                | if self.p.functions[k].class_kind == 3 || (k == 0 && self.p.eval_live_this) {
                    EVAL_LIVE_THIS
                } else {
                    0
                }
                | if self.p.initializers.contains(&k) || (k == 0 && self.p.eval_field) { EVAL_FIELD } else { 0 }
                | if self.p.eval_privates
                    || visible.chunks(3).any(|t| matches!(&t[0].kind, ExprKind::Str(n) if n.starts_with('#')))
                {
                    EVAL_PRIVATE
                } else {
                    0
                }
                | if global_decl { EVAL_GLOBAL_DECL } else { 0 };
            self.emit(Op::LdaSmi, &[Arg::Imm(flags as i32)]);
            self.star(strict);
            let params = self.alloc(pos)?;
            // In parameter expressions, the names the eval's code may not
            // declare a `var` by: the parameters are bound in an
            // environment of their own between it and its varEnv, with
            // `arguments` (ES2026 10.2.11 FunctionDeclarationInstantiation;
            // an arrow has no `arguments` of its own), so it
            // is a SyntaxError (19.2.1.3 EvalDeclarationInstantiation step
            // 3.d), and no Annex B `var` is made for a function by the
            // name (B.3.2.3). In an `eval`'s code, outside its functions,
            // `true`: that `eval`'s names, its own `var`s' varEnv the
            // same (see `intrinsics::eval_param_names`). Else `false`.
            if self.in_params {
                let mut names: Vec<&str> = self.f.param_bound.iter().map(|n| &**n).collect();
                if !self.f.arrow {
                    names.push("arguments");
                }
                self.string(&names.join(" "));
            } else if top {
                self.emit(Op::LdaTrue, &[]);
            } else {
                self.emit(Op::LdaFalse, &[]);
            }
            self.star(params);
            let decl = self.alloc(pos)?;
            if top {
                // (`eval` in `eval`'s code: its declarations the function's
                // scope object's, as the `eval`'s: see
                // `intrinsics::direct_eval`.)
                self.load_raw("%e2", pos)?;
            } else if global_decl {
                // (A script's: its `var`s are the global object's. The
                // register holds `this`, for the scope chain; which object
                // the declarations go to is `EVAL_GLOBAL_DECL`, not this
                // value, which is the receiver where the host installed
                // one.)
                self.ldar(0);
            } else if self.index == 0 {
                // (A module's top level: register 0 is `undefined` there,
                // and its `var`s are its own environment's.)
                self.ldar(0);
            } else {
                self.ldar(self.locals[if body { BODY_ENV } else { ENV }]);
            }
            self.star(decl);
            if let Some(rr) = receiver {
                let r = self.alloc(pos)?;
                self.mov(rr, r);
            }
            let mut group_regs = Vec::new();
            for e in &chain {
                let r = self.alloc(pos)?;
                match *e {
                    Ok(i) if entries[i].0 == 'd' => self.ldar(decl),
                    Ok(i) => self.load_raw(&entries[i].1.clone(), pos)?,
                    Err(p) => {
                        group_regs.push((p, r));
                        self.emit(Op::LdaUndefined, &[]);
                    }
                }
                self.star(r);
            }
            let nargs = (7 + receiver.is_some() as usize + chain.len()) as u8;
            if kept.is_empty() {
                self.intrinsic("direct_eval", fr, nargs);
                self.temp = mark;
                return Ok(());
            }
            // What the bindings are: the block-scoped count, the bindings
            // function's upvalues, and each binding's kind, upvalue (`-`
            // if none: its value in registers, see `intrinsics::eval_scope`),
            // place among the scopes and name (a boxed one's box's key
            // after a tab).
            let mut desc = format!("{nlex} {}\n", carrier.map_or(0, |cf| self.scopes.upvalues[cf].len()));
            for (&(o, v, kind, up), p) in kept.iter().zip(&at) {
                let key = if kind & EVAL_BOXED as i32 != 0 { format!("\t{}", self.env_key(v)) } else { String::new() };
                let up = up.map_or("-".to_string(), |u| u.to_string());
                desc.push_str(&format!("{kind} {up} {p} {o}{key}\n"));
            }
            // Then the bindings function, the description and the site's
            // number.
            if let Some(cf) = bound {
                let c = self.alloc(pos)?;
                debug_assert_eq!(c as usize, fr as usize + nargs as usize);
                self.closure(cf);
                self.star(c);
                let d = self.alloc(pos)?;
                self.string(&desc);
                self.star(d);
                // (Its number: the key its code is kept by, with its source.)
                static SITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
                let n = self.alloc(pos)?;
                self.constant(Constant::Number(SITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) as f64));
                self.star(n);
                self.intrinsic("direct_eval_bound", fr, nargs + 3);
                self.temp = mark;
                return Ok(());
            }
            // Else the scope objects of them: the bindings with an upvalue
            // by the description, the others by their values, in parts of
            // so many registers. (Any number of bindings: #173.)
            let m2 = self.temp;
            let c = self.alloc(pos)?;
            match carrier {
                Some(f) if kept.iter().any(|b| b.3.is_some()) => self.closure(f),
                _ => self.emit(Op::LdaUndefined, &[]),
            }
            self.star(c);
            let d = self.alloc(pos)?;
            self.string(&desc);
            self.star(d);
            let m4 = self.temp;
            for &(p, g) in &group_regs {
                let valued: Vec<_> =
                    kept.iter().zip(&at).filter(|(b, q)| b.3.is_none() && **q == p).map(|(b, _)| *b).collect();
                // (Four registers each, in the room left past those in use,
                // with some for loading an import's holder or a value.)
                let part_size = (256usize.saturating_sub(self.temp + 12) / 4).clamp(1, 48);
                for part in valued.chunks(part_size).chain(valued.is_empty().then_some(&[][..])) {
                    let first = self.alloc(pos)?;
                    self.lda_smi(p as i32);
                    self.star(first);
                    for from in [c, d, g] {
                        let r = self.alloc(pos)?;
                        self.mov(from, r);
                    }
                    for &(o, v, kind, _) in part {
                        let k = self.alloc(pos)?;
                        self.string(o);
                        self.star(k);
                        // (An imported binding's the object holding it, read
                        // by its accessor: live, and not assignable, #151.)
                        let r = self.alloc(pos)?;
                        let var = self.alloc(pos)?;
                        let tag = match self.p.imports.get(v) {
                            Some(imp) => {
                                let (holder, slot, prop) = (imp.holder.clone(), imp.slot, imp.prop.clone());
                                match prop {
                                    Some(p) => self.string(&p),
                                    None => self.emit(Op::LdaUndefined, &[]),
                                }
                                self.star(var);
                                self.load_raw(&holder, pos)?;
                                if let Some(slot) = slot {
                                    self.star(r);
                                    self.lda_smi(slot as i32);
                                    let ic = self.auto_ic("[]keyed");
                                    self.emit(Op::GetKeyed, &[Arg::Reg(r), ic]);
                                }
                                EVAL_IMPORT
                            }
                            None => {
                                self.emit(Op::LdaUndefined, &[]);
                                self.star(var);
                                self.load_raw(v, pos)?;
                                EVAL_DATA
                            }
                        };
                        self.star(r);
                        let b = self.alloc(pos)?;
                        self.emit(Op::LdaSmi, &[Arg::Imm((tag << 4) | kind)]);
                        self.star(b);
                    }
                    self.intrinsic("eval_scope", first, (4 + 4 * part.len()) as u8);
                    self.star(g);
                    self.temp = m4;
                }
            }
            self.temp = m2;
            self.intrinsic("direct_eval", fr, nargs);
            let result = self.alloc(pos)?;
            self.star(result);
            // What it stored in the scope objects but to the bindings (the
            // function's `var`s it assigned, the ones it declared) goes on
            // to the function's.
            for &(p, g) in &group_regs {
                let m3 = self.temp;
                let s = self.alloc(pos)?;
                self.mov(g, s);
                let d = self.alloc(pos)?;
                self.mov(decl, d);
                let k = self.alloc(pos)?;
                self.string(&desc);
                self.star(k);
                let n = self.alloc(pos)?;
                self.lda_smi(p as i32);
                self.star(n);
                self.intrinsic("eval_scope_flush", s, 4);
                self.temp = m3;
            }
            for (i, &(o, v, kind, up)) in kept.iter().enumerate() {
                if kind & EVAL_CONST as i32 != 0 || up.is_some() {
                    continue;
                }
                let g = group_regs.iter().find(|&&(p, _)| p == at[i]).map_or(decl, |&(_, g)| g);
                let m3 = self.temp;
                let s = self.alloc(pos)?;
                self.mov(g, s);
                let k = self.alloc(pos)?;
                self.string(o);
                self.star(k);
                let cur = self.alloc(pos)?;
                self.load_raw(v, pos)?;
                self.star(cur);
                let d = self.alloc(pos)?;
                if (i as i32) < nlex {
                    self.emit(Op::LdaUndefined, &[]);
                    self.star(d);
                } else {
                    self.mov(decl, d);
                }
                self.intrinsic("eval_scope_get", s, 4);
                // (The binding itself, not a `var` of the `eval`'s by its
                // name, which a function's lookups would find first.)
                let withs = std::mem::take(&mut self.withs);
                let r = self.store_raw(v, pos);
                self.withs = withs;
                r?;
                self.temp = m3;
            }
            self.ldar(result);
            self.temp = mark;
            return Ok(());
        }
        // (`super.m?.()`: the method checked, `this` still the receiver.)
        let (f, super_optional) = match &f.kind {
            ExprKind::Optional(m) if !new && matches!(m.kind, ExprKind::SuperMember(..)) => (&**m, true),
            _ => (f, false),
        };
        if let ExprKind::SuperMember(_, _, this) = &f.kind
            && !new
        {
            // The method, then a call with `this`.
            let mark = self.temp;
            let c = self.alloc(pos)?;
            self.value(f)?;
            if super_optional {
                self.chain_check(pos)?;
            }
            self.star(c);
            if self.args_array_needed(args) {
                let w = self.alloc(pos)?;
                self.into(this, w)?;
                let a = self.alloc(pos)?;
                self.args_array(args, a, pos)?;
                self.intrinsic("call_spread", c, 3);
                self.temp = mark;
                return Ok(());
            }
            let n = u8::try_from(args.len()).or_else(|_| unsupported(pos, "more than 255 arguments"))?;
            let w = self.alloc(pos)?;
            for _ in 0..n {
                self.alloc(pos)?;
            }
            self.into(this, w)?;
            for (i, a) in args.iter().enumerate() {
                self.into(a, w + 1 + i as u8)?;
            }
            let ic = self.auto_ic(Op::Call.name());
            let op = if tail { Op::TailCall } else { Op::Call };
            self.emit(op, &[Arg::Reg(c), Arg::Reg(w), Arg::Count(n), ic]);
            self.temp = mark;
            return Ok(());
        }
        if let ExprKind::Ident(n) = &f.kind
            && !new
            && self.in_with(n)
        {
            return self.with_call(n, args, tail, pos);
        }
        let method = !new && is_method(f);
        // `g.apply(x, arguments)` passing the frame's arguments on. (Never
        // in an array: the function has no `arguments` to put there.)
        let forward = method && !chain && apply_arguments(f, args) && forwards_arguments(self.p, self.index);
        if !forward && self.args_array_needed(args) {
            return self.call_spread(f, args, new, optional, chain, pos);
        }
        let n = u8::try_from(args.len()).or_else(|_| unsupported(pos, "more than 255 arguments"))?;
        let c = self.alloc(pos)?;
        let w;
        if method {
            w = self.alloc(pos)?;
            let (o, key) = match &f.kind {
                ExprKind::Member(o, name) => (o, Ok(name)),
                ExprKind::Index(o, k) => (o, Err(k)),
                _ => unreachable!(),
            };
            // (In `(o?.m)()`, `o`'s chain ending at `nil`.)
            let nil = chain.then(|| self.label());
            let ro = match self.local(o) {
                Some(r) => r,
                None => {
                    self.chain_into(o, w, nil)?;
                    w
                }
            };
            match key {
                Ok(name) => self.member(Op::GetNamed, ro, name)?,
                Err(k) => {
                    self.value(k)?;
                    let ic = self.auto_ic("[]keyed");
                    self.emit(Op::GetKeyed, &[Arg::Reg(ro), ic]);
                }
            }
            if let Some(nil) = nil {
                self.chain_end(nil, w);
            }
            self.star(c);
            if optional {
                self.chain_check(pos)?;
            }
            self.mov(ro, w);
            for _ in 0..n {
                self.alloc(pos)?;
            }
            // (Not `arguments`, which `CallApplyArguments` passes.)
            for (i, a) in args.iter().enumerate().take(if forward { 1 } else { args.len() }) {
                self.into(a, w + 1 + i as u8)?;
            }
        } else {
            self.value(f)?;
            self.star(c);
            match (args, args.first().and_then(|a| self.local(a))) {
                ([_], Some(r)) => w = r,
                _ => {
                    w = self.temp as u8;
                    for _ in 0..n {
                        self.alloc(pos)?;
                    }
                    for (i, a) in args.iter().enumerate() {
                        self.into(a, w + i as u8)?;
                    }
                }
            }
        }
        let op = match (new, method) {
            _ if forward => Op::CallApplyArguments,
            (true, _) => Op::Construct,
            (false, true) if tail => Op::TailCall,
            (false, false) if tail => Op::TailCallUndefined,
            (false, true) => Op::Call,
            (false, false) => Op::CallUndefined,
        };
        let ic = self.auto_ic(op.plain().name());
        self.emit(op, &[Arg::Reg(c), Arg::Reg(w), Arg::Count(n), ic]);
        Ok(())
    }

    /// A call or `new` with a spread argument: the arguments into an
    /// array, for the runtime (`[f, this, args]` or `[f, args]`).
    fn call_spread(&mut self, f: &Expr, args: &[Expr], new: bool, optional: bool, chain: bool, pos: Pos) -> R<()> {
        let mark = self.temp;
        let c = self.alloc(pos)?;
        let w = if new { c } else { self.alloc(pos)? };
        let nil = chain.then(|| self.label());
        match &f.kind {
            ExprKind::Member(o, name) if !new => {
                self.chain_into(o, w, nil)?;
                self.member(Op::GetNamed, w, name)?;
                if let Some(nil) = nil {
                    self.chain_end(nil, w);
                }
                self.star(c);
            }
            ExprKind::Index(o, k) if !new => {
                self.chain_into(o, w, nil)?;
                self.value(k)?;
                let ic = self.auto_ic("[]keyed");
                self.emit(Op::GetKeyed, &[Arg::Reg(w), ic]);
                if let Some(nil) = nil {
                    self.chain_end(nil, w);
                }
                self.star(c);
            }
            _ => {
                self.into(f, c)?;
                if !new {
                    self.emit(Op::LdaUndefined, &[]);
                    self.star(w);
                }
            }
        }
        if optional {
            self.ldar(c);
            self.chain_check(pos)?;
        }
        let a = self.alloc(pos)?;
        self.args_array(args, a, pos)?;
        if new {
            self.intrinsic("construct_spread", c, 2);
        } else {
            self.intrinsic("call_spread", c, 3);
        }
        self.temp = mark;
        Ok(())
    }

    /// Whether a call's arguments go in an array: with a spread, or too
    /// many for consecutive registers (the callee's and receiver's too)
    /// with [`SPARE_REGS`] left. (Not a few, which the array's register
    /// and `call_spread` wouldn't save registers for, only time.)
    fn args_array_needed(&self, args: &[Expr]) -> bool {
        let n = args.len();
        args.iter().any(|a| matches!(a.kind, ExprKind::Spread(_)))
            || n > 255
            || (n > SPARE_REGS && self.temp + 3 + n + SPARE_REGS > 256)
    }

    /// Arguments (some spread) into a new array in register `a`.
    fn args_array(&mut self, args: &[Expr], a: u8, pos: Pos) -> R<()> {
        self.emit(Op::CreateArray, &[Arg::Count(args.len().min(255) as u8)]);
        self.star(a);
        for x in args {
            match &x.kind {
                ExprKind::Spread(x) => {
                    let m = self.temp;
                    let t = self.alloc(pos)?;
                    self.into(x, t)?;
                    self.intrinsic("spread", a, 2);
                    self.temp = m;
                }
                _ => {
                    self.value(x)?;
                    self.emit(Op::PushLiteral, &[Arg::Reg(a)]);
                }
            }
        }
        Ok(())
    }

    /// A class: its constructor, its prototype (`class_setup`), its
    /// methods defined on them, its home objects' and inner binding's
    /// variables set; the constructor in `acc`.
    ///
    /// An anonymous class named after the property key in register `key`
    /// (`Gen::named_value`) is named once made, before its elements are
    /// defined and its static ones run (ECMA-262 15.7.14
    /// ClassDefinitionEvaluation: SetFunctionName comes first, and a
    /// static `name` method or field of the class then replaces it).
    fn class(&mut self, c: &Class, key: Option<u8>, pos: Pos) -> R<()> {
        let outer = self.temp;
        // Its decorators first, outside it (proposal-decorators: the
        // DecoratorList before ClassDefinitionEvaluation).
        let decorators = match &c.decorated {
            Some(_) => {
                let r = self.alloc(pos)?;
                self.decorator_list(&c.decorators, r, pos)?;
                Some(r)
            }
            None => None,
        };
        // (New bindings before the closures capturing them are made: every
        // variable the class sets, each evaluation of it its own, as its
        // closures keep them.)
        self.fresh_binding(&c.home, false, pos)?;
        self.fresh_binding(&c.home_static, false, pos)?;
        let vars = (c.privates.iter().map(|(v, _)| v))
            .chain(c.fields.iter().map(|(v, _)| v))
            .chain(c.decorated.iter())
            .chain(c.members.iter().filter_map(|m| m.var.as_ref()))
            .chain(c.members.iter().filter_map(|m| m.setter.as_ref()?.1.as_ref()));
        for v in vars {
            self.fresh_binding(v, false, pos)?;
        }
        // Its private names: a new symbol each.
        for (v, n) in &c.privates {
            let mark = self.temp;
            let t = self.alloc(pos)?;
            self.string(n);
            self.star(t);
            self.intrinsic("private_name", t, 1);
            self.init_var(v, pos)?;
            self.temp = mark;
        }
        // (The inner binding not initialized while the heritage is
        // evaluated: `class x extends x {}` is a ReferenceError.)
        if let Some(inner) = &c.inner {
            self.fresh_binding(inner, true, pos)?;
        }
        let mark = self.temp;
        let h = self.alloc(pos)?;
        match &c.heritage {
            Some(x) => self.value(x)?,
            None => self.emit(Op::LdaHole, &[]),
        }
        self.star(h);
        let f = self.alloc(pos)?;
        self.closure(c.constructor);
        self.star(f);
        if let Some(k) = key {
            self.name_function(f, k, pos)?;
        }
        self.intrinsic("class_setup", h, 2);
        let p = self.alloc(pos)?;
        self.star(p);
        self.ldar(p);
        self.init_var(&c.home, pos)?;
        self.ldar(f);
        self.init_var(&c.home_static, pos)?;
        if let Some(d) = decorators {
            self.class_decorated(c, [d, h, f, p], key, pos)?;
            self.temp = outer;
            return Ok(());
        }
        for m in &c.members {
            let m4 = self.temp;
            if m.kind == 4 {
                self.auto_accessor(c, m, f, p, pos)?;
                self.temp = m4;
                continue;
            }
            if m.kind == 3 {
                // A field's computed key.
                let PropKey::Computed(e) = &m.key else { unreachable!() };
                let k = self.alloc(pos)?;
                self.into(e, k)?;
                self.intrinsic("property_key", k, 1);
                self.init_var(m.var.as_ref().unwrap(), pos)?;
                self.temp = m4;
                continue;
            }
            if let Some(v) = &m.var {
                // A private method: (a static one's defined on the class.)
                self.closure(m.function);
                self.init_var(v, pos)?;
                if m.is_static {
                    let o = self.alloc(pos)?;
                    self.mov(f, o);
                    let k = self.alloc(pos)?;
                    let PropKey::Name(n) = &m.key else { unreachable!() };
                    let pv = &c.privates.iter().find(|(_, p)| p == n).unwrap().0;
                    self.load_var(pv, pos)?;
                    self.star(k);
                    let fr = self.alloc(pos)?;
                    self.load_var(v, pos)?;
                    self.star(fr);
                    let kind = self.alloc(pos)?;
                    self.lda_smi(m.kind as i32);
                    self.star(kind);
                    self.intrinsic("private_method", o, 4);
                }
                self.temp = m4;
                continue;
            }
            let o = self.alloc(pos)?;
            self.mov(if m.is_static { f } else { p }, o);
            let k = self.alloc(pos)?;
            match &m.key {
                PropKey::Name(n) => self.string(n),
                PropKey::Computed(e) => self.value(e)?,
            }
            self.star(k);
            let fr = self.alloc(pos)?;
            self.closure(m.function);
            self.star(fr);
            let flag = self.alloc(pos)?;
            if matches!(m.key, PropKey::Computed(_)) {
                self.emit(Op::LdaTrue, &[]);
            } else {
                self.emit(Op::LdaFalse, &[]);
            }
            self.star(flag);
            let which = match m.kind {
                0 => "define_method",
                1 => "define_getter",
                _ => "define_setter",
            };
            self.intrinsic(which, o, 4);
            self.temp = m4;
        }
        if let Some((v, init)) = &c.fields {
            self.closure(*init);
            self.init_var(v, pos)?;
        }
        if let Some(inner) = &c.inner {
            self.ldar(f);
            self.init_var(inner, pos)?;
        }
        // Its static fields and blocks, in order, with the class `this`.
        for &s in &c.statics {
            let m = self.temp;
            let fr = self.alloc(pos)?;
            self.closure(s);
            self.star(fr);
            let t = self.alloc(pos)?;
            self.mov(f, t);
            let ic = self.auto_ic(Op::Call.name());
            self.emit(Op::Call, &[Arg::Reg(fr), Arg::Reg(t), Arg::Count(0), ic]);
            self.temp = m;
        }
        self.ldar(f);
        self.temp = mark;
        Ok(())
    }

    /// Auto-accessor `m` (`accessor x`) of a class without decorators: its
    /// getter and setter defined on prototype `p` (on class `f`, a static
    /// one), or if private, in their variables (a static one's added to
    /// the class).
    fn auto_accessor(&mut self, c: &Class, m: &ClassMember, f: u8, p: u8, pos: Pos) -> R<()> {
        let (setter, setter_var) = m.setter.as_ref().unwrap();
        if let (Some(gv), PropKey::Name(_)) = (&m.var, &m.key) {
            let sv = setter_var.as_ref().unwrap();
            self.closure(m.function);
            self.init_var(gv, pos)?;
            self.closure(*setter);
            self.init_var(sv, pos)?;
            if m.is_static {
                let PropKey::Name(n) = &m.key else { unreachable!() };
                let pv = &c.privates.iter().find(|(_, p)| p == n).unwrap().0;
                for (v, kind) in [(gv, 1), (sv, 2)] {
                    let mark = self.temp;
                    let o = self.alloc(pos)?;
                    self.mov(f, o);
                    let k = self.alloc(pos)?;
                    self.load_var(pv, pos)?;
                    self.star(k);
                    let fr = self.alloc(pos)?;
                    self.load_var(v, pos)?;
                    self.star(fr);
                    let kr = self.alloc(pos)?;
                    self.lda_smi(kind);
                    self.star(kr);
                    self.intrinsic("private_method", o, 4);
                    self.temp = mark;
                }
            }
            return Ok(());
        }
        let o = self.alloc(pos)?;
        self.mov(if m.is_static { f } else { p }, o);
        let k = self.alloc(pos)?;
        match &m.key {
            PropKey::Name(n) => self.string(n),
            PropKey::Computed(e) => {
                // (Its key once: ToPropertyKey called once; in its
                // variable for its initializer.)
                self.into(e, k)?;
                self.intrinsic("property_key", k, 1);
                if let Some(v) = &m.var {
                    self.init_var(v, pos)?;
                }
            }
        }
        self.star(k);
        for (function, which) in [(m.function, "define_getter"), (*setter, "define_setter")] {
            let mark = self.temp;
            let fr = self.alloc(pos)?;
            self.closure(function);
            self.star(fr);
            let flag = self.alloc(pos)?;
            if matches!(m.key, PropKey::Computed(_)) {
                self.emit(Op::LdaTrue, &[]);
            } else {
                self.emit(Op::LdaFalse, &[]);
            }
            self.star(flag);
            // (Moved: the intrinsic's registers are consecutive.)
            let ro = self.alloc(pos)?;
            self.mov(o, ro);
            let rk = self.alloc(pos)?;
            self.mov(k, rk);
            let rf = self.alloc(pos)?;
            self.mov(fr, rf);
            let rl = self.alloc(pos)?;
            self.mov(flag, rl);
            self.intrinsic(which, ro, 4);
            self.temp = mark;
        }
        Ok(())
    }

    /// Decorators `ds` evaluated in order into a new array in register
    /// `r`, each with the `this` it is called with: `[decorator, this,
    /// …]` (proposal-decorators, DecoratorEvaluation: a member
    /// expression's object, else `undefined`).
    fn decorator_list(&mut self, ds: &[Expr], r: u8, pos: Pos) -> R<()> {
        self.emit(Op::CreateArray, &[Arg::Count(0)]);
        self.star(r);
        for d in ds {
            let mark = self.temp;
            match &d.kind {
                ExprKind::Member(o, name) => {
                    let t = self.alloc(pos)?;
                    self.into(o, t)?;
                    self.member(Op::GetNamed, t, name)?;
                    self.emit(Op::PushLiteral, &[Arg::Reg(r)]);
                    self.ldar(t);
                }
                _ => {
                    self.value(d)?;
                    self.emit(Op::PushLiteral, &[Arg::Reg(r)]);
                    self.emit(Op::LdaUndefined, &[]);
                }
            }
            self.emit(Op::PushLiteral, &[Arg::Reg(r)]);
            self.temp = mark;
        }
        Ok(())
    }

    /// A class with decorators, past its prototype `p` and its
    /// constructor `f` made from heritage `h` (its decorators in register
    /// `d`): its elements evaluated in order into records (see
    /// `decorators`), which `decorate_elements` applies their decorators
    /// to and defines; then its private methods' variables set to what
    /// theirs returned and its fields' function made (what an instance
    /// gets, set up before its own decorators run: they may construct
    /// it); then the class its own decorators return (`decorate_class`),
    /// its static fields and blocks run, its extra initializers called;
    /// the class in `acc`. Under a computed key in register `key` (named after it by
    /// `Gen::class` already), that key is the className its decorators'
    /// context gets.
    fn class_decorated(&mut self, c: &Class, [d, h, f, p]: [u8; 4], key: Option<u8>, pos: Pos) -> R<()> {
        use crate::decorators::{COMPUTED, PRIVATE, SET, STATIC, VALUE};
        let dv = c.decorated.as_ref().unwrap();
        let elems = self.alloc(pos)?;
        self.emit(Op::CreateArray, &[Arg::Count(0)]);
        self.star(elems);
        for _ in 0..3 {
            self.emit(Op::LdaUndefined, &[]);
            self.emit(Op::PushLiteral, &[Arg::Reg(elems)]);
        }
        self.intrinsic("decorator_metadata", h, 1);
        self.emit(Op::PushLiteral, &[Arg::Reg(elems)]);
        self.ldar(elems);
        self.init_var(dv, pos)?;
        let private_var = |n: &Name| &c.privates.iter().find(|(_, p)| p == n).unwrap().0;
        for m in &c.members {
            let mark = self.temp;
            let r = self.alloc(pos)?;
            let ds = self.alloc(pos)?;
            if m.decorators.is_empty() {
                self.emit(Op::LdaUndefined, &[]);
                self.star(ds);
            } else {
                self.decorator_list(&m.decorators, ds, pos)?;
            }
            self.emit(Op::CreateArray, &[Arg::Count(0)]);
            self.star(r);
            self.lda_smi(m.kind as i32);
            self.emit(Op::PushLiteral, &[Arg::Reg(r)]);
            let private = matches!(&m.key, PropKey::Name(n) if n.starts_with('#'));
            let computed = matches!(&m.key, PropKey::Computed(_));
            let flags = if m.is_static { STATIC } else { 0 }
                | if computed { COMPUTED } else { 0 }
                | if private { PRIVATE } else { 0 };
            self.lda_smi(flags);
            self.emit(Op::PushLiteral, &[Arg::Reg(r)]);
            match &m.key {
                PropKey::Name(n) if private => self.load_var(private_var(n), pos)?,
                PropKey::Name(n) => self.string(n),
                PropKey::Computed(e) => {
                    let k = self.alloc(pos)?;
                    self.into(e, k)?;
                    self.intrinsic("property_key", k, 1);
                    if let Some(v) = &m.var {
                        self.init_var(v, pos)?;
                    }
                }
            }
            self.emit(Op::PushLiteral, &[Arg::Reg(r)]);
            if m.kind == 3 {
                self.emit(Op::LdaUndefined, &[]);
            } else {
                self.closure(m.function);
                if m.kind != 4
                    && let Some(v) = &m.var
                {
                    self.init_var(v, pos)?;
                    self.load_var(v, pos)?;
                }
            }
            self.emit(Op::PushLiteral, &[Arg::Reg(r)]);
            match &m.setter {
                Some((s, _)) => self.closure(*s),
                None => self.emit(Op::LdaUndefined, &[]),
            }
            self.emit(Op::PushLiteral, &[Arg::Reg(r)]);
            self.ldar(ds);
            self.emit(Op::PushLiteral, &[Arg::Reg(r)]);
            self.ldar(r);
            self.emit(Op::PushLiteral, &[Arg::Reg(elems)]);
            self.temp = mark;
        }
        let mark = self.temp;
        let args = self.alloc(pos)?;
        for (i, from) in [f, p, elems].into_iter().enumerate() {
            if i > 0 {
                self.alloc(pos)?;
            }
            self.mov(from, args + i as u8);
        }
        self.intrinsic("decorate_elements", args, 3);
        self.temp = mark;
        // Its private methods' and accessors' variables: what their
        // decorators returned (an instance's added by its fields'
        // function; a static one's added to the class already).
        for (i, m) in c.members.iter().enumerate() {
            let vars = match (m.kind, &m.var, &m.setter) {
                (3, ..) | (_, None, _) => continue,
                (4, Some(g), Some((_, Some(s)))) => vec![(g, VALUE), (s, SET)],
                // (A computed key's variable.)
                (4, Some(_), _) => continue,
                (_, Some(v), _) => vec![(v, VALUE)],
            };
            for (v, field) in vars {
                let mark = self.temp;
                let a = self.alloc(pos)?;
                self.mov(elems, a);
                let ir = self.alloc(pos)?;
                self.lda_smi(i as i32);
                self.star(ir);
                let fr = self.alloc(pos)?;
                self.lda_smi(field as i32);
                self.star(fr);
                self.intrinsic("decorated_get", a, 3);
                self.store_var(v, pos)?;
                self.temp = mark;
            }
        }
        if let Some((v, init)) = &c.fields {
            self.closure(*init);
            self.init_var(v, pos)?;
        }
        let args = self.alloc(pos)?;
        for (i, from) in [f, elems, d].into_iter().enumerate() {
            if i > 0 {
                self.alloc(pos)?;
            }
            self.mov(from, args + i as u8);
        }
        let name = self.alloc(pos)?;
        match key {
            Some(k) => self.mov(k, name),
            None => {
                self.string(self.p.functions[c.constructor].name.as_deref().unwrap_or(""));
                self.star(name);
            }
        }
        self.intrinsic("decorate_class", args, 4);
        let class = args;
        self.star(class);
        self.temp = class as usize + 1;
        if let Some(inner) = &c.inner {
            self.ldar(class);
            self.init_var(inner, pos)?;
        }
        // The static methods' extra initializers, its static fields and
        // blocks in order, then its own extra initializers, each with the
        // class as `this`.
        self.decorated_extra(class, elems, -2, pos)?;
        for &s in &c.statics {
            let m = self.temp;
            let fr = self.alloc(pos)?;
            self.closure(s);
            self.star(fr);
            let t = self.alloc(pos)?;
            self.mov(class, t);
            let ic = self.auto_ic(Op::Call.name());
            self.emit(Op::Call, &[Arg::Reg(fr), Arg::Reg(t), Arg::Count(0), ic]);
            self.temp = m;
        }
        self.decorated_extra(class, elems, -3, pos)?;
        self.ldar(class);
        Ok(())
    }

    /// `decorated_extra(o, elems, which)` (see `decorators`).
    fn decorated_extra(&mut self, o: u8, elems: u8, which: i32, pos: Pos) -> R<()> {
        let mark = self.temp;
        let a = self.alloc(pos)?;
        self.mov(o, a);
        let e = self.alloc(pos)?;
        self.mov(elems, e);
        let w = self.alloc(pos)?;
        self.lda_smi(which);
        self.star(w);
        self.intrinsic("decorated_extra", a, 3);
        self.temp = mark;
        Ok(())
    }

    /// Destructure register `r` into pattern `p` (`mode` as
    /// `ExprKind::Destructure`'s).
    fn destructure(&mut self, p: &Pattern, r: u8, mode: u8, pos: Pos) -> R<()> {
        deep(pos)?;
        match p {
            Pattern::Name(n) => {
                if mode == 2 {
                    self.ldar(r);
                    self.init_var(n, pos)?;
                } else {
                    self.store_resolved_var(n, r, pos)?;
                }
            }
            Pattern::Target(t) => match &t.kind {
                ExprKind::Member(o, name) => {
                    let mark = self.temp;
                    let ro = self.reg(o, &[])?;
                    self.ldar(r);
                    self.member(Op::SetNamed, ro, name)?;
                    self.temp = mark;
                }
                ExprKind::Index(o, k) => {
                    let mark = self.temp;
                    let ro = self.reg(o, &[k])?;
                    let rk = self.reg(k, &[])?;
                    self.ldar(r);
                    let ic = self.auto_ic("[]keyed");
                    self.emit(Op::SetKeyed, &[Arg::Reg(ro), Arg::Reg(rk), ic]);
                    self.temp = mark;
                }
                ExprKind::SuperMember(..) => {
                    let mark = self.temp;
                    let h = self.super_ref(t, pos)?;
                    self.ldar(r);
                    self.super_store(h, pos)?;
                    self.temp = mark;
                }
                _ => return unsupported(pos, "this destructuring target"),
            },
            Pattern::Array(es, rest) => {
                let mark = self.temp;
                // (`it` and the register after it: `IteratorOpen`'s state.)
                let it = self.alloc(pos)?;
                self.alloc(pos)?;
                self.mov(r, it);
                self.emit(Op::IteratorOpen, &[Arg::Reg(it)]);
                let hole = self.alloc(pos)?;
                self.emit(Op::LdaHole, &[]);
                self.star(hole);
                let v = self.alloc(pos)?;
                // Where something but a step may throw (a default, a
                // nested pattern, a target), a handler closes the iterator
                // unless done (`it` then `undefined`) and throws on: the
                // steps outside it. (Not otherwise: a function with a
                // handler isn't inlined, and an exception in its compiled
                // code unwinds in the interpreter.)
                let close = es.iter().flatten().any(|(p, d)| self.may_throw(p, *d, mode))
                    || rest.as_ref().is_some_and(|p| self.may_throw(p, None, mode));
                if close {
                    self.open_try(None);
                    self.trys.last_mut().unwrap().close = Some(it);
                    self.in_try += 1;
                }
                for e in es {
                    // (A target's object and key first, then the step.)
                    let target = match e {
                        Some((p, _)) => self.pattern_ref(p, mode, pos)?,
                        _ => None,
                    };
                    let have = self.label();
                    if close {
                        self.pause_try();
                    }
                    if e.is_none() {
                        // (An elision: a step that doesn't read a record's
                        // step's `value`, a builtin's in place, as
                        // `IteratorNext`'s: see `pattern_skip`.)
                        // (`undefined` stepped, else `HOLE`, done.)
                        self.intrinsic("pattern_skip", it, 1);
                        self.emit(Op::TestUndefined, &[]);
                        self.jump_if(Jmp::True, have);
                        self.emit(Op::LdaUndefined, &[]);
                        self.star(it);
                        self.bind(have);
                        if close {
                            self.resume_try();
                        }
                        continue;
                    }
                    self.emit(Op::IteratorNext, &[Arg::Reg(it)]);
                    self.star(v);
                    if close {
                        self.resume_try();
                    }
                    self.emit(Op::TestStrictEqual, &[Arg::Reg(hole)]);
                    self.jump_if(Jmp::False, have);
                    // Done: no more steps, and `undefined`.
                    self.emit(Op::LdaUndefined, &[]);
                    self.star(it);
                    self.star(v);
                    self.bind(have);
                    if let Some((p, d)) = e {
                        self.pattern_default(v, *d)?;
                        match target {
                            Some(t) => self.store_target(t, v)?,
                            None => self.destructure(p, v, mode, pos)?,
                        }
                    }
                }
                if let Some(rest) = rest {
                    let target = self.pattern_ref(rest, mode, pos)?;
                    if close {
                        self.pause_try();
                    }
                    self.intrinsic("iterator_rest", it, 2);
                    self.star(v);
                    self.emit(Op::LdaUndefined, &[]);
                    self.star(it);
                    if close {
                        self.resume_try();
                    }
                    match target {
                        Some(t) => self.store_target(t, v)?,
                        None => self.destructure(rest, v, mode, pos)?,
                    }
                }
                if close {
                    self.in_try -= 1;
                    let ranges = self.close_try();
                    let end = self.label();
                    if self.reachable {
                        self.jump(end);
                    }
                    let handler = self.label();
                    self.labels[handler.0].used = true;
                    self.reachable = false;
                    self.bind(handler);
                    let at = self.asm.offset() as u32;
                    self.handlers.extend(ranges.iter().map(|&(s, e)| (s, e, at)));
                    let e = self.alloc(pos)?;
                    self.star(e);
                    self.intrinsic("iterator_close_quiet", it, 2);
                    self.ldar(e);
                    self.emit(Op::Throw, &[]);
                    self.bind(end);
                }
                if rest.is_none() {
                    self.intrinsic("iterator_close", it, 2);
                }
                self.temp = mark;
            }
            Pattern::Object(ps, rest) => {
                let mark = self.temp;
                let src = self.alloc(pos)?;
                self.mov(r, src);
                // (The error on a cold path: the intrinsic alone doesn't
                // keep the function interpreted, see `intrinsics::is_cold`.)
                self.ldar(src);
                self.emit(Op::TestNullish, &[]);
                let ok = self.label();
                self.jump_if(Jmp::False, ok);
                self.intrinsic("require_coercible", src, 1);
                self.bind(ok);
                let keys = if rest.is_some() {
                    let k = self.alloc(pos)?;
                    self.emit(Op::CreateArray, &[Arg::Count(ps.len().min(255) as u8)]);
                    self.star(k);
                    Some(k)
                } else {
                    None
                };
                let v = self.alloc(pos)?;
                for (key, p, d) in ps {
                    let m = self.temp;
                    // (The key, then a target's object and key, then the
                    // property's value: ECMA-262 13.15.5.3-5.)
                    let kr = match key {
                        PatKey::Name(n) => {
                            if let Some(k) = keys {
                                self.string(n);
                                self.emit(Op::PushLiteral, &[Arg::Reg(k)]);
                            }
                            None
                        }
                        PatKey::Computed(e) => {
                            let kr = self.alloc(pos)?;
                            self.into(e, kr)?;
                            // (A property key at once: ECMA-262 13.2.5.4,
                            // ComputedPropertyName. The rest's list too.
                            // Only where it shows: before a target's
                            // reference, for a rest's list that converts it
                            // again; a literal's is one. Else the get's
                            // conversion is as soon, and costs no call.)
                            let shows = keys.is_some() || self.has_pattern_ref(p, mode, pos);
                            if shows && !matches!(e.kind, ExprKind::Str(_) | ExprKind::Num(_)) {
                                self.intrinsic("property_key", kr, 1);
                                self.star(kr);
                            }
                            if let Some(k) = keys {
                                self.ldar(kr);
                                self.emit(Op::PushLiteral, &[Arg::Reg(k)]);
                            }
                            Some(kr)
                        }
                    };
                    let target = self.pattern_ref(p, mode, pos)?;
                    match (key, kr) {
                        (PatKey::Name(n), _) => {
                            // (An index key is an element's.)
                            match n.parse::<i32>().ok().filter(|i| *i >= 0 && i.to_string() == **n) {
                                Some(i) => {
                                    self.lda_smi(i);
                                    let ic = self.auto_ic("[]keyed");
                                    self.emit(Op::GetKeyed, &[Arg::Reg(src), ic]);
                                }
                                None => self.named(Op::GetNamed, src, n),
                            }
                        }
                        (PatKey::Computed(_), kr) => {
                            self.ldar(kr.expect("its key"));
                            let ic = self.auto_ic("[]keyed");
                            self.emit(Op::GetKeyed, &[Arg::Reg(src), ic]);
                        }
                    }
                    self.star(v);
                    self.pattern_default(v, *d)?;
                    match target {
                        Some(t) => self.store_target(t, v)?,
                        None => self.destructure(p, v, mode, pos)?,
                    }
                    self.temp = m;
                }
                if let (Some(rest), Some(k)) = (rest, keys) {
                    let m = self.temp;
                    // (A target's object and key first: 13.15.5.4.)
                    let target = self.pattern_ref(rest, mode, pos)?;
                    let a = self.alloc(pos)?;
                    self.mov(src, a);
                    let b = self.alloc(pos)?;
                    self.mov(k, b);
                    self.intrinsic("object_rest", a, 2);
                    self.star(v);
                    match target {
                        Some(t) => self.store_target(t, v)?,
                        None => self.destructure(rest, v, mode, pos)?,
                    }
                    self.temp = m;
                }
                self.temp = mark;
            }
        }
        Ok(())
    }

    /// Whether `name` resolves to a global object binding (not a lexical
    /// `let`/`const`/`class` binding).
    fn is_global_binding(&self, name: &str, pos: Pos) -> bool {
        !global_lexical(self.p, name) && matches!(self.resolve(name, pos), Ok(Var::Global))
    }

    /// Whether `p` in `mode` has a reference evaluated before its value
    /// ([`Self::pattern_ref`]): a target, a `with` lookup, or a global
    /// binding (which may invoke an exotic global's `has` trap or check
    /// strict resolvability).
    fn has_pattern_ref(&self, p: &Pattern, mode: u8, pos: Pos) -> bool {
        match p {
            Pattern::Target(_) => true,
            Pattern::Name(n) => {
                mode != 2 && (self.in_with(n) || self.may_be_unresolvable(n, pos) || self.is_global_binding(n, pos))
            }
            _ => false,
        }
    }

    /// Store register `val` into variable `name`, emitting `StaGlobalAssign`
    /// for a global object binding (where `val` is already evaluated so no
    /// RHS runs between `ResolveBinding` and `PutValue`).
    fn store_resolved_var(&mut self, name: &str, val: u8, pos: Pos) -> R<()> {
        self.ldar(val);
        if !self.in_with(name) && self.is_global_binding(name, pos) {
            self.global(Op::StaGlobalAssign, name);
            return Ok(());
        }
        self.store_var(name, pos)
    }

    /// `v = d` if `v` is `undefined` (a pattern element's default).
    /// Whether destructuring `p` (with default `d`, in `mode`: see
    /// [`Self::destructure`]) may throw: a default not a literal, a nested
    /// pattern, a target, a resolved reference (including global bindings on
    /// exotic globals), or an assignment to what isn't a local variable.
    fn may_throw(&self, p: &Pattern, d: Option<&Expr>, mode: u8) -> bool {
        if d.is_some_and(|e| !literal(e)) || self.has_pattern_ref(p, mode, 0) {
            return true;
        }
        match p {
            Pattern::Name(n) => {
                mode == 0
                    && !(self.locals.contains_key(&**n)
                        && !self.in_with(n)
                        && !self.needs_check(n, 0)
                        && !self.p.lexicals.get(&**n).is_some_and(|l| l.constant))
            }
            _ => true,
        }
    }

    /// The reference of a pattern's element evaluated before its value,
    /// if it has one: a target's object and key ([`Self::target_ref`]), or
    /// an identifier resolved inside `with` statements or a global binding
    /// ([`Self::may_be_unresolvable`], [`Self::is_global_binding`]), not one
    /// `mode` 2 initializes, a block-scoped binding or a parameter:
    /// ResolveBinding before the value's Get or IteratorStep (ECMA-262
    /// KeyedBindingInitialization, IteratorBindingInitialization's
    /// SingleNameBinding, KeyedDestructuringAssignmentEvaluation and
    /// IteratorDestructuringAssignmentEvaluation: the reference first).
    fn pattern_ref(&mut self, p: &Pattern, mode: u8, pos: Pos) -> R<Option<TargetRef>> {
        Ok(match p {
            Pattern::Target(t) => Some(self.target_ref(t, pos)?),
            Pattern::Name(n) if mode != 2 && self.in_with(n) => {
                Some(TargetRef::With(self.with_ref(n, pos)?, n.clone()))
            }
            Pattern::Name(n) if mode != 2 && self.may_be_unresolvable(n, pos) => {
                Some(TargetRef::Global(self.global_ref(n, pos)?, n.clone()))
            }
            Pattern::Name(n) if mode != 2 && self.is_global_binding(n, pos) => {
                let res = self.alloc(pos)?;
                self.global(Op::ResolveGlobal, n);
                self.star(res);
                Some(TargetRef::GlobalResolved(res, n.clone()))
            }
            _ => None,
        })
    }

    /// An assignment target's object, and key if computed (`o.x`, `o[k]`),
    /// evaluated into temporaries, and the property's name: for
    /// [`Self::store_target`] after.
    fn target_ref(&mut self, t: &Expr, pos: Pos) -> R<TargetRef> {
        match &t.kind {
            ExprKind::Member(o, name) => {
                let ro = self.alloc(pos)?;
                self.into(o, ro)?;
                Ok(TargetRef::Named(ro, name.clone()))
            }
            ExprKind::Index(o, k) => {
                let ro = self.alloc(pos)?;
                self.into(o, ro)?;
                let rk = self.alloc(pos)?;
                self.into(k, rk)?;
                Ok(TargetRef::Keyed(ro, rk))
            }
            ExprKind::SuperMember(..) => self.super_ref(t, pos).map(TargetRef::Super),
            _ => unsupported(pos, "this destructuring target"),
        }
    }

    /// `super[k]`'s reference: its base, key and `this` (`this` resolved
    /// before the key is evaluated, the base, the home's prototype, after:
    /// MakeSuperPropertyReference), in three registers from the one
    /// returned: `super_get_at`'s arguments. The key isn't converted:
    /// GetValue does that once, before reading (`super_ref_key`), else
    /// PutValue (`super_store`).
    fn super_ref(&mut self, t: &Expr, pos: Pos) -> R<u8> {
        let ExprKind::SuperMember(home, k, this) = &t.kind else { unreachable!("a super property") };
        let h = self.alloc(pos)?;
        self.load_home(home, pos)?;
        self.star(h);
        let kr = self.alloc(pos)?;
        let tr = self.alloc(pos)?;
        self.into(this, tr)?;
        self.into(k, kr)?;
        self.intrinsic("super_ref_base", h, 1);
        self.star(h);
        Ok(h)
    }

    /// GetValue of the super reference [`Self::super_ref`] made in `h`:
    /// its key converted and kept there, then read (`acc` the value).
    fn super_ref_get(&mut self, h: u8) {
        self.intrinsic("super_ref_key", h, 2);
        self.star(h + 1);
        self.intrinsic("super_get_at", h, 3);
    }

    /// `acc` stored into the super property [`Self::super_ref`] evaluated
    /// in `h` (`acc` the result): PutValue, which converts the key if
    /// GetValue didn't.
    fn super_store(&mut self, h: u8, pos: Pos) -> R<()> {
        let mark = self.temp;
        // `[home, key, value, this]`
        let order = self.alloc(pos)?;
        let o2 = self.alloc(pos)?;
        let o3 = self.alloc(pos)?;
        let o4 = self.alloc(pos)?;
        self.star(o3);
        self.mov(h, order);
        self.mov(h + 1, o2);
        self.mov(h + 2, o4);
        // (Sloppy code's failure silent.)
        let name = if self.f.strict { "super_set_at" } else { "super_set_at_sloppy" };
        self.intrinsic(name, order, 4);
        self.temp = mark;
        Ok(())
    }

    /// `v` stored into a target [`Self::target_ref`] evaluated.
    fn store_target(&mut self, t: TargetRef, v: u8) -> R<()> {
        self.ldar(v);
        match t {
            TargetRef::Keyed(ro, rk) => {
                let ic = self.auto_ic("[]keyed");
                self.emit(Op::SetKeyed, &[Arg::Reg(ro), Arg::Reg(rk), ic]);
                Ok(())
            }
            TargetRef::Named(ro, n) => self.member(Op::SetNamed, ro, &n),
            TargetRef::Super(h) => self.super_store(h, self.f.pos),
            TargetRef::With(r, n) => self.with_put(&n, r, v, self.f.pos),
            TargetRef::Global(r, n) => self.global_put(r, &n, v, self.f.pos),
            TargetRef::GlobalResolved(res, n) => {
                self.global_reg(Op::StaGlobalResolved, res, &n);
                Ok(())
            }
        }
    }

    fn pattern_default(&mut self, v: u8, d: Option<&Expr>) -> R<()> {
        let Some(d) = d else { return Ok(()) };
        let skip = self.label();
        self.ldar(v);
        self.emit(Op::TestUndefined, &[]);
        self.jump_if(Jmp::False, skip);
        self.value(d)?;
        self.star(v);
        self.bind(skip);
        Ok(())
    }

    /// `return acc`: through the `finally` blocks being left. (A derived
    /// class's constructor checks what it returns after them, outside its
    /// `try`s: `derived_return`.)
    /// (`undefined`: `acc` is known to hold it.)
    fn return_acc(&mut self, pos: Pos, undefined: bool) -> R<()> {
        if self.trys.iter().any(|t| t.finally.is_some() || t.close.is_some())
            || self.f.class_kind == 3 && !self.trys.is_empty()
        {
            // The value waits in a register while the `finally` blocks run.
            let mark = self.temp;
            let r = self.alloc(pos)?;
            self.star(r);
            self.leave_trys(0)?;
            self.ldar(r);
            self.derived_return(pos, undefined)?;
            self.emit(Op::Return, &[]);
            self.reenter_trys(0);
            self.temp = mark;
        } else {
            self.derived_return(pos, undefined)?;
            self.emit(Op::Return, &[]);
        }
        Ok(())
    }

    /// Whether a `return` here is in tail position (ECMA-262 15.10.1
    /// IsInTailPosition, with tail calls on: see `js::set_tail_calls`):
    /// strict code, in a function neither a generator nor async (nor a
    /// class constructor, whose frame a tail call couldn't reuse), and in
    /// no `try` block, `catch` block followed by `finally`, `for … of`
    /// (whose iterator closes after) or block with `using` declarations
    /// (15.10.2 HasCallInTailPosition): the statements whose code runs
    /// after the return value is computed, which are those `trys` lists.
    /// The others' (`if`, loops, `switch`, labels, blocks, a `catch` with
    /// no `finally`, a `finally`) are in tail position.
    fn tail_position(&self) -> bool {
        super::tail_calls()
            && self.f.strict
            && !self.eval
            && function_kind(self.f) <= 1
            && self.trys.is_empty()
            && self.in_try == 0
    }

    /// A generator's start, once its parameters are set: its generator
    /// object made, and returned (see `Op::InitialYield`).
    fn initial_yield(&mut self) -> R<()> {
        let Var::Reg(g) = self.resolve(GEN, self.f.pos)? else {
            return unsupported(self.f.pos, "a generator with this many variables");
        };
        let op = if self.f.is_async && !self.f.generator { Op::AsyncStart } else { Op::InitialYield };
        self.emit(op, &[Arg::Reg(g)]);
        // (Resumed by `next()`: a fresh accumulator.)
        self.acc = Acc::default();
        self.reachable = true;
        Ok(())
    }

    /// Suspend at a `yield` of `acc`; resumed, the value sent (`next(v)`)
    /// in `acc`, or its exception thrown (`throw(e)`), or a return
    /// (`return(v)`) made, through the `finally` blocks.
    fn yield_acc(&mut self, pos: Pos) -> R<()> {
        self.suspend(pos, false)
    }

    /// [`Self::yield_acc`], or an async generator's `yield` with `unwrap`:
    /// a `return(v)`'s `v` awaited first, its rejection thrown at the
    /// `yield` (AsyncGeneratorUnwrapYieldResumption).
    fn suspend(&mut self, pos: Pos, unwrap: bool) -> R<()> {
        let Var::Reg(g) = self.resolve(GEN, pos)? else {
            return unsupported(pos, "a generator with this many variables");
        };
        self.emit(Op::Yield, &[Arg::Reg(g)]);
        self.acc = Acc::default();
        self.reachable = true;
        let mark = self.temp;
        let v = self.alloc(pos)?;
        self.star(v);
        self.intrinsic("generator_mode", g, 1);
        let (thrown, returned, done) = (self.label(), self.label(), self.label());
        self.compare_jump(Op::JumpIfStrictEqualSmi, Arg::Imm(1), thrown);
        self.compare_jump(Op::JumpIfStrictEqualSmi, Arg::Imm(2), returned);
        self.jump(done);
        self.bind(thrown);
        self.ldar(v);
        self.emit(Op::Throw, &[]);
        self.bind(returned);
        self.ldar(v);
        if unwrap {
            let rejected = self.label();
            self.emit(Op::Yield, &[Arg::Reg(g)]);
            self.acc = Acc::default();
            self.star(v);
            self.intrinsic("generator_mode", g, 1);
            self.compare_jump(Op::JumpIfStrictEqualSmi, Arg::Imm(1), rejected);
            self.ldar(v);
            self.return_acc(pos, false)?;
            self.bind(rejected);
            self.ldar(v);
            self.emit(Op::Throw, &[]);
        } else {
            self.return_acc(pos, false)?;
        }
        self.bind(done);
        self.ldar(v);
        self.temp = mark;
        Ok(())
    }

    /// `yield* x`: each of `x`'s iterator's values yielded, what's sent
    /// passed on to it; its result's value at the end.
    fn yield_star(&mut self, x: &Expr, pos: Pos) -> R<()> {
        let Var::Reg(g) = self.resolve(GEN, pos)? else {
            return unsupported(pos, "a generator with this many variables");
        };
        let mark = self.temp;
        // `[iterator, received, mode]` for `delegate_step`: the first step a
        // `next`, whatever the generator last resumed with before this
        // `yield*` (a `throw()` caught, a `return()` running a `finally`),
        // then the generator, whose mode is that of its resumption here.
        let it = self.alloc(pos)?;
        let received = self.alloc(pos)?;
        let mode = self.alloc(pos)?;
        self.into(x, it)?;
        self.intrinsic("get_iterator", it, 1);
        self.star(it);
        self.emit(Op::LdaUndefined, &[]);
        self.star(received);
        self.lda_smi(0);
        self.star(mode);
        // (`[generator, result]` for `delegate_yield`.)
        let gen_copy = self.alloc(pos)?;
        let result = self.alloc(pos)?;
        self.mov(g, gen_copy);
        let (top, done) = (self.loop_label(), self.label());
        self.bind(top);
        self.intrinsic("delegate_step", it, 3);
        self.star(result);
        self.intrinsic("delegate_done", result, 1);
        self.jump_if(Jmp::True, done);
        // (The inner result yielded as it is, its `value` unread.)
        self.intrinsic("delegate_yield", gen_copy, 2);
        self.emit(Op::Yield, &[Arg::Reg(g)]);
        self.acc = Acc::default();
        self.reachable = true;
        self.star(received);
        self.mov(g, mode);
        self.jump(top);
        self.bind(done);
        // (A `return()` passed on: the generator returns the value.)
        let v = self.alloc(pos)?;
        self.named(Op::GetNamed, result, "value");
        self.star(v);
        let (ret, end) = (self.label(), self.label());
        self.intrinsic("generator_mode", mode, 1);
        self.compare_jump(Op::JumpIfStrictEqualSmi, Arg::Imm(2), ret);
        self.jump(end);
        self.bind(ret);
        self.ldar(v);
        self.return_acc(pos, false)?;
        self.bind(end);
        self.ldar(v);
        self.temp = mark;
        Ok(())
    }

    /// `yield* x` in an async generator: as [`Self::yield_star`] over
    /// `x`'s async iterator, each result awaited (a sync iterator's
    /// values too), the mode a resumption was in kept for the next step.
    fn async_yield_star(&mut self, x: &Expr, pos: Pos) -> R<()> {
        let Var::Reg(g) = self.resolve(GEN, pos)? else {
            return unsupported(pos, "a generator with this many variables");
        };
        let mark = self.temp;
        // `[iterator, received, mode, sync]` for `async_delegate_step`.
        let it = self.alloc(pos)?;
        let received = self.alloc(pos)?;
        let mode = self.alloc(pos)?;
        let sync = self.alloc(pos)?;
        let result = self.alloc(pos)?;
        let v = self.alloc(pos)?;
        let gr = self.alloc(pos)?;
        self.into(x, it)?;
        // (GetIterator(x, async): its `Symbol.asyncIterator` read once.)
        self.intrinsic("async_iterator_method", it, 1);
        self.star(received);
        self.intrinsic("async_iterator_sync", received, 1);
        self.star(sync);
        self.intrinsic("get_async_iterator", it, 2);
        self.star(it);
        self.emit(Op::LdaUndefined, &[]);
        self.star(received);
        self.lda_smi(0);
        self.star(mode);
        let (top, done) = (self.loop_label(), self.label());
        self.bind(top);
        // The result awaited, its value into `v` (a sync iterator's step
        // AsyncFromSyncIterator's: a promise of the value, `done` kept in
        // the record, or 0 there if an iterator result to read as an
        // async one's), whether done in `acc`.
        let (inner, stepped) = (self.label(), self.label());
        self.intrinsic("async_delegate_step", it, 4);
        self.yield_acc(pos)?;
        self.star(result);
        self.ldar(sync);
        self.jump_if(Jmp::False, inner);
        self.mov(result, v);
        self.intrinsic("async_from_sync_done", it, 1);
        let read = self.label();
        self.compare_jump(Op::JumpIfStrictEqualSmi, Arg::Imm(0), read);
        self.jump(stepped);
        self.bind(inner);
        // (A `throw` or `return` step to an iterator without the method
        // may have marked the record: see `intrinsics::delegate_call`.)
        let (closing, returned, checked) = (self.label(), self.label(), self.loop_label());
        self.ldar(mode);
        self.compare_jump(Op::JumpIfStrictEqualSmi, Arg::Imm(1), closing);
        self.compare_jump(Op::JumpIfStrictEqualSmi, Arg::Imm(2), returned);
        self.bind(checked);
        self.bind(read);
        self.intrinsic("delegate_done", result, 1);
        self.star(gr);
        self.named(Op::GetNamed, result, "value");
        self.star(v);
        self.ldar(gr);
        self.bind(stepped);
        self.jump_if(Jmp::True, done);
        // Yielded as it is; what the generator resumes with (and how) sent
        // on, a `return(v)`'s `v` awaited first (its rejection a `throw`).
        self.mov(g, gr);
        self.intrinsic("async_gen_yield", gr, 1);
        self.ldar(v);
        self.emit(Op::Yield, &[Arg::Reg(g)]);
        self.acc = Acc::default();
        self.reachable = true;
        self.star(received);
        self.mov(g, gr);
        self.intrinsic("generator_mode", gr, 1);
        self.star(mode);
        let unwrap = self.label();
        self.compare_jump(Op::JumpIfStrictEqualSmi, Arg::Imm(2), unwrap);
        self.jump(top);
        self.bind(unwrap);
        self.ldar(received);
        self.emit(Op::Yield, &[Arg::Reg(g)]);
        self.acc = Acc::default();
        self.star(received);
        self.mov(g, gr);
        self.intrinsic("generator_mode", gr, 1);
        let thrown = self.label();
        self.compare_jump(Op::JumpIfStrictEqualSmi, Arg::Imm(1), thrown);
        self.lda_smi(2);
        self.bind(thrown);
        self.star(mode);
        self.jump(top);
        self.bind(closing);
        self.intrinsic("async_delegate_closed", it, 1);
        self.jump(checked);
        // (`received` awaited: the generator returns it.)
        self.bind(returned);
        self.intrinsic("async_from_sync_done", it, 1);
        self.jump_if(Jmp::False, checked);
        self.mov(result, v);
        self.bind(done);
        // (A `return()` passed on: the generator returns the value.)
        let (ret, end) = (self.label(), self.label());
        self.ldar(mode);
        self.compare_jump(Op::JumpIfStrictEqualSmi, Arg::Imm(2), ret);
        self.jump(end);
        self.bind(ret);
        self.ldar(v);
        self.return_acc(pos, false)?;
        self.bind(end);
        self.ldar(v);
        self.temp = mark;
        Ok(())
    }

    /// A derived class's constructor returning `acc`: the object it
    /// returns, else `this` (see `intrinsics::derived_return`).
    fn derived_return(&mut self, pos: Pos, undefined: bool) -> R<()> {
        if self.f.class_kind != 3 || !self.reachable {
            return Ok(());
        }
        let mark = self.temp;
        // `undefined` returned (`return;`, the end): `this`, checked
        // initialized (`derived_this`, which compiled code makes inline).
        if undefined {
            let t = self.alloc(pos)?;
            if self.f.uses_this {
                self.load_raw("%this", pos)?;
                self.star(t);
            } else {
                self.mov(0, t);
            }
            self.intrinsic("derived_this", t, 1);
            self.temp = mark;
            return Ok(());
        }
        let v = self.alloc(pos)?;
        self.star(v);
        let t = self.alloc(pos)?;
        if self.f.uses_this {
            self.load_raw("%this", pos)?;
            self.star(t);
        } else {
            self.mov(0, t);
        }
        self.intrinsic("derived_return", v, 2);
        self.temp = mark;
        Ok(())
    }

    /// Whether `this` here is a derived class constructor's (not
    /// initialized until `super()` returns).
    fn derived_this(&self) -> bool {
        let mut k = self.index;
        while self.p.functions[k].arrow {
            match self.p.functions[k].parent {
                Some(q) => k = q,
                None => return false,
            }
        }
        self.p.functions[k].class_kind == 3 || (k == 0 && self.p.direct_eval && self.p.eval_new_target)
    }

    /// Whether this is a direct `eval`'s code run by a function, maybe a
    /// derived class's constructor before `super()`: its `this` (register
    /// 0) checked, as such a constructor's.
    fn eval_this(&self) -> bool {
        self.index == 0 && self.p.direct_eval && self.p.eval_new_target
    }

    // ---- Tests ----

    /// Jump to `t` if `e` is truthy and to `f` otherwise, one of which is
    /// reached by falling through (see [`Fall`]).
    fn test(&mut self, e: &Expr, t: L, f: L, fall: Fall) -> R<()> {
        deep(e.pos)?;
        let mark = self.temp;
        match &e.kind {
            ExprKind::Unary(UnOp::Not, x) => self.test(x, f, t, fall.flip())?,
            ExprKind::Logical(true, a, b) => {
                let mid = self.label();
                self.test(a, mid, f, Fall::True)?;
                self.bind(mid);
                self.test(b, t, f, fall)?;
            }
            ExprKind::Logical(false, a, b) => {
                let mid = self.label();
                self.test(a, t, mid, Fall::False)?;
                self.bind(mid);
                self.test(b, t, f, fall)?;
            }
            ExprKind::Bool(v) => {
                if *v && fall == Fall::False {
                    self.jump(t);
                } else if !*v && fall == Fall::True {
                    self.jump(f);
                }
            }
            ExprKind::Binary(op, l, r) => self.test_binary(*op, l, r, t, f, fall, e.pos)?,
            _ => {
                self.value(e)?;
                self.branch(is_boolean(e), t, f, fall);
            }
        }
        self.temp = mark;
        Ok(())
    }

    /// Jump on the value in the accumulator.
    fn branch(&mut self, boolean: bool, t: L, f: L, fall: Fall) {
        match (fall, boolean) {
            (Fall::True, true) => self.jump_if(Jmp::False, f),
            (Fall::True, false) => self.jump_if(Jmp::ToBooleanFalse, f),
            (Fall::False, true) => self.jump_if(Jmp::True, t),
            (Fall::False, false) => self.jump_if(Jmp::ToBooleanTrue, t),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn test_binary(&mut self, op: BinOp, l: &Expr, r: &Expr, t: L, f: L, fall: Fall, pos: Pos) -> R<()> {
        match op {
            BinOp::Ne => return self.test_binary(BinOp::Eq, l, r, f, t, fall.flip(), pos),
            BinOp::StrictNe => {
                return self.test_binary(BinOp::StrictEq, l, r, f, t, fall.flip(), pos);
            }
            // The relational compare-and-jumps only jump when true (a
            // negation isn't one: NaN makes both false).
            BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge if fall == Fall::False => {
                // A local `r` is read at the jump, after `l`: what `l OP r`
                // reads anyway, even if `l` assigns it.
                if let Some(k) = smi(r) {
                    self.value(l)?;
                    self.compare_jump(Self::jump_smi_op(op), Arg::Imm(k), t);
                    return Ok(());
                }
                if let Some(rr) = self.local(r) {
                    self.value(l)?;
                    self.compare_jump(Self::jump_reg_op(op), Arg::Reg(rr), t);
                    return Ok(());
                }
            }
            _ => {}
        }
        let tests_one_value = Self::nullish_test(op, l, r).is_some();
        self.binary(op, l, r, pos)?;
        let boolean = tests_one_value
            || matches!(op, BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge | BinOp::Eq | BinOp::StrictEq);
        self.branch(boolean, t, f, fall);
        Ok(())
    }

    /// Whether a test of `e` jumps more cheaply when true than when false.
    fn jumps_when_true(&self, e: &Expr) -> bool {
        matches!(&e.kind, ExprKind::Binary(BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge, _, r)
            if smi(r).is_some() || self.local(r).is_some())
    }

    /// The compare-and-jump `acc OP imm` for relational `op`.
    fn jump_smi_op(op: BinOp) -> Op {
        match op {
            BinOp::Lt => Op::JumpIfLessSmi,
            BinOp::Le => Op::JumpIfLessEqualSmi,
            BinOp::Gt => Op::JumpIfGreaterSmi,
            _ => Op::JumpIfGreaterEqualSmi,
        }
    }

    /// The compare-and-jump `acc OP r` for relational `op`.
    fn jump_reg_op(op: BinOp) -> Op {
        match op {
            BinOp::Lt => Op::JumpIfLess,
            BinOp::Le => Op::JumpIfLessEqual,
            BinOp::Gt => Op::JumpIfGreater,
            _ => Op::JumpIfGreaterEqual,
        }
    }

    // ---- Statements ----

    fn stmt(&mut self, s: &'a Stmt) -> R<()> {
        self.depth += 1;
        let r = self.stmt_inner(s);
        self.depth -= 1;
        r
    }

    fn stmt_inner(&mut self, s: &'a Stmt) -> R<()> {
        deep(s.pos)?;
        let mark = self.temp;
        let labels = std::mem::take(&mut self.pending_labels);
        match &s.kind {
            StmtKind::Var(ds) => self.var_decls(ds)?,
            StmtKind::Lexical(_, ds) => self.lexical_decls(ds)?,
            // A function declaration in a block: its binding there was
            // made where the block starts; in sloppy mode its `var` (Annex
            // B), `undefined` so far, gets it here.
            StmtKind::Function(i) if self.p.functions[*i].binding.is_some() => {
                let f = &self.p.functions[*i];
                if f.annex_b {
                    let b = f.binding.as_deref().unwrap();
                    // (A direct `eval`'s: none if a block-scoped binding
                    // around the `eval` in its function has the name, a
                    // catch parameter's the function's `var` past it: see
                    // `intrinsics::eval_annex_b`.)
                    let end = self.label();
                    if self.p.direct_eval && self.index == 0 {
                        let name = f.name.as_deref().unwrap();
                        let mark = self.temp;
                        let fenv = self.alloc(s.pos)?;
                        if self.p.eval_global {
                            self.emit(Op::LdaUndefined, &[]);
                        } else {
                            self.load_raw("%e2", s.pos)?;
                        }
                        self.star(fenv);
                        let n = self.alloc(s.pos)?;
                        self.string(name);
                        self.star(n);
                        let v = self.alloc(s.pos)?;
                        self.load_raw(b, s.pos)?;
                        self.star(v);
                        let k = self.alloc(s.pos)?;
                        self.lda_smi(bound_kind(self.p, name).unwrap_or(0) as i32);
                        self.star(k);
                        // (The scope objects of bindings inside the
                        // function's, `%e2`: see `parse::parse_pass`.)
                        let chain = &self.p.functions[0].withs;
                        let d = chain.iter().position(|w| &**w == "%e2").map_or(0, |d| d + 1);
                        let inner: Vec<Name> = chain[d..].iter().filter(|w| w.starts_with("%s")).cloned().collect();
                        for w in &inner {
                            let r = self.alloc(s.pos)?;
                            self.load_raw(w, s.pos)?;
                            self.star(r);
                        }
                        self.intrinsic("eval_annex_b", fenv, (4 + inner.len()) as u8);
                        self.temp = mark;
                        self.jump_if(Jmp::True, end);
                    }
                    self.load_raw(b, s.pos)?;
                    if self.p.direct_eval && self.index == 0 && !self.p.eval_global {
                        // (Its `var` is the caller's: in the scope object.)
                        self.store_var(f.name.as_deref().unwrap(), s.pos)?;
                    } else if self.index == 0 {
                        // (A global, unless a block-scoped binding or the
                        // global object stopped this specific declaration when
                        // the script's declarations were made; else stored as
                        // any, a block-scoped binding made since first.)
                        let name = f.name.as_deref().unwrap();
                        let slot = *self
                            .annex_b_slots
                            .get(i)
                            .expect("Annex B declaration slot recorded where the script begins");
                        let record = self.annex_b_skipped.expect("Annex B functions recorded where the script begins");
                        let mark = self.temp;
                        let v = self.alloc(s.pos)?;
                        self.star(v);
                        let idx_r = self.alloc(s.pos)?;
                        self.lda_smi(slot as i32);
                        self.star(idx_r);
                        let r = self.alloc(s.pos)?;
                        self.mov(record, r);
                        let n_r = self.alloc(s.pos)?;
                        self.string(original(name));
                        self.star(n_r);
                        let v_r = self.alloc(s.pos)?;
                        self.mov(v, v_r);
                        self.intrinsic("annex_b_skipped", idx_r, 4);
                        self.jump_if(Jmp::True, end);
                        self.ldar(v);
                        self.temp = mark;
                        self.global(Op::StaGlobal, name);
                    } else {
                        self.init_var(f.annex_var.as_deref().or(f.name.as_deref()).unwrap(), s.pos)?;
                    }
                    self.bind(end);
                }
            }
            StmtKind::Function(i) if self.depth > 1 => {
                self.closure(*i);
                let name = self.p.functions[*i].name.as_deref().unwrap();
                self.store_var(name, s.pos)?;
            }
            StmtKind::Function(_) | StmtKind::Empty => {}
            StmtKind::Expr(e) if self.completion.is_some() => {
                self.value(e)?;
                self.star(self.completion.unwrap());
            }
            StmtKind::Expr(e) => self.effect(e)?,
            // A statement with a body completes as `undefined` unless an
            // expression statement in it says otherwise (UpdateEmpty).
            StmtKind::If(..)
            | StmtKind::For { .. }
            | StmtKind::ForIn { .. }
            | StmtKind::ForOf { .. }
            | StmtKind::While(..)
            | StmtKind::DoWhile(..)
            | StmtKind::Switch(..)
            | StmtKind::Try(..)
            | StmtKind::With(..)
                if self.completion.is_some() && !std::ptr::eq(self.cleared, s) && !using_try(s) =>
            {
                self.emit(Op::LdaUndefined, &[]);
                self.star(self.completion.unwrap());
                let outer = std::mem::replace(&mut self.cleared, s);
                self.pending_labels = labels;
                let r = self.stmt_inner(s);
                self.cleared = outer;
                return r;
            }
            StmtKind::If(c, then, None) if self.in_try == 0 && returns(then) && self.jumps_when_true(c) => {
                // The `then` branch goes out of line, so the test can jump
                // to it.
                let (lt, cont) = (self.label(), self.label());
                self.test(c, lt, cont, Fall::False)?;
                self.bind(cont);
                self.deferred.push((lt, then));
            }
            StmtKind::If(c, then, other) => {
                let (lt, lf) = (self.label(), self.label());
                self.test(c, lt, lf, Fall::True)?;
                self.bind(lt);
                self.stmt(then)?;
                match other {
                    None => self.bind(lf),
                    Some(other) => {
                        let end = self.label();
                        self.jump(end);
                        self.bind(lf);
                        self.stmt(other)?;
                        self.bind(end);
                    }
                }
            }
            StmtKind::For { init, test, update, body } => {
                let mut fresh = Vec::new();
                let scope = self.enter_loop(s)?;
                let mut head = Vec::new();
                match init {
                    Some(ForInit::Var(ds)) => self.var_decls(ds)?,
                    Some(ForInit::Lexical(_, ds)) => {
                        for (n, _) in ds {
                            self.fresh_binding(n, true, s.pos)?;
                            if self.scopes.captured[self.index].contains(&&**n) {
                                fresh.push(&**n);
                            }
                        }
                        self.lexical_decls(ds)?;
                        // The first iteration's copy, before the first test:
                        // closures made in the declarations keep theirs
                        // (CreatePerIterationEnvironment, ForBodyEvaluation
                        // step 2).
                        for n in &fresh {
                            self.fresh_binding(n, false, s.pos)?;
                        }
                        if let Some(b) = scope {
                            head = b.vars.iter().copied().filter(|v| ds.iter().any(|(n, _)| &**n == *v)).collect();
                            self.fresh_loop_box(b, &head, s.pos)?;
                        }
                    }
                    Some(ForInit::Expr(e)) => self.effect(e)?,
                    None => {}
                }
                let first_passes = match test {
                    None => true,
                    Some(c) => first_test_passes(init.as_ref(), c),
                };
                self.fresh = fresh;
                self.fresh_box = scope.map(|b| (b, head));
                self.looping(labels, *test, *update, body, !first_passes)?;
            }
            StmtKind::While(c, body) => {
                let first_passes = matches!(c.kind, ExprKind::Bool(true));
                self.fresh_box = self.enter_loop(s)?.map(|b| (b, Vec::new()));
                self.looping(labels, Some(c), None, body, !first_passes)?;
            }
            StmtKind::DoWhile(body, c) => {
                self.fresh_box = self.enter_loop(s)?.map(|b| (b, Vec::new()));
                self.looping(labels, Some(c), None, body, false)?
            }
            StmtKind::With(o, name, body) => {
                // (Each time the statement runs, its own binding: closures in
                // it keep their object, `for (…) with (o) f = () => x`. First:
                // a box's copies its value through `acc`.)
                let saved = std::mem::take(&mut self.withs);
                self.fresh_binding(name, false, s.pos)?;
                self.withs = saved;
                let mark = self.temp;
                let t = self.alloc(s.pos)?;
                self.into(o, t)?;
                self.intrinsic("to_object", t, 1);
                self.temp = mark;
                let saved = std::mem::take(&mut self.withs);
                self.store_var(name, s.pos)?;
                self.withs = saved;
                self.withs.push(name.clone());
                let res = self.stmt(body);
                self.withs.pop();
                res?;
            }
            StmtKind::ForIn { name, object, body, fresh, head, .. } => {
                self.fresh_box = self.enter_loop(s)?.map(|b| (b, Vec::new()));
                self.for_in(labels, name, *fresh, head, object, body, s.pos)?
            }
            StmtKind::ForOf { kind, target, iterable, body, pattern, is_await } => {
                self.fresh_box = self.enter_loop(s)?.map(|b| (b, Vec::new()));
                self.for_of(labels, *kind, target, pattern.as_deref(), iterable, body, *is_await, s.pos)?
            }
            StmtKind::Switch(d, cases) => self.switch(labels, d, cases)?,
            StmtKind::Try(block, catch, finally) => self.try_stmt(block, catch, finally, s.pos)?,
            StmtKind::Throw(e) => {
                self.value(e)?;
                self.emit(Op::Throw, &[]);
            }
            StmtKind::Return(e) => {
                match e {
                    Some(e) if self.tail_position() => {
                        tail_callees(e, &mut self.tail);
                        let r = self.value(e);
                        self.tail.clear();
                        r?
                    }
                    Some(e) => self.value(e)?,
                    None => self.emit(Op::LdaUndefined, &[]),
                }
                // (An async generator's value awaited.)
                if self.f.is_async && self.f.generator && e.is_some() {
                    self.yield_acc(s.pos)?;
                }
                self.return_acc(s.pos, e.is_none())?;
            }
            StmtKind::Break(label) | StmtKind::Continue(label) => {
                let brk = matches!(s.kind, StmtKind::Break(_));
                let target = self.targets.iter().rev().find(|t| match (label, brk) {
                    (Some(l), _) => t.labels.contains(l),
                    (None, true) => t.breakable,
                    (None, false) => t.cont.is_some(),
                });
                let l = match target {
                    Some(t) if brk => t.brk,
                    Some(Target { cont: Some(c), .. }) => *c,
                    _ => {
                        let what = if brk { "break" } else { "continue" };
                        return Err(Error::new(s.pos as usize, format!("no target for `{what}`")));
                    }
                };
                // The `try` statements inside the target, left on the way.
                let t = target.map(|t| t as *const Target).unwrap();
                let at = self.targets.iter().position(|x| std::ptr::eq(x, t)).unwrap();
                // A break or continue may replace a throw, but must not
                // cancel termination. Check each exceptional `finally` exited
                // by this jump against the frame's active termination handler.
                let mut i = self.cleanup_frames.len();
                while i > 0 {
                    i -= 1;
                    let (depth, handler_pc) = self.cleanup_frames[i];
                    if at < depth {
                        let mark = self.temp;
                        let r = self.alloc(s.pos)?;
                        self.lda_smi(handler_pc as i32);
                        self.star(r);
                        self.intrinsic("leave_cleanup", r, 1);
                        self.temp = mark;
                    }
                }
                let mut depth = self.trys.iter().position(|c| c.targets > at).unwrap_or(self.trys.len());
                // (`continue` stays in a `for … of`'s own.)
                if !brk && let Some(k) = self.targets[at].inner_try {
                    depth = depth.max(k + 1);
                }
                if self.trys[depth..].iter().any(|c| c.finally.is_some() || c.close.is_some()) {
                    self.leave_trys(depth)?;
                    self.jump(l);
                    self.reenter_trys(depth);
                } else {
                    self.jump(l);
                }
            }
            StmtKind::Block(b) => {
                self.enter_scope(b, s.pos)?;
                for s in b {
                    self.stmt(s)?;
                }
            }
            StmtKind::Labeled(name, body) => {
                let mut labels = labels;
                labels.push(name.clone());
                if matches!(
                    body.kind,
                    StmtKind::For { .. }
                        | StmtKind::While(..)
                        | StmtKind::DoWhile(..)
                        | StmtKind::ForIn { .. }
                        | StmtKind::ForOf { .. }
                        | StmtKind::Labeled(..)
                ) {
                    self.pending_labels = labels;
                    self.stmt(body)?;
                } else {
                    let brk = self.label();
                    self.targets.push(Target { labels, brk, cont: None, breakable: false, inner_try: None });
                    self.stmt(body)?;
                    self.targets.pop();
                    self.bind(brk);
                }
            }
        }
        self.temp = mark;
        Ok(())
    }

    /// `switch`: the discriminant in a temporary, then a test of each case
    /// in order, jumping to its statements (`JumpIfStrictEqualSmi` for an
    /// int32 literal, which keeps the discriminant in `acc`), then a jump
    /// to `default` or past the end; the statements follow in order, each
    /// falling into the next.
    fn switch(&mut self, labels: Vec<Name>, d: &Expr, cases: &'a [(Option<Expr>, Vec<Stmt>)]) -> R<()> {
        // A local discriminant tested only against literals can't change
        // before the jump: its register serves.
        let literal_tests = cases.iter().all(|(t, _)| t.as_ref().is_none_or(|t| smi(t).is_some()));
        let dr = match self.local(d) {
            Some(r) if literal_tests => r,
            _ => {
                self.value(d)?;
                let t = self.alloc(d.pos)?;
                self.star(t);
                t
            }
        };
        for (_, body) in cases {
            self.enter_scope(body, d.pos)?;
        }
        let bodies: Vec<L> = cases.iter().map(|_| self.label()).collect();
        let end = self.label();
        for ((test, _), &l) in cases.iter().zip(&bodies) {
            let Some(test) = test else { continue };
            match smi(test) {
                Some(k) => {
                    self.ldar(dr);
                    self.compare_jump(Op::JumpIfStrictEqualSmi, Arg::Imm(k), l);
                }
                None => {
                    self.value(test)?;
                    self.emit(Op::TestStrictEqual, &[Arg::Reg(dr)]);
                    self.jump_if(Jmp::True, l);
                }
            }
        }
        match cases.iter().position(|(t, _)| t.is_none()) {
            Some(i) => self.jump(bodies[i]),
            None => self.jump(end),
        }
        self.targets.push(Target { labels, brk: end, cont: None, breakable: true, inner_try: None });
        for ((_, body), &l) in cases.iter().zip(&bodies) {
            self.bind(l);
            for s in body {
                self.stmt(s)?;
            }
        }
        self.targets.pop();
        self.bind(end);
        Ok(())
    }

    /// `for (target of iterable) body`: the iterator in a register; each
    /// step's value (`HOLE` when done, see `intrinsics::iterator_step`) to
    /// the target, then the body. Inside a `try` of its own whose exits
    /// close the iterator (see `TryCtx::close`), and an exception too.
    fn for_of(
        &mut self,
        labels: Vec<Name>,
        kind: u8,
        target: &Expr,
        pattern: Option<&Pattern>,
        iterable: &Expr,
        body: &'a Stmt,
        is_await: bool,
        pos: Pos,
    ) -> R<()> {
        let scope = self.fresh_box.take();
        let it = self.alloc(pos)?;
        // (`for await`: whether over a sync iterator, stepped as
        // AsyncFromSyncIterator; `[record, sync, v]` for the intrinsics.
        // Else the register after `it` is the rest of `IteratorOpen`'s
        // state.)
        let sync = if is_await { Some(self.alloc(pos)?) } else { None };
        if !is_await {
            self.alloc(pos)?;
        }
        let v = self.alloc(pos)?;
        let hole = self.alloc(pos)?;
        // (`let`/`const`: not initialized while the iterable is evaluated.)
        if kind >= 2 {
            let mut ns = Vec::new();
            match (pattern, &target.kind) {
                (Some(p), _) => p.names(&mut ns),
                (None, ExprKind::Ident(n)) => ns.push(n.clone()),
                _ => {}
            }
            for n in &ns {
                self.fresh_binding(n, true, pos)?;
            }
        }
        self.into(iterable, v)?;
        match sync {
            Some(sync) => {
                // (`[iterable, method]`: GetIterator(iterable, async), its
                // `Symbol.asyncIterator` read once.)
                let mark = self.temp;
                let (t, s) = (self.alloc(pos)?, self.alloc(pos)?);
                self.intrinsic("async_iterator_method", v, 1);
                self.star(s);
                self.intrinsic("async_iterator_sync", s, 1);
                self.star(sync);
                self.mov(v, t);
                self.intrinsic("get_async_iterator", t, 2);
                self.temp = mark;
                self.star(it);
            }
            None => {
                self.mov(v, it);
                self.emit(Op::IteratorOpen, &[Arg::Reg(it)]);
            }
        }
        self.emit(Op::LdaHole, &[]);
        self.star(hole);
        let (top, cont, done, brk) = (self.loop_label(), self.label(), self.label(), self.label());
        self.targets.push(Target { labels, brk, cont: Some(cont), breakable: true, inner_try: Some(self.trys.len()) });
        self.open_try(None);
        self.trys.last_mut().unwrap().close = Some(it);
        self.trys.last_mut().unwrap().close_async = sync;
        self.in_try += 1;
        self.bind(top);
        // (What the step throws, `next()`, a result's `done` or `value`,
        // doesn't close the iterator: outside the loop's `try`, its awaits
        // too, whose returns would leave it.)
        self.pause_try();
        let paused = self.trys.pop().expect("the loop's try");
        let step = |g: &mut Self| -> R<()> {
            if sync.is_none() {
                g.emit(Op::IteratorNext, &[Arg::Reg(it)]);
                return Ok(());
            }
            // `await it.next()`, then its value.
            g.intrinsic("async_iterator_next", it, 2);
            g.yield_acc(pos)?;
            g.star(v);
            g.intrinsic("async_iterator_value", it, 3);
            Ok(())
        };
        let r = step(self);
        self.trys.push(paused);
        r?;
        self.star(v);
        self.resume_try();
        self.emit(Op::TestStrictEqual, &[Arg::Reg(hole)]);
        self.jump_if(Jmp::True, done);
        // (Each iteration's scope object, if the loop has one.)
        if let Some((b, _)) = &scope {
            self.fresh_loop_box(b, &[], pos)?;
        }
        match (kind, &target.kind) {
            _ if pattern.is_some() => {
                let p = pattern.unwrap();
                if kind >= 2 {
                    let mut ns = Vec::new();
                    p.names(&mut ns);
                    for n in &ns {
                        self.fresh_binding(n, false, pos)?;
                    }
                }
                self.destructure(
                    p,
                    v,
                    if kind >= 2 {
                        2
                    } else if kind == 1 {
                        1
                    } else {
                        0
                    },
                    pos,
                )?;
            }
            (2 | 3, ExprKind::Ident(n)) => {
                self.fresh_binding(n, false, pos)?;
                self.ldar(v);
                self.init_var(n, pos)?;
            }
            (_, ExprKind::Ident(n)) => {
                self.store_resolved_var(n, v, pos)?;
            }
            (_, ExprKind::Member(o, name)) => {
                let ro = self.reg(o, &[])?;
                self.ldar(v);
                self.member(Op::SetNamed, ro, name)?;
            }
            (_, ExprKind::Index(o, k)) => {
                let ro = self.reg(o, &[k])?;
                let rk = self.reg(k, &[])?;
                self.ldar(v);
                let ic = self.auto_ic("[]keyed");
                self.emit(Op::SetKeyed, &[Arg::Reg(ro), Arg::Reg(rk), ic]);
            }
            (_, ExprKind::SuperMember(..)) => {
                let mark = self.temp;
                let h = self.super_ref(target, pos)?;
                self.ldar(v);
                self.super_store(h, pos)?;
                self.temp = mark;
            }
            (_, ExprKind::Call(..)) => self.invalid_target(target)?,
            _ => return unsupported(pos, "this `for … of` target"),
        }
        self.stmt(body)?;
        self.bind(cont);
        self.jump(top);
        self.bind(done);
        self.in_try -= 1;
        let ranges = self.close_try();
        self.targets.pop();
        if self.reachable {
            self.jump(brk);
        }
        // An exception: the iterator closed (its own errors lost, and
        // with `for await`, how what `return()` gives settles, but awaited
        // all the same), then thrown on.
        let handler = self.label();
        self.labels[handler.0].used = true;
        self.reachable = false;
        self.bind(handler);
        let at = self.asm.offset() as u32;
        self.handlers.extend(ranges.iter().map(|&(s, e)| (s, e, at)));
        let e = self.alloc(pos)?;
        self.star(e);
        if is_await {
            let Var::Reg(g) = self.resolve(GEN, pos)? else {
                return unsupported(pos, "a generator with this many variables");
            };
            let closed = self.label();
            let (t, s) = (self.alloc(pos)?, self.alloc(pos)?);
            self.mov(it, t);
            self.mov(sync.expect("a for await"), s);
            self.intrinsic("async_iterator_close_quiet", t, 2);
            self.star(t);
            self.emit(Op::TestStrictEqual, &[Arg::Reg(hole)]);
            self.jump_if(Jmp::True, closed);
            self.ldar(t);
            self.emit(Op::Yield, &[Arg::Reg(g)]);
            self.acc = Acc::default();
            self.reachable = true;
            self.bind(closed);
        } else {
            self.intrinsic("iterator_close_quiet", it, 2);
        }
        self.ldar(e);
        self.emit(Op::Throw, &[]);
        self.bind(brk);
        Ok(())
    }

    /// `for (x in o) body`: the keys as an array (`ForInKeys`), then a
    /// loop over them with an index in a temporary:
    /// `keys; i = 0; Jump test; body: x = keys[i]; …; continue: i++;
    /// test: keys.length > i, back to body; break:`.
    #[expect(clippy::too_many_arguments, reason = "a statement's parts")]
    fn for_in(
        &mut self,
        labels: Vec<Name>,
        name: &str,
        fresh: bool,
        head: &[Name],
        object: &Expr,
        body: &'a Stmt,
        pos: Pos,
    ) -> R<()> {
        let scope = self.fresh_box.take();
        if fresh {
            self.fresh_binding(name, true, pos)?;
        }
        // (A pattern's names: not initialized while the object is
        // evaluated, ForIn/OfHeadEvaluation steps 2-3; the body's
        // declaration makes each iteration's.)
        for n in head {
            self.fresh_binding(n, true, pos)?;
        }
        // A key deleted before its turn isn't visited (§14.7.5.9): checked
        // before each, with the object and the key (`ForInHas`). Whatever
        // the body, as a getter, a setter, a conversion or a proxy's trap
        // it runs may delete one, and so may the target's store.
        let (o, k) = (self.alloc(pos)?, self.alloc(pos)?);
        self.value(object)?;
        self.star(o);
        self.emit(Op::ForInKeys, &[]);
        let keys = self.alloc(pos)?;
        self.star(keys);
        let i = self.alloc(pos)?;
        self.lda_smi(0);
        self.star(i);
        let (top, cont, test, brk) = (self.loop_label(), self.label(), self.label(), self.label());
        self.jump(test);
        self.bind(top);
        // (Each iteration's scope object, if the loop has one.)
        if let Some((b, _)) = &scope {
            self.fresh_loop_box(b, &[], pos)?;
        }
        self.ldar(i);
        let ic = self.auto_ic("[]keyed");
        self.emit(Op::GetKeyed, &[Arg::Reg(keys), ic]);
        self.star(k);
        self.ldar(o);
        self.emit(Op::ForInHas, &[Arg::Reg(k)]);
        self.jump_if(Jmp::False, cont);
        if fresh {
            self.fresh_binding(name, false, pos)?;
            self.ldar(k);
            self.init_var(name, pos)?;
        } else {
            self.store_resolved_var(name, k, pos)?;
        }
        self.targets.push(Target { labels, brk, cont: Some(cont), breakable: true, inner_try: None });
        self.stmt(body)?;
        self.targets.pop();
        self.bind(cont);
        self.ldar(i);
        self.emit(Op::Inc, &[]);
        self.star(i);
        self.bind(test);
        self.named(Op::GetNamed, keys, "length");
        self.compare_jump(Op::JumpIfGreater, Arg::Reg(i), top);
        self.bind(brk);
        Ok(())
    }

    /// `let`/`const` declarations: each initialized (`undefined` if not
    /// given a value).
    fn lexical_decls(&mut self, ds: &[(Name, Option<Expr>)]) -> R<()> {
        for (name, init) in ds {
            match init {
                Some(Expr { kind: ExprKind::Bound, .. }) => continue,
                Some(e) if name.is_empty() => {
                    self.effect(e)?;
                    continue;
                }
                Some(e) => self.value(e)?,
                None if name.is_empty() => continue,
                None => self.emit(Op::LdaUndefined, &[]),
            }
            self.init_var(name, init.as_ref().map_or(0, |e| e.pos))?;
        }
        Ok(())
    }

    fn var_decls(&mut self, ds: &[(Name, Option<Expr>)]) -> R<()> {
        for (name, init) in ds {
            if let Some(Expr { kind: ExprKind::Bound, .. }) = init {
                continue;
            }
            if name.is_empty() {
                if let Some(e) = init {
                    self.effect(e)?;
                }
                continue;
            }
            // (Inside `with`, the reference resolved before the value, as
            // an assignment's: VariableDeclaration's Evaluation, ECMA-262
            // 14.3.2.1, ResolveBinding first.)
            match init {
                Some(e) if self.in_with(name) => self.with_assign(name, e, e.pos)?,
                // (A global checked: see `may_be_unresolvable`.)
                Some(e) if !literal(e) && self.may_be_unresolvable(name, e.pos) => {
                    let mark = self.temp;
                    let r = self.global_ref(name, e.pos)?;
                    self.value(e)?;
                    let val = self.alloc(e.pos)?;
                    self.star(val);
                    self.global_put(r, name, val, e.pos)?;
                    self.temp = mark;
                }
                Some(e) if literal(e) && self.is_global_binding(name, e.pos) => {
                    self.value(e)?;
                    self.global(Op::StaGlobalAssign, name);
                }
                Some(e) if self.is_global_binding(name, e.pos) => {
                    let mark = self.temp;
                    let res = self.alloc(e.pos)?;
                    self.global(Op::ResolveGlobal, name);
                    self.star(res);
                    self.value(e)?;
                    self.global_reg(Op::StaGlobalResolved, res, name);
                    self.temp = mark;
                }
                Some(e) => {
                    self.value(e)?;
                    self.store_var(name, e.pos)?;
                }
                None => {}
            }
        }
        Ok(())
    }

    /// A rotated loop: `[Jump test]; body: …; continue: update; test: …,
    /// jumping back to body; break:`.
    fn looping(
        &mut self,
        labels: Vec<Name>,
        test: Option<&Expr>,
        update: Option<&Expr>,
        body: &'a Stmt,
        jump_to_test: bool,
    ) -> R<()> {
        let fresh = std::mem::take(&mut self.fresh);
        let scope = self.fresh_box.take();
        let (top, cont, test_l, brk) = (self.loop_label(), self.label(), self.label(), self.label());
        if jump_to_test {
            self.jump(test_l);
        }
        self.bind(top);
        self.targets.push(Target { labels, brk, cont: Some(cont), breakable: true, inner_try: None });
        self.stmt(body)?;
        self.targets.pop();
        self.bind(cont);
        // `for (let i …)`: closures of this iteration keep its `i`.
        for n in fresh {
            self.fresh_binding(n, false, body.pos)?;
        }
        // (Its scope object, if it has one: the next iteration's, with
        // the head's variables as they are, before the update.)
        if let Some((b, head)) = &scope {
            self.fresh_loop_box(b, head, body.pos)?;
        }
        if let Some(u) = update {
            self.effect(u)?;
        }
        self.bind(test_l);
        match test {
            Some(c) => self.test(c, top, brk, Fall::False)?,
            None => self.jump(top),
        }
        self.bind(brk);
        Ok(())
    }
}

/// Whether `for (init; test; …)`'s first test is known to pass: `init`
/// sets `x` to `a` and `test` is `x < b` (or `<=`, `>`, `>=`), and `a` is
/// in that relation to `b`.
fn first_test_passes(init: Option<&ForInit>, test: &Expr) -> bool {
    let ExprKind::Binary(op @ (BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge), x, b) = &test.kind else {
        return false;
    };
    let (ExprKind::Ident(x), Some(b)) = (&x.kind, smi(b)) else {
        return false;
    };
    let start = match init {
        // The last initializer must be `x`'s, so no other can change it.
        Some(ForInit::Var(ds) | ForInit::Lexical(_, ds)) => match ds.last() {
            Some((n, Some(e))) if n == x => smi(e),
            _ => None,
        },
        Some(ForInit::Expr(Expr { kind: ExprKind::Assign(None, t, e), .. })) if matches!(&t.kind, ExprKind::Ident(n) if n == x) => {
            smi(e)
        }
        _ => None,
    };
    start.is_some_and(|a| match op {
        BinOp::Lt => a < b,
        BinOp::Le => a <= b,
        BinOp::Gt => a > b,
        _ => a >= b,
    })
}

#[cfg(test)]
mod tests {
    /// Sibling functions that each run out of registers compile again
    /// together: one pass more, not one for each (and a third for those
    /// still out of registers, which take one loop more each time).
    #[test]
    fn functions_out_of_registers_compile_again_together() {
        let lets = (0..230).map(|i| format!("b{i}")).collect::<Vec<_>>().join(", ");
        let keep = (0..230).map(|i| format!("b{i}")).collect::<Vec<_>>().join(" + ");
        let loop_ = (0..50).map(|i| format!("f{i} = {i}")).collect::<Vec<_>>().join(", ");
        let uses = (0..50).map(|i| format!("f{i}")).collect::<Vec<_>>().join(" + ");
        let sibling = |k: usize| {
            format!(
                "function* g{k}() {{ {{ let {lets}; var keep = () => {keep}; }} for (let i = 0; i < 2; i++) {{ let {loop_}; yield () => i + {uses}; }} }}\n"
            )
        };
        let passes = |src: &str| {
            let before = super::PASSES.with(|c| c.get());
            crate::js::compile(src).unwrap_or_else(|e| panic!("{e}"));
            super::PASSES.with(|c| c.get()) - before
        };
        assert_eq!(passes(&sibling(0)), 2);
        let many: String = (0..8).map(sibling).collect();
        assert_eq!(passes(&many), 2);
        // (One that fits compiles once.)
        assert_eq!(passes("function* g() { for (let i = 0; i < 2; i++) yield () => i; }"), 1);
    }

    /// One whose expression runs out of temporaries takes all its loops'
    /// variables out of registers at once, not a loop more at each pass:
    /// one pass more, however many loops it has (150 here).
    #[test]
    fn an_expression_out_of_registers_takes_all_loops_at_once() {
        let lets = (0..50).map(|i| format!("x{i} = {i}")).collect::<Vec<_>>().join(", ");
        let loops: String =
            (0..150).map(|k| format!("do {{ let c{k} = {k}; fs.push(() => c{k}); }} while (false);\n")).collect();
        let deep = (0..190).fold("x0".to_string(), |e, i| format!("x{} * 1 + ({e})", i % 50));
        let pad: String = (0..50).map(|k| format!("function pad{k}(a) {{ return a + {k}; }}\n")).collect();
        let src = format!("function* g() {{ var fs = []; let {lets};\n{loops}var deep = {deep}; yield deep; }}\n{pad}");
        let before = super::PASSES.with(|c| c.get());
        crate::js::compile(&src).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(super::PASSES.with(|c| c.get()) - before, 2);
    }
}
