//! The lexer: the whole source into tokens, up front.
//!
//! A `/` starts a regular expression literal where an expression can
//! start: not after a token that ends one (a name, a literal, `)`, `]`,
//! `}`, `this`, …). That's the usual rule without the parser's feedback;
//! it misreads only a regular expression right after a block's `}`.

use super::Error;
use super::ast::Name;

#[derive(Clone, Debug, PartialEq)]
pub enum Tok {
    Ident(Name),
    /// A reserved word (`function`, `var`, `this`, `true`, …).
    Keyword(&'static str),
    Num(f64),
    /// A BigInt literal: its digits (after a `0x`, `0o` or `0b`), without
    /// separators or the `n`.
    BigInt(Box<str>),
    /// (Strings boxed, not `String`s: a token takes 32 bytes, not 40, and
    /// Mandreel's source is 1.5 million of them.)
    Str(Box<str>),
    /// An operator or punctuator.
    Punct(&'static str),
    /// A regular expression literal: its pattern and flags.
    RegExp(Box<(String, String)>),
    /// A piece of a template literal: from its `` ` `` or a substitution's
    /// `}` to its `` ` `` (`tail`) or the next `${`.
    Template(Box<TemplatePart>),
    Eof,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TemplatePart {
    /// The text with its escapes decoded; `None` if one is invalid (only
    /// a tagged template allows that).
    pub cooked: Option<String>,
    /// The text as written (line breaks normalized to `\n`).
    pub raw: String,
    /// It ends the template.
    pub tail: bool,
    /// It starts the template (at its `` ` ``).
    pub head: bool,
}

/// Where lone surrogates (`"\uD800"`) go in a Rust string: code points
/// `LONE_SURROGATES + (u - 0xD800)`, in a private use plane (see
/// [`units_to_string`]; `Vm::string_constant` maps them back). A code
/// point of the string itself from there to [`ESCAPE`] (which may be in
/// a string as well) follows an `ESCAPE`, so that the mapping goes back
/// unambiguously. So does a U+FDD0 of the string: the runtime's own names
/// start with one (`symbol::SYMBOL_MARK`), which no string's then does.
pub const LONE_SURROGATES: u32 = 0xF0000;

/// What a code point of a string in [`LONE_SURROGATES`]' range, this one
/// or U+FDD0, follows in a Rust string.
pub const ESCAPE: u32 = LONE_SURROGATES + 0x800;

/// Whether code point `c` is mapped (see [`LONE_SURROGATES`]): a lone
/// surrogate's, or one an [`ESCAPE`] precedes.
fn mapped(c: u32) -> bool {
    (LONE_SURROGATES..=ESCAPE).contains(&c)
}

/// Whether code point `c` of a string follows an [`ESCAPE`].
fn escaped(c: u32) -> bool {
    mapped(c) || c == 0xFDD0
}

/// UTF-16 code units as a string, lone surrogates mapped (see
/// [`LONE_SURROGATES`]).
pub fn units_to_string(units: &[u16]) -> String {
    // (Mostly ASCII: nothing to map.)
    if units.iter().all(|&u| u < 0x80) {
        return units.iter().map(|&u| u as u8 as char).collect();
    }
    let mut s = String::with_capacity(units.len());
    for r in char::decode_utf16(units.iter().copied()) {
        match r {
            Ok(c) => {
                if escaped(c as u32) {
                    s.push(char::from_u32(ESCAPE).unwrap());
                }
                s.push(c);
            }
            Err(e) => s.push(char::from_u32(LONE_SURROGATES + (e.unpaired_surrogate() as u32 - 0xD800)).unwrap()),
        }
    }
    s
}

/// A character of source text as [`units_to_string`] has it: pushed to
/// `s`, after an [`ESCAPE`] if [`escaped`].
pub fn push_source_char(s: &mut String, c: char) {
    if escaped(c as u32) {
        s.push(char::from_u32(ESCAPE).unwrap());
    }
    s.push(c);
}

/// A string's UTF-16 code units, lone surrogates mapped back (see
/// [`LONE_SURROGATES`]).
pub fn string_units(s: &str, out: &mut Vec<u16>) {
    if s.is_ascii() {
        out.extend(s.bytes().map(u16::from));
        return;
    }
    let mut escaped = false;
    for c in s.chars() {
        let u = c as u32;
        if !escaped && u == ESCAPE {
            escaped = true;
            continue;
        }
        if !escaped && mapped(u) {
            out.push((u - LONE_SURROGATES + 0xD800) as u16);
        } else {
            let mut b = [0; 2];
            out.extend_from_slice(c.encode_utf16(&mut b));
        }
        escaped = false;
    }
}

/// [`string_units`], into a new vector.
pub fn to_units(s: &str) -> Vec<u16> {
    let mut out = Vec::with_capacity(s.len());
    string_units(s, &mut out);
    out
}

/// Whether string `s` (as [`units_to_string`] has it) has a lone
/// surrogate.
pub fn has_lone_surrogate(s: &str) -> bool {
    let mut escaped = false;
    for c in s.chars() {
        let u = c as u32;
        if !escaped && u == ESCAPE {
            escaped = true;
            continue;
        }
        if !escaped && mapped(u) {
            return true;
        }
        escaped = false;
    }
    false
}

/// Source code as the front end lexes it: a file's text as it is
/// ([`Source::from_text`], its offsets the text's), or a string's code
/// units ([`Source::from_units`]: `eval`'s, `Function`'s) as
/// [`units_to_string`] has them, so that a lone surrogate is a code unit
/// of its own, in a string, template or regular expression literal as it
/// is (see [`LONE_SURROGATES`]). The entry points taking a `&str` take
/// text.
#[derive(Clone, Debug)]
pub struct Source<'a> {
    s: std::borrow::Cow<'a, str>,
    /// A string's code units (else a file's text).
    units: bool,
}

impl<'a> Source<'a> {
    /// A file's text `s` as source code (at its offsets).
    pub fn from_text(s: &'a str) -> Source<'a> {
        Source { s: std::borrow::Cow::Borrowed(s), units: false }
    }

    /// A string's code units as source code.
    pub fn from_units(units: &[u16]) -> Source<'static> {
        Source { s: std::borrow::Cow::Owned(units_to_string(units)), units: true }
    }

    /// Code units as [`units_to_string`] has them (a piece of a string's
    /// source code, as `asm::LazyFn::source` keeps it), as source code.
    pub(crate) fn of_unit_string(s: &'a str) -> Source<'a> {
        Source { s: std::borrow::Cow::Borrowed(s), units: true }
    }

    /// The source code: a file's text, or a string's code units as
    /// [`units_to_string`] has them (see [`Source::is_units`]).
    pub fn as_str(&self) -> &str {
        &self.s
    }

    /// Whether it is a string's code units (not a file's text).
    pub fn is_units(&self) -> bool {
        self.units
    }

    /// Its code units as [`units_to_string`] has them, as functions keep
    /// their source text (`asm::FunctionDef::text`, `asm::LazyFn`), and
    /// the offset there of each of its offsets: a file's text made so if
    /// it has characters to escape (see [`ESCAPE`]).
    pub(crate) fn unit_string(&self) -> (std::rc::Rc<str>, Box<dyn Fn(u32) -> u32>) {
        let s = &*self.s;
        if self.units || !s.bytes().any(|c| c >= 0xEF) || !s.chars().any(|c| escaped(c as u32)) {
            return (s.into(), Box::new(|pos| pos));
        }
        // (An `ESCAPE` before each character to escape: the offsets past
        // one that many `ESCAPE`s on.)
        let mut out = String::with_capacity(s.len() + 16);
        let mut at = Vec::new();
        for (k, c) in s.char_indices() {
            if escaped(c as u32) {
                at.push(k as u32);
            }
            push_source_char(&mut out, c);
        }
        let len = char::from_u32(ESCAPE).unwrap().len_utf8() as u32;
        (out.into(), Box::new(move |pos| pos + at.partition_point(|&k| k < pos) as u32 * len))
    }
}

/// The [`ESCAPE`]s string `s` (as [`units_to_string`] has it) puts before
/// characters up to byte `pos` (an escaped character is not one, an
/// `ESCAPE` of the string too).
pub(crate) fn escapes_before(s: &str, pos: usize) -> usize {
    if !s.as_bytes()[..pos.min(s.len())].iter().any(|&c| c >= 0xEF) {
        return 0;
    }
    let (mut n, mut after) = (0, false);
    for c in s[..pos.min(s.len())].chars() {
        after = !after && c as u32 == ESCAPE;
        n += after as usize;
    }
    n
}

/// The source character at the start of `s` (not empty; a string's code
/// units as [`units_to_string`] has them if `units`, else a file's text):
/// its code units onto `out`, and its length (an [`ESCAPE`]'s and its
/// character's).
fn source_char(s: &str, out: &mut Vec<u16>, units: bool) -> usize {
    let ch = s.chars().next().unwrap();
    let u = ch as u32;
    if units
        && u == ESCAPE
        && let Some(next) = s[ch.len_utf8()..].chars().next()
    {
        let mut b = [0; 2];
        out.extend_from_slice(next.encode_utf16(&mut b));
        return ch.len_utf8() + next.len_utf8();
    }
    if units && mapped(u) {
        out.push((u - LONE_SURROGATES + 0xD800) as u16);
    } else {
        let mut b = [0; 2];
        out.extend_from_slice(ch.encode_utf16(&mut b));
    }
    ch.len_utf8()
}

/// Text `s` of source code (a string's code units if `units`, see
/// [`source_char`]) as [`units_to_string`] has it, onto `out`.
fn push_source_text(out: &mut String, s: &str, units: bool) {
    if units || !s.bytes().any(|c| c >= 0xEF) {
        out.push_str(s);
    } else {
        s.chars().for_each(|c| push_source_char(out, c));
    }
}

/// The source character at the start of `s`, for a message: a lone
/// surrogate's as `\uXXXX`.
fn shown_char(s: &str, units: bool) -> String {
    let mut u = Vec::new();
    source_char(s, &mut u, units);
    crate::vm::source_text(&u)
}

#[derive(Clone, Debug)]
pub struct Token {
    pub tok: Tok,
    /// Byte offset of its first character (its end: [`token_end`],
    /// not kept: a token per 2 bytes of a minified bundle).
    pub pos: u32,
    /// Whether a line break precedes it (for automatic semicolons).
    pub newline_before: bool,
    /// An identifier written with escapes (never a contextual keyword).
    pub escaped: bool,
    /// A `(` whose `)` is followed by `=>` on its line: an arrow
    /// function's parameters.
    pub arrow: bool,
    /// A number or string literal of Annex B's, not in strict code: a
    /// legacy octal (or non-octal decimal, `08`) integer, a string with
    /// a legacy octal escape (or `\8`, `\9`).
    pub legacy: bool,
}

// (A bundle's tokens all live at once: a field more, 8 bytes more each,
// is +9% of a compile's peak memory.)
#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<Token>() == 32);

/// The reserved words.
const KEYWORDS: &[&str] = &[
    "break",
    "case",
    "catch",
    "class",
    "const",
    "continue",
    "debugger",
    "default",
    "delete",
    "do",
    "else",
    "export",
    "extends",
    "false",
    "finally",
    "for",
    "function",
    "if",
    "import",
    "in",
    "instanceof",
    "new",
    "null",
    "return",
    "super",
    "switch",
    "this",
    "throw",
    "true",
    "try",
    "typeof",
    "var",
    "void",
    "while",
    "with",
];

/// Longest first, so that the first match is the longest.
const PUNCTS: &[&str] = &[
    ">>>=", "===", "!==", ">>>", "<<=", ">>=", "**=", "...", "&&=", "||=", "??=", "=>", "==", "!=", "<=", ">=", "&&",
    "||", "??", "?.", "++", "--", "+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=", "<<", ">>", "**", "{", "}", "(", ")",
    "[", "]", ";", ",", "<", ">", "+", "-", "*", "/", "%", "&", "|", "^", "!", "~", "?", ":", "=", ".",
    // (A decorator's, proposal-decorators: `@x class C {}`.)
    "@",
];

/// Up to 16 bytes as an integer, the first in the low byte (a word or a
/// punctuator compares as one integer, with no call to `memcmp`).
fn pack(s: &[u8]) -> u128 {
    s.iter().enumerate().fold(0, |v, (k, &c)| v | (c as u128) << (8 * k))
}

/// Punctuator `p` [`pack`]ed, as [`puncts`] has it (a constant).
const fn packed(p: &str) -> u32 {
    let b = p.as_bytes();
    let (mut v, mut k) = (0, 0);
    while k < b.len() {
        v |= (b[k] as u32) << (8 * k);
        k += 1;
    }
    v
}

/// The punctuators beginning with byte `c`, longest first (as in
/// [`PUNCTS`]): each [`pack`]ed, with the mask of its bytes.
fn puncts(c: u8) -> &'static [(u32, u32, &'static str)] {
    static BY_FIRST: std::sync::OnceLock<Vec<Vec<(u32, u32, &'static str)>>> = std::sync::OnceLock::new();
    let by_first = BY_FIRST.get_or_init(|| {
        let mut v = vec![Vec::new(); 128];
        for &p in PUNCTS {
            let mask = (u64::MAX >> (64 - 8 * p.len())) as u32;
            v[p.as_bytes()[0] as usize].push((pack(p.as_bytes()) as u32, mask, p));
        }
        v
    });
    by_first.get(c as usize).map_or(&[], |v| v.as_slice())
}

/// Whether string `s` (a literal's value, a template's) is past the
/// longest string's code units: only a source past them has one (not
/// `eval`'s, a string's), so its string constant can't be made.
fn too_long(s: &str) -> bool {
    s.len() > crate::vm::MAX_STRING_LEN && s.encode_utf16().count() > crate::vm::MAX_STRING_LEN
}

/// The tokens of a script's text `text` (at its offsets).
pub fn lex(text: &str) -> Result<Vec<Token>, Error> {
    lex_as(text, false)
}

/// [`lex`]; `module`: as a module's text, where HTML-like comments are
/// none (Annex B's are scripts' only).
pub fn lex_as(text: &str, module: bool) -> Result<Vec<Token>, Error> {
    lex_source(&Source::from_text(text), module)
}

/// The tokens of source code `src` (at its offsets); `module`: as
/// [`lex_as`]'s. Strings' values (and templates', regular expressions'
/// patterns) are as [`units_to_string`] has their code units.
pub fn lex_source(src: &Source, module: bool) -> Result<Vec<Token>, Error> {
    let units = src.is_units();
    let src = src.as_str();
    let b = src.as_bytes();
    // Minified code has a token per 2 bytes or so (jQuery's 2.2), others
    // fewer: room no token takes costs no memory, a vector grown copies.
    let mut toks = Vec::with_capacity(src.len() / 2 + 16);
    // Each distinct name once.
    let mut names: crate::jit::HashMap<&str, Name> = Default::default();
    let mut i = 0;
    let mut newline = false;
    // The `{`s open: a block's (0), an expression's (1: an object
    // literal), a template substitution's (2). After a block's `}` a `/`
    // starts a regular expression.
    let mut braces: Vec<u8> = Vec::new();
    let mut closed_expression = false;
    let mut escaped = false;
    let mut legacy = false;
    let mut lexical = false;
    // The tokens of the `(`s open, and of the last one closed.
    let mut parens: Vec<usize> = Vec::new();
    let mut closed_paren = usize::MAX;
    // A hashbang comment (`#!…`), first thing in the source only: to the
    // end of its line.
    if src.starts_with("#!") {
        i = src.find(['\n', '\r', '\u{2028}', '\u{2029}']).unwrap_or(src.len());
    }
    while i < b.len() {
        let c = b[i];
        let start = i;
        let err = |m: &str| Error::new(start, m.to_string());
        match c {
            b'\n' | b'\r' => {
                newline = true;
                i += 1;
                continue;
            }
            b' ' | b'\t' | 0x0b | 0x0c => {
                i += 1;
                continue;
            }
            0xC2 | 0xE1 | 0xE2 | 0xE3 | 0xEF
                if {
                    let ch = src[i..].chars().next().unwrap();
                    is_space_char(ch) || ch == '\u{2028}' || ch == '\u{2029}'
                } =>
            {
                let ch = src[i..].chars().next().unwrap();
                newline |= ch == '\u{2028}' || ch == '\u{2029}';
                i += ch.len_utf8();
                continue;
            }
            // (Annex B's HTML-like comments: `<!--`, and `-->` first on a
            // line, as `//`.)
            b'<' if !module && b[i..].starts_with(b"<!--") => {
                while i < b.len() && b[i] != b'\n' && b[i] != b'\r' {
                    i += 1;
                }
                continue;
            }
            b'-' if !module && b[i..].starts_with(b"-->") && (newline || toks.is_empty()) => {
                while i < b.len() && b[i] != b'\n' && b[i] != b'\r' {
                    i += 1;
                }
                continue;
            }
            b'/' if b.get(i + 1) == Some(&b'/') => {
                // (To a line terminator: U+2028 and U+2029 too.)
                while i < b.len()
                    && b[i] != b'\n'
                    && b[i] != b'\r'
                    && !b[i..].starts_with("\u{2028}".as_bytes())
                    && !b[i..].starts_with("\u{2029}".as_bytes())
                {
                    i += 1;
                }
                continue;
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                let end = src[i + 2..].find("*/").ok_or_else(|| err("unterminated comment"))?;
                newline |= src[i + 2..i + 2 + end].contains(['\n', '\r', '\u{2028}', '\u{2029}']);
                i += end + 4;
                continue;
            }
            _ => {}
        }
        let tok = if c.is_ascii_digit() || (c == b'.' && b.get(i + 1).is_some_and(u8::is_ascii_digit)) {
            if let Some((digits, n)) = bigint(&src[i..]) {
                i += n;
                Tok::BigInt(digits.into())
            } else {
                let (v, n) = number(&src[i..]).ok_or_else(|| err("bad number"))?;
                legacy = c == b'0' && b.get(i + 1).is_some_and(u8::is_ascii_digit);
                i += n;
                Tok::Num(v)
            }
        } else if c == b'"' || c == b'\'' {
            // (Escapes in it: then not a directive, `"use strict"`.)
            let (s, n, esc) = string(&src[i..], units).ok_or_else(|| err("unterminated string"))?;
            escaped = esc != 0;
            legacy = esc == ESCAPE_LEGACY;
            i += n;
            if too_long(&s) {
                return Err(err("Invalid string length"));
            }
            Tok::Str(s.into())
        } else if c == b'`' || (c == b'}' && braces.last() == Some(&2)) {
            if c == b'}' {
                braces.pop();
            }
            let (mut part, n) = template(&src[i + 1..], units).ok_or_else(|| err("unterminated template literal"))?;
            if part.cooked.as_deref().is_some_and(too_long) || too_long(&part.raw) {
                return Err(err("Invalid string length"));
            }
            part.head = c == b'`';
            i += 1 + n;
            if !part.tail {
                braces.push(2);
            }
            Tok::Template(Box::new(part))
        } else if c == b'/' && !divides(&toks, closed_expression, closed_paren) {
            let (pattern, flags, n) = regexp(&src[i..], units).ok_or_else(|| err("unterminated regular expression"))?;
            i += n;
            Tok::RegExp(Box::new((pattern, flags)))
        } else if c == b'#'
            && src[i + 1..].chars().next().is_some_and(|ch| {
                ch.is_ascii_alphabetic() || ch == '_' || ch == '$' || ch == '\\' || !ch.is_ascii() && is_ident_start(ch)
            })
        {
            // A private name (`#x`): an identifier its `#` begins,
            // never a keyword (its escapes decoded: `#\u{6F}` is `#o`).
            let n = 1 + src[i + 1..]
                .char_indices()
                .find(|&(_, ch)| !is_ident_part(ch))
                .map_or(src.len() - i - 1, |(n, _)| n);
            if b.get(i + n) == Some(&b'\\') {
                let (word, m) = escaped_ident(&src[i + 1..]).ok_or_else(|| err("bad escape in identifier"))?;
                i += 1 + m;
                let w: &str = format!("#{word}").leak();
                Tok::Ident(names.entry(w).or_insert_with(|| w.into()).clone())
            } else {
                let word = &src[i..i + n];
                i += n;
                Tok::Ident(names.entry(word).or_insert_with(|| word.into()).clone())
            }
        } else if is_ascii_ident_part(c) || c >= 0x80 && src[i..].chars().next().is_some_and(is_ident_start) {
            // ASCII a byte at a time, past it a character at a time.
            let mut n = 1 + b[i + 1..].iter().take_while(|&&x| is_ascii_ident_part(x)).count();
            if b.get(i + n).is_some_and(|&x| x >= 0x80) || c >= 0x80 {
                n = src[i..].char_indices().find(|&(_, ch)| !is_ident_part(ch)).map_or(src.len() - i, |(n, _)| n);
            }
            if b.get(i + n) == Some(&b'\\') {
                // An identifier with escapes (`\u0061`): decoded,
                // never a keyword.
                let (word, m) = escaped_ident(&src[i..]).ok_or_else(|| err("bad escape in identifier"))?;
                i += m;
                escaped = true;
                {
                    let w: &str = word.leak();
                    Tok::Ident(names.entry(w).or_insert_with(|| w.into()).clone())
                }
            } else {
                let word = &src[i..i + n];
                i += n;
                // Keywords: lowercase, of 2 to 10 letters.
                let keyword = if c.is_ascii_lowercase() && (2..=10).contains(&n) { keyword(b, i - n, n) } else { None };
                lexical |= n == 3 && word == "let" || matches!(keyword, Some("const" | "class"));
                match keyword {
                    Some(k) => Tok::Keyword(k),
                    None => Tok::Ident(names.entry(word).or_insert_with(|| word.into()).clone()),
                }
            }
        } else if c == b'\\' && b.get(i + 1) == Some(&b'u') {
            let (word, m) = escaped_ident(&src[i..]).ok_or_else(|| err("bad escape in identifier"))?;
            i += m;
            escaped = true;
            {
                let w: &str = word.leak();
                Tok::Ident(names.entry(w).or_insert_with(|| w.into()).clone())
            }
        } else if let Some(&(v, _, p)) = {
            let next = match b.get(i..i + 4) {
                Some(w) => u32::from_le_bytes(w.try_into().unwrap()),
                None => pack(&b[i..]) as u32,
            };
            puncts(c).iter().find(|&&(v, mask, _)| next & mask == v)
        } {
            // (`a?.5:b` is a conditional.)
            // (Told apart by their packed bytes `v`: no string compares.)
            let (v, p) = if v == packed("?.") && b.get(i + 2).is_some_and(u8::is_ascii_digit) {
                (packed("?"), "?")
            } else {
                (v, p)
            };
            i += p.len();
            if v == packed("{") {
                let expression = match toks.last().map(|t: &Token| &t.tok) {
                    None => false,
                    // A function expression's body (`(function () {}) / 1`).
                    Some(Tok::Punct(")")) if closed_paren != usize::MAX => {
                        let mut j = closed_paren;
                        if j > 0 && matches!(toks[j - 1].tok, Tok::Ident(_)) {
                            j -= 1;
                        }
                        j > 1
                            && toks[j - 1].tok == Tok::Keyword("function")
                            && !matches!(
                                toks[j - 2].tok,
                                Tok::Punct(";" | "}" | "{" | ")") | Tok::Keyword("else" | "do")
                            )
                    }
                    Some(Tok::Punct(q)) => !matches!(*q, ")" | "]" | "}" | ";" | "{" | "=>"),
                    Some(Tok::Keyword(k)) => matches!(
                        *k,
                        "return" | "typeof" | "case" | "delete" | "void" | "throw" | "new" | "in" | "instanceof"
                    ),
                    Some(Tok::Template(_)) => true,
                    _ => false,
                };
                braces.push(expression as u8);
            } else if v == packed("}") {
                closed_expression = braces.pop() == Some(1);
            } else if v == packed("(") {
                parens.push(toks.len());
            } else if v == packed(")") {
                closed_paren = parens.pop().unwrap_or(usize::MAX);
            } else if v == packed("=>")
                && !newline
                && toks.last().is_some_and(|t: &Token| t.tok == Tok::Punct(")"))
                && closed_paren != usize::MAX
            {
                toks[closed_paren].arrow = true;
            }
            Tok::Punct(p)
        } else {
            let ch = shown_char(&src[i..], units);
            return Err(err(&format!("unexpected character `{ch}`")));
        };
        toks.push(Token {
            tok,
            pos: start as u32,
            newline_before: std::mem::take(&mut newline),
            escaped: std::mem::take(&mut escaped),
            arrow: false,
            legacy: std::mem::take(&mut legacy),
        });
    }
    toks.push(Token {
        tok: Tok::Eof,
        pos: src.len() as u32,
        newline_before: true,
        // (On the end: whether `let`, `const` or `class` appear.)
        escaped: lexical,
        arrow: false,
        legacy: false,
    });
    Ok(toks)
}

/// Give the strings and regular expressions of `src`'s tokens `toks` their
/// text back, which a pass of the parser took (see `Parser::bump`), for
/// another pass: lexed again, they alone.
pub fn restore_texts(src: &Source, toks: &mut [Token]) {
    let (s, units) = (src.as_str(), src.is_units());
    for t in toks {
        let at = t.pos as usize;
        match &mut t.tok {
            Tok::Str(text) if text.is_empty() => *text = string(&s[at..], units).unwrap().0.into(),
            Tok::RegExp(r) if r.0.is_empty() => {
                let (pattern, flags, _) = regexp(&s[at..], units).unwrap();
                **r = (pattern, flags);
            }
            _ => {}
        }
    }
}

/// The byte offset past the last character of token `toks[j]` (not the
/// last) of source code `src`: tokens keep only where they start. (Not
/// lexed again by the lexer's helpers, which `lex_source` inlines.)
pub fn token_end(src: &Source, toks: &[Token], j: usize) -> u32 {
    let t = &toks[j];
    // Its text, then what separates it from the next token: white space
    // and comments, which begin with a space, a line break, `/` or `<`
    // (`<!--`; `-->` only on a line of its own).
    let s = &src.as_str()[t.pos as usize..toks[j + 1].pos as usize];
    let b = s.as_bytes();
    // Up to the first `quote` (or `${` too) not escaped, at least from
    // byte 1, past it.
    let quoted = |quote: u8, template: bool| {
        let mut k = 1;
        while k < b.len() && b[k] != quote && !(template && b[k] == b'$' && b.get(k + 1) == Some(&b'{')) {
            k += if b[k] == b'\\' { 2 } else { 1 };
        }
        k + if b.get(k) == Some(&b'$') { 2 } else { 1 }
    };
    let n = match &t.tok {
        Tok::Punct(p) => p.len(),
        Tok::Str(_) => quoted(b[0], false),
        Tok::Template(_) => quoted(b'`', true),
        Tok::RegExp(_) => {
            let (mut k, mut class) = (1, false);
            while k < b.len() && (b[k] != b'/' || class) {
                match b[k] {
                    b'\\' => k += 1,
                    b'[' => class = true,
                    b']' => class = false,
                    _ => {}
                }
                k += 1;
            }
            // (Flags but ASCII letters are an early error.)
            k + 1 + b[(k + 1).min(b.len())..].iter().take_while(|c| c.is_ascii_alphanumeric()).count()
        }
        // A number, a word: none of those characters in it.
        _ => s
            .char_indices()
            .find(|&(_, c)| {
                matches!(c, ' ' | '\t' | '\n' | '\r' | '\u{b}' | '\u{c}' | '/' | '<' | '\u{feff}') || c.is_whitespace()
            })
            .map_or(s.len(), |(k, _)| k),
    };
    t.pos + n as u32
}

/// What [`escape`] found, and what [`string`]'s escapes are, as bits:
/// an escape (valid), and a legacy octal one (`\1`, `\00`, `\08`…) or a
/// non-octal decimal one (`\8`, `\9`), not in strict code (ECMA-262
/// 12.9.4.1). None (0): no escape, or [`escape`]'s invalid one.
const ESCAPE_OK: u8 = 1;
const ESCAPE_LEGACY: u8 = 2 | ESCAPE_OK;

/// Whether a `/` after the tokens `toks` divides, else starts a regular
/// expression: after what ends an expression (a property name too: `o.if
/// / 2`), but a block's `}` (not
/// `closed_expression`), a statement's head (`if (x) /a/.test(s)`, its
/// `(` at `closed_paren`), a prefix `++` or `--` (not after an operand on
/// its line), `yield` and `await` (as keywords: `yield /a/`), `of` after
/// an operand.
fn divides(toks: &[Token], closed_expression: bool, closed_paren: usize) -> bool {
    let Some(t) = toks.last() else {
        return false;
    };
    if property_name(toks, toks.len() - 1) {
        return true;
    }
    match &t.tok {
        Tok::Punct("}") => closed_expression,
        Tok::Punct(")") => {
            !(closed_paren != usize::MAX
                && closed_paren > 0
                && matches!(toks[closed_paren - 1].tok, Tok::Keyword("if" | "while" | "for" | "with"))
                && !property_name(toks, closed_paren - 1))
        }
        Tok::Punct("++" | "--") => !t.newline_before && toks.len() >= 2 && ends_operand(toks, toks.len() - 2),
        Tok::Ident(n) if matches!(&**n, "yield" | "await") => false,
        // `for (x of /a/g…)`: `of` after an operand is the keyword.
        Tok::Ident(n) if &**n == "of" && toks.len() >= 2 && ends_operand(toks, toks.len() - 2) => false,
        t => ends_expression(t),
    }
}

/// Whether `toks[j]` is a word after `.` or `?.` (`o.if`, `o?.yield`): a
/// property name, which ends an expression whatever the word.
fn property_name(toks: &[Token], j: usize) -> bool {
    j > 0 && matches!(toks[j].tok, Tok::Ident(_) | Tok::Keyword(_)) && matches!(toks[j - 1].tok, Tok::Punct("." | "?."))
}

/// Whether `toks[j]` ends an expression (a property name or as
/// `ends_expression`).
fn ends_operand(toks: &[Token], j: usize) -> bool {
    property_name(toks, j) || ends_expression(&toks[j].tok)
}

/// Whether a `/` after `t` divides (`t` ends an expression).
fn ends_expression(t: &Tok) -> bool {
    match t {
        Tok::Ident(_) | Tok::Num(_) | Tok::BigInt(_) | Tok::Str(_) | Tok::RegExp(..) => true,
        Tok::Keyword(k) => matches!(*k, "this" | "true" | "false" | "null" | "super"),
        Tok::Punct(p) => matches!(*p, ")" | "]" | "}" | "++" | "--"),
        Tok::Template(t) => t.tail,
        Tok::Eof => false,
    }
}

/// A regular expression literal at the start of `s` (at its `/`): its
/// pattern (escapes kept for the regular expression compiler), flags and
/// length. A `/` in a class (`[/]`) doesn't end it.
fn regexp(s: &str, units: bool) -> Option<(String, String, usize)> {
    let mut class = false;
    let mut it = s.char_indices().skip(1);
    let end = loop {
        let (i, c) = it.next()?;
        match c {
            '\\' => {
                let (_, e) = it.next()?;
                if matches!(e, '\n' | '\r' | '\u{2028}' | '\u{2029}') {
                    return None;
                }
            }
            '\n' | '\r' | '\u{2028}' | '\u{2029}' => return None,
            '[' => class = true,
            ']' => class = false,
            '/' if !class => break i,
            _ => {}
        }
    };
    let flags_len = s[end + 1..].char_indices().find(|&(_, c)| !is_ident_part(c)).map_or(s.len() - end - 1, |(n, _)| n);
    let flags = s[end + 1..end + 1 + flags_len].to_string();
    // (As `units_to_string` has its code units.)
    let mut body = String::with_capacity(end);
    push_source_text(&mut body, &s[1..end], units);
    Some((body, flags, end + 1 + flags_len))
}

/// The word of `n` bytes at `b[i..]` as the [`KEYWORDS`] entry it is,
/// if any: one of those of its first letter and length, compared as
/// [`pack`]ed integers.
fn keyword(b: &[u8], i: usize, n: usize) -> Option<&'static str> {
    static BY_FIRST: std::sync::OnceLock<Vec<Vec<(usize, u128, &'static str)>>> = std::sync::OnceLock::new();
    let by_first = BY_FIRST.get_or_init(|| {
        let mut v = vec![Vec::new(); 26];
        for &k in KEYWORDS {
            v[(k.as_bytes()[0] - b'a') as usize].push((k.len(), pack(k.as_bytes()), k));
        }
        v
    });
    let first = by_first.get(b[i].wrapping_sub(b'a') as usize)?;
    let w = match b.get(i..i + 16) {
        Some(w) => u128::from_le_bytes(w.try_into().unwrap()) & (u128::MAX >> (128 - 8 * n)),
        None => pack(&b[i..i + n]),
    };
    first.iter().find(|&&(len, v, _)| len == n && v == w).map(|&(.., k)| k)
}

/// The code points of Unicode's ID_Start and ID_Continue (the tables
/// regexp property escapes use, `\p{ID_Start}`).
static ID_START: std::sync::LazyLock<&[(u32, u32)]> =
    std::sync::LazyLock::new(|| crate::regexp::property_set("ID_Start").expect("ID_Start is generated"));
static ID_CONTINUE: std::sync::LazyLock<&[(u32, u32)]> =
    std::sync::LazyLock::new(|| crate::regexp::property_set("ID_Continue").expect("ID_Continue is generated"));

/// IdentifierStartChar (§12.7):UnicodeIDStart (the code points of
/// Unicode's ID_Start), `$` or `_`. ASCII is decided here; the rest by
/// the Unicode Character Database's table, so that a Pattern_Syntax
/// letter (U+2E2F) is left out and every ID_Start one is in.
#[inline(never)]
fn is_ident_start(c: char) -> bool {
    if c.is_ascii() { c.is_ascii_alphabetic() || c == '_' || c == '$' } else { is_unicode_id_start(c) }
}

/// A non-ASCII `c`'s [`is_ident_start`], kept out of the lexer's loop
/// (ASCII never looks the tables up).
#[cold]
#[inline(never)]
fn is_unicode_id_start(c: char) -> bool {
    crate::regexp::in_set(&ID_START, c)
}

/// Whether `c` is Unicode whitespace as JavaScript has it (`Zs`, tab,
/// vertical tab, form feed, no-break space, BOM).
fn is_space_char(c: char) -> bool {
    matches!(
        c,
        '\t' | '\u{0B}' | '\u{0C}' | ' ' | '\u{A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' | '\u{FEFF}'
    )
}

/// An identifier with `\uXXXX` or `\u{X…}` escapes at the start of `s`:
/// its decoded name and its length.
fn escaped_ident(s: &str) -> Option<(String, usize)> {
    let mut out = String::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let c = s[i..].chars().next()?;
        let ch = if c == '\\' {
            if b.get(i + 1) != Some(&b'u') {
                return None;
            }
            let (cp, n) = if b.get(i + 2) == Some(&b'{') {
                let end = s[i + 3..].find('}')?;
                (u32::from_str_radix(&s[i + 3..i + 3 + end], 16).ok()?, end + 4)
            } else {
                (u32::from_str_radix(s.get(i + 2..i + 6)?, 16).ok()?, 6)
            };
            i += n;
            char::from_u32(cp)?
        } else {
            i += c.len_utf8();
            c
        };
        let ok = if out.is_empty() { is_ident_start(ch) } else { is_ident_part(ch) };
        if !ok {
            if c == '\\' {
                return None;
            }
            i -= c.len_utf8();
            break;
        }
        out.push(ch);
    }
    if out.is_empty() {
        return None;
    }
    Some((out, i))
}

/// An ASCII identifier character (a digit only past the first: digits
/// begin numbers, lexed before identifiers).
fn is_ascii_ident_part(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'$'
}

/// IdentifierPartChar (§12.7): UnicodeIDContinue (the code points of
/// Unicode's ID_Continue), `$`, ZWNJ or ZWJ (`_` is ID_Continue).
#[inline(never)]
fn is_ident_part(c: char) -> bool {
    if c.is_ascii() { is_ascii_ident_part(c as u8) } else { is_unicode_id_part(c) }
}

/// A non-ASCII `c`'s [`is_ident_part`], kept out of the lexer's loop.
#[cold]
#[inline(never)]
fn is_unicode_id_part(c: char) -> bool {
    matches!(c, '\u{200C}' | '\u{200D}') || crate::regexp::in_set(&ID_CONTINUE, c)
}

/// A numeric literal at the start of `s`: its value and length.
fn number(s: &str) -> Option<(f64, usize)> {
    let b = s.as_bytes();
    if b.len() > 1 && b[0] == b'0' && matches!(b[1], b'x' | b'X' | b'o' | b'O' | b'b' | b'B') {
        let radix = match b[1] | 0x20 {
            b'x' => 16,
            b'o' => 8,
            _ => 2,
        };
        let n = 2 + s[2..].find(|c: char| !c.is_digit(radix) && c != '_').unwrap_or(s.len() - 2);
        if n == 2 || !separated(&s[2..n]) {
            return None;
        }
        // (As a double, rounded once: past 2^64 too.)
        let v = crate::math::integer_of_digits(s[2..n].chars().filter_map(|c| c.to_digit(radix)), radix);
        return (!s[n..].starts_with(is_ident_part)).then_some((v, n));
    }
    let mut n = 0;
    // (With numeric separators, `1_000`.)
    let digits = |n: &mut usize| {
        while *n < b.len() && (b[*n].is_ascii_digit() || b[*n] == b'_') {
            *n += 1;
        }
    };
    digits(&mut n);
    // (No separator in one with a leading zero.)
    if b[0] == b'0' && n > 1 && b[..n].contains(&b'_') {
        return None;
    }
    // A legacy octal integer (`070`, Annex B; not `08`, decimal).
    if b[0] == b'0' && n > 1 && b[1..n].iter().all(|d| (b'0'..=b'7').contains(d)) {
        let v = crate::math::integer_of_digits(s[1..n].bytes().map(|d| (d - b'0') as u32), 8);
        return (!s[n..].starts_with(is_ident_part)).then_some((v, n));
    }
    if n < b.len() && b[n] == b'.' {
        n += 1;
        digits(&mut n);
    }
    if n < b.len() && (b[n] | 0x20) == b'e' {
        let mut m = n + 1;
        if m < b.len() && matches!(b[m], b'+' | b'-') {
            m += 1;
        }
        if m < b.len() && b[m].is_ascii_digit() {
            n = m;
            digits(&mut n);
        }
    }
    if s[n..].starts_with(is_ident_part) {
        return None;
    }
    if !s[..n].contains('_') {
        return Some((s[..n].parse().ok()?, n));
    }
    // Each separator between two digits.
    let parts_ok = s[..n].split(['.', 'e', 'E', '+', '-']).all(separated);
    if !parts_ok {
        return None;
    }
    Some((s[..n].replace('_', "").parse().ok()?, n))
}

/// A BigInt literal at the start of `s` (integer digits and `n`): its
/// digits, with their radix prefix, and its length.
fn bigint(s: &str) -> Option<(String, usize)> {
    let b = s.as_bytes();
    let (radix, start) = match b {
        [b'0', p, ..] if matches!(p | 0x20, b'x' | b'o' | b'b') => (
            match p | 0x20 {
                b'x' => 16,
                b'o' => 8,
                _ => 2,
            },
            2,
        ),
        _ => (10, 0),
    };
    let n = start + s[start..].find(|c: char| !c.is_digit(radix) && c != '_').unwrap_or(s.len() - start);
    if n == start || b.get(n) != Some(&b'n') || !separated(&s[start..n]) {
        return None;
    }
    // (No leading zero: not `01n`, legacy octal.)
    if radix == 10 && b[0] == b'0' && n > 1 {
        return None;
    }
    if s[n + 1..].starts_with(is_ident_part) {
        return None;
    }
    Some((s[..start].to_ascii_lowercase() + &s[start..n].replace('_', ""), n + 1))
}

/// Whether digits `s`' separators (`_`) are each between two digits.
fn separated(s: &str) -> bool {
    !s.starts_with('_') && !s.ends_with('_') && !s.contains("__")
}

/// A string literal at the start of `s` (source code, a string's code
/// units if `units`: see [`Source`]): its value, length, and escapes.
fn string(s: &str, units_source: bool) -> Option<(String, usize, u8)> {
    let b = s.as_bytes();
    let quote = b[0];
    // Mostly no escapes: the text as is (unless a file's has a character
    // to escape, see `ESCAPE`: theirs and U+FDD0's UTF-8 start with byte
    // 0xEF or more).
    if let Some(k) = b[1..].iter().position(|&c| c == quote || c == b'\\' || c == b'\n' || c == b'\r')
        && b[1 + k] == quote
    {
        let t = &s[1..1 + k];
        if units_source || !(t.bytes().any(|c| c >= 0xEF) && t.chars().any(|c| escaped(c as u32))) {
            return Some((t.to_string(), k + 2, 0));
        }
    }
    // With escapes: the runs between them copied at once, straight into
    // the string `units_to_string` would make of the code units (a
    // character at a time, through UTF-16, was a fifth of TypeScript's
    // loading). A high surrogate waits for a low one, escaped or not.
    let mut out = String::new();
    let (mut units, mut high) = (Vec::with_capacity(2), None::<u16>);
    let mut i = 1;
    // (`ESCAPE_OK` and `ESCAPE_LEGACY` bits.)
    let mut escapes = 0;
    loop {
        let k = b[i..].iter().position(|&c| c == quote || c == b'\\' || c == b'\n' || c == b'\r')?;
        if k > 0 {
            let run = &s[i..i + k];
            // (A lone surrogate's, or a character to escape's, UTF-8
            // starts with byte 0xEF or more: then a unit at a time.)
            if run.bytes().any(|c| c >= 0xEF) && run.chars().any(|c| escaped(c as u32)) {
                units.clear();
                if units_source {
                    string_units(run, &mut units);
                } else {
                    units.extend(run.encode_utf16());
                }
                units.iter().for_each(|&u| push_unit(&mut out, &mut high, u));
            } else {
                if let Some(h) = high.take() {
                    out.push(lone(h));
                }
                out.push_str(run);
            }
            i += k;
        }
        match b[i] {
            c if c == quote => {
                if let Some(h) = high.take() {
                    out.push(lone(h));
                }
                return Some((out, i + 1, escapes));
            }
            b'\\' => {
                units.clear();
                let (found, n) = escape(s, i, &mut units, units_source);
                if found == 0 {
                    return None;
                }
                escapes |= found;
                i += n;
                units.iter().for_each(|&u| push_unit(&mut out, &mut high, u));
            }
            _ => return None,
        }
    }
}

/// A lone surrogate's character in a string (see [`LONE_SURROGATES`]).
fn lone(u: u16) -> char {
    char::from_u32(LONE_SURROGATES + (u as u32 - 0xD800)).unwrap()
}

/// Code unit `u` of a string onto `out` (as [`units_to_string`] has it),
/// a high surrogate waiting in `high` for a low one.
fn push_unit(out: &mut String, high: &mut Option<u16>, u: u16) {
    match (high.take(), u) {
        (Some(h), 0xDC00..=0xDFFF) => {
            let c = 0x10000 + ((h as u32 - 0xD800) << 10) + (u as u32 - 0xDC00);
            push_source_char(out, char::from_u32(c).unwrap());
        }
        (h, _) => {
            if let Some(h) = h {
                out.push(lone(h));
            }
            match u {
                0xD800..=0xDBFF => *high = Some(u),
                0xDC00..=0xDFFF => out.push(lone(u)),
                _ => push_source_char(out, char::from_u32(u as u32).unwrap()),
            }
        }
    }
}

/// The escape sequence at `s[i..]` (at its `\`): its code units onto
/// `out`, what it is (`ESCAPE_OK`, `ESCAPE_LEGACY`, or 0: invalid), and
/// its length (an invalid one's up to where it goes wrong, at least 2).
/// `units`: `s` is a string's code units (see [`Source`]).
fn escape(s: &str, i: usize, out: &mut Vec<u16>, units: bool) -> (u8, usize) {
    let b = s.as_bytes();
    let Some(&e) = b.get(i + 1) else {
        return (0, 1);
    };
    let unit = |out: &mut Vec<u16>, u: u16| out.push(u);
    match e {
        b'n' => unit(out, 10),
        b't' => unit(out, 9),
        b'r' => unit(out, 13),
        b'b' => unit(out, 8),
        b'f' => unit(out, 12),
        b'v' => unit(out, 11),
        b'0'..=b'7' => {
            // `\0`, or a legacy octal escape (up to 377).
            let mut v = (e - b'0') as u32;
            let mut n = 2;
            let max = if e <= b'3' { 3 } else { 2 };
            while n < max + 1 && b.get(i + n).is_some_and(|d| (b'0'..=b'7').contains(d)) {
                v = v * 8 + (b[i + n] - b'0') as u32;
                n += 1;
            }
            unit(out, v as u16);
            // (Not `\0` alone: a legacy octal escape.)
            let legacy = e != b'0' || b.get(i + 2).is_some_and(u8::is_ascii_digit);
            return (if legacy { ESCAPE_LEGACY } else { ESCAPE_OK }, n);
        }
        b'x' => {
            let v = s
                .get(i + 2..i + 4)
                .and_then(|h| u32::from_str_radix(h, 16).ok().filter(|_| h.bytes().all(|c| c.is_ascii_hexdigit())));
            match v {
                Some(v) => {
                    unit(out, v as u16);
                    return (ESCAPE_OK, 4);
                }
                None => return (0, 2),
            }
        }
        b'u' => {
            if b.get(i + 2) == Some(&b'{') {
                let Some(end) = s[i + 3..].find('}') else {
                    return (0, 2);
                };
                let h = &s[i + 3..i + 3 + end];
                match u32::from_str_radix(h, 16) {
                    Ok(v) if !h.is_empty() && h.bytes().all(|c| c.is_ascii_hexdigit()) && v <= 0x10FFFF => {
                        if v >= 0x10000 {
                            let v = v - 0x10000;
                            unit(out, 0xD800 + (v >> 10) as u16);
                            unit(out, 0xDC00 + (v & 0x3FF) as u16);
                        } else {
                            unit(out, v as u16);
                        }
                        return (ESCAPE_OK, end + 4);
                    }
                    _ => return (0, 2),
                }
            }
            let v = s
                .get(i + 2..i + 6)
                .filter(|h| h.bytes().all(|c| c.is_ascii_hexdigit()))
                .and_then(|h| u32::from_str_radix(h, 16).ok());
            match v {
                Some(v) => {
                    unit(out, v as u16);
                    return (ESCAPE_OK, 6);
                }
                None => return (0, 2),
            }
        }
        // A line continuation.
        b'\r' => {
            return (ESCAPE_OK, if b.get(i + 2) == Some(&b'\n') { 3 } else { 2 });
        }
        b'\n' => {}
        // A non-octal decimal escape (not in strict code).
        b'8' | b'9' => {
            unit(out, e as u16);
            return (ESCAPE_LEGACY, 2);
        }
        // (Mostly `\"`, `\'`, `\\`: the character itself.)
        0..0x80 => unit(out, e as u16),
        _ => {
            let ch = s[i + 1..].chars().next().unwrap();
            if ch == '\u{2028}' || ch == '\u{2029}' {
                return (ESCAPE_OK, 1 + ch.len_utf8());
            }
            // (A source character: a lone surrogate's unit, or an
            // `ESCAPE`d one's.)
            return (ESCAPE_OK, 1 + source_char(&s[i + 1..], out, units));
        }
    }
    (ESCAPE_OK, 2)
}

/// A template literal's piece at the start of `s` (past its `` ` `` or
/// `}`): the piece and its length, up to and including its `` ` `` or
/// `${`.
fn template(s: &str, units_source: bool) -> Option<(TemplatePart, usize)> {
    let b = s.as_bytes();
    let mut cooked: Option<Vec<u16>> = Some(Vec::new());
    let mut raw = String::new();
    let mut i = 0;
    loop {
        let c = *b.get(i)?;
        match c {
            b'`' => {
                let cooked = cooked.map(|u| units_to_string(&u));
                return Some((TemplatePart { cooked, raw, tail: true, head: false }, i + 1));
            }
            b'$' if b.get(i + 1) == Some(&b'{') => {
                let cooked = cooked.map(|u| units_to_string(&u));
                return Some((TemplatePart { cooked, raw, tail: false, head: false }, i + 2));
            }
            b'\\' => {
                let mut units = Vec::new();
                let (found, n) = escape(s, i, &mut units, units_source);
                // (`\0` followed by a digit, an octal escape, `\8`, `\9`:
                // invalid.)
                if found != ESCAPE_OK {
                    cooked = None;
                } else if let Some(c) = &mut cooked {
                    c.extend_from_slice(&units);
                }
                let n = n.max(2).min(s.len() - i);
                // (An escaped line break is raw `\` and `\n`.)
                push_source_text(&mut raw, &s[i..i + n].replace("\r\n", "\n").replace('\r', "\n"), units_source);
                i += n;
            }
            b'\r' => {
                let n = if b.get(i + 1) == Some(&b'\n') { 2 } else { 1 };
                raw.push('\n');
                if let Some(c) = &mut cooked {
                    c.push(10);
                }
                i += n;
            }
            _ => {
                // (A source character: a lone surrogate's unit, or an
                // `ESCAPE`d one's.)
                let n = match &mut cooked {
                    Some(c) => source_char(&s[i..], c, units_source),
                    None => source_char(&s[i..], &mut Vec::new(), units_source),
                };
                push_source_text(&mut raw, &s[i..i + n], units_source);
                i += n;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toks(s: &str) -> Vec<Tok> {
        lex(s).unwrap().into_iter().map(|t| t.tok).collect()
    }

    #[test]
    fn lexes_words_numbers_strings_and_operators() {
        assert_eq!(
            toks("var x1 = 0x1F + .5e1 >>>= 'a\\n'; // c\n/* d */ y"),
            [
                Tok::Keyword("var"),
                Tok::Ident("x1".into()),
                Tok::Punct("="),
                Tok::Num(31.0),
                Tok::Punct("+"),
                Tok::Num(5.0),
                Tok::Punct(">>>="),
                Tok::Str("a\n".into()),
                Tok::Punct(";"),
                Tok::Ident("y".into()),
                Tok::Eof,
            ]
        );
    }

    /// Identifiers: ASCII, past it, and words that only look like keywords.
    #[test]
    fn lexes_identifiers_and_keywords() {
        let id = |s: &str| Tok::Ident(s.into());
        assert_eq!(
            toks("aé1 éb $x_9 _ instanceofx instanceof If in i iff"),
            [
                id("aé1"),
                id("éb"),
                id("$x_9"),
                id("_"),
                id("instanceofx"),
                Tok::Keyword("instanceof"),
                id("If"),
                Tok::Keyword("in"),
                id("i"),
                id("iff"),
                Tok::Eof,
            ]
        );
    }

    #[test]
    fn keywords_are_found() {
        let word = |w: &str| keyword(w.as_bytes(), 0, w.len());
        for &k in KEYWORDS {
            assert_eq!(word(k), Some(k));
            let padded = format!("{k}_padding_beyond_16");
            assert_eq!(keyword(padded.as_bytes(), 0, k.len()), Some(k));
        }
        assert_eq!(word("iff"), None);
        assert_eq!(word("thi"), None);
        assert_eq!(word("thisx"), None);
    }

    #[test]
    fn records_line_breaks_and_positions() {
        let t = lex("a /* \n */ b\nc d").unwrap();
        let nl: Vec<bool> = t.iter().map(|t| t.newline_before).collect();
        assert_eq!(nl, [false, true, true, false, true]);
        assert_eq!(t[3].pos, 14);
    }

    #[test]
    fn rejects_bad_input() {
        assert!(lex("'abc").is_err());
        assert!(lex("3in").is_err());
        assert!(lex("a # b").is_err());
        assert!(lex("/* x").is_err());
    }

    /// [`restore_texts`]: the tokens whose texts were taken are the lexer's
    /// again, of text and of code units.
    #[test]
    fn gives_taken_texts_back() {
        let text = r#"f("a\n\u{1F600}\uD800", '', "use strict", 'é\
x'); s = "\07" + `t${"in"}`; r = /[/]\/é/giu.test(x) / 2; ({ "k": /a/ })"#;
        let lone = "'".encode_utf16().chain([0xD800]).chain("', /".encode_utf16()).chain([0xDC00]);
        let lone: Vec<u16> = lone.chain("/, 'z'".encode_utf16()).collect();
        for src in [Source::from_text(text), Source::from_units(&lone)] {
            let whole = lex_source(&src, false).unwrap();
            let mut toks = whole.clone();
            for t in &mut toks {
                match &mut t.tok {
                    Tok::Str(s) => drop(std::mem::take(s)),
                    Tok::RegExp(r) => drop(std::mem::take(r)),
                    _ => {}
                }
            }
            let texts = |toks: &[Token]| toks.iter().map(|t| t.tok.clone()).collect::<Vec<_>>();
            assert_ne!(texts(&toks), texts(&whole));
            restore_texts(&src, &mut toks);
            assert_eq!(texts(&toks), texts(&whole));
        }
    }

    /// [`token_end`]: each token's text lexes as the token alone, and
    /// what follows it to the next token as nothing (white space and
    /// comments only), here and in the test scripts.
    #[test]
    fn finds_where_tokens_end() {
        let check = |text: &str| {
            let Ok(all) = lex(text) else { return 0 };
            let src = Source::from_text(text);
            for j in 0..all.len() - 1 {
                let t = &all[j];
                let end = token_end(&src, &all, j) as usize;
                let (pos, next) = (t.pos as usize, all[j + 1].pos as usize);
                assert!(pos < end && end <= next, "{text}: token {j} {:?} at {pos}: end {end}", t.tok);
                let gap = lex(&text[end..next]).map(|g| g.len()).ok();
                assert_eq!(gap, Some(1), "{text}: after token {j} {:?}: {:?}", t.tok, &text[end..next]);
                // (A template's piece from a `}` lexes as one only after
                // its `${`, a division only after an operand.)
                if !matches!(&t.tok, Tok::Template(p) if !p.head) && !matches!(t.tok, Tok::Punct("/" | "/=")) {
                    let alone = lex(&text[pos..end]).map(|g| g.into_iter().map(|g| g.tok).collect::<Vec<_>>()).ok();
                    assert_eq!(alone, Some(vec![t.tok.clone(), Tok::Eof]), "{text}: token {j}");
                }
            }
            all.len()
        };
        let n = check(concat!(
            "a\\u0062/*c*/+ \\u{61}b\u{a0}c\u{feff}x\u{2028}\u{e9}t\u{e9}//c\n1e-7<!--c\n.5e+3/ 08.5 0x1F 1_000n ",
            "010 1..x \"s\\\"\\\n\"/**/'q'//\n`a${1}\\`b${`c`}d$`<!--\n/[/\\]]+\\//gi/2/1 #p\\u0071 ",
            "this?.5:1 => a>>>=b\n--> c\n x",
        ));
        assert!(n > 40, "{n} tokens");
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/scripts");
        let mut tokens = 0;
        for e in std::fs::read_dir(dir).unwrap() {
            let path = e.unwrap().path();
            if path.extension().is_some_and(|x| x == "js" || x == "mjs") {
                tokens += check(&std::fs::read_to_string(&path).unwrap());
            }
        }
        assert!(tokens > 100_000, "{tokens} tokens");
    }
}
