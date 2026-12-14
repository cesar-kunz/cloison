#!/usr/bin/env python3
"""Diff the stencil verifier's arm64 decoder against a real disassembler.

`build/verify.rs`'s `arm64::reg_effects` reads an instruction's
destination registers out of a hand-rolled A64 decoder, and the whole
marker-word analysis rests on it. It answers in three parts, and the
parts are not equally dangerous: a register given a *fresh* value (one
loaded from a cell, a constant, a callee's return) stands for itself at
displacement 0, which is the premise the check rests on, while one
computed from another register, or one the decoder cannot vouch for,
holds no value at all and a store through it is simply not judged. Six
reviews each found another encoding whose low five bits are not `Rd`,
or another write the decoder missed.

This asks llvm-mc instead, for every instruction of every stencil, and
reports three things:

  missed   a GP register the instruction writes that the decoder records
           nowhere -- the register keeps a stale value, and a store
           through it is judged against that. Unsound.
  extra    a GP register the decoder calls a fresh value and the
           disassembly does not write at all -- so the register still
           holds what the stencil walked it to, while a store through it
           is read as a displacement from a cell's own address. Unsound.
  unvouched  a register the decoder records as computed from another, or
           as a write it cannot vouch for, where the disassembly writes
           none. No value where one was there to be had: safe, and this
           is the precision that costs.

Run from the repository root:

    CLOISON_DECODER_DUMP=$PWD/claims.tsv \\
        cargo build --release --target aarch64-unknown-linux-musl
    python3 -I scripts/arm64-decoder-audit.py claims.tsv

Needs llvm-mc (Ubuntu's llvm package, or a toolchain's). Exits non-zero
if anything lands in `missed` or `extra`.
"""

import re
import subprocess
import sys
from collections import Counter

MATTR = "+lse,+neon,+fp-armv8,+v8.4a"

# Mnemonics whose first operand is not a destination.
NO_DEST = set(
    """b bl br blr ret eret drps cbz cbnz tbz tbnz
    cmp cmn tst ccmp ccmn fcmp fcmpe fccmp fccmpe
    str strb strh stur sturb sturh sttr sttrb sttrh stp stnp stlr stlrb stlrh stllr
    st1 st2 st3 st4 stzg stg st2g stz2g prfm prfum
    msr hint nop dmb dsb isb brk hlt svc hvc smc sev sevl wfe wfi yield
    esb psb csdb bti dc ic at tlbi sys xpaclri smstart smstop
    paciasp pacibsp autiasp autibsp pacia pacib autia autib""".split()
)
STXR = {"stxr", "stlxr", "stxrb", "stlxrb", "stxrh", "stlxrh", "stxp", "stlxp"}
LDPAIR = {"ldp", "ldnp", "ldxp", "ldaxp", "ldpsw"}
ATOMIC_RT = re.compile(r"^(swp|ldadd|ldclr|ldeor|ldset|ldsmax|ldsmin|ldumax|ldumin)(a|l|al)?(b|h)?$")
ATOMIC_NO_RT = re.compile(r"^(stadd|stclr|steor|stset|stsmax|stsmin|stumax|stumin)(l)?(b|h)?$")
CAS = re.compile(r"^cas(p)?(a|l|al)?(b|h)?$")
# The registers a callee may write, which `bl`'s disassembly doesn't show.
CALLER_SAVED = set(range(0, 19)) | {30}


def gp(tok):
    """The general-purpose register a token names, or None."""
    tok = tok.strip()
    if tok in ("xzr", "wzr", "sp", "wsp"):
        return 31
    m = re.fullmatch(r"[xw](\d+)", tok)
    return int(m.group(1)) if m else None


def operands(rest):
    """Split an operand list on commas outside brackets and braces."""
    out, depth, cur = [], 0, ""
    for c in rest:
        if c in "[{":
            depth += 1
        if c in "]}":
            depth -= 1
        if c == "," and depth == 0:
            out.append(cur)
            cur = ""
        else:
            cur += c
    if cur.strip():
        out.append(cur)
    return [o.strip() for o in out]


def writes(line):
    """The GP registers a disassembled instruction writes."""
    parts = line.strip().split(None, 1)
    mn, rest = parts[0], (parts[1] if len(parts) > 1 else "")
    ops = operands(rest)
    w = set()
    # A pre- or post-indexed access writes its base. The post-index may
    # be a register rather than an immediate (`ld1 {v0.2d}, [x1], x2`),
    # which this missed exactly as the decoder did -- a classifier blind
    # in the same direction as what it checks proves nothing.
    if "]!" in rest or re.search(r"\],\s*(#|[xw]\d)", rest):
        mem = re.search(r"\[([^\]]*)\]", rest)
        if mem and (b := gp(mem.group(1).split(",")[0])) is not None:
            w.add(b)
    first = gp(ops[0]) if ops else None
    if re.fullmatch(r"b\.\w+", mn):
        return w
    if mn in ("bl", "blr"):
        return w | CALLER_SAVED
    if mn in ("cmp", "cmn", "tst"):
        # Aliases of forms whose destination is `xzr`.
        return w | {31}
    if CAS.match(mn):
        if first is not None:
            w.add(first)
            if mn.startswith("casp"):
                w.add((first + 1) % 32)
        return w
    if ATOMIC_RT.match(mn):
        if len(ops) > 1 and (r := gp(ops[1])) is not None:
            w.add(r)
        return w
    if ATOMIC_NO_RT.match(mn) or mn in NO_DEST:
        return w
    if mn in STXR or mn == "mrs":
        if first is not None:
            w.add(first)
        return w
    if mn in LDPAIR:
        for o in ops[:2]:
            if (r := gp(o)) is not None:
                w.add(r)
        return w
    # Everything else writes its first operand, when that is a GP
    # register; an FP or vector one says nothing about the X register of
    # the same number.
    if first is not None:
        w.add(first)
    return w


def main():
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    claim, seen = {}, Counter()
    for line in open(sys.argv[1]):
        _, _, word, ws, dv, un, off = line.rstrip("\n").split("\t")
        rec = (
            frozenset(int(x) for x in ws.split(",") if x),
            frozenset(int(x) for x in dv.split(",") if x),
            frozenset(int(x) for x in un.split(",") if x),
            frozenset({int(off.split(":")[0])} if off else ()),
        )
        if word in claim and claim[word] != rec:
            sys.exit(f"{word}: the decoder answered it two ways")
        claim[word] = rec
        seen[word] += 1
    if not claim:
        sys.exit("no instructions in the dump: was CLOISON_DECODER_DUMP set for an aarch64 build?")

    words = sorted(claim)
    hexed = "".join(",".join(f"0x{b:02x}" for b in reversed(bytes.fromhex(w))) + "\n" for w in words)
    try:
        out = subprocess.run(
            ["llvm-mc", "--disassemble", "--triple=aarch64", f"-mattr={MATTR}"],
            input=hexed, capture_output=True, text=True, check=True,
        ).stdout
    except FileNotFoundError:
        sys.exit("llvm-mc not found: install LLVM, or add a toolchain's bin to PATH")
    dis = [l for l in out.splitlines() if l.strip() and not l.strip().startswith(".text")]
    if len(dis) != len(words):
        sys.exit(f"llvm-mc returned {len(dis)} instructions for {len(words)} words")

    missed, extra, unvouched = Counter(), Counter(), Counter()
    for word, line in zip(words, dis):
        ws, dv, un, dst = claim[word]
        claimed = set(ws) | set(dv) | set(un) | set(dst)
        want = writes(line)
        mn = line.strip().split()[0]
        for r in want - claimed:
            missed[(mn, r, word)] += seen[word]
        for r in claimed - want:
            # Only a claim of a fresh value can be wrong in a way that
            # matters: the other two answers give no value, so a store
            # through the register goes unjudged either way.
            (extra if r in ws else unvouched)[(mn, r, word)] += seen[word]

    total = sum(seen.values())
    print(f"{total} instructions, {len(words)} distinct encodings")
    bad = 0
    for title, rows in (("missed a write", missed), ("a fresh value that is not", extra), ("unvouched for", unvouched)):
        n = sum(rows.values())
        print(f"\n{title}: {n} instructions, {len(rows)} encodings")
        for (mn, r, word), c in rows.most_common(10):
            print(f"  {c:7}  {mn:12} x{r:<3} {word}")
        if title != "unvouched for":
            bad += n
    if bad:
        print(f"\n{bad} instructions the decoder reads differently from llvm-mc")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
