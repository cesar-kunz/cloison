#!/usr/bin/env python3
"""How compiling a scope grows with the names it declares.

    python3 -I scripts/compile-scaling.py [cloison] [sizes ...]

For each kind of scope, the instructions a declaration takes in scopes of
500, 4,000 and 16,000 of them (by default), a run of an empty script's
taken off, and the last over the first: about 1 where the work is linear,
the sizes' ratio (32) where it is quadratic. What the unit test
`a_scope_of_many_names_is_scanned_in_linear_time` can't see it shows: it
counts only the lookups of `Names::position`, not a scan of the list
itself, nor the parser's. Needs `perf`. Each scope is run once, so that
it is compiled: the interpreter's part is in the figures, and linear.
(A script's `let`s are still quadratic: the parser scans them for repeats.)
"""
import os
import subprocess
import sys
import tempfile

args = sys.argv[1:]
cloison = args.pop(0) if args and not args[0].isdigit() else "target/release/cloison"
sizes = [int(a) for a in args] or [500, 4000, 16000]


def lines(n, f):
    return "".join(f(i) + "\n" for i in range(n))


def variables(n):
    return lines(n, lambda i: f"var x{i} = {i}; x{i} = x{i} + 1;")


def functions(n):
    return lines(n, lambda i: f"function g{i}(a) {{ return a ? g{i // 2}(a - 1) : i; }}")


SCOPES = {
    "vars": lambda n: f"function f() {{ {variables(n)} }} f();",
    "captured vars": lambda n: f"function f() {{ {variables(n)} return () => {{ "
    + "; ".join(f"x{i}" for i in range(n)) + "; }; } f()();",
    "a generator's vars": lambda n: f"function* f() {{ {variables(n)} yield () => x0 + x{n - 1}; }} f().next();",
    "nested functions": lambda n: f"function f(i) {{ {functions(n)} }} f(0);",
    "top-level functions": lambda n: f"var i; {functions(n)}",
    "top-level lets": lambda n: lines(n, lambda i: f"let x{i} = {i};"),
}


def instructions(source):
    with tempfile.TemporaryDirectory() as d:
        js, out = os.path.join(d, "a.js"), os.path.join(d, "perf")
        with open(js, "w") as f:
            f.write(source)
        perf = ["perf", "stat", "-x,", "-e", "instructions:u", "-o", out]
        env = {**os.environ, "CLOISON_GC_STW": "1", "CLOISON_NO_JIT": "1"}
        subprocess.run([*perf, cloison, js], env=env, check=True, stdout=subprocess.DEVNULL)
        with open(out) as f:
            return next(int(x.split(",")[0]) for x in f if "instructions" in x)


empty = instructions("")
print(f"{'instructions a declaration':28}" + "".join(f"{n:>10,}" for n in sizes) + f"{'last/first':>12}")
for what, source in SCOPES.items():
    each = [(instructions(source(n)) - empty) / n for n in sizes]
    print(f"{what:28}" + "".join(f"{x:>10,.0f}" for x in each) + f"{each[-1] / each[0]:>12.2f}")
