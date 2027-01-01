//! The JS front end: source text into a bytecode [`Module`].
//!
//! [`lex`] turns the whole source into tokens, [`parse`] builds the syntax
//! tree of every function, and [`codegen`] compiles each function to
//! bytecode. The language is the ES5 subset the microbenchmarks in
//! `bench/micro/` are written in; the code generator further rejects what
//! the instruction set can't express yet.

pub mod ast;
pub mod codegen;
pub mod lex;
mod names;
pub mod parse;

use crate::asm::{Checked, LazyFn, Module};
use lex::Source;
use std::sync::atomic::{AtomicBool, Ordering};

static GLOBAL_STORE_CHECK: AtomicBool = AtomicBool::new(false);
static HTML_DDA: AtomicBool = AtomicBool::new(false);

/// Whether code compiled from now on, in every VM, checks that strict
/// code's store to an undeclared global resolves before the value it
/// stores runs (`--strict-global-check`, which test262's runs use).
///
/// ECMA-262 13.15.2 evaluates the assignment's reference first, so
/// `"use strict"; x = (globalThis.x = 1)` throws a ReferenceError if `x`
/// didn't exist before: PutValue of a reference unresolvable when it was
/// made. No engine does: V8, SpiderMonkey and JavaScriptCore look the
/// global up again when they store (SpiderMonkey's bug 605515, open since
/// 2010; WebKit's bug 247493, closed WONTFIX in 2022 since the spec is to
/// change). ecma262 PR #2205 ("Re-resolve unresolvable references on the
/// global in PutValue", <https://github.com/tc39/ecma262/pull/2205>, open,
/// needing consensus) would make that the spec. Off, the default, cloison
/// does as they do.
pub fn set_global_store_check(on: bool) {
    GLOBAL_STORE_CHECK.store(on, Ordering::Relaxed);
}

pub(crate) fn global_store_check() -> bool {
    GLOBAL_STORE_CHECK.load(Ordering::Relaxed)
}

/// Whether VMs made from now on give test262's host object `$262` an
/// `IsHTMLDDA` (`--is-html-dda`, which test262's runs use), and code
/// compiled from now on, in every VM, is ready for it.
///
/// That object has the [[IsHTMLDDA]] internal slot of ECMA-262's Annex B
/// (B.3.6, `document.all`'s): `typeof` gives "undefined" (B.3.6.3),
/// ToBoolean false (B.3.6.1), and IsLooselyEqual finds it equal to
/// `undefined` and `null` (B.3.6.2). Being an object, it is no nullish
/// value for `??`, `?.`, defaults or `===`. The runtime's ToBoolean,
/// `typeof` and `==` know it in any case (on paths that read an
/// object's class already: a native function's ToBoolean is the
/// runtime's in compiled code). What this option changes is what would
/// cost every program: `x == null` and `x == undefined`, compiled
/// otherwise as `x`'s test for the two values (`TestNullish`, which `??`
/// shares) and as the generic `==` with it on; compiled code's `==` of
/// values its types don't tell, which takes `null` and any object for
/// unequal otherwise and leaves to the interpreter with it on; and the
/// JIT's `typeof` of a native function known by its shape, folded to
/// "function" otherwise. Off, the default, no such object can exist and
/// no code pays for it.
pub fn set_html_dda(on: bool) {
    HTML_DDA.store(on, Ordering::Relaxed);
}

pub(crate) fn html_dda() -> bool {
    HTML_DDA.load(Ordering::Relaxed)
}

static TAIL_CALLS: AtomicBool = AtomicBool::new(false);

/// Whether code compiled from now on, in every VM, makes its calls in
/// tail position proper tail calls (`--tail-calls`, which test262's runs
/// use): ECMA-262 15.10, a strict function's call whose result it
/// returns at once (IsInTailPosition) runs in the caller's frame
/// (PrepareForTailCall), so that tail recursion runs in constant space.
///
/// Only JavaScriptCore ships them; V8 and SpiderMonkey don't (frames
/// vanish from stack traces). Here the interpreter reuses the frame (see
/// `interp::op_tail_call`), and compiled code leaves to it at such a
/// call; a function with one isn't inlined nor called directly from
/// compiled code. That costs strict code, which has many such calls, and
/// nothing to code compiled without them. Off, the default, a call in
/// tail position is a call.
///
/// Some calls in tail position still grow the stack, as a plain call:
/// one with spread arguments (`f(...xs)`, an array the runtime spreads),
/// and one of a function that makes `arguments` or a rest parameter with
/// more arguments than it has parameters (the reused frame keeps its
/// arguments in the parameters' registers). So do calls of a generator,
/// an async function, a class constructor, a native or bound function, a
/// proxy or a function not run yet, and any call in a frame of `new`.
pub fn set_tail_calls(on: bool) {
    TAIL_CALLS.store(on, Ordering::Relaxed);
}

pub(crate) fn tail_calls() -> bool {
    TAIL_CALLS.load(Ordering::Relaxed)
}

/// An error at a byte offset of the source.
#[derive(Debug)]
pub struct Error {
    pub pos: usize,
    pub msg: String,
}

impl Error {
    pub fn new(pos: usize, msg: String) -> Error {
        Error { pos, msg }
    }

    /// `line:column: message`, both 1-based, the offset one of `text`
    /// (a file's text, as the entry points taking a `&str` take it).
    pub fn display(&self, text: &str) -> String {
        let before = &text[..self.pos.min(text.len())];
        let line = before.matches('\n').count() + 1;
        let col = before.rsplit('\n').next().unwrap().chars().count() + 1;
        format!("{line}:{col}: {}", self.msg)
    }

    /// [`Error::display`], the offset one of source code `src`: a
    /// string's code units' column counts their characters, not the
    /// `ESCAPE`s (see `lex::Source`).
    pub fn display_source(&self, src: &Source) -> String {
        if !src.is_units() {
            return self.display(src.as_str());
        }
        let s = src.as_str();
        let before = &s[..self.pos.min(s.len())];
        let line = before.matches('\n').count() + 1;
        let last = &before[before.rfind('\n').map_or(0, |k| k + 1)..];
        let col = last.chars().count() - lex::escapes_before(last, last.len()) + 1;
        format!("{line}:{col}: {}", self.msg)
    }
}

// The entry points taking a `&str` take a file's text, their offsets (an
// AST's, a token's, an error's) the text's; the others, source code
// (`lex::Source`), their offsets its: `eval`'s and `Function`'s a string's
// code units, lone surrogates their own (see `lex::Source::from_units`).

/// Parse `text`, a script's text: its syntax error, if any (at an offset
/// of `text`).
pub fn parse(text: &str) -> Result<(), Error> {
    check_source(&Source::from_text(text))
}

/// [`parse`] of source code `src` (its error at an offset of `src`).
pub fn check_source(src: &Source) -> Result<(), Error> {
    parse::parse(src, &mut lex::lex_source(src, false)?, &ast::Arenas::default()).map(|_| ())
}

/// Whether `src` is a script of one function expression alone, as what
/// `Function` makes of its parameters and body must be: text of either
/// can't end the function and go on after it (`"}); f(); (function(){"`).
pub fn is_one_function_source(src: &Source) -> bool {
    let arena = ast::Arenas::default();
    parse::parse_source_code(src, &arena, true).is_ok_and(|p| {
        matches!(&p.functions[0].body[..], [ast::Stmt { kind: ast::StmtKind::Expr(e), .. }]
            if matches!(e.kind, ast::ExprKind::Function(_)))
    })
}

/// Compile `text`, a script's text, to a module; errors are
/// `line:column: message`.
pub fn compile(text: &str) -> Result<Checked, String> {
    let src = Source::from_text(text);
    compile_checked(&src).map_err(|e| e.display(text))
}

/// [`compile`] of source code `src`.
pub fn compile_source(src: &Source) -> Result<Checked, String> {
    compile_checked(src).map_err(|e| e.display_source(src))
}

fn compile_checked(src: &Source) -> Result<Checked, Error> {
    let arena = ast::Arenas::default();
    parse::parse_source_code(src, &arena, false)
        .and_then(|p| codegen::generate_source(&p, src))
        // SAFETY: the front end's code is right by construction.
        .map(|m| unsafe { Checked::new_unchecked(m) })
}

/// Module text `text`'s requests, imports and exports (module `id`'s);
/// errors are `line:column: message`.
pub fn module_info(text: &str, id: i32) -> Result<ast::ModuleInfo, String> {
    let src = Source::from_text(text);
    let arena = ast::Arenas::default();
    let p = parse::parse_module_source(&src, &arena, id).map_err(|e| e.display(text))?;
    Ok(p.module.unwrap_or_default())
}

/// Compile module text `text` (module `id`, see `module`): a script whose
/// value is the module's function (see `ast::MODULE_FUNCTION`). `links`:
/// per import (see `ast::ModuleInfo::imports`), the variable of the scope
/// object its holder is, or none (the holder is the value).
pub fn compile_module(text: &str, id: i32, links: &[Option<String>]) -> Result<Module, String> {
    let src = Source::from_text(text);
    let arena = ast::Arenas::default();
    parse::parse_module_source(&src, &arena, id)
        .and_then(|mut p| {
            for imp in p.imports.values_mut() {
                imp.prop = links[imp.index].clone();
            }
            codegen::generate_source(&p, &src)
        })
        .map_err(|e| e.display(text))
}

/// Compile `src`, a script run by `eval` or made by `Function`, leaving
/// its functions to compile at their first calls (see
/// [`codegen::generate_lazy`]), their bodies only skimmed (see
/// [`parse::parse_with`]).
pub fn compile_script_lazy_source(src: &Source) -> Result<Module, String> {
    let (source, at) = src.unit_string();
    let compile = |skim| {
        let arena = ast::Arenas::default();
        parse::parse_source_code(src, &arena, skim)
            .and_then(|p| codegen::generate_lazy_units(&p, 0, &source, &*at, &[]))
    };
    match compile(true) {
        Err(e) if e.msg == codegen::SKIMMED_TOO_SOON => compile(false),
        r => r,
    }
    .map_err(|e| e.display_source(src))
}

/// Compile `src` as indirect `eval`'s code: as a script's, but its
/// block-scoped bindings its own, and strict code's `var`s and functions.
pub fn compile_indirect_eval_source(src: &Source) -> Result<Module, String> {
    let (source, at) = src.unit_string();
    let compile = |skim| {
        let arena = ast::Arenas::default();
        parse::parse_source_code(src, &arena, skim).and_then(|mut p| {
            p.eval_locals = p.functions[0].strict;
            p.script = false;
            codegen::generate_lazy_units(&p, 0, &source, &*at, &[])
        })
    };
    match compile(true) {
        Err(e) if e.msg == codegen::SKIMMED_TOO_SOON => compile(false),
        r => r,
    }
    .map_err(|e| e.display_source(src))
}

/// [`compile_indirect_eval`] of strict code: a strict script's own direct
/// `eval`'s (as an indirect one's, but strict).
pub fn compile_strict_eval_source(src: &Source) -> Result<Module, String> {
    parse::STRICT.set(true);
    let r = compile_indirect_eval_source(src);
    parse::STRICT.set(false);
    r
}

/// Compile `src` as direct `eval`'s code (`strict`: the caller is;
/// `new_target`: it has a `new.target`, see `parse::parse_source_as`;
/// `home`: a home object, a method's, see `ast::EVAL_HOME`; `live_this`:
/// its `this` the caller's binding, see `ast::EVAL_LIVE_THIS`; `field`: in
/// a class field's initializer, `ast::EVAL_FIELD`), in the
/// scopes `chain` (see `parse::parse_pass`): its names looked up in their
/// objects (see `intrinsics::direct_eval`). Or, with `bound`
/// (`ast::Program::eval_upvalues`), also in the caller's bindings, its
/// upvalues (see `intrinsics::direct_eval_bound`). `privates`: the private
/// names (`#x`) its code may use, its caller's classes' (see
/// `parse::EVAL_PRIVATES`).
pub fn compile_direct_eval_source(
    src: &Source,
    strict: bool,
    new_target: bool,
    home: bool,
    live_this: bool,
    field: bool,
    chain: &str,
    global: bool,
    bound: &[(ast::Name, u8, ast::Name, usize)],
    privates: &[ast::Name],
) -> Result<Module, String> {
    parse::EVAL_PRIVATES.set(privates.to_vec());
    let r = compile_direct_eval_inner(src, strict, new_target, home, live_this, field, chain, global, bound);
    parse::EVAL_PRIVATES.with_borrow_mut(Vec::clear);
    r
}

fn compile_direct_eval_inner(
    src: &Source,
    strict: bool,
    new_target: bool,
    home: bool,
    live_this: bool,
    field: bool,
    chain: &str,
    global: bool,
    bound: &[(ast::Name, u8, ast::Name, usize)],
) -> Result<Module, String> {
    let (source, at) = src.unit_string();
    let compile = |skim| {
        let arena = ast::Arenas::default();
        parse::parse_source_code_as(
            src,
            &arena,
            skim,
            Some((strict, chain, !bound.is_empty(), global, new_target, home, live_this, field)),
        )
        .and_then(|mut p| {
            p.eval_upvalues = bound.to_vec();
            codegen::generate_lazy_units(&p, 0, &source, &*at, &[])
        })
    };
    match compile(true) {
        Err(e) if e.msg == codegen::SKIMMED_TOO_SOON => compile(false),
        r => r,
    }
    .map_err(|e| e.display_source(src))
}

// The same of a script's text (`line:column`s the text's: see
// `Error::display_source`).

/// [`is_one_function_source`] of a script's text.
pub fn is_one_function(text: &str) -> bool {
    is_one_function_source(&Source::from_text(text))
}

/// [`compile_script_lazy_source`] of a script's text.
pub fn compile_script_lazy(text: &str) -> Result<Module, String> {
    compile_script_lazy_source(&Source::from_text(text))
}

/// [`compile_indirect_eval_source`] of a script's text.
pub fn compile_indirect_eval(text: &str) -> Result<Module, String> {
    compile_indirect_eval_source(&Source::from_text(text))
}

/// [`compile_strict_eval_source`] of a script's text.
pub fn compile_strict_eval(text: &str) -> Result<Module, String> {
    compile_strict_eval_source(&Source::from_text(text))
}

/// [`compile_direct_eval_source`] of a script's text.
pub fn compile_direct_eval(
    text: &str,
    strict: bool,
    new_target: bool,
    home: bool,
    live_this: bool,
    field: bool,
    chain: &str,
    global: bool,
    bound: &[(ast::Name, u8, ast::Name, usize)],
) -> Result<Module, String> {
    compile_direct_eval_source(
        &Source::from_text(text),
        strict,
        new_target,
        home,
        live_this,
        field,
        chain,
        global,
        bound,
        &[],
    )
}

/// Compile the function `f` stands for: its text, parsed again inside a
/// function declaring its upvalues (so their names resolve as where it
/// came from); the functions nested in it are left for later in turn.
/// Its code is the module's `script`.
pub fn compile_lazy(f: &LazyFn) -> Result<Module, String> {
    let strict = if f.strict { "\"use strict\";" } else { "" };
    let mut text = format!("(function({}){{{strict}(function ", f.upvalues.join(","));
    if let Some(n) = &f.own_name {
        text.push_str(n);
    }
    let prefix = text.len();
    text.push_str(&f.source[f.start as usize..f.end as usize]);
    text.push_str(")})");
    // Offsets in `text` as in the source.
    let at = |pos: ast::Pos| (pos as usize).saturating_sub(prefix) as u32 + f.start;
    let compile = |skim| {
        let arena = ast::Arenas::default();
        parse::parse_source_code(&Source::of_unit_string(&text), &arena, skim).and_then(|mut p| {
            p.own_names = f.own_names.iter().map(|n| (**n).into()).collect();
            codegen::generate_lazy_units(&p, 2, &f.source, &at, &f.upvalues)
        })
    };
    match compile(true) {
        Err(e) if e.msg == codegen::SKIMMED_TOO_SOON => compile(false),
        r => r,
    }
    .map_err(|e| Error::new(at(e.pos as ast::Pos) as usize, e.msg).display_source(&Source::of_unit_string(&f.source)))
}

/// `String(v)` for a number, as a property key.
pub(crate) fn number_to_string(v: f64) -> String {
    crate::vm::number_to_string(v)
}
