#!/bin/bash
# The GC hazard analysis (tools/gc-hazards): a cell held in a Rust local
# across a call that may collect, rooted nowhere else. Rust frames' native
# words no longer mark (docs/gc.md), so each is a use after free waiting
# for its collection. Checks the hazards found against the reviewed ones
# (tools/gc-hazards/baseline.txt): a new one fails; one gone is to be
# dropped from it.
#   scripts/gc-hazards.sh            check
#   scripts/gc-hazards.sh --update   rewrite the baseline
# GC_HAZARDS_FEATURES (`intl`) analyses the library with those cargo
# features (CI runs it with and without `intl`); GC_HAZARDS_TARGET moves
# the target directory.
# Needs the pinned toolchain's `rustc-dev` (rustup component add rustc-dev
# llvm-tools-preview). The analysis' assumptions: tools/gc-hazards/annotations.txt.
# The same run finds the recursion with no native stack check (see
# tools/gc-hazards/src/recursion.rs): each cycle it finds must be reviewed
# in tools/gc-hazards/recursion.txt, a new one fails.
set -euo pipefail
cd "$(dirname "$0")/.."
target=${GC_HAZARDS_TARGET:-target/gc-hazards}
features=${GC_HAZARDS_FEATURES:-}
baseline=tools/gc-hazards/baseline.txt
# Hazards reviewed and safe: a baseline line, a tab, `# ` and why.
safe=tools/gc-hazards/safe.txt
# Cycles reviewed as bounded: the cycle's functions and the fingerprint of
# its unchecked edges, a tab, `# ` and why.
reviewed=tools/gc-hazards/recursion.txt
mkdir -p "$target"
out=$(realpath "$target")/hazards.txt
rec=$(realpath "$target")/recursion.txt

# The driver links rustc's libraries dynamically: not with the static host
# flags of .cargo/config.toml (RUSTFLAGS overrides them).
RUSTFLAGS="-Cdebuginfo=0" cargo build --quiet --release --manifest-path tools/gc-hazards/Cargo.toml \
    --target-dir "$target/tool"
sysroot=$(rustc --print sysroot)
tool=$(realpath "$target")/tool/release/gc-hazards

# The recursion analysis on its fixtures first (a second): the cycles
# expected, and a planted edge changing its component's key.
fixture() {
    LD_LIBRARY_PATH="$sysroot/lib" GC_HAZARDS_RECURSION_OUT="$1" GC_HAZARDS_RECURSION_ONLY=1 \
        GC_HAZARDS_OUT="$target/fixture-hazards.txt" GC_HAZARDS_ANNOTATIONS=/dev/null \
        "$tool" rustc --crate-name cloison --crate-type lib --edition 2024 --emit=metadata \
        -o "$target/fixture.rmeta" -A warnings "${@:2}" tools/gc-hazards/fixtures/recursion.rs 2>/dev/null
}
fixture "$target/fixture.txt"
fixture "$target/fixture-plant.txt" --cfg plant
# (A planted component: found, with another key.)
planted() {
    grep -qF -- "$1 [" "$target/fixture-plant.txt" &&
        ! grep -qxF -- "$(grep -F -- "$1 [" "$target/fixture.txt" | cut -f1)" <(cut -f1 "$target/fixture-plant.txt")
}
if ! diff <(grep -v '^#' tools/gc-hazards/fixtures/recursion.expected) <(cut -f1 "$target/fixture.txt") >&2 ||
    ! planted 'ring_a | ring_b | ring_c' || ! planted 'spawn | spawn::{closure}'; then
    echo "gc-hazards: the recursion analysis' fixtures (tools/gc-hazards/fixtures) are not found as expected" >&2
    exit 1
fi
# The hazard analysis' fixtures: the hazards expected (function, hazard).
LD_LIBRARY_PATH="$sysroot/lib" GC_HAZARDS_OUT="$target/fixture-hazards.txt" \
    GC_HAZARDS_ANNOTATIONS=tools/gc-hazards/fixtures/holders.annotations \
    "$tool" rustc --crate-name cloison --crate-type lib --edition 2024 --emit=metadata \
    -o "$target/fixture.rmeta" -A warnings tools/gc-hazards/fixtures/holders.rs 2>/dev/null
if ! diff <(grep -v '^#' tools/gc-hazards/fixtures/holders.expected) \
    <(cut -f2,3 "$target/fixture-hazards.txt" | sort) >&2; then
    echo "gc-hazards: the hazard analysis' fixtures (tools/gc-hazards/fixtures) are not found as expected" >&2
    exit 1
fi

# (A check cargo finds fresh runs no rustc: forget it.)
find "$target/debug" -path '*fingerprint*' -name '*lib-cloison*' -delete 2>/dev/null || true
rm -f "$out" "$rec"
LD_LIBRARY_PATH="$sysroot/lib" RUSTC_WORKSPACE_WRAPPER="$tool" \
    GC_HAZARDS_OUT="$out" GC_HAZARDS_ANNOTATIONS="$PWD/tools/gc-hazards/annotations.txt" \
    GC_HAZARDS_RECURSION_OUT="$rec" cargo check --quiet --lib --target-dir "$target" ${features:+--features "$features"}
[ -f "$out" ] && [ -f "$rec" ] || { echo "gc-hazards: the analysis wrote nothing" >&2; exit 1; }

# The cycles found against the reviewed ones (a cycle's key: its functions
# and the fingerprint of its unchecked edges, the line up to its first tab).
cycles() { grep -v '^#' "$1" | sed -E 's/\t.*$//' | grep . | sort -u || true; }
rnew=$(comm -13 <(cycles "$reviewed") <(cycles "$rec"))
rgone=$(comm -23 <(cycles "$reviewed") <(cycles "$rec"))
if [ -n "$rgone" ]; then
    echo "gc-hazards: recursion no longer found (drop it from $reviewed):"
    echo "$rgone" | sed 's/^/  /'
fi
if [ -n "$rnew" ]; then
    echo "gc-hazards: recursion with no native stack check (check the stack on the cycle, or say in $reviewed why it is bounded):"
    while IFS= read -r k; do
        grep -F -- "$k" "$rec" | awk -F'\t' -v k="$k" '$1 == k { print "  " $1 "\n    e.g. " $2 }'
        # (A reviewed component whose unchecked edges changed: which.)
        if cycles "$reviewed" | sed -E 's/ \[[0-9a-f]+\]$//' | grep -qxF -- "${k% \[*}"; then
            echo "    reviewed with other unchecked edges; its edges now:"
            grep -F -- "$k" "$rec" | awk -F'\t' -v k="$k" '$1 == k { print "      " $3 }'
        fi
    done <<< "$rnew"
fi

# A hazard's key: its function, value and callee (not its line; a
# temporary's number neither).
keys() { awk -F'\t' 'NF { print $2 "\t" $3 }' "$1" | sed -E 's/`_[0-9]+:/`_:/; s/\{closure@[^}]*\}/{closure}/g' | sort -u; }
if [ "${1:-}" = --update ]; then
    {
        echo "# The GC hazards scripts/gc-hazards.sh found and that are not fixed yet: each"
        echo "# to be fixed (rooted: a Scope's handle, Vm::rooted) or, if safe, explained"
        echo "# in annotations.txt. Function, then the hazard. (--update rewrites it.)"
        comm -23 <(keys "$out") <(grep -v '^#' "$safe" | sed -E 's/\t# .*$//' | sort -u)
    } > "$baseline"
    echo "gc-hazards: $(grep -vc '^#' "$baseline") in $baseline"
    exit 0
fi
# The baseline's and the safe list's keys (the safe list's without its reason).
known() { { grep -v '^#' "$baseline"; grep -v '^#' "$safe" | sed -E 's/\t# .*$//'; } | grep . | sort -u; }
new=$(comm -13 <(known) <(keys "$out"))
gone=$(comm -23 <(known) <(keys "$out"))
if [ -n "$gone" ]; then
    echo "gc-hazards: no longer found (drop them from $baseline or $safe: --update does the baseline):"
    echo "$gone" | sed 's/^/  /'
fi
if [ -n "$new" ]; then
    echo "gc-hazards: new hazards (root the value, or explain why it is safe in annotations.txt):"
    while IFS= read -r k; do
        f=$(echo "$k" | cut -f1)
        awk -F'\t' -v f="$f" '$2 == f' "$out" | sed -E 's/`_[0-9]+:/`_:/' | grep -F -- "$(echo "$k" | cut -f2)" | sed 's/^/  /'
    done <<< "$new"
    exit 1
fi
[ -z "$rnew" ] || exit 1
echo "gc-hazards: $(keys "$out" | wc -l) known, none new; $(cycles "$rec" | wc -l) cycles reviewed bounded, none new"
