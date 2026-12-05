#!/usr/bin/env python3
"""Run JS files under every execution tier and report where they differ:
the interpreter (`CLOISON_NO_JIT=1`), tier-up after one and after two
back edges (`CLOISON_TIER=1`, `CLOISON_TIER=2`, which compile code the
default tiering compiles only on other programs) and the default. A
difference in stdout, stderr or the exit status is a miscompile in one
of them; a crash fails too.

This is for the repository's own corpora, through the CLI, each run a
process of its own: by default tests/scripts (whose harness,
tests/scripts.rs, compares tier budgets in one process, on the value
only), tests/octane and bench/micro; or the files and directories
given; and with `--test262=FILTER`, test262's tests whose path under
test/ contains FILTER, or all with `--test262` (a script test with its
harness, run once: sloppy, or strict if `onlyStrict`, with the options
test262's runs pass, `--tail-calls` among them; module tests are left
out). Random programs are cloison-fuzz's: its `hunt` compares the same
configurations, and the reference engines.

A difference is run again, every configuration: one whose outcomes don't
repeat is listed as flaky, with them, not failed (a benchmark printing
its times). A configuration crashing in both runs fails whatever the
outputs; only a crash that doesn't repeat is flaky, and a crash
followed by a timeout is a crash. A configuration past the time limit
while others finish is run again with four times the limit: past it
again, it hangs, and fails, unless the configurations that finished took
more than half the limit themselves (a slow file, listed). A file past
the limit in every configuration is listed as slow, not failed.
`--self-test` checks that classification.

Usage: scripts/tier-diff.py [--bin PATH] [--jobs N] [--limit S]
                            [--test262[=FILTER]] [--test262-dir DIR] [--self-test] [PATH ...]
"""
import argparse, concurrent.futures, os, pathlib, re, subprocess, sys, tempfile, time

ROOT = pathlib.Path(__file__).resolve().parent.parent
CONFIGS = {
    "interp": {"CLOISON_NO_JIT": "1"},
    "tier1": {"CLOISON_TIER": "1"},
    "tier2": {"CLOISON_TIER": "2"},
    "default": {},
}
# What the configurations set, unset for the others.
KNOBS = ("CLOISON_NO_JIT", "CLOISON_TIER")
# How much longer a configuration past the limit is given, when others
# finished in it.
LONGER = 4


def run(cli, path, config, limit, argv=()):
    """(status, stdout, stderr), or None past the limit; and the seconds
    it took."""
    env = {k: v for k, v in os.environ.items() if k not in KNOBS}
    env.update(CONFIGS[config])
    start = time.monotonic()
    try:
        p = subprocess.run([cli, *argv, str(path)], env=env, capture_output=True, timeout=limit,
                           cwd=path.parent)
    except subprocess.TimeoutExpired:
        return None, limit
    took = time.monotonic() - start
    out = p.stdout.decode(errors="replace")
    # (The temporary file's name, in test262's errors.)
    err = p.stderr.decode(errors="replace").replace(str(path), "FILE")
    return (p.returncode, out, err), took


def outcomes(cli, path, limit, argv=(), configs=CONFIGS):
    """Per configuration: (status, stdout, stderr), or None past the
    limit; and per configuration the seconds it took."""
    runs = {c: run(cli, path, c, limit, argv) for c in configs}
    return {c: o for c, (o, _) in runs.items()}, {c: t for c, (_, t) in runs.items()}


def summary(o):
    if o is None:
        return "timeout"
    code, out, err = o
    tail = (out.strip()[-200:] + (" | " if out.strip() and err.strip() else "") + err.strip()[-200:])
    return f"exit {code}: {tail!r}"


def compare(res, took=None, limit=None):
    """'same', 'crash', 'differ'; with timeouts (None), the rest agreeing:
    'slow' if every configuration timed out or those that finished took
    more than half of `limit` (by `took`), else 'hang'."""
    done = {c: o for c, o in res.items() if o is not None}
    if any(code < 0 or code > 1 for code, _, _ in done.values()):
        return "crash"
    if len(set(done.values())) > 1:
        return "differ"
    if len(done) == len(res):
        return "same"
    if not done or took is None or max(took[c] for c in done) > limit / 2:
        return "slow"
    return "hang"


def crashed(o):
    return o is not None and (o[0] < 0 or o[0] > 1)


def verdict(res, again):
    """The state of a file from its two runs' outcomes: a configuration
    crashing in both, or crashing then timing out, is a crash whatever
    it prints (its output, or another configuration's, may vary); else
    outcomes that don't repeat are flaky."""
    state = compare(res)
    if state == "crash":
        if any(crashed(res[c]) and (again[c] is None or crashed(again[c])) for c in res):
            return "crash"
        return "flaky"
    if state == "differ" and again != res:
        return "flaky"
    return state


def check(cli, path, limit, argv=()):
    res, took = outcomes(cli, path, limit, argv)
    late = [c for c, o in res.items() if o is None]
    if late and len(late) < len(res):
        # Some finished: give the others longer before calling it a hang.
        longer, more = outcomes(cli, path, LONGER * limit, argv, late)
        res, took = {**res, **longer}, {**took, **more}
    state = compare(res, took, limit)
    if state in ("crash", "differ"):
        state = verdict(res, outcomes(cli, path, limit, argv)[0])
    return state, res


def self_test():
    ok = (0, "1\n", "")
    def runs(**over):
        return {c: over.get(c, ok) for c in CONFIGS}
    cases = [
        # A crash every time, printing something else each time: a crash.
        (runs(tier1=(2, "pid 1", "")), runs(tier1=(2, "pid 2", "")), "crash"),
        (runs(tier1=(-11, "", "a")), runs(tier1=(-11, "", "b"), interp=(0, "2\n", "")), "crash"),
        # A crash once, in another configuration the second time: flaky.
        (runs(tier1=(-11, "", "")), runs(), "flaky"),
        (runs(tier1=(-11, "", "")), runs(tier2=(-11, "", "")), "flaky"),
        # A difference that doesn't repeat: flaky; one that does: differs.
        (runs(tier2=(0, "2\n", "")), runs(tier2=(0, "3\n", "")), "flaky"),
        (runs(tier2=(0, "2\n", "")), runs(tier2=(0, "2\n", "")), "differ"),
        (runs(), runs(), "same"),
        # A crash, then a timeout in the same configuration: a crash.
        (runs(tier1=(-11, "", "")), runs(tier1=None), "crash"),
    ]
    for first, again, want in cases:
        got = verdict(first, again)
        assert got == want, f"{first} then {again}: {got}, not {want}"
    # Timeouts left after the longer run, the configurations' times, the limit.
    fast = {c: 0.1 for c in CONFIGS}
    timed = [
        # One tier hanging while the others finish at once: a hang.
        (runs(tier1=None), fast, 10, "hang"),
        (runs(tier1=None, tier2=None), fast, 10, "hang"),
        # The others took most of the limit themselves: slow.
        (runs(tier1=None), {**fast, "interp": 6}, 10, "slow"),
        # Every configuration past the limit: slow.
        ({c: None for c in CONFIGS}, fast, 10, "slow"),
        # A crash, or a difference, among the finished ones still counts.
        (runs(tier1=None, tier2=(-11, "", "")), fast, 10, "crash"),
        (runs(tier1=None, tier2=(0, "2\n", "")), fast, 10, "differ"),
    ]
    for res, took, limit, want in timed:
        got = compare(res, took, limit)
        assert got == want, f"{res} in {took}: {got}, not {want}"
    print(f"{len(cases) + len(timed)} cases pass")


# ---- test262 ----

def t262_meta(src):
    m = re.search(r"/\*---(.*?)---\*/", src, re.S)
    y = m.group(1) if m else ""

    def lst(k):
        m = re.search(k + r":\s*\[(.*?)\]", y, re.S)
        if m:
            return [x.strip() for x in m.group(1).split(",") if x.strip()]
        m = re.search(k + r":\s*\n((?:\s+-.*\n?)+)", y)
        return [x.strip()[1:].strip() for x in m.group(1).splitlines()] if m else []

    return lst("flags"), lst("includes")


# The options test262's runs pass (scripts/test262-editions.py): with
# `--tail-calls` off, the interpreter overflows the VM stack in the tail
# call tests (`$MAX_ITERATIONS` frames), where compiled code may run a
# self call in tail position as a jump, so that they differ by tier
# without either being wrong.
T262_ARGV = ["--strict-global-check", "--is-html-dda", "--tail-calls"]


def t262_jobs(test262, filt, tmp):
    """(name, file, argv) per test262 script test under FILTER, written
    with its harness into `tmp`."""
    harness = {}

    def h(n):
        if n not in harness:
            p = test262 / "harness" / n
            harness[n] = p.read_text() if p.exists() else ""
        return harness[n]

    jobs = []
    for d in ("built-ins", "language", "annexB"):
        for p in sorted((test262 / "test" / d).rglob("*.js")):
            rel = str(p.relative_to(test262 / "test"))
            if filt not in rel or "_FIXTURE" in p.name or p.name.startswith("__t262_"):
                continue
            src = p.read_text(encoding="utf8", errors="replace")
            flags, inc = t262_meta(src)
            if "module" in flags:
                continue
            is_async = "async" in flags
            pre = "" if "raw" in flags else "".join(
                h(n) for n in ["assert.js", "sta.js"] + (["doneprintHandle.js"] if is_async else []) + inc) + "\n"
            strict = '"use strict";\n' if "onlyStrict" in flags else ""
            f = pathlib.Path(tmp) / (rel.replace("/", "__"))
            f.write_text(strict + pre + src)
            argv = T262_ARGV + (["--no-block"] if "CanBlockIsFalse" in flags else [])
            jobs.append((rel, f, argv))
    return jobs


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--bin", default=str(ROOT / "target/release/cloison"))
    ap.add_argument("--jobs", type=int, default=os.cpu_count())
    ap.add_argument("--limit", type=float, default=60, help="seconds a run may take (default 60)")
    ap.add_argument("--test262", metavar="FILTER", nargs="?", const="",
                    help="test262's script tests whose path under test/ contains FILTER, "
                         "all without one (with the PATHs given, besides them)")
    ap.add_argument("--test262-dir", default=str(ROOT / "test262"))
    ap.add_argument("--self-test", action="store_true",
                    help="check how two runs' outcomes are classified, and exit")
    ap.add_argument("paths", nargs="*", type=pathlib.Path)
    a = ap.parse_args()
    if a.self_test:
        self_test()
        return 0
    # (Runs start in each file's directory.)
    a.bin = str(pathlib.Path(a.bin).resolve())

    default = [ROOT / "tests/scripts", ROOT / "tests/octane", ROOT / "bench/micro"]
    files = []
    for p in a.paths or ([] if a.test262 is not None else default):
        files += sorted(p.rglob("*.js")) if p.is_dir() else [p]
    with tempfile.TemporaryDirectory() as tmp:
        jobs = []
        for f in files:
            f = f.resolve()
            jobs.append((str(f.relative_to(ROOT)) if f.is_relative_to(ROOT) else str(f), f, []))
        if a.test262 is not None:
            if not (pathlib.Path(a.test262_dir) / "harness").is_dir():
                sys.exit(f"no test262 checkout at {a.test262_dir} (--test262-dir)")
            jobs += t262_jobs(pathlib.Path(a.test262_dir), a.test262, tmp)
        bad, flaky, slow = [], [], []
        with concurrent.futures.ThreadPoolExecutor(a.jobs) as ex:
            futures = {ex.submit(check, a.bin, f, a.limit, argv): name for name, f, argv in jobs}
            for fut in concurrent.futures.as_completed(futures):
                name = futures[fut]
                state, res = fut.result()
                if state in ("crash", "differ", "hang", "flaky"):
                    lines = [f"{name}: {state}"] + [f"  {c}: {summary(o)}" for c, o in res.items()]
                    (flaky if state == "flaky" else bad).append("\n".join(lines))
                    print(lines[0] if state == "flaky" else (bad[-1]), flush=True)
                elif state == "slow":
                    slow.append(name)
    print(f"{len(jobs) - len(bad) - len(flaky) - len(slow)} of {len(jobs)} files agree in every tier, "
          f"{len(bad)} differ, crash or hang, {len(flaky)} flaky, {len(slow)} past {a.limit:g} s")
    for s in sorted(slow):
        print(f"  slow: {s}")
    for f in sorted(flaky):
        print(f)
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
