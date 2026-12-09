//! Compiled regular expressions: a pattern's program (`regexp::Insn`) as
//! native code, copied from the `rx_*` stencils (at the end of
//! `stencils/stencils.rs`, which describes their machine state) and
//! patched. `regexp` picks the pieces; this lays them out and patches them.

use super::{ExecMem, Instance, Sym, arch};

/// Where a piece continues, or where it branches (a failing one: to
/// `rx_fail`).
#[derive(Clone, Copy, Debug)]
pub(crate) enum To {
    /// The next piece.
    Next,
    Piece(usize),
}

/// A piece's 64-bit operand: a value, or a piece's address.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Imm64 {
    Value(u64),
    Piece(usize),
}

/// One stencil to copy, with its operands.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Piece {
    pub name: &'static str,
    pub imm: u32,
    pub imm64: Imm64,
    pub imm64b: u64,
    pub cont: To,
    pub jump: To,
}

impl Piece {
    pub(crate) fn new(name: &'static str, jump: To) -> Piece {
        Piece { name, imm: 0, imm64: Imm64::Value(0), imm64b: 0, cont: To::Next, jump }
    }
}

pub(crate) use crate::layout::rx::{BAIL, Class, Ctx, Entry, Head, LEAVE, NOMATCH, NONE, Run};

/// Pieces laid out and patched.
pub(crate) struct Code {
    _mem: ExecMem,
    /// Each piece's address.
    pub at: Vec<usize>,
}

impl Code {
    /// `None` if the code would be too large for its branches to reach,
    /// even through veneers (see `super::code_limit`): the pattern is
    /// matched interpreted.
    pub(crate) fn assemble(pieces: &[Piece]) -> Option<Code> {
        let stencils: Vec<Instance> = pieces.iter().map(|p| Instance::get(p.name)).collect();
        let target = |i: usize, t: To| match t {
            To::Next => i + 1,
            To::Piece(k) => k,
        };
        // A piece continuing at the one after it drops its final jump.
        let lens: Vec<usize> = stencils
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let st = s.stencil();
                let trims = target(i, pieces[i].cont) == i + 1 && arch::ends_with_continue(st.code, st.relocs);
                st.code.len() - if trims { arch::TRAILING_JUMP } else { 0 }
            })
            .collect();
        let mut offs = Vec::with_capacity(pieces.len() + 1);
        let mut pos = 0;
        for &len in &lens {
            offs.push(pos);
            pos += len;
        }
        offs.push(pos);
        if pos > super::code_limit() {
            return None;
        }
        // Where a piece's branch goes, in the layout without islands.
        let place = |i: usize, sym: Sym| match sym {
            Sym::Continue => Some(offs[target(i, pieces[i].cont)]),
            Sym::JumpTarget => Some(offs[target(i, pieces[i].jump)]),
            _ => None,
        };
        // Larger than its short branches reach (to `rx_fail`, at the end):
        // islands of veneers (see `super::Islands`).
        let islands = if pos > super::short_reach() {
            let mut branches = Vec::new();
            for (i, s) in stencils.iter().enumerate() {
                for r in
                    s.stencil().relocs.iter().filter(|r| (r.0 as usize) < lens[i] && arch::short_branch(r.1 as u32))
                {
                    if let Some(t) = place(i, r.2) {
                        branches.push((offs[i] + r.0 as usize, t.wrapping_add_signed(r.3 as isize)));
                    }
                }
            }
            super::Islands::plan(pos, &offs[..pieces.len()], &branches)
        } else {
            super::Islands::default()
        };
        let len = pos + islands.extra();
        if len > super::code_limit() {
            return None;
        }
        let mut reach = true;
        let mut mem = ExecMem::new(len);
        let base = mem.ptr as usize;
        let at: Vec<usize> = offs.iter().map(|&o| base + islands.map(o)).collect();
        let buf = mem.bytes();
        for (i, (p, s)) in pieces.iter().zip(&stencils).enumerate() {
            let o = offs[i];
            s.copy_to(&mut buf[islands.map(o)..], lens[i]);
            for r in s.stencil().relocs.iter().filter(|r| (r.0 as usize) < lens[i]) {
                let value = match r.2 {
                    Sym::HoleImm => p.imm as u64,
                    Sym::HoleImm64U32 | Sym::HoleImm64 | Sym::HoleImm64Full => match p.imm64 {
                        Imm64::Value(v) => v,
                        Imm64::Piece(k) => at[k] as u64,
                    },
                    Sym::HoleImm64b | Sym::HoleImm64bFull => p.imm64b,
                    sym @ (Sym::Continue | Sym::JumpTarget) => (base + islands.map(place(i, sym).unwrap())) as u64,
                    s => panic!("{}: relocation to {s:?}", p.name),
                };
                // As in `Jit::write`: the hole symbol declares how wide
                // the stencil reads the immediate, and the value has to
                // fit that. A class's bitmap is any 64 bits and reads
                // through the full-width hole; a piece's address fits 48.
                let bits = match r.2 {
                    Sym::HoleImm64U32 => 32,
                    Sym::HoleImm64 | Sym::HoleImm64b => 48,
                    _ => 64,
                };
                assert!(
                    bits == 64 || value >> bits == 0,
                    "{}: {value:#x} past the {bits} bits of the hole the stencil reads it through",
                    p.name
                );
                let field = o + r.0 as usize;
                // A short branch to a veneer: there, with no addend.
                let (value, addend) = match islands.veneer(field) {
                    Some(v) => ((base + v) as u64, 0),
                    None => (value, r.3 as i64),
                };
                let field = islands.map(field);
                reach &= arch::patch(&mut buf[field..], r.1 as u32, value, addend, (base + field) as u64);
            }
        }
        reach &= islands.write(buf);
        if !reach {
            return None;
        }
        // Profiling: as the JIT's pieces (`CLOISON_PERF_MAP`).
        if std::env::var_os("CLOISON_PERF_MAP").is_some() {
            let mut map = String::new();
            for (i, p) in pieces.iter().enumerate() {
                if lens[i] > 0 {
                    map.push_str(&format!("{:x} {:x} jit:{}\n", at[i], lens[i], p.name));
                }
            }
            crate::jit::perf_map_append(&map);
        }
        mem.seal();
        Some(Code { _mem: mem, at })
    }

    pub(crate) fn entry(&self) -> Entry {
        unsafe { std::mem::transmute::<usize, Entry>(self.at[0]) }
    }
}
