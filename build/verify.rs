//! Checks of every stencil's machine code, after `build.rs`'s rewrites,
//! of what the JIT assumes when it copies and patches it. A violation fails
//! the build: LLVM or a rewrite produced code the JIT would miscompile
//! with, silently.
//!
//! - The code decodes, exactly to its end, and doesn't fall off it.
//! - Each relocation patches one instruction's field: a branch's to a
//!   continuation, an exit, a helper or a runtime function, its
//!   displacement at the end of a `jmp`/`jcc`/`call` (x86-64), or the
//!   instruction itself (arm64).
//! - Local branches land on an instruction of the stencil.
//! - No PC-relative reference without a relocation: the JIT copies code,
//!   not data.
//! - No call through a register, but in a regular expression's stencils:
//!   a JavaScript stencil reaches Rust only by a call of a `cloison_rt_*`
//!   function (the only symbols `build.rs` lets a stencil call).
//! - An exit leaves before the stencil changed anything: no memory store
//!   (but to the native stack) on a path to a branch to `cloison_exit`,
//!   except in [`STORES_BEFORE_EXIT`].
//! - A store that can be shown to write one of the words the concurrent
//!   marker reads and follows ([`MARKER_WORDS`]) writes it with one
//!   naturally-aligned 64-bit store, never in pieces nor as part of a
//!   wider one, except in [`PARTIAL_MARKER_WORDS`]. What can't be shown
//!   is in [`StoreAt`]: a store at a computed index, one through a
//!   register that never holds a cell, and a narrow one whose base
//!   register's value this doesn't follow.
//! - A 64-bit hole is read at the width its symbol declares
//!   ([`IMM64_HOLES`]): one of 32, 48 or 64 bits, never two widths of one
//!   value in a stencil, and on arm64 with as many `movz`/`movk` parts as
//!   the declaration says. The JIT asserts a patched value fits the
//!   declared width.

/// A relocation as the checks see it: where its field is, its ELF type,
/// what it refers to (`@slow` for the stencil's helper).
pub struct Reloc<'a> {
    pub offset: usize,
    pub r_type: u32,
    pub symbol: &'a str,
}

/// The hole symbols a 64-bit immediate is read through: which of the two
/// values the JIT patches there (`p.imm64` or `p.imm64b`), and how many
/// bits the reading code takes. A stencil declares both by the reader it
/// uses in `stencils/stencils.rs` -- `imm64_u32`, `imm64` or `imm64_full`
/// -- and the JIT asserts a value it patches fits the width declared.
///
/// Three widths, so three symbols: one symbol read at two widths would
/// put the narrower read beyond what either check can see, which is how
/// the bug of 2026-12-05 escaped x86-64.
/// `imm64b` has no 32-bit reader yet; one would add the symbol here, the
/// `static` in `stencils/stencils.rs` and the `Sym` `build.rs` maps it to,
/// and `build.rs` fails loudly on a hole symbol it does not know.
const IMM64_HOLES: [(&str, &str, u32); 5] = [
    ("cloison_hole_imm64_u32", "imm64", 32),
    ("cloison_hole_imm64", "imm64", 48),
    ("cloison_hole_imm64b", "imm64b", 48),
    ("cloison_hole_imm64_full", "imm64", 64),
    ("cloison_hole_imm64b_full", "imm64b", 64),
];

/// The reader a hole symbol belongs to, for a message.
fn imm64_reader(width: u32) -> &'static str {
    match width {
        32 => "imm64_u32",
        48 => "imm64",
        _ => "imm64_full",
    }
}

/// arm64 relocations of a `movz`/`movk` immediate, one per 16-bit part of
/// the value, so how many of them a read carries is how wide it reads.
/// Each part has a checking and a non-checking form (`_NC`); what LLVM
/// emits for these reads is the non-checking one, but a build that saw the
/// other must not conclude the part is missing, so both count.
const MOVW_UABS: [[u32; 2]; 4] = [[263, 264], [265, 266], [267, 268], [269, 269]];

/// Which part of a value a `movz`/`movk` relocation carries, counted from
/// the low 16 bits.
fn movw_part(r_type: u32) -> Option<usize> {
    MOVW_UABS.iter().position(|forms| forms.contains(&r_type))
}

/// Byte offsets from a cell's address of the header words the concurrent
/// marker reads while the mutator may be writing them: an object's
/// `shape`, `props`, `elems` and `code` (`layout::Header`; docs/gc.md,
/// "What the compiler checks of the concurrent marking"). It reads each
/// once and follows what it read -- the `shape` with an Acquire load in
/// `drain_to_in`, passed down `trace_with`, `heap::cell_size_with`,
/// `mark_object_shape` and `mark_function_code` without being read
/// again; the other three Relaxed, inside `trace_with` and
/// `mark_function_code`. The orderings are not what this checks: half of
/// an old value and half of a new one is a pointer to nothing under any
/// of them.
///
/// The runtime writes them through `layout::Racy`/`Published`, so a store
/// there is one atomic word by construction. Compiled code's stores follow
/// the same rule by hand, and nothing checked them: a stencil that wrote
/// such a word as two halves (`stp` or two `str`s on arm64, two `mov`s, a
/// byte store, a 16-byte `movups`) would hand the marker a torn word to
/// follow as a shape or a cell, the shape of the bug fixed by "Make the
/// marker's heap words atomic" (2026-11-01). LLVM is free to produce that
/// from a new stencil or a toolchain bump; pinning the toolchain
/// (`rust-toolchain.toml`) makes such a change deliberate, and this check
/// makes it visible.
///
/// `layout.rs` asserts that these are the offsets of those four fields.
pub const MARKER_WORDS: [usize; 4] = [0, 16, 24, 32];

/// Per stencil that has any, how many narrow stores [`check`] declined
/// to judge, because the paths reaching one disagreed about its base
/// register or something wrote that register this could not follow.
/// Recorded so the reach the check does not have cannot drift unnoticed:
/// `build.rs` pins the list per target, as `scripts/unsafe-count.py`
/// pins its own baseline. Per stencil and not as one total, so that a
/// store entering the set and another leaving it cannot cancel out.
pub static STORES_NOT_JUDGED: std::sync::Mutex<Vec<(String, usize)>> = std::sync::Mutex::new(Vec::new());

/// Stencils that write a [`MARKER_WORDS`] word otherwise than with one
/// aligned 64-bit store, and why that can't hand the marker a torn word.
/// Matched as a whole name or a family's prefix (see
/// [`partial_marker_words`]).
const PARTIAL_MARKER_WORDS: &[(&str, &str)] = &[
    // These bump-allocate the cell themselves (the heap's pointer in
    // `HeapPtrs`) and fill its header before storing it anywhere: nothing
    // names the cell yet, so the marker cannot be following a word of it,
    // and a 16-byte `movups` of two words at once is safe. This is
    // `layout::Published::init`'s case in machine code; a stencil that
    // wrote the words of a cell it did not just allocate would not be
    // here.
    ("create_object", "fills the header of a cell it just bump-allocated"),
    ("create_array", "fills the header of a cell it just bump-allocated"),
];

/// Whether stencil `name` may write a [`MARKER_WORDS`] word in pieces: one
/// of [`PARTIAL_MARKER_WORDS`], or a member of such a family (the
/// per-capacity `create_object_<k>`, `create_array_n`).
fn partial_marker_words(name: &str) -> bool {
    let name = name.strip_suffix("__slow").unwrap_or(name);
    PARTIAL_MARKER_WORDS.iter().any(|&(n, _)| {
        name == n
            || name
                .strip_prefix(n)
                .and_then(|r| r.strip_prefix('_'))
                .is_some_and(|r| !r.is_empty() && (r == "n" || r.bytes().all(|b| b.is_ascii_digit())))
    })
}

/// Where a store writes, as the instruction alone gives it: what the
/// [`MARKER_WORDS`] check needs.
pub struct StoreAt {
    /// Bytes one register's worth of the store writes.
    pub width: usize,
    /// A pair store (`stp`): two registers, so twice `width` from `disp`.
    pub pair: bool,
    /// Its constant displacement from the base register.
    pub disp: i64,
    /// The address has an index register. Such a store is left out of the
    /// [`super::MARKER_WORDS`] check on an assumption, not a proof: that
    /// an indexed address names an element, a slot, a string unit or a
    /// side table, never a header word, which the stencils always reach
    /// at a constant displacement from the cell's address. It is the
    /// largest exclusion by far (1555 stores on x86-64, 2445 on arm64)
    /// and so the check's weakest link -- a stencil that computed a
    /// header offset through an index register would pass here, with
    /// nothing else to catch it.
    pub indexed: bool,
    /// Its base register is one of the fixed ones that never holds a cell
    /// address: the native stack pointer, `regs` (the VM register file,
    /// r13/x21) or `ctx` (the exit record, r15/x23). See
    /// `stencils/stencils.rs`, "Machine state".
    pub fixed_base: bool,
    /// Whether [`disp`](Self::disp) is a displacement from a value the
    /// stencil was given, so that a cell's address in that register puts
    /// a header word at a known displacement. False where the base
    /// register's value was computed by code [`resolve_bases`] doesn't
    /// follow, and the check then has nothing to say about which word, if
    /// any, the store writes.
    pub base_known: bool,
    /// Its base register, as [`Insn::writes`] numbers them.
    pub base: u8,
}

impl StoreAt {
    /// The [`MARKER_WORDS`] word this store writes part of, or more than,
    /// if it is not the one aligned 64-bit store that word takes.
    fn torn_word(&self) -> Option<usize> {
        if self.indexed || self.fixed_base {
            return None;
        }
        // A store of one naturally-aligned 64-bit register writes every
        // word it touches whole, and single-copy atomically, which is what
        // the marker needs; a pair of them (`stp` of two `x` registers) is
        // two such stores, one word each. Anything else — a narrower
        // store, a pair of `w` registers, a 16-byte vector store — writes
        // a word in pieces or two words together. This holds wherever the
        // base register points, as long as it is 8-aligned, which every
        // cell and every offset into one taken in words is.
        if self.width == 8 && self.disp % 8 == 0 {
            return None;
        }
        // What is left writes part of a word, so it has to miss the four
        // of them, and that takes a displacement from the cell. Where the
        // base register's value isn't one this followed, there is nothing
        // to compare: see [`base_known`](Self::base_known).
        if !self.base_known {
            return None;
        }
        let bytes = if self.pair { 2 * self.width } else { self.width };
        let (from, to) = (self.disp, self.disp + bytes as i64);
        MARKER_WORDS.into_iter().find(|&w| from < w as i64 + 8 && (w as i64) < to)
    }
}

/// Stencils that may store before an exit, and why that is safe.
const STORES_BEFORE_EXIT: &[(&str, &str)] = &[
    // Counting down a function's heat is the point: the exit at zero is
    // the tier-up, and the interpreter doesn't count it again.
    ("tier_count", "counts down the heat it exits on"),
    // Its exits come after the call returned, as `call`'s do: the
    // interpreter resumes past the `new`, not at it.
    ("construct_direct", "exits after its call, as `call`"),
    // Recording the exit is the point: its exit is the code's exit tail,
    // which returns to the driver, never an exit stub that resumes.
    ("exit", "records the exit, then goes to the code's exit tail"),
    // `Vm::callee`, which the native's runtime call reads, is scratch:
    // every native call sets it, the interpreter's redo too.
    ("call_leaf2_m", "stores the VM's callee, which every native call sets"),
    ("call_leaf_this_m", "stores the VM's callee, which every native call sets"),
    // Its runtime call may also have run the native before leaving (the
    // code's epoch moved): the interpreter's redo changes nothing more
    // (`Code::alloc_this`).
    ("call_alloc_this_m", "stores the VM's callee, which every native call sets"),
];

/// Whether stencil `name` may store before an exit: one of
/// [`STORES_BEFORE_EXIT`], or a push's helper (`array_push`, `_nc`, `_i`,
/// `_i_nc`, `_knc`, `_i_knc`, of a slot register `g<k>` or memory `m`).
/// Before its runtime call, such a helper may give an array without
/// elements an empty room for some (`first_elements`), which changes
/// nothing a redo would see; its exit after the call is a panic's in it,
/// never resumed in the interpreter (`jit::unwinding`). Its other exits
/// (a flag, `knc`'s value the elements don't take) are before that store.
fn stores_before_exit(name: &str) -> bool {
    if STORES_BEFORE_EXIT.iter().any(|&(n, _)| n == name) {
        return true;
    }
    let Some(rest) = name.strip_prefix("array_push").and_then(|r| r.strip_suffix("__slow")) else {
        return false;
    };
    let Some(loc) = ["_i_knc_", "_knc_", "_i_nc_", "_nc_", "_i_", "_"].iter().find_map(|k| rest.strip_prefix(k)) else {
        return false;
    };
    loc == "m" || loc.strip_prefix('g').is_some_and(|k| !k.is_empty() && k.bytes().all(|b| b.is_ascii_digit()))
}

/// One place a stencil materializes a 64-bit hole: the hole's symbol,
/// where the first of its `movz`/`movk` parts is, and the parts it takes
/// with the register each lands in.
struct Site<'a> {
    sym: &'a str,
    base: i64,
    parts: Vec<(usize, Option<u8>)>,
}

/// Whether the code reads each 64-bit immediate to the width its hole
/// symbol declares, and reads each hole at one width only.
///
/// On arm64 a 64-bit immediate is `movz` and up to three `movk`s, and how
/// many parts the code took is in the relocations, so the declared width
/// and the code's own can be compared directly: two parts for 32 bits,
/// three for 48, four for a whole word. x86-64 reads every width with one
/// instruction, so there only the mixing check applies -- but the
/// declaration is the same on both targets, so x86-64 keeps the JIT's
/// check of the values it patches honest.
fn imm64_widths(arch: &str, code: &[u8], relocs: &[Reloc]) -> Vec<String> {
    let mut errors = Vec::new();
    let declared = |s: &str| IMM64_HOLES.iter().find(|&&(n, _, _)| n == s).map(|&(_, _, w)| w);
    // The three readers patch one value each way, so a stencil reading one
    // value at two widths would truncate it on one of the paths. Reported
    // once, from the narrowest symbol present.
    for value in ["imm64", "imm64b"] {
        let widths: Vec<u32> = IMM64_HOLES
            .iter()
            .filter(|&&(sym, v, _)| v == value && relocs.iter().any(|r| r.symbol == sym))
            .map(|&(_, _, w)| w)
            .collect();
        if let (Some(&narrow), Some(&wide)) = (widths.first(), widths.last())
            && narrow != wide
        {
            errors.push(format!(
                "reads the same 64-bit immediate through `{}` and `{}`: the first cuts it to {narrow} bits",
                imm64_reader(narrow),
                imm64_reader(wide),
            ));
        }
    }
    if arch != "aarch64" {
        return errors;
    }
    // How wide the code reads a hole, at each place it materializes one.
    // A `movz` and its `movk`s are four bytes apart, with one relocation
    // per 16-bit part, so the parts of one materialization all share
    // `offset - 4 * part`: group by that and judge each group alone.
    // Taking the highest part over the whole stencil instead would let a
    // complete read at one site cover a short one at another, and would
    // accept a sequence with a part missing from the middle. The JIT's
    // assertion sees neither, because the value does fit the width the
    // symbol declares. (Parts that do not group this way land in sites of
    // their own and are reported, so an encoding this does not expect
    // fails the build rather than passing it.)
    // Which register a part lands in, if it is a move-wide immediate at
    // all (`movz`, `movk`, `movn`: bits 28 to 23).
    let movw_into = |off: usize| -> Option<u8> {
        let w = u32::from_le_bytes(code.get(off..off + 4)?.try_into().ok()?);
        (w >> 23 & 0x3F == 0b100101).then_some((w & 31) as u8)
    };
    let mut sites: Vec<Site> = Vec::new();
    for r in relocs {
        let (Some(part), Some(_)) = (movw_part(r.r_type), declared(r.symbol)) else {
            continue;
        };
        let base = r.offset as i64 - 4 * part as i64;
        let into = movw_into(r.offset);
        match sites.iter_mut().find(|s| s.sym == r.symbol && s.base == base) {
            Some(s) => s.parts.push((part, into)),
            None => sites.push(Site { sym: r.symbol, base, parts: vec![(part, into)] }),
        }
    }
    for Site { sym, base, mut parts } in sites {
        let want = declared(sym).unwrap_or(64);
        let at = base.max(0) as usize;
        parts.sort_unstable();
        // The relocation names which 16 bits a part carries, not where it
        // lands, so parts going to different registers would group as one
        // whole read while each register holds only a piece of the value.
        let into = parts[0].1;
        if into.is_none() || parts.iter().any(|&(_, rd)| rd != into) {
            let lands: Vec<_> = parts.iter().map(|&(p, rd)| (p, rd)).collect();
            errors.push(format!(
                "the read of `{sym}` at {at:#x} is not one `movz`/`movk` sequence into one register: its parts \
                 land in {lands:?}"
            ));
            continue;
        }
        let parts: Vec<usize> = parts.into_iter().map(|(p, _)| p).collect();
        // `movz` takes the low 16 bits and each `movk` the next 16, so the
        // parts of a read are the low ones, in order and with none
        // missing.
        if parts.iter().enumerate().any(|(k, &p)| p != k) {
            errors.push(format!(
                "the read of `{sym}` at {at:#x} takes the parts {parts:?}: a `movz`/`movk` sequence with one \
                 missing leaves those 16 bits of the value behind"
            ));
            continue;
        }
        let read = 16 * parts.len() as u32;
        if read == want {
            continue;
        }
        if read < want {
            errors.push(format!(
                "the read of `{sym}` at {at:#x} takes {read} bits, so it cuts to {read} what its symbol declares \
                 a value of {want} (`{}`)",
                imm64_reader(want),
            ));
        } else {
            errors.push(format!(
                "the read of `{sym}` at {at:#x} takes {read} bits, but its symbol declares a value of at most \
                 {want} bits: read it through `{}`",
                imm64_reader(read),
            ));
        }
    }
    errors
}

/// The violations in stencil `name` (code and relocations), on `arch`.
pub fn check(name: &str, arch: &str, code: &[u8], relocs: &[Reloc]) -> Vec<String> {
    let mut errors = Vec::new();
    let retargeted: Vec<usize> = relocs.iter().filter(|r| branch_symbol(r.symbol)).map(|r| r.offset).collect();
    let insns = match arch {
        "x86_64" => x86::decode(code, &retargeted),
        "aarch64" => arm64::decode(code, &retargeted),
        _ => return errors,
    };
    let insns = match insns {
        Ok(i) => i,
        Err(e) => return vec![e],
    };
    if insns.is_empty() {
        return vec!["no code".into()];
    }
    // What the decoder claims each instruction does to the registers,
    // for `scripts/arm64-decoder-audit.py` to diff against a real
    // disassembler: the whole analysis rests on `arm64::reg_effects`
    // reading destinations out of a hand-rolled decoder, and six
    // reviews running to 2026-12-14 each found another encoding whose
    // low five bits are not `Rd`, or another write it missed. One line
    // per instruction: stencil, offset, the word, the registers given a
    // fresh value, the ones computed from another register, the ones a
    // write could not be vouched for, and the `dst:src:delta` of a
    // derived pointer. The three register columns together are every
    // destination this claims, which is what the script diffs; a write
    // in none of them is one it missed, and leaves a stale value.
    if arch == "aarch64"
        && let Ok(path) = std::env::var("CLOISON_DECODER_DUMP")
    {
        use std::io::Write;
        let mut out = String::new();
        for i in &insns {
            let w = u32::from_le_bytes(code[i.at..i.at + 4].try_into().unwrap());
            let csv = |v: &[u8]| v.iter().map(|r| r.to_string()).collect::<Vec<_>>().join(",");
            let off = i.offset.map_or(String::new(), |(d, s, k)| format!("{d}:{s}:{k}"));
            out.push_str(&format!(
                "{name}\t{:#x}\t{w:08x}\t{}\t{}\t{}\t{off}\n",
                i.at,
                csv(&i.writes),
                csv(&i.derived),
                csv(&i.unknown)
            ));
        }
        let _ =
            std::fs::OpenOptions::new().create(true).append(true).open(path).map(|mut f| f.write_all(out.as_bytes()));
    }
    let starts: std::collections::HashSet<usize> = insns.iter().map(|i| i.at).collect();
    let index_of = |at: usize| insns.binary_search_by_key(&at, |i| i.at).ok();
    let containing = |off: usize| insns.iter().position(|i| (i.at..i.at + i.len).contains(&off));

    let last = insns.last().unwrap();
    if !last.ends_flow {
        errors.push(format!("falls off its end after {:#x}", last.at));
    }

    errors.extend(imm64_widths(arch, code, relocs));

    // Relocations, and which instructions branch to a symbol.
    let mut sym_branch: Vec<Option<&str>> = vec![None; insns.len()];
    for r in relocs {
        let off = r.offset;
        let Some(k) = containing(off) else {
            errors.push(format!("relocation at {off:#x} past the code"));
            continue;
        };
        let i = &insns[k];
        let width = match (arch, r.r_type) {
            ("x86_64", 1) => 8,
            ("x86_64", _) => 4,
            _ => 4,
        };
        let whole = if arch == "x86_64" { off > i.at && off + width <= i.at + i.len } else { off == i.at };
        if !whole {
            errors.push(format!("relocation to `{}` at {off:#x} isn't within one instruction's field", r.symbol));
            continue;
        }
        let branch_sym = branch_symbol(r.symbol);
        if branch_sym {
            let field_ok = arch != "x86_64" || off + 4 == i.at + i.len;
            if !i.branch || !field_ok {
                errors.push(format!("relocation to `{}` at {off:#x} isn't a branch's target", r.symbol));
                continue;
            }
            sym_branch[k] = Some(r.symbol);
        }
    }
    for (k, i) in insns.iter().enumerate() {
        // A `cloison_rt_*` call goes to a wrapper that saves the slot
        // registers the region uses, and to a function that catches a
        // panic, which can't unwind through the copied code (it has no
        // unwind tables: `jit::unwinding`). A call through a register
        // would do neither. (A regular expression's stencils call their
        // helpers so, through their context; the helpers catch panics
        // themselves, giving `rx::LEAVE`.)
        if i.indirect_call && !name.starts_with("rx_") {
            errors.push(format!("the call at {:#x} goes through a register, not to a runtime call's wrapper", i.at));
        }
        if let Some(f) = i.pc_rel_field
            && !relocs.iter().any(|r| r.offset == f)
        {
            errors.push(format!("PC-relative reference at {:#x} without a relocation", i.at));
        }
        if sym_branch[k].is_none()
            && let Some(t) = i.target
            && !(t >= 0 && starts.contains(&(t as usize)))
        {
            errors.push(format!("branch at {:#x} to {t:#x}, not an instruction of the stencil", i.at));
        }
    }
    if !errors.is_empty() {
        return errors;
    }

    // Words the concurrent marker loads once and follows.
    if !partial_marker_words(name) {
        // The narrow stores whose base went unfollowed: not violations,
        // and not clearances either.
        let not_judged = insns
            .iter()
            .filter_map(|i| i.store_at.as_ref())
            .filter(|s| !s.indexed && !s.fixed_base && !s.base_known && !(s.width == 8 && s.disp % 8 == 0))
            .count();
        if not_judged > 0 {
            STORES_NOT_JUDGED.lock().unwrap().push((name.to_string(), not_judged));
        }
        for i in &insns {
            if let Some(s) = &i.store_at
                && let Some(w) = s.torn_word()
            {
                let bytes = if s.pair { 2 * s.width } else { s.width };
                errors.push(format!(
                    "the {bytes}-byte store at {:#x} writes the word at {w} of a cell, which the concurrent \
                     marker loads once and follows: it takes one aligned 64-bit store (or the stencil to be in \
                     `PARTIAL_MARKER_WORDS`, with why the marker can't be following that word)",
                    i.at
                ));
            }
        }
    }

    // Stores reaching an exit.
    if stores_before_exit(name) {
        return errors;
    }
    let succ = |k: usize| -> Vec<usize> {
        let i = &insns[k];
        let mut s = Vec::new();
        if !i.ends_flow && k + 1 < insns.len() {
            s.push(k + 1);
        }
        if sym_branch[k].is_none()
            && let Some(t) = i.target
            && let Some(j) = index_of(t as usize)
        {
            s.push(j);
        }
        s
    };
    for k in (0..insns.len()).filter(|&k| insns[k].store) {
        let mut seen = vec![false; insns.len()];
        let mut stack = vec![k];
        while let Some(x) = stack.pop() {
            if std::mem::replace(&mut seen[x], true) {
                continue;
            }
            if sym_branch[x] == Some("cloison_exit") {
                errors.push(format!(
                    "the store at {:#x} reaches the exit at {:#x}: an exit must leave before any change \
                     (or the stencil be in `STORES_BEFORE_EXIT`, with why that is safe)",
                    insns[k].at, insns[x].at
                ));
                break;
            }
            stack.extend(succ(x));
        }
    }
    errors
}

/// What the checks need of an instruction.
pub struct Insn {
    pub at: usize,
    pub len: usize,
    /// A branch or call (its target a relocation, or `target`).
    pub branch: bool,
    /// Its local target, if a direct branch or call (with a relocation,
    /// its target is a symbol instead).
    pub target: Option<i64>,
    /// Nothing follows it: an unconditional branch, a return, a trap.
    pub ends_flow: bool,
    /// Where the field of a PC-relative data reference is.
    pub pc_rel_field: Option<usize>,
    /// It may write memory, but the native stack.
    pub store: bool,
    /// Where it writes, for a store whose shape the instruction gives.
    /// `None` for anything else, a store whose form the decoding doesn't
    /// cover included -- on arm64 the exclusive and ordered stores, and
    /// the vector-structure stores. Nothing checks those: a torn header
    /// word is a pointer the marker follows into nothing, and
    /// `CLOISON_GC_VERIFY`'s oracle is a reachable cell left unmarked, a
    /// different failure.
    pub store_at: Option<StoreAt>,
    /// A call through a register or memory.
    pub indirect_call: bool,
    /// The registers it gives a fresh value [`resolve_bases`] can't
    /// follow: one loaded from memory other than the native stack, a
    /// constant, or a callee's return. Each of these ends up standing
    /// for itself at displacement 0, which is the premise the check
    /// rests on: such a register may hold a cell's own address, and then
    /// a store's displacement from it is the header offset. What a
    /// *fresh* value cannot be is an interior pointer the stencil walked
    /// to, because nothing it was walked from is in it -- unlike
    /// [`derived`](Self::derived).
    pub writes: Vec<u8>,
    /// The registers it computes from another register by something
    /// [`offset`](Self::offset) doesn't follow: `add x1, x0, x2`, an
    /// `orr`, a 32-bit form, an address `lea` with an index, a value
    /// reloaded from the native stack. Such a register may hold a
    /// pointer into the middle of a cell, so reading it as standing for
    /// itself would judge a store through it at the displacement the
    /// store carries when the real one is that plus however far the
    /// register was walked -- blessing a store that writes part of a
    /// marker word. No value, so a store through it is one this declines
    /// to judge and counts in the pin.
    pub derived: Vec<u8>,
    /// The registers this may have written without the decoder being
    /// able to say so -- the low five bits of an instruction whose
    /// group does not put `Rd` there. Reading such a register's
    /// displacement at face value would be a wrong word; these are left
    /// with no value at all instead, so a store through one is counted
    /// as a base that was not followed and not judged.
    pub unknown: Vec<u8>,
    /// `(d, s, k)` where it sets register `d` to `s + k`, the only effect
    /// this follows. Takes the place of `writes` for `d`.
    pub offset: Option<(u8, u8, i64)>,
}

/// What each store's displacement is from, for the [`MARKER_WORDS`] check:
/// a cell's header word is reached at a constant displacement from the
/// cell's address, but the register a store uses need not hold that
/// address. `concat_short` walks a short string's units from `cell + 40`,
/// and read as a displacement of 0 that looks like half the shape.
///
/// So follow the one effect that matters, `d = s + k` ([`Insn::offset`]),
/// forwards over the stencil's flow to a fixed point, and give each store
/// its displacement from the value its base register was derived from.
///
/// A register the stencil was entered with, or given a value this doesn't
/// follow (loaded from memory, returned by a call), stands for itself at
/// displacement 0 -- which is the assumption the check rests on anyway:
/// that register may hold a cell's address, and then the instruction's
/// displacement is the header offset. That is the common case and the one
/// worth checking.
///
/// What it has to give up on is a register two paths disagree about: one
/// reaching it with `cell + 40` and another with `cell + 42`, as a loop
/// walking a short string's units does. There is no one displacement
/// then, so a narrow store through it is left alone (`base_known`
/// false).
/// Whether a relocation to `s` retargets a branch out of the stencil.
/// The copier patches these fields, so where one points inside the code
/// is not an edge: the field is usually zero, which reads as a branch to
/// the next instruction.
fn branch_symbol(s: &str) -> bool {
    s == "cloison_continue"
        || s == "cloison_jump_target"
        || s == "cloison_exit"
        || s == "@slow"
        || s.starts_with("cloison_rt_")
}

fn resolve_bases(insns: &mut [Insn], fixed: &[u8], retargeted: &[usize]) {
    // `at` to index, for branch targets.
    let index: std::collections::HashMap<i64, usize> =
        insns.iter().enumerate().map(|(k, i)| (i.at as i64, k)).collect();
    // Per instruction, what each register holds on entry: `(origin,
    // delta)` for the value `origin` was given plus `delta`, where
    // `origin` standing for itself at 0 means "what the stencil was
    // entered with", which the machine state says. `None` for a value
    // this cannot name -- where the paths reaching here disagree, or
    // where the register has been written since with a value this does
    // not follow -- and no entry at all for an instruction no path has
    // reached. Only a named value is judged: see `base_known`.
    type State = [Option<(u8, i64)>; 32];
    let entry: State = std::array::from_fn(|r| Some((r as u8, 0)));
    let mut inn: Vec<Option<State>> = vec![None; insns.len()];
    inn[0] = Some(entry);
    // Meet into `to`: a register keeps its value only where every path
    // agrees on it.
    let meet = |to: &mut Option<State>, from: &State| -> bool {
        match to {
            None => {
                *to = Some(*from);
                true
            }
            Some(have) => {
                let mut changed = false;
                for r in 0..32 {
                    if have[r] != from[r] && have[r].is_some() {
                        have[r] = None;
                        changed = true;
                    }
                }
                changed
            }
        }
    };
    // To a fixed point: a stencil is a few dozen instructions, and each
    // register's value only ever goes from followed to not.
    loop {
        let mut changed = false;
        for k in 0..insns.len() {
            let Some(state) = inn[k] else { continue };
            let mut out = state;
            if let Some((d, s, delta)) = insns[k].offset {
                out[d as usize] = state[s as usize].map(|(origin, had)| (origin, had + delta));
            }
            // A fresh value -- loaded from a cell, a constant, a
            // callee's return -- stands for itself: it may be a cell's
            // own address, and then a store's displacement from it is
            // the header offset, which is the premise the check rests
            // on. What it cannot be is a pointer into the middle of a
            // cell the stencil walked to, since nothing it walked from
            // reached this register.
            for &w in &insns[k].writes {
                if insns[k].offset.is_none_or(|(d, ..)| d != w) {
                    out[w as usize] = Some((w, 0));
                }
            }
            // A value computed from another register, or one the
            // decoder cannot vouch for: no value. That may be an
            // interior pointer, and reading it as standing for itself
            // would judge a store through it at the displacement the
            // store carries while the real one is that plus however far
            // the register was walked -- blessing a store that writes
            // part of a marker word. This is the state two disagreeing
            // paths leave too, and it makes a store through the register
            // one this declines to judge and counts in the pin below.
            for &u in insns[k].derived.iter().chain(&insns[k].unknown) {
                if insns[k].offset.is_none_or(|(d, ..)| d != u) {
                    out[u as usize] = None;
                }
            }
            let mut to = Vec::new();
            if !insns[k].ends_flow && k + 1 < insns.len() {
                to.push(k + 1);
            }
            // Not where a relocated branch's field points: the copier
            // sends it out of the stencil, so following it would let the
            // values on two paths meet at an instruction neither
            // reaches, and a base they disagree on is one this gives up
            // on -- which reads a later store at its own displacement.
            let field = insns[k].at..insns[k].at + insns[k].len;
            if let Some(t) = insns[k].target
                && !retargeted.iter().any(|o| field.contains(o))
                && let Some(&n) = index.get(&t)
            {
                to.push(n);
            }
            for n in to {
                changed |= meet(&mut inn[n], &out);
            }
        }
        if !changed {
            break;
        }
    }
    for (k, i) in insns.iter_mut().enumerate() {
        if let Some(a) = &mut i.store_at
            && let Some(Some((origin, delta))) = inn[k].map(|s| s[a.base as usize])
        {
            a.disp += delta;
            a.fixed_base = fixed.contains(&origin);
            a.base_known = true;
        }
    }
}

pub mod x86 {
    use super::{Insn, StoreAt};
    use iced_x86::{
        Decoder, DecoderOptions, FlowControl, InstructionInfoFactory, Mnemonic, OpAccess, OpKind, Register,
    };

    /// The register number [`super::resolve_bases`] uses: the 16 general
    /// ones, by their 64-bit form, so that a write of `eax` or `al` is a
    /// write of `rax`. `None` for anything else (a vector register, a
    /// flag, `rip`), which no address is taken from.
    fn reg_id(r: Register) -> Option<u8> {
        let full = r.full_register();
        (full.is_gpr64() && full != Register::None).then(|| (full as u32 - Register::RAX as u32) as u8)
    }

    /// Stands for "no base register" in a memory operand that has none
    /// (an absolute address). It is not a register [`reg_id`] can name,
    /// so nothing ever writes it and the analysis keeps it at itself plus
    /// zero: an absolute address is then read as a displacement from a
    /// cell, which can only report a store that isn't one. There are no
    /// such stores in the stencils; a report would be a false one, not a
    /// missed word.
    const NO_REG: u8 = 31;

    /// What the C ABI lets a callee write, as [`reg_id`] numbers them:
    /// rax, rcx, rdx, rsi, rdi, r8 to r11.
    const CALLER_SAVED: [u8; 9] = [0, 1, 2, 6, 7, 8, 9, 10, 11];

    /// The registers that never hold a cell's address, as [`reg_id`]
    /// numbers them: `rsp`, `regs` (r13) and `ctx` (r15). See
    /// `stencils/stencils.rs`, "Machine state".
    const FIXED_BASE: [u8; 3] = [4, 13, 15];

    /// Decode `code` to its end.
    pub fn decode(code: &[u8], retargeted: &[usize]) -> Result<Vec<Insn>, String> {
        let mut d = Decoder::with_ip(64, code, 0, DecoderOptions::NONE);
        let mut info = InstructionInfoFactory::new();
        let mut out = Vec::new();
        while d.can_decode() {
            let i = d.decode();
            let at = i.ip() as usize;
            if i.is_invalid() {
                return Err(format!("no instruction decodes at {at:#x}"));
            }
            let flow = i.flow_control();
            let direct = matches!(flow, FlowControl::UnconditionalBranch | FlowControl::ConditionalBranch);
            let pc_rel_field =
                i.is_ip_rel_memory_operand().then(|| at + d.get_constant_offsets(&i).displacement_offset());
            let written = |m: &iced_x86::UsedMemory| {
                matches!(
                    m.access(),
                    OpAccess::Write | OpAccess::CondWrite | OpAccess::ReadWrite | OpAccess::ReadCondWrite
                )
            };
            let store = info.info(&i).used_memory().iter().any(|m| written(m) && m.base() != Register::RSP);
            // One written memory operand: x86-64 has no two-destination
            // store, and `rep movs`'s is not one this resolves.
            let store_at = info.info(&i).used_memory().iter().find(|m| written(m)).and_then(|m| {
                let width = m.memory_size().size();
                (width > 0).then(|| StoreAt {
                    width,
                    pair: false,
                    disp: m.displacement() as i64,
                    indexed: m.index() != Register::None,
                    fixed_base: matches!(m.base(), Register::RSP | Register::R13 | Register::R15),
                    // `super::resolve_bases` decides, as on arm64: iced
                    // gives the displacement from the base register, and
                    // nothing here says what that register holds. `lea
                    // rbx, [rdi+16]` then `mov [rbx], eax` writes half of
                    // `props`, and reading the displacement alone would
                    // call it the shape.
                    base_known: false,
                    base: reg_id(m.base()).unwrap_or(NO_REG),
                })
            });
            // Every register the instruction gives a value, and the one
            // effect the analysis follows: `lea d, [s+k]`, and `add`/`sub`
            // of an immediate to a register.
            let mut writes: Vec<u8> = info
                .info(&i)
                .used_registers()
                .iter()
                .filter(|r| {
                    matches!(
                        r.access(),
                        OpAccess::Write | OpAccess::CondWrite | OpAccess::ReadWrite | OpAccess::ReadCondWrite
                    )
                })
                .filter_map(|r| reg_id(r.register()))
                .collect();
            // Whether the value is fresh -- out of memory other than the
            // native stack, or a constant -- rather than computed from a
            // register the instruction reads. `mov rax, (%r13)` loads a
            // `Value` out of the register file: a cell's own address or
            // no pointer at all, so it stands for itself and a store's
            // displacement from it is the header offset, which is what
            // the check is for. `add rdi, rax`, `or rdi, rax` and a
            // `lea` with an index all compute from a register instead
            // and may land inside a cell the stencil walked, and a
            // reload off `rsp` is whatever was spilled there, interior
            // pointers included. Those give no value.
            let fresh = match i.mnemonic() {
                Mnemonic::Mov | Mnemonic::Movzx | Mnemonic::Movsx | Mnemonic::Movsxd if i.op0_register().is_gpr64() => {
                    match i.op1_kind() {
                        OpKind::Memory => i.memory_base() != Register::RSP,
                        OpKind::Immediate32 | OpKind::Immediate32to64 | OpKind::Immediate64 => true,
                        _ => false,
                    }
                }
                _ => false,
            };
            let mut derived = Vec::new();
            if !fresh && !matches!(flow, FlowControl::Call | FlowControl::IndirectCall) {
                derived = std::mem::take(&mut writes);
            }
            if matches!(flow, FlowControl::Call | FlowControl::IndirectCall) {
                // A callee may write any register the ABI doesn't save,
                // and `used_registers` doesn't say so for a call. Through
                // a register just as much as to a symbol: only the `rx_`
                // stencils call that way, and leaving their tracked
                // values alive across one read a later store at a
                // displacement the callee had already made stale.
                writes.extend(CALLER_SAVED);
            }
            let offset = match i.mnemonic() {
                // A 32-bit `lea` or `add` zeroes the register's upper
                // half, so what it holds is not the base plus a constant:
                // leave it unfollowed, which reads it at face value.
                Mnemonic::Lea if i.op0_register().is_gpr64() => {
                    let m = i.memory_base();
                    (i.memory_index() == Register::None)
                        .then(|| Some((reg_id(i.op0_register())?, reg_id(m)?, i.memory_displacement64() as i64)))
                        .flatten()
                }
                // Every immediate form, not just one: LLVM encodes a
                // small constant as `imm8`, so following only `imm32`
                // would leave the common case unfollowed -- and an
                // unfollowed register is read at face value, which is a
                // wrong word rather than no word.
                Mnemonic::Add | Mnemonic::Sub if i.op0_register().is_gpr64() => {
                    let k = match i.op1_kind() {
                        OpKind::Immediate8 => Some(i.immediate8() as i64),
                        OpKind::Immediate8to64 => Some(i.immediate8to64()),
                        OpKind::Immediate32to64 => Some(i.immediate32to64()),
                        _ => None,
                    };
                    match (k, reg_id(i.op0_register())) {
                        (Some(k), Some(d)) => Some((d, d, if i.mnemonic() == Mnemonic::Sub { -k } else { k })),
                        _ => None,
                    }
                }
                // A full-width register copy carries the value and its
                // offset with it. Treating it as a fresh value in the
                // destination would read a later store through it at
                // face value, which is a wrong word rather than no word.
                // A 32-bit `mov` zeroes the upper half, so it is not a
                // copy of a pointer and is left unfollowed.
                Mnemonic::Mov
                    if i.op0_register().is_gpr64()
                        && i.op1_kind() == OpKind::Register
                        && i.op1_register().is_gpr64() =>
                {
                    match (reg_id(i.op0_register()), reg_id(i.op1_register())) {
                        (Some(d), Some(s)) => Some((d, s, 0)),
                        _ => None,
                    }
                }
                _ => None,
            };
            out.push(Insn {
                at,
                len: i.len(),
                writes,
                derived,
                // iced says which registers an instruction writes, so
                // there is nothing here the decoder cannot vouch for.
                unknown: Vec::new(),
                offset,
                branch: direct || flow == FlowControl::Call,
                target: (direct || flow == FlowControl::Call).then(|| i.near_branch_target() as i64),
                ends_flow: matches!(
                    flow,
                    FlowControl::UnconditionalBranch
                        | FlowControl::IndirectBranch
                        | FlowControl::Return
                        | FlowControl::Exception
                ),
                pc_rel_field,
                store,
                store_at,
                indirect_call: flow == FlowControl::IndirectCall,
            });
        }
        if d.position() != code.len() {
            return Err(format!("the last instruction ends past the code ({:#x})", code.len()));
        }
        super::resolve_bases(&mut out, &FIXED_BASE, retargeted);
        Ok(out)
    }

    /// A `jmp rel32` or `jcc rel32` at `i` (its rel32 field the last four
    /// bytes): what a relocation can retarget.
    pub fn is_rel32_jump(code: &[u8], i: &Insn) -> bool {
        (i.len == 5 && code[i.at] == 0xE9)
            || (i.len == 6 && code[i.at] == 0x0F && (0x80..=0x8F).contains(&code[i.at + 1]))
    }
}

pub mod arm64 {
    use super::Insn;

    /// Decode `code` (fixed-width) into what the checks need.
    pub fn decode(code: &[u8], retargeted: &[usize]) -> Result<Vec<Insn>, String> {
        if !code.len().is_multiple_of(4) {
            return Err(format!("{} bytes: not whole instructions", code.len()));
        }
        let mut insns: Vec<Insn> = code
            .chunks(4)
            .enumerate()
            .map(|(k, w)| {
                let i = u32::from_le_bytes(w.try_into().unwrap());
                let at = 4 * k;
                let disp = |bits: u32, shift: u32| {
                    let v = ((i >> shift) & ((1 << bits) - 1)) as i64;
                    (v << (64 - bits) >> (64 - bits)) * 4
                };
                let (target, branch) = if i & 0xFC00_0000 == 0x1400_0000 {
                    (Some(disp(26, 0)), true) // b
                } else if i & 0xFC00_0000 == 0x9400_0000 {
                    (None, true) // bl
                } else if i & 0xFF00_0010 == 0x5400_0000 || i & 0x7E00_0000 == 0x3400_0000 {
                    (Some(disp(19, 5)), true) // b.cond, cbz/cbnz
                } else if i & 0x7E00_0000 == 0x3600_0000 {
                    (Some(disp(14, 5)), true) // tbz/tbnz
                } else {
                    (None, false)
                };
                let Effects { writes, derived, unknown, offset } = reg_effects(i);
                let ret_br = i & 0xFFFF_FC1F == 0xD65F_0000 || i & 0xFFFF_FC1F == 0xD61F_0000;
                let trap = i & 0xFFE0_001F == 0xD420_0000 || i >> 16 == 0;
                let pc_rel = i & 0x1F00_0000 == 0x1000_0000 // adr, adrp
                    || i & 0x3B00_0000 == 0x1800_0000; // ldr (literal)
                Insn {
                    at,
                    len: 4,
                    unknown,
                    branch,
                    target: target.map(|d| at as i64 + d),
                    ends_flow: i & 0xFC00_0000 == 0x1400_0000 || ret_br || trap,
                    pc_rel_field: pc_rel.then_some(at),
                    store: is_store(i) && (i >> 5) & 31 != 31,
                    store_at: is_store(i).then(|| store_at(i)).flatten(),
                    indirect_call: i & 0xFFFF_FC1F == 0xD63F_0000, // blr
                    writes,
                    derived,
                    offset,
                }
            })
            .collect();
        super::resolve_bases(&mut insns, &FIXED_BASE, retargeted);
        Ok(insns)
    }

    /// What instruction `i` does to the registers [`super::resolve_bases`]
    /// follows: `(writes, offset)`.
    ///
    /// `writes` has to name every register the instruction gives a value,
    /// or the analysis would believe a stale one. `Rd`/`Rt` is the low
    /// five bits in nearly every A64 form, but these shapes write more
    /// than that, and each is a way to get a wrong answer rather than no
    /// answer:
    ///
    /// - a load pair writes `Rt2` as well (bits 14 to 10), whether it is
    ///   the pair group's `ldp` or the exclusive group's `ldxp`, which
    ///   marks a pair by bit 21 instead;
    /// - a pre- or post-indexed load or store writes its base;
    /// - a compare-and-swap or swap writes `Rs` (bits 20 to 16), and so
    ///   does a store-exclusive, whose `Rs` takes whether it succeeded;
    /// - a store whose form [`store_at`] doesn't decode may still write
    ///   its base (a post-indexed vector-structure store), so give up on
    ///   both its base and its `Rt`.
    ///
    /// A call is every register a callee may write: x0 to x18 and x30
    /// (`blr` as well as `bl`, which the decoder doesn't mark a branch).
    /// What [`reg_effects`] found an instruction does to the registers.
    #[derive(Default)]
    struct Effects {
        writes: Vec<u8>,
        derived: Vec<u8>,
        unknown: Vec<u8>,
        offset: Option<(u8, u8, i64)>,
    }

    /// What instruction `i` does to the registers, as four answers: the
    /// registers it gives a fresh value this can't follow, the ones it
    /// computes from another register by something this doesn't follow,
    /// the ones it may have written without the decoder being able to
    /// say which, and the `(dst, src, delta)` of one it derives from
    /// another by a constant. The first stands for itself, the other
    /// two hold no value this can name: see [`super::Insn::writes`].
    fn reg_effects(i: u32) -> Effects {
        let (rt, rn, rt2, rs) = ((i & 31) as u8, (i >> 5 & 31) as u8, (i >> 10 & 31) as u8, (i >> 16 & 31) as u8);
        // `bl`, `blr`, and any branch with a link.
        let call = i & 0xFC00_0000 == 0x9400_0000 || i & 0xFFFF_FC1F == 0xD63F_0000;
        if call {
            return Effects { writes: (0..=18).chain([30]).collect(), ..Effects::default() };
        }
        // `add`/`sub Xd, Xn, #imm12`, the immediate shifted by 12 or not,
        // 64-bit and without flags: the forms that walk a cell.
        let (add, sub) = (i & 0xFF80_0000 == 0x9100_0000, i & 0xFF80_0000 == 0xD100_0000);
        if add || sub {
            let imm = ((i >> 10 & 0xFFF) as i64) << (if i >> 22 & 1 == 1 { 12 } else { 0 });
            return Effects { offset: Some((rt, rn, if sub { -imm } else { imm })), ..Effects::default() };
        }
        // A register-to-register move carries the value and its offset
        // with it. On arm64 `mov xD, xS` is `orr xD, xzr, xS`, which
        // this would otherwise take for a fresh value in `xD` and read a
        // later store through it at face value. `xzr` and `sp` are
        // register 31 either way, so a move from or to it is left alone.
        if i & 0xFFE0_FFE0 == 0xAA00_03E0 {
            let rm = (i >> 16 & 31) as u8;
            if rm != 31 && rt != 31 {
                return Effects { offset: Some((rt, rm, 0)), ..Effects::default() };
            }
            return Effects { writes: vec![rt], ..Effects::default() };
        }
        // A conditional compare (`ccmp`, `ccmn`) and a floating-point
        // compare (`fcmp`, `fcmpe`) write only the flags: the low five
        // bits of the first are its `nzcv` operand and of the second an
        // opcode field. Read as a destination they fall to the data
        // processing arm below, which takes a register computed from
        // another to hold no value, so the pointer the stencil had
        // walked into that register is lost and every later store
        // through it goes uncounted -- loudly, through the pin, but for
        // the wrong reason. The same shape of bug as the one the
        // branches had.
        let compares = i & 0x3FE0_0410 == 0x3A40_0000 // ccmp, ccmn
            || i & 0xFF20_3C00 == 0x1E20_2000; // fcmp, fcmpe
        if compares {
            return Effects::default();
        }
        // A branch writes no general-purpose register, and the low five
        // bits of its encoding are not a register field: `b` holds an
        // `imm26` there, `b.cond` its condition (`eq` being 0, which
        // reads as `x0`), `cbz` and `tbz` the register they *read*.
        // Taking those bits for a destination loses what the register
        // holds: a branch is outside the groups this decodes, so the
        // register would be one it cannot vouch for, and every store
        // through a pointer the stencil had walked past the branch would
        // go uncounted instead of checked. (`bl` and `blr` do clobber
        // registers, and are taken as calls above.)
        let branch = i & 0xFC00_0000 == 0x1400_0000 // b
            || i & 0xFF00_0010 == 0x5400_0000 // b.cond
            || i & 0x7E00_0000 == 0x3400_0000 // cbz, cbnz
            || i & 0x7E00_0000 == 0x3600_0000 // tbz, tbnz
            || i & 0xFFFF_FC1F == 0xD61F_0000 // br
            || i & 0xFFFF_FC1F == 0xD65F_0000; // ret
        if branch {
            return Effects::default();
        }
        // A64's top-level groups, by bits 28 to 25 (`op0` in the
        // manual). The low five bits are `Rd` in the two data-processing
        // groups and in the loads and stores, which is what the rest of
        // this decodes; in the others they are not. In the scalar
        // floating-point and SIMD group the destination may be an FP
        // register of that number (`fadd d0, ...`) or a general one
        // (`fmov x0, d0`), and this does not tell the two apart; among
        // the system and exception forms those bits can be an immediate
        // (`brk`) or a register the instruction reads (`msr`); SVE, SME
        // and the reserved space are not decoded at all. Taking them for
        // a destination would claim a fresh value for a register that
        // may still hold a pointer the stencil had walked, and a fresh
        // value stands for itself at displacement 0 -- so the store
        // would be judged at the displacement it carries. Recorded as a
        // write this cannot vouch for instead, which gives no answer
        // rather than a wrong one.
        let op0 = i >> 25 & 0xF;
        let rd_is_low = op0 & 0b0101 == 0b0100 // loads and stores
            || op0 & 0b0111 == 0b0101 // data processing -- register
            || op0 & 0b1110 == 0b1000; // data processing -- immediate
        if !rd_is_low {
            // Register 31 is the stack pointer to this analysis, and
            // nothing in these groups writes it: there those low bits
            // name `v31` or `xzr`, or are part of an encoding (a `nop`
            // is `hint #0`, which ends in 31). Marking it unknown would
            // lose the stack as an origin, and a pointer derived from it
            // after such an instruction would be counted as a store this
            // declined to judge instead of skipped as stack-relative --
            // tripping the pin below loudly, for the wrong reason.
            if rt == 31 {
                return Effects::default();
            }
            return Effects { unknown: vec![rt], ..Effects::default() };
        }
        if !is_load_or_store(i) {
            // `movz`/`movn`/`movk` (bits 28 to 23 `100101`) build a
            // constant, and `adrp` a page address: neither carries
            // anything the stencil had walked, so the result stands for
            // itself -- a stencil's patched cell address is one of
            // these, and stores through it are the ones most worth
            // judging. `movk` merges into what its destination already
            // holds, but only ever after the `movz` that starts the
            // constant, so it merges into one of these too.
            //
            // Everything else here computes from a register operand:
            // `add x1, x0, x2`, an `orr`, a 32-bit form that zeroes the
            // upper half. Any of those may land in the middle of a cell
            // the stencil walked to, so they give no value.
            let wide = i & 0x1F80_0000 == 0x1280_0000;
            let adrp = i & 0x9F00_0000 == 0x9000_0000;
            return match wide || adrp {
                true => Effects { writes: vec![rt], ..Effects::default() },
                false => Effects { derived: vec![rt], ..Effects::default() },
            };
        }
        let mut writes = Vec::new();
        // Bit 22 is `L` for a pair and for the exclusive and ordered
        // forms, but only the low bit of `opc` for a single register --
        // where a sign-extending load (`ldrsw`, and `ldrsb`/`ldrsh` into
        // an `x` register) has `opc` 10. Reading bit 22 alone took those
        // for stores and left the register they load carrying whatever
        // had been tracked in it, which judges a later store through it
        // at a stale displacement.
        let single = i >> 27 & 7 == 0b111;
        let vector = i >> 26 & 1 == 1;
        let loads = if single && !vector { i >> 22 & 3 != 0 } else { i >> 22 & 1 == 1 };
        // Load/store exclusive is a group of its own (bits 29 to 24), in
        // which a pair is marked by bit 21 rather than by the group, and
        // a store writes to `Rs` whether it succeeded.
        let excl = i >> 24 & 0x3F == 0b00_1000;
        // Inside that group bit 23 marks a compare-and-swap, which takes
        // the pair encoding's bit 21 without being one of the pairs:
        // `casp` is the compare-and-swap with bit 31 clear, `ldxp` and
        // `stxp` have it set.
        let cas = excl && (i >> 23 & 1 == 1 || (i >> 21 & 1 == 1 && i >> 31 & 1 == 0));
        let casp = cas && i >> 23 & 1 == 0;
        let pair = i >> 27 & 7 == 0b101 || (excl && !cas && i >> 21 & 1 == 1);
        // An atomic (`cas`, `casp`, `swp`) reads and writes memory and
        // puts the old value in `Rs`; `is_store` takes it for a load.
        let atomic = i >> 27 & 7 == 0b111 && i >> 24 & 1 == 0 && i >> 21 & 1 == 1 && i >> 10 & 3 == 0;
        // A vector form's `Rt` (and `Rt2`) name an FP/SIMD register and
        // so say nothing about the X register of that number: `ldr d0,
        // [x2]` leaves `x0` alone, where pushing `Rt` claimed a fresh
        // value for a register still holding a pointer the stencil had
        // walked -- the one kind of mistake here that is unsound.
        let gp_rt = !vector;
        // A value loaded from memory is fresh -- a `Value` out of the
        // register file or a cell's slot, which is a cell's own address
        // or not a pointer at all -- but one reloaded from the native
        // stack is whatever was spilled there, and a stencil spills the
        // interior pointers it walks to (`lea r9, [r11 + r10*8]` then
        // `mov [rsp - 8], r9`). So a load through the stack pointer
        // gives no value, and every other load stands for itself.
        let spill = rn == 31;
        let mut derived = Vec::new();
        let mut got = |r: u8| match spill {
            true => derived.push(r),
            false => writes.push(r),
        };
        if cas {
            // A compare-and-swap puts the value it read in `Rs` (and in
            // `Rs + 1` too, for `casp`) and only reads `Rt`, whichever
            // of its ordering bits are set. Taking bit 22 for `L` made
            // the acquiring forms look like loads of `Rt`, so `Rs` kept
            // what had been tracked in it.
            got(rs);
            if casp {
                got((rs + 1) % 32);
            }
        } else {
            if loads || atomic {
                if gp_rt {
                    got(rt);
                    if pair {
                        got(rt2);
                    }
                }
                if atomic {
                    got(rs);
                }
            }
            if excl && !loads {
                // The status of a store-exclusive: 0 or 1, a value of
                // its own and never a pointer into a cell.
                writes.push(rs);
            }
        }
        let mut unknown = Vec::new();
        // The advanced-SIMD load/store structure forms (this group with
        // bit 26 set) post-index their base where bit 23 is set, by a
        // count of bytes their opcode gives -- or by a register, in the
        // `[xN], xM` form. A *load* of this group reaches neither
        // `writes_base`, which knows the two single-and-pair groups
        // only, nor the store arm below, so without this `ld1 {v0.2d},
        // [x1], #16` left x1 carrying what had been tracked in it and a
        // later store through it was judged at a stale displacement --
        // the one case where this decoder missed a write outright,
        // rather than claiming one too many.
        if vector && i >> 27 & 7 == 0b001 && i >> 23 & 1 == 1 {
            unknown.push(rn);
        }
        // Either the form says it writes its base, or it is a store this
        // doesn't decode at all (`store_at`), which may be post-indexed:
        // a vector-structure store is one, and `is_store` does recognize
        // it, so that is not the question to ask here. Only the base: a
        // store reads the register it stores from and never writes it,
        // and taking `Rt` for a write claimed a destination it hasn't
        // got. Where the base is written but by how much this can't say,
        // the register is one this cannot vouch for and not one whose
        // value it knows: `writes` would be a claim on a destination,
        // which the audit script counts against this decoder.
        let mut delta = None;
        if writes_base(i) || (!loads && store_at(i).is_none()) {
            match writeback_delta(i).filter(|_| writes_base(i)) {
                Some(d) => delta = Some((rn, rn, d)),
                None => unknown.push(rn),
            }
        }
        Effects { writes, derived, unknown, offset: delta }
    }

    /// Whether `i` is in the load/store encoding group at all (op0 `x1x0`,
    /// bits 28 to 25), store or load.
    fn is_load_or_store(i: u32) -> bool {
        i & 0x0A00_0000 == 0x0800_0000
    }

    /// What a pre- or post-indexed form adds to its base register, when
    /// this decodes the immediate. Getting it wrong is unsound, not
    /// merely imprecise: the base keeps a tracked value, and a store
    /// through it is judged at that value plus its own displacement. A
    /// form whose immediate this cannot decode gives the base no value
    /// at all instead.
    fn writeback_delta(i: u32) -> Option<i64> {
        match i >> 27 & 7 {
            // A pair: `imm7` (bits 21 to 15), scaled by the access size.
            0b101 => {
                let imm = ((i >> 15 & 0x7F) as i64) << 57 >> 57;
                let opc = i >> 30 & 3;
                let scale = if i >> 26 & 1 == 1 {
                    // A vector pair: 4, 8 or 16 bytes.
                    match opc {
                        0..=2 => 4i64 << opc,
                        _ => return None,
                    }
                } else {
                    // An integer pair: 4 bytes, or 8 for `opc` 10.
                    match opc {
                        0 | 1 => 4,
                        2 => 8,
                        _ => return None,
                    }
                };
                Some(imm * scale)
            }
            // A single register: `imm9` (bits 20 to 12), unscaled.
            0b111 => Some(((i >> 12 & 0x1FF) as i64) << 55 >> 55),
            _ => None,
        }
    }

    /// Whether store `i` writes its base register: the pre-indexed and
    /// post-indexed forms do.
    fn writes_base(i: u32) -> bool {
        match i >> 27 & 7 {
            0b101 => matches!(i >> 23 & 3, 0b01 | 0b11),
            0b111 => i >> 24 & 1 == 0 && matches!(i >> 10 & 3, 0b01 | 0b11),
            _ => false,
        }
    }

    /// Whether `i` may write memory (its base register aside).
    fn is_store(i: u32) -> bool {
        // Loads and stores: op0 `x1x0` (bits 28 to 25).
        if i & 0x0A00_0000 != 0x0800_0000 {
            return false;
        }
        let l = i >> 22 & 1;
        match i >> 27 & 7 {
            // Pairs: `L` (bit 22) 0 stores.
            0b101 => l == 0,
            // Single registers: `opc` (bits 23-22) 00 stores, and a
            // vector `opc` 10 of size 00 (a `q` register). Atomics
            // (bit 21 with bits 11-10 00, not unsigned-offset) write too.
            0b111 => {
                let opc = i >> 22 & 3;
                let vector = i >> 26 & 1 == 1;
                let atomic = i >> 24 & 1 == 0 && i >> 21 & 1 == 1 && i >> 10 & 3 == 0;
                opc == 0 || vector && opc == 2 && i >> 30 == 0 || atomic
            }
            // Literal loads.
            0b011 => false,
            // Exclusive and ordered ones, and vector structures: `L`.
            _ => l == 0,
        }
    }

    /// `regs` (x21) and `ctx` (x23), the fixed registers that never hold a
    /// cell's address, and the stack pointer (31), which `Rn` encodes as
    /// `sp` in these forms (`stencils/stencils.rs`, "Machine state").
    const FIXED_BASE: [u8; 3] = [21, 23, 31];

    /// Where store `i` writes, where its form gives it: the pair and
    /// single-register forms with a constant or register offset. `None`
    /// for the forms this doesn't cover (the exclusive and ordered ones,
    /// the vector structures, the atomics' read-modify-write): the
    /// [`super::MARKER_WORDS`] check says nothing about those, and
    /// nothing else checks them either.
    fn store_at(i: u32) -> Option<super::StoreAt> {
        let base = (i >> 5 & 31) as u8;
        let fixed_base = FIXED_BASE.contains(&base);
        let vector = i >> 26 & 1 == 1;
        let sign = |v: u32, bits: u32| ((v as i64) << (64 - bits)) >> (64 - bits);
        match i >> 27 & 7 {
            // Load/store pair: `opc` (bits 31-30) sizes the registers,
            // `imm7` (bits 21-15) scales by that. A post-indexed one
            // (bits 24-23 `01`) writes at the base itself.
            0b101 => {
                let width = match (vector, i >> 30) {
                    (false, 0b00) => 4,
                    (false, 0b10) => 8,
                    (true, 0b00) => 4,
                    (true, 0b01) => 8,
                    (true, 0b10) => 16,
                    _ => return None,
                };
                let post = i >> 23 & 3 == 0b01;
                let imm7 = sign(i >> 15 & 0x7F, 7) * width as i64;
                Some(super::StoreAt {
                    width,
                    pair: true,
                    disp: if post { 0 } else { imm7 },
                    indexed: false,
                    fixed_base,
                    base_known: false,
                    base,
                })
            }
            // Load/store a single register.
            0b111 => {
                let size = i >> 30;
                let opc = i >> 22 & 3;
                let width: usize = if vector { 1 << (size | (opc & 2) << 1) } else { 1 << size };
                let unsigned_offset = i >> 24 & 1 == 1;
                let (disp, indexed) = if unsigned_offset {
                    ((i >> 10 & 0xFFF) as i64 * width as i64, false)
                } else if i >> 21 & 1 == 1 {
                    // A register offset (bits 11-10 `10`), or an atomic.
                    (0, i >> 10 & 3 == 0b10)
                } else {
                    // Unscaled (`stur`, bits 11-10 `00`) and pre-indexed
                    // (`11`) write at `imm9`; post-indexed (`01`) at the
                    // base.
                    let imm9 = sign(i >> 12 & 0x1FF, 9);
                    (if i >> 10 & 3 == 0b01 { 0 } else { imm9 }, false)
                };
                Some(super::StoreAt { width, pair: false, disp, indexed, fixed_base, base_known: false, base })
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Reloc, check, partial_marker_words, stores_before_exit};

    fn r(offset: usize, r_type: u32, symbol: &str) -> Reloc<'_> {
        Reloc { offset, r_type, symbol }
    }
    fn x86(code: &[u8], relocs: &[Reloc]) -> Vec<String> {
        check("t", "x86_64", code, relocs)
    }
    fn arm64(words: &[u32], relocs: &[Reloc]) -> Vec<String> {
        let code: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        check("t", "aarch64", &code, relocs)
    }
    /// The errors, and how many narrow stores the check declined to judge
    /// and counted in the pin. Counted by the stencil's name rather than
    /// as a difference in the pin's length: the pin is one global the
    /// whole test binary shares, so a length taken before and after
    /// races every other test. Each call needs a name of its own.
    fn judged(name: &str, arch: &str, code: &[u8], relocs: &[Reloc]) -> (Vec<String>, usize) {
        let errors = check(name, arch, code, relocs);
        let pin = super::STORES_NOT_JUDGED.lock().unwrap();
        (errors, pin.iter().filter(|(s, _)| s == name).map(|(_, c)| c).sum())
    }
    /// The same for arm64, from instruction words.
    fn arm64_judged(name: &str, words: &[u32]) -> (Vec<String>, usize) {
        const RET: u32 = 0xD65F_03C0;
        let code: Vec<u8> = [words, &[RET][..]].concat().iter().flat_map(|w| w.to_le_bytes()).collect();
        judged(name, "aarch64", &code, &[])
    }
    fn fails(errors: Vec<String>, what: &str) {
        assert!(errors.iter().any(|e| e.contains(what)), "expected `{what}`, got {errors:?}");
    }
    const PC32: u32 = 2;
    const JUMP26: u32 = 282;
    const CONDBR19: u32 = 280;

    // `jmp rel32` to the continuation.
    const JMP: [u8; 5] = [0xE9, 0, 0, 0, 0];
    // `jne rel32` (to an exit).
    const JNE: [u8; 6] = [0x0F, 0x85, 0, 0, 0, 0];

    #[test]
    fn x86_stencils_the_jit_can_copy_pass() {
        assert!(x86(&JMP, &[r(1, PC32, "cloison_continue")]).is_empty());
        // A store to the native stack before an exit is no change.
        let code = [&[0x48, 0x89, 0x04, 0x24][..], &JNE, &JMP].concat();
        assert!(x86(&code, &[r(6, PC32, "cloison_exit"), r(11, PC32, "cloison_continue")]).is_empty());
        // A store after it is fine.
        let code = [&JNE[..], &[0x48, 0x89, 0x07], &JMP].concat();
        assert!(x86(&code, &[r(2, PC32, "cloison_exit"), r(10, PC32, "cloison_continue")]).is_empty());
    }

    /// Only the push helpers' names, of a slot or memory, are exempt.
    #[test]
    fn push_helpers_alone_store_before_an_exit() {
        for n in ["array_push_g0__slow", "array_push_nc_m__slow", "array_push_i_g11__slow", "array_push_i_nc_g5__slow"]
        {
            assert!(stores_before_exit(n), "{n}");
        }
        for n in
            ["array_push_g0", "array_push__slow", "array_push_x_g0__slow", "array_push_g__slow", "array_pop_g0__slow"]
        {
            assert!(!stores_before_exit(n), "{n}");
        }
    }

    #[test]
    fn x86_violations_are_found() {
        fails(x86(&[0x90], &[]), "falls off");
        fails(x86(&[0x06], &[]), "no instruction decodes");
        // A truncated `jmp rel32`.
        fails(x86(&[0xE9, 0, 0], &[]), "no instruction decodes");
        // `mov qword [rdi], rax`, then an exit.
        let code = [&[0x48, 0x89, 0x07][..], &JNE, &JMP].concat();
        fails(x86(&code, &[r(5, PC32, "cloison_exit"), r(10, PC32, "cloison_continue")]), "reaches the exit");
        // `jmp +1`: into the middle of the next instruction.
        let code = [&[0xEB, 0x01][..], &JMP].concat();
        fails(x86(&code, &[r(3, PC32, "cloison_continue")]), "not an instruction of the stencil");
        // A continuation in `mov eax, imm32`.
        let code = [&[0xB8, 0, 0, 0, 0][..], &JMP].concat();
        fails(x86(&code, &[r(1, PC32, "cloison_continue"), r(6, PC32, "cloison_continue")]), "isn't a branch's target");
        // `mov rax, [rip]`: data the JIT doesn't copy.
        let code = [&[0x48, 0x8B, 0x05, 0, 0, 0, 0][..], &JMP].concat();
        fails(x86(&code, &[r(8, PC32, "cloison_continue")]), "without a relocation");
        // A relocation across two instructions.
        fails(x86(&[&[0x90][..], &JMP].concat(), &[r(0, PC32, "cloison_hole_imm")]), "within one instruction");
    }

    const B: u32 = 0x1400_0000;
    const B_NE: u32 = 0x5400_0001;

    #[test]
    fn arm64_stencils_the_jit_can_copy_pass() {
        assert!(arm64(&[B], &[r(0, JUMP26, "cloison_continue")]).is_empty());
        let exits = [r(4, CONDBR19, "cloison_exit"), r(8, JUMP26, "cloison_continue")];
        // `str x1, [sp]` and `ldr x1, [x0]` before an exit change nothing.
        assert!(arm64(&[0xF900_03E1, B_NE, B], &exits).is_empty());
        assert!(arm64(&[0xF940_0001, B_NE, B], &exits).is_empty());
    }

    #[test]
    fn arm64_violations_are_found() {
        fails(arm64(&[0xD503_201F], &[]), "falls off");
        let exits = [r(4, CONDBR19, "cloison_exit"), r(8, JUMP26, "cloison_continue")];
        // `str x1, [x0]`, `stp x0, x1, [x2]`, `str q0, [x0]`.
        for store in [0xF900_0001, 0xA900_0440, 0x3D80_0000] {
            fails(arm64(&[store, B_NE, B], &exits), "reaches the exit");
        }
        // `b.eq +16`, past the end.
        fails(arm64(&[0x5400_0080, B], &[r(4, JUMP26, "cloison_continue")]), "not an instruction of the stencil");
        // `ldr x0, <literal>`.
        fails(arm64(&[0x5800_0000, B], &[r(4, JUMP26, "cloison_continue")]), "without a relocation");
        // A continuation on an `add`.
        fails(
            arm64(&[0x9100_0000, B], &[r(0, JUMP26, "cloison_continue"), r(4, JUMP26, "cloison_continue")]),
            "isn't a branch's target",
        );
    }

    /// A word the marker loads once and follows takes one aligned 64-bit
    /// store. The stencils' own stores are the baseline here: nothing but
    /// the cell-filling families writes one otherwise.
    #[test]
    fn x86_whole_stores_of_marker_words_pass() {
        let ok: &[(&[u8], &str)] = &[
            (&[0x48, 0x89, 0x07], "mov [rdi], rax: the shape, whole"),
            (&[0x48, 0x89, 0x47, 0x10], "mov [rdi+0x10], rax: `props`, whole"),
            (&[0x48, 0x89, 0x47, 0x20], "mov [rdi+0x20], rax: `code`, whole"),
            (&[0xC6, 0x47, 0x08, 0x01], "mov byte [rdi+8], 1: the class byte, no marker word"),
            (&[0x89, 0x47, 0x0C], "mov [rdi+0xc], eax: `elems_len`, no marker word"),
            (&[0x41, 0x89, 0x45, 0x00], "mov [r13], eax: the VM register file, never a cell"),
            (&[0xC6, 0x04, 0x07, 0x01], "mov byte [rdi+rax], 1: indexed, so elements or units"),
        ];
        for (store, what) in ok {
            let code = [store, &JMP[..]].concat();
            let at = store.len() + 1;
            assert!(x86(&code, &[r(at, PC32, "cloison_continue")]).is_empty(), "{what}");
        }
    }

    #[test]
    fn x86_partial_stores_of_marker_words_are_found() {
        let bad: &[(&[u8], &str)] = &[
            (&[0x89, 0x07], "mov [rdi], eax: half the shape"),
            (&[0x89, 0x47, 0x04], "mov [rdi+4], eax: the shape's high half"),
            (&[0x0F, 0x11, 0x47, 0x10], "movups [rdi+0x10], xmm0: `props` and `elems` at once"),
        ];
        for (store, what) in bad {
            let code = [store, &JMP[..]].concat();
            let at = store.len() + 1;
            let errors = x86(&code, &[r(at, PC32, "cloison_continue")]);
            assert!(errors.iter().any(|e| e.contains("loads once and follows")), "{what}: got {errors:?}");
        }
    }

    /// The families that fill a cell they just bump-allocated, and only
    /// those, may write those words in pieces.
    #[test]
    fn only_the_cell_filling_families_may_write_marker_words_in_pieces() {
        for n in ["create_object", "create_object_0", "create_object_8", "create_array", "create_array_n"] {
            assert!(partial_marker_words(n), "{n}");
            assert!(partial_marker_words(&format!("{n}__slow")), "{n}__slow");
        }
        for n in ["create_object_x", "create_arrays", "create", "array_pop_g0", "set_keyed_m", "exit"] {
            assert!(!partial_marker_words(n), "{n}");
        }
        // A `movups` of two marker words passes in the family, fails outside.
        let code = [&[0x0F, 0x11, 0x47, 0x10][..], &JMP].concat();
        let relocs = [r(5, PC32, "cloison_continue")];
        assert!(check("create_object_3", "x86_64", &code, &relocs).is_empty());
        fails(check("create_objectx", "x86_64", &code, &relocs), "loads once and follows");
    }

    #[test]
    fn arm64_whole_stores_of_marker_words_pass() {
        let ok: &[(u32, &str)] = &[
            (0xF900_0001, "str x1, [x0]: the shape, whole"),
            (0xF900_0801, "str x1, [x0, #16]: `props`, whole"),
            (0xF900_1001, "str x1, [x0, #32]: `code`, whole"),
            (0xA900_0400, "stp x0, x1, [x0]: two whole words, one store each"),
            (0x3900_2001, "strb w1, [x0, #8]: the class byte, no marker word"),
            (0xB900_0C01, "str w1, [x0, #12]: `elems_len`, no marker word"),
            (0xB900_02A1, "str w1, [x21]: the VM register file, never a cell"),
            (0xF822_6801, "str x1, [x0, x2]: indexed, so elements or units"),
        ];
        for &(store, what) in ok {
            assert!(arm64(&[store, B], &[r(4, JUMP26, "cloison_continue")]).is_empty(), "{what}");
        }
    }

    #[test]
    fn arm64_partial_stores_of_marker_words_are_found() {
        let bad: &[(u32, &str)] = &[
            (0xB900_0001, "str w1, [x0]: half the shape"),
            (0xB800_4001, "stur w1, [x0, #4]: the shape's high half"),
            (0x3D80_0400, "str q0, [x0, #16]: `props` and `elems` at once"),
            (0x2903_0400, "stp w0, w1, [x0, #24]: `elems` in two halves"),
        ];
        for &(store, what) in bad {
            let errors = arm64(&[store, B], &[r(4, JUMP26, "cloison_continue")]);
            assert!(errors.iter().any(|e| e.contains("loads once and follows")), "{what}: got {errors:?}");
        }
    }

    /// Which word a store writes is a displacement from a cell's address,
    /// and the register it uses need not hold that address: the analysis
    /// follows `add`, `sub` and `lea` of a constant to find out what it
    /// does hold, and has to forget a register wherever it can't.
    ///
    /// Every case here is one where believing a stale value would give
    /// the wrong word, or no check at all.
    #[test]
    fn arm64_what_a_stores_base_register_holds_is_followed() {
        const RET: u32 = 0xD65F_03C0;
        let run = |words: &[u32]| arm64(&[words, &[RET]].concat(), &[]);
        // `add x14, x12, #40` then `strh w16, [x14]`: a short string's
        // units, past the header, which `concat_short` walks this way.
        // Read as a displacement of 0 it would look like half the shape.
        assert!(run(&[0x9100_A18E, 0x7900_01D0]).is_empty());
        // `add x1, x0, #16` then `str w2, [x1]`: half of `props`, which a
        // displacement of 0 from `x1` hides and the offset finds.
        fails(run(&[0x9100_4001, 0xB900_0022]), "the word at 16");
        // `sub x1, x0, #8` then `str w2, [x1, #12]`: the shape's high
        // half, reached from after the cell.
        fails(run(&[0xD100_2001, 0xB900_0C22]), "the word at 0");
        // A load pair writes `Rt2` as well as `Rt`: after `ldp x5, x1,
        // [x2]`, `x1` is not `x0 + 8` any more, and the store is back to
        // a displacement of 0 from whatever it loaded.
        fails(run(&[0x9100_2001, 0xA940_0445, 0xB900_0023]), "the word at 0");
        // A post-indexed load adds to its base rather than replacing
        // it: after `add x1, x0, #8` and `ldr x5, [x1], #8`, `x1` is
        // `x0 + 16`, so the store writes `props` and not the shape.
        fails(run(&[0x9100_2001, 0xF840_8425, 0xB900_0023]), "the word at 16");
        // A store whose form this doesn't decode may be post-indexed too:
        // `st1 {v0.16b}, [x1], #16`, a vector-structure store. The base
        // is `x0 + 24` after it, so the store writes part of `elems` --
        // but by how much the form moved it is not decoded here, so
        // there is no displacement to say that with. Taking the base for
        // a fresh value instead reported the word at 0: loud here, and
        // only by luck, since the same store one word further along
        // would have been read at 8 and blessed. It gives no value, and
        // the store is counted in the pin.
        let words = [0x9100_2001, 0x4C9F_7020, 0xB900_0023];
        assert_eq!(arm64_judged("pin_struct_store", &words), (Vec::new(), 1));
        // A register whose tracked origin is `regs` (x21) must lose it
        // the moment something else is loaded into it, or every store
        // through it would be dropped as one to the register file.
        fails(run(&[0x9100_02A1, 0xA940_0445, 0xB900_0023]), "the word at 0");
        // Two paths disagreeing leave nothing to compare: a loop adding
        // to the pointer each time round, which is `concat_short` again.
        // `add x1, x0, #40; b.eq +8; add x1, x1, #2; strh w2, [x1]`.
        assert!(run(&[0x9100_A001, 0x5400_0040, 0x9100_0821, 0x7900_0022]).is_empty());
        // A whole aligned 64-bit store needs none of this: it writes
        // every word it touches whole wherever it points.
        assert!(run(&[0xF940_0001, 0xF900_0022]).is_empty());
    }

    /// The forms that write a register the low five bits don't name. Each
    /// of these believed a stale value until a review of 2026-12-10 found
    /// them; none is in a stencil today, which is why only a test holds
    /// them.
    #[test]
    fn arm64_the_forms_that_write_more_than_rt_are_known() {
        const RET: u32 = 0xD65F_03C0;
        let run = |words: &[u32]| arm64(&[words, &[RET]].concat(), &[]);
        // `ldxp x5, x1, [x2]` writes `Rt2`, so `x1` is no longer `x0 + 8`:
        // a store through it is at a displacement of 0 from what was
        // loaded, which is the shape's low half.
        fails(run(&[0x9100_2001, 0xC87F_0445, 0xB900_0023]), "the word at 0");
        // And it must not be read as `x0 + 40` either, which would clear
        // a store that really does write the shape.
        fails(run(&[0x9100_A001, 0xC87F_0445, 0xB900_0023]), "the word at 0");
        // `stxr w1, x2, [x3]` writes its status to `Rs`, here `x1`.
        fails(run(&[0x9100_A001, 0xC801_7C62, 0xB900_0023]), "the word at 0");
        // A single `ldxr x1, [x2]` writes only `Rt`, and that is `x1` too.
        fails(run(&[0x9100_A001, 0xC85F_7C41, 0xB900_0023]), "the word at 0");
    }

    /// The same, on x86-64, where `lea` is how a stencil holds an offset
    /// into a cell.
    #[test]
    fn x86_what_a_stores_base_register_holds_is_followed() {
        let run = |code: &[u8]| {
            let whole = [code, &JMP[..]].concat();
            x86(&whole, &[r(code.len() + 1, PC32, "cloison_continue")])
        };
        // `lea rbx, [rdi+16]` then `mov [rbx], eax`: half of `props`, not
        // of the shape, which is what the displacement alone would say.
        fails(run(&[0x48, 0x8D, 0x5F, 0x10, 0x89, 0x03]), "the word at 16");
        // `lea rbx, [rdi+4]` then `mov [rbx], rax`: eight bytes across
        // the shape and the word after it, which "64-bit and aligned"
        // would wave through if the 4 were not known.
        fails(run(&[0x48, 0x8D, 0x5F, 0x04, 0x48, 0x89, 0x03]), "the word at 0");
        // `lea rbx, [rdi+40]` then `mov [rbx], ax`: past the header, as
        // a short string's units are.
        assert!(run(&[0x48, 0x8D, 0x5F, 0x28, 0x66, 0x89, 0x03]).is_empty());
        // A call may write any caller-saved register: `lea rbx, [rdi+40]`
        // is not what `rcx` holds after one.
        fails(run(&[0x48, 0x8D, 0x4F, 0x28, 0xE8, 0, 0, 0, 0, 0x66, 0x89, 0x01]), "the word at 0");
    }

    /// The copier patches a relocated branch's field to leave the
    /// stencil, so where it points in the code is not an edge. Following
    /// it let two paths meet at an instruction neither reaches, and a
    /// base they disagree on is one the analysis gives up on -- which
    /// reads a later store at its own displacement. Found by a review of
    /// 2026-12-10.
    #[test]
    fn x86_a_relocated_branch_is_not_an_edge() {
        // `lea rbx, [rdi+8]`, `jne L`, `lea rbx, [rdi+40]`,
        // `jmp cloison_continue`, `L: mov [rbx+8], ax`, and the tail
        // jump. The `jmp`'s `rel32` is 0, which reads as a jump to `L`:
        // taken for an edge, `rbx` is `rdi+8` on one path and `rdi+40`
        // on the other, and the store goes unjudged. It writes two bytes
        // at 16, inside `props`.
        let code = [
            0x48, 0x8D, 0x5F, 0x08, 0x0F, 0x85, 0x09, 0x00, 0x00, 0x00, 0x48, 0x8D, 0x5F, 0x28, 0xE9, 0x00, 0x00, 0x00,
            0x00, 0x66, 0x89, 0x43, 0x08, 0xE9, 0x00, 0x00, 0x00, 0x00,
        ];
        let relocs = [r(15, PC32, "cloison_continue"), r(24, PC32, "cloison_continue")];
        fails(x86(&code, &relocs), "the word at 16");
    }

    /// A conditional or floating-point compare writes only the flags,
    /// and the low five bits of its encoding are not a register field:
    /// `ccmp` holds its `nzcv` operand there and `fcmp` an opcode. The
    /// same shape of bug as the branches had. Found by a review of
    /// 2026-12-10.
    #[test]
    fn arm64_a_compare_keeps_what_the_registers_hold() {
        const RET: u32 = 0xD65F_03C0;
        let run = |words: &[u32]| arm64(&[words, &[RET]].concat(), &[]);
        // `add x4, x0, #8`, `ccmp x1, x2, #4, ne`, `strh w3, [x4, #8]`:
        // the `nzcv` of 4 reads as `x4`, the register the store walks.
        fails(run(&[0x9100_2004, 0xFA42_1024, 0x7900_1083]), "the word at 16");
        // `add x0, x1, #16`, `fcmp d0, d1`, `stur w2, [x0, #-16]`: the
        // compare's opcode field is zero, which reads as `x0`.
        fails(run(&[0x9100_4020, 0x1E61_2000, 0xB81F_0002]), "the word at 0");
    }

    /// Bit 22 is `L` for a pair but only the low bit of `opc` for a
    /// single register, where a sign-extending load has `opc` 10: read
    /// as a store, it left the register it loads carrying what had been
    /// tracked in it, and a later store through it was judged at a stale
    /// displacement. Found by a review of 2026-12-10.
    #[test]
    fn arm64_a_sign_extending_load_writes_its_register() {
        const RET: u32 = 0xD65F_03C0;
        let run = |words: &[u32]| arm64(&[words, &[RET]].concat(), &[]);
        // `add x1, x0, #8`, `ldrsw x1, [x2]`, `strh w3, [x1, #8]`: the
        // load replaces `x1`, so the store is at 8 from whatever it
        // loaded and not at 16 from `x0`.
        assert!(run(&[0x9100_2001, 0xB980_0041, 0x7900_1023]).is_empty());
        // A plain `ldr x1, [x2]` has always been read as a load, and
        // means the same thing here.
        assert!(run(&[0x9100_2001, 0xF940_0041, 0x7900_1023]).is_empty());
    }

    /// A compare-and-swap puts what it read in `Rs` and only reads `Rt`,
    /// whichever of its ordering bits are set. Taking bit 22 for `L`
    /// made the acquiring forms look like loads of `Rt`, leaving `Rs`
    /// carrying what had been tracked in it. Found by a review of
    /// 2026-12-10.
    #[test]
    fn arm64_a_compare_and_swap_writes_the_register_it_reads_into() {
        const RET: u32 = 0xD65F_03C0;
        let run = |words: &[u32]| arm64(&[words, &[RET]].concat(), &[]);
        // `add x1, x0, #8`, `casal x1, x3, [x2]`, `strh w3, [x1, #8]`:
        // `x1` holds what the swap read, not `x0 + 8`.
        assert!(run(&[0x9100_2001, 0xC8E1_FC43, 0x7900_1023]).is_empty());
        // `cas x1, x3, [x2]`, the form without the ordering bits, was
        // already right and stays so.
        assert!(run(&[0x9100_2001, 0xC8A1_7C43, 0x7900_1023]).is_empty());
    }

    /// The low five bits of an instruction outside the two
    /// data-processing groups and the loads and stores are not `Rd`. An
    /// FP/SIMD write was taken for a write of the X register of the same
    /// number, which forgot a pointer the stencil had walked; a
    /// forgotten register stands for itself at displacement 0, so the
    /// store was judged at the displacement it carries. Found by a
    /// review of 2026-12-11.
    #[test]
    fn arm64_a_floating_point_write_is_not_a_general_one() {
        const RET: u32 = 0xD65F_03C0;
        let run = |words: &[u32]| arm64(&[words, &[RET]].concat(), &[]);
        // `add x0, x1, #40`, the instruction, `str w2, [x0]`: the store
        // is past the header, which only holds while `x0` is known to be
        // `x1 + 40`. Read as `x0` standing for itself the displacement
        // is 0, the shape word, and the check reports a store that isn't
        // one.
        for insn in [
            0x1E62_2820, // fadd d0, d1, d2
            0x1E61_1400, // fccmp d0, d1, #0, ne
            0x9E67_0060, // fmov d0, x3
            0x1E62_0060, // scvtf d0, w3
            0x9E66_0000, // fmov x0, d0, which does write `x0`
            0xD503_201F, // nop, in the system group
        ] {
            assert!(run(&[0x9100_A020, insn, 0xB900_0002]).is_empty(), "{insn:#010x}");
        }
        // A vector load's `Rt` is an FP register, so `ldr d0, [x2]`
        // leaves `x0` alone and the walk is still known: four bytes at
        // the shape word.
        fails(run(&[0x9100_4020, 0xFD40_0040, 0xB81F_0002]), "the word at 0");
        // `ldr x0, [x2]`, whose `Rt` is the X register, does replace it.
        assert!(run(&[0x9100_4020, 0xF940_0040, 0xB81F_0002]).is_empty());
    }

    /// A call through a register clobbers what a callee may write just as
    /// one to a symbol does. Only the `rx_` stencils call that way.
    /// Found by a review of 2026-12-11.
    #[test]
    fn x86_an_indirect_call_clobbers_the_caller_saved() {
        let run = |code: &[u8]| {
            let whole = [code, &JMP[..]].concat();
            check("rx_t", "x86_64", &whole, &[r(code.len() + 1, PC32, "cloison_continue")])
        };
        // `lea rcx, [rdi+40]`, `call rax`, `mov [rcx], ax`: `rcx` is
        // caller-saved, so after the call it is not `rdi + 40` and the
        // store is at the shape word for all this knows.
        fails(run(&[0x48, 0x8D, 0x4F, 0x28, 0xFF, 0xD0, 0x66, 0x89, 0x01]), "the word at 0");
        // Without the call the walk stands, and the store is past the
        // header.
        assert!(run(&[0x48, 0x8D, 0x4F, 0x28, 0x66, 0x89, 0x01]).is_empty());
    }

    /// A register the stencil computes from another register by
    /// something this doesn't follow -- `add x1, x0, x2`, an `orr`, a
    /// 32-bit form -- may hold a pointer into the middle of a cell. Read
    /// as standing for itself, a narrow store through it was judged at
    /// the displacement the store carries while the real one is that
    /// plus however far the register was walked, which blesses a store
    /// that writes part of a marker word. It gives no value instead, so
    /// the store is one the check declines to judge and counts in the
    /// pin. A value *loaded* from a cell is not this case: it is a
    /// `Value`, a cell's own address or no pointer at all, and judging
    /// stores through it is what the check is for. Found by a review of
    /// 2026-12-14.
    #[test]
    fn arm64_a_register_derived_base_is_not_judged() {
        // `add x1, x0, x2` then `str w3, [x1, #8]`: where x2 is 8 the
        // store writes four bytes at 16, inside `props`. The register
        // operand is not a constant, so there is no displacement to
        // judge the store at.
        assert_eq!(arm64_judged("pin_add_reg", &[0x8B02_0001, 0xB900_0823]), (Vec::new(), 1));
        // `adds x1, x0, #8` sets the flags and is not the `add` form
        // this follows, so it is a value of its own.
        assert_eq!(arm64_judged("pin_adds", &[0xB100_2001, 0xB900_0823]), (Vec::new(), 1));
        // `orr x1, x0, x2` likewise -- and it is not the `orr` that
        // encodes `mov x1, x2`, whose source this carries.
        assert_eq!(arm64_judged("pin_orr", &[0xAA02_0001, 0xB900_0823]), (Vec::new(), 1));
        // A 32-bit `add` zeroes the upper half, so what it holds is not
        // the base plus a constant.
        assert_eq!(arm64_judged("pin_add32", &[0x1100_2001, 0xB900_0823]), (Vec::new(), 1));
        // But a load gives a fresh value, which stands for itself: `ldr
        // x1, [x0, #24]` then `str w3, [x1, #16]` is judged, and at 16 it
        // is `props` of the cell the elements pointer names.
        let (errors, n) = arm64_judged("pin_load", &[0xF940_0C01, 0xB900_1023]);
        fails(errors, "the word at 16");
        assert_eq!(n, 0);
    }

    /// The advanced-SIMD load/store structure forms post-index their base
    /// where bit 23 is set. A *load* of that group reaches neither the
    /// pre/post-index test, which knows the single-and-pair groups only,
    /// nor the arm that gives up on a store this cannot decode, so the
    /// base kept the value tracked in it and a later store through it was
    /// judged at a stale displacement. The one write this decoder missed
    /// outright rather than claiming one too many. Found by a review of
    /// 2026-12-14.
    #[test]
    fn arm64_a_structure_load_writes_back_its_base() {
        // `add x1, x0, #8`, `ld1 {v0.2d}, [x1], #16`, `str w3, [x1]`: the
        // base is `x0 + 24` by then, so the store writes four bytes of
        // `elems`. Read as `x0 + 8` it looks like the class word.
        let words = [0x9100_2001, 0x4CDF_7C20, 0xB900_0023];
        assert_eq!(arm64_judged("pin_ld1_imm", &words), (Vec::new(), 1));
        // The same with a register post-index, `[x1], x2`, whose delta
        // is not even an immediate.
        let words = [0x9100_2001, 0x4CC2_7C20, 0xB900_0023];
        assert_eq!(arm64_judged("pin_ld1_reg", &words), (Vec::new(), 1));
        // A store of the same shape, which the store arm gives up on.
        let words = [0x9100_2001, 0x4C9F_7C20, 0xB900_0023];
        assert_eq!(arm64_judged("pin_st1", &words), (Vec::new(), 1));
    }

    /// A stencil spills the interior pointers it walks to on the native
    /// stack and reloads them, so a value off the stack pointer is not a
    /// fresh one: read as standing for itself it loses however far the
    /// pointer had been walked. Found by a review of 2026-12-14.
    #[test]
    fn x86_a_value_reloaded_from_the_stack_is_not_fresh() {
        let run = |name: &str, code: &[u8]| {
            let whole = [code, &JMP[..]].concat();
            judged(name, "x86_64", &whole, &[r(code.len() + 1, PC32, "cloison_continue")])
        };
        // `lea rax, [rdi+8]`, spill it, reload it, `mov [rax+8], edx`:
        // the real word is 16, inside `props`. The spill and the reload
        // are through `rsp`, which this does not follow, so the store is
        // one it declines to judge rather than one it reads at 8.
        let code =
            [0x48, 0x8D, 0x47, 0x08, 0x48, 0x89, 0x44, 0x24, 0xF8, 0x48, 0x8B, 0x44, 0x24, 0xF8, 0x89, 0x50, 0x08];
        assert_eq!(run("pin_reload", &code), (Vec::new(), 1));
        // A load through anything else is a `Value` out of a cell or the
        // register file, which stands for itself: `mov rax, [r13]` then
        // `mov [rax+16], edx` is judged, and 16 is `props`.
        let (errors, n) = run("pin_load_r13", &[0x49, 0x8B, 0x45, 0x00, 0x89, 0x50, 0x10]);
        fails(errors, "the word at 16");
        assert_eq!(n, 0);
    }

    /// Register 31 is the stack pointer to this analysis, and nothing in
    /// the groups whose low five bits are not `Rd` writes it: there they
    /// name `v31` or `xzr`, or belong to an encoding. Marking it unknown
    /// lost the stack as an origin, so a pointer derived from it after a
    /// `nop` was counted as a store the check declined to judge instead
    /// of skipped as stack-relative -- loud, through the pin, but for
    /// the wrong reason. Found by a review of 2026-12-11.
    #[test]
    fn arm64_the_stack_pointer_survives_an_undecoded_instruction() {
        const RET: u32 = 0xD65F_03C0;
        // `add x1, sp, #16` then `str w2, [x1]`: a stack store, which
        // this skips, so nothing is counted as unjudged.
        let unjudged = |name: &str, words: &[u32]| {
            let (errors, n) = arm64_judged(name, words);
            assert!(errors.is_empty(), "{errors:?}");
            n
        };
        assert_eq!(unjudged("pin_sp", &[0x9100_43E1, 0xB900_0022]), 0);
        // The same behind a `nop` (`hint #0`, whose low five bits are
        // 31) and behind `fadd d31, d1, d2`.
        assert_eq!(unjudged("pin_sp_nop", &[0xD503_201F, 0x9100_43E1, 0xB900_0022]), 0);
        assert_eq!(unjudged("pin_sp_fadd", &[0x1E62_283F, 0x9100_43E1, 0xB900_0022]), 0);
        // A write this can't vouch for to any other register still
        // leaves no value: `fadd d1, …` then a store through `x1`.
        assert_eq!(unjudged("pin_sp_other", &[0x9100_43E1, 0x1E62_2821, 0xB900_0022]), 1);
    }

    /// A register-to-register move carries the offset its source holds.
    /// A register allocator can introduce one without changing what a
    /// stencil means, so a copy that lost the offset would hide the word
    /// a later store really writes. Found by a review of 2026-12-10.
    #[test]
    fn x86_a_register_copy_carries_what_it_copies() {
        let run = |code: &[u8]| {
            let whole = [code, &JMP[..]].concat();
            x86(&whole, &[r(code.len() + 1, PC32, "cloison_continue")])
        };
        // `lea rax, [rdi+8]` then `mov dword [rax+8], edx`: four bytes at
        // 16, inside `props`, which the two displacements together say.
        fails(run(&[0x48, 0x8D, 0x47, 0x08, 0x89, 0x50, 0x08]), "the word at 16");
        // The same store with `mov rcx, rax` in between: the copy must
        // not turn the 8 it carries into a fresh value read at 8.
        fails(run(&[0x48, 0x8D, 0x47, 0x08, 0x48, 0x89, 0xC1, 0x89, 0x51, 0x08]), "the word at 16");
        // And the copy must not invent an offset either: the same store
        // through a copy of an untracked pointer is past the header.
        assert!(run(&[0x48, 0x89, 0xF9, 0x66, 0x89, 0x51, 0x28]).is_empty());
    }

    /// A pre- or post-indexed access leaves `base + imm` in the base
    /// register. Forgetting that made the base stand for itself at 0, so
    /// a store through it was judged at its own displacement rather than
    /// the one it really writes. Found by a review of 2026-12-10.
    #[test]
    fn arm64_a_writeback_keeps_the_offset_it_adds() {
        const RET: u32 = 0xD65F_03C0;
        let run = |words: &[u32]| arm64(&[words, &[RET]].concat(), &[]);
        // `ldr x7, [x0], #8` then `str w2, [x0, #8]`: four bytes at 16,
        // inside `props`, where the store's own displacement says 8.
        fails(run(&[0xF840_8407, 0xB900_0802]), "the word at 16");
        // Pre-indexed, where the access itself already used the offset:
        // `ldr x7, [x0, #8]!` then `str w2, [x0, #8]` is the same word.
        fails(run(&[0xF840_8C07, 0xB900_0802]), "the word at 16");
        // `stp x1, x2, [x0], #16`, whose `imm7` is scaled by eight, then
        // `str w2, [x0, #8]`: four bytes at 24, the elements pointer.
        fails(run(&[0xA881_0801, 0xB900_0802]), "the word at 24");
        // The writeback must not invent an offset: without it the same
        // store is at 8, between the words the marker follows.
        assert!(run(&[0xF940_0407, 0xB900_0802]).is_empty());
    }

    /// `mov xD, xS` is `orr xD, xzr, xS`, which the decoder took for a
    /// fresh value in `xD`. The reviewer of 2026-12-10 reported the copy
    /// for x86-64; arm64 had it too.
    #[test]
    fn arm64_a_register_move_carries_what_it_moves() {
        const RET: u32 = 0xD65F_03C0;
        let run = |words: &[u32]| arm64(&[words, &[RET]].concat(), &[]);
        // `add x3, x0, #8`, `mov x4, x3`, `str w2, [x4, #8]`: 16, inside
        // `props`.
        fails(run(&[0x9100_2003, 0xAA03_03E4, 0xB900_0882]), "the word at 16");
        // `mov x4, xzr` is a zero, not a copy of a pointer: the store
        // through it must not be read as `x3 + 8`.
        assert!(run(&[0x9100_2003, 0xAA1F_03E4, 0xB900_0882]).is_empty());
    }

    /// A branch writes no register, but the low five bits of its encoding
    /// are not a register field, so reading them as a destination lost
    /// what the register held and left every store through a walked
    /// pointer past the branch uncounted rather than checked. Found by a
    /// review of 2026-12-10.
    #[test]
    fn arm64_a_branch_keeps_what_the_registers_hold() {
        const RET: u32 = 0xD65F_03C0;
        let run = |words: &[u32]| arm64(&[words, &[RET]].concat(), &[]);
        // `add x0, x1, #16` then `stur w2, [x0, #-16]`: four bytes at
        // `x1 + 0`, the shape word, which is reported.
        fails(run(&[0x9100_4020, 0xB81F_0002]), "the word at 0");
        // The same with a `b.eq` over the store between them. Its low
        // five bits hold the condition, and `eq` is 0, which read as a
        // register is `x0` -- the very register the store walks.
        fails(run(&[0x9100_4020, 0x5400_0040, 0xB81F_0002]), "the word at 0");
        // And with `cbz x3`, whose low five bits are the register it
        // reads, not one it writes.
        fails(run(&[0x9100_4023, 0xB400_0043, 0xB81F_0062]), "the word at 0");
    }

    /// On x86-64 a small constant is added with an `imm8`, so following
    /// only the `imm32` form left the common case unfollowed -- found by
    /// a review of 2026-12-10.
    #[test]
    fn x86_every_immediate_form_of_add_is_followed() {
        let run = |code: &[u8]| {
            let whole = [code, &JMP[..]].concat();
            x86(&whole, &[r(code.len() + 1, PC32, "cloison_continue")])
        };
        // `add rdi, 8` as `imm8`, then `mov [rdi+8], eax`: the low half of
        // `props`, which reading the displacement alone puts at 8.
        fails(run(&[0x48, 0x83, 0xC7, 0x08, 0x89, 0x47, 0x08]), "the word at 16");
        // The same with an `imm32`.
        fails(run(&[0x48, 0x81, 0xC7, 0x08, 0, 0, 0, 0x89, 0x47, 0x08]), "the word at 16");
        // `add rdi, 40` then `mov [rdi], eax`: past the header.
        assert!(run(&[0x48, 0x83, 0xC7, 0x28, 0x89, 0x07]).is_empty());
        // A 32-bit `add` zeroes the register's upper half, so what it
        // holds is not the base plus a constant and must not be
        // followed. Nor is it a fresh value stacked at 0: it is computed
        // from a register, and what it points into is not known, so the
        // store is one the check declines to judge. Were the 40 followed
        // the store would be past the header and judged, counting
        // nothing.
        let whole = [&[0x83, 0xC7, 0x28, 0x89, 0x07][..], &JMP].concat();
        let pin = judged("pin_add32_x86", "x86_64", &whole, &[r(6, PC32, "cloison_continue")]);
        assert_eq!(pin, (Vec::new(), 1));
    }

    /// A 64-bit immediate is read as wide as its hole symbol declares.
    /// arm64 reads one in three `movk`s (48 bits, an address) or four, and
    /// which the code took is in the relocations.
    #[test]
    fn arm64_immediates_are_read_as_wide_as_declared() {
        // `movz x0, #0; movk x0, #0, lsl 16; movk x0, #0, lsl 32; movk x0,
        // #0, lsl 48` then `b`: the four parts of a 64-bit immediate.
        const PARTS: [u32; 4] = [0xD280_0000, 0xF2A0_0000, 0xF2C0_0000, 0xF2E0_0000];
        const G0: u32 = 264;
        const G1: u32 = 266;
        const G2: u32 = 268;
        const G3: u32 = 269;
        let read = |sym: &str, parts: usize| {
            let code: Vec<u32> = PARTS[..parts].iter().copied().chain([B]).collect();
            let mut relocs: Vec<Reloc> = [G0, G1, G2, G3][..parts]
                .iter()
                .enumerate()
                .map(|(k, &t)| Reloc { offset: 4 * k, r_type: t, symbol: sym })
                .collect();
            relocs.push(Reloc { offset: 4 * parts, r_type: JUMP26, symbol: "cloison_continue" });
            let bytes: Vec<u8> = code.iter().flat_map(|w| w.to_le_bytes()).collect();
            check("t", "aarch64", &bytes, &relocs)
        };
        // Each width read in as many parts as it declares.
        assert!(read("cloison_hole_imm64_u32", 2).is_empty());
        assert!(read("cloison_hole_imm64", 3).is_empty());
        assert!(read("cloison_hole_imm64b", 3).is_empty());
        assert!(read("cloison_hole_imm64_full", 4).is_empty());
        assert!(read("cloison_hole_imm64b_full", 4).is_empty());
        // A full word cut to 48 bits: the bug of 2026-12-05.
        fails(read("cloison_hole_imm64_full", 3), "cuts to 48");
        fails(read("cloison_hole_imm64b_full", 3), "cuts to 48");
        // The same bug one width down, which the branch's first version of
        // this check could not see: the 32-bit reader shared the 48-bit
        // reader's symbol, so a value between the two was truncated with
        // nothing to compare the read against.
        fails(read("cloison_hole_imm64", 2), "cuts to 32");
        fails(read("cloison_hole_imm64_full", 2), "cuts to 32");
        // More parts than the declaration: the JIT asserts the value fits
        // the declared width, so the extra part would be dead and the
        // declaration wrong.
        fails(read("cloison_hole_imm64", 4), "at most 48 bits");
        fails(read("cloison_hole_imm64_u32", 3), "at most 32 bits");
    }

    /// The parts of one read must land in one register: the relocation
    /// says which 16 bits a part carries, not where it goes, so a final
    /// `movk` into another register would leave the value short while
    /// the parts still counted to the width declared. Found by a review
    /// of 2026-12-10.
    #[test]
    fn arm64_the_parts_of_one_read_land_in_one_register() {
        const FULL: &str = "cloison_hole_imm64";
        // `movz x0, #0`, `movk x0, #0, lsl 16`, `movk x0, #0, lsl 32`:
        // the whole 48 bits of an address, into one register.
        let whole = [0xD280_0000u32, 0xF2A0_0000, 0xF2C0_0000];
        let run = |words: [u32; 3]| {
            let relocs = [r(0, 264, FULL), r(4, 266, FULL), r(8, 268, FULL), r(12, JUMP26, "cloison_continue")];
            arm64(&[&words[..], &[B]].concat(), &relocs)
        };
        assert!(run(whole).is_empty());
        // The same relocations with only the last instruction's
        // destination changed, to `x1`: `x0` is left without its top 16
        // bits, and a 48-bit value still fits what the symbol declares.
        let split = [whole[0], whole[1], whole[2] | 1];
        fails(run(split), "into one register");
    }

    /// Each place a stencil materializes a hole is judged on its own. The
    /// highest part taken anywhere in the stencil would let a whole read
    /// at one site cover a short one at another, and would accept a
    /// sequence with a part missing from the middle; the JIT's assertion
    /// catches neither, since the value fits the width declared. Found by
    /// a review of 2026-12-10.
    #[test]
    fn arm64_every_read_of_an_immediate_is_judged_alone() {
        const PARTS: [u32; 4] = [0xD280_0000, 0xF2A0_0000, 0xF2C0_0000, 0xF2E0_0000];
        const G: [u32; 4] = [264, 266, 268, 269];
        const FULL: &str = "cloison_hole_imm64_full";
        // The parts of each site in turn, laid out one after the other.
        let read = |sites: &[&[usize]]| {
            let mut words: Vec<u32> = Vec::new();
            let mut relocs: Vec<Reloc> = Vec::new();
            for parts in sites {
                for &part in *parts {
                    relocs.push(r(4 * words.len(), G[part], FULL));
                    words.push(PARTS[part]);
                }
            }
            relocs.push(r(4 * words.len(), JUMP26, "cloison_continue"));
            words.push(B);
            let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
            check("t", "aarch64", &bytes, &relocs)
        };
        // One whole 64-bit read passes.
        assert!(read(&[&[0, 1, 2, 3]]).is_empty());
        // A whole read, then a second read of the same hole stopping at
        // 48 bits: the first must not cover the second.
        fails(read(&[&[0, 1, 2, 3], &[0, 1, 2]]), "cuts to 48");
        // And the other way round, the short read first.
        fails(read(&[&[0, 1, 2], &[0, 1, 2, 3]]), "cuts to 48");
        // One sequence whose second part is missing: it reaches the
        // fourth part, so the highest-part rule saw 64 bits, but bits 16
        // to 31 of the value are left behind.
        fails(read(&[&[0, 2, 3]]), FULL);
    }

    /// One value goes into every width's hole of its own name, so no
    /// stencil may read it at two widths. Checked on both targets.
    #[test]
    fn reading_one_immediate_at_two_widths_is_found() {
        for arch in ["x86_64", "aarch64"] {
            let (code, at): (Vec<u8>, usize) = if arch == "x86_64" {
                // `movabs rax, imm64` twice, then `jmp`.
                let movabs = [0x48, 0xB8, 0, 0, 0, 0, 0, 0, 0, 0];
                ([&movabs[..], &movabs, &JMP].concat(), 21)
            } else {
                let words: Vec<u32> = vec![0xD280_0000, 0xD280_0000, B];
                (words.iter().flat_map(|w| w.to_le_bytes()).collect(), 8)
            };
            let (t, cont) = if arch == "x86_64" { (1, PC32) } else { (264, JUMP26) };
            let relocs = [
                r(if arch == "x86_64" { 2 } else { 0 }, t, "cloison_hole_imm64"),
                r(if arch == "x86_64" { 12 } else { 4 }, t, "cloison_hole_imm64_full"),
                r(at, cont, "cloison_continue"),
            ];
            fails(check("t", arch, &code, &relocs), "the first cuts it to 48 bits");
        }
    }
}
