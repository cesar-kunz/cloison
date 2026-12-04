"""Markdown tables from startup.tsv, octane.tsv, gcgen.tsv: per benchmark,
then a geomean per engine with its ratio to the best and its rank."""
import collections, math, os, sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from eng import OUT, JIT, NOJIT, TIERS
BENCHES = ("richards deltablue crypto raytrace earley-boyer regexp splay navier-stokes "
           "pdfjs mandreel gbemu code-load box2d zlib typescript").split()


def load(name):
    d = collections.defaultdict(dict)
    if os.path.exists(f"{OUT}/{name}"):
        for l in open(f"{OUT}/{name}"):
            e, b, k, v = l.rstrip("\n").split("\t")
            try:
                d[(e, b)][k] = float(v)
            except ValueError:
                pass
    return d


def load_status(name):
    """webapps.tsv's rows: the numbers, and each run's status (ok, work, fail)."""
    d, st = collections.defaultdict(dict), {}
    if os.path.exists(f"{OUT}/{name}"):
        for l in open(f"{OUT}/{name}"):
            e, b, k, v = l.rstrip("\n").split("\t")
            if k == "status":
                st[(e, b)] = v
            elif k != "why":
                d[(e, b)][k] = float(v)
    # A run that failed or did other work than the reference counts for nothing.
    return {key: m for key, m in d.items() if st.get(key) == "ok"}, st


def geomean(xs):
    xs = [x for x in xs if x and x > 0 and not math.isnan(x)]
    return math.exp(sum(map(math.log, xs)) / len(xs)) if xs else None


def fmt(v):
    if v is None or (isinstance(v, float) and math.isnan(v)):
        return "—"
    if abs(v) >= 1000:
        return f"{v:,.0f}"
    if abs(v) >= 100:
        return f"{v:.0f}"
    if abs(v) >= 10:
        return f"{v:.1f}"
    return f"{v:.2f}"


def table(title, d, metric, engines, higher_better, scale=1.0, benches=BENCHES, agg="geomean", common=True):
    """Per-benchmark values, the geomean, its ratio to the best, the rank."""
    print(f"\n### {title}\n")
    print("| benchmark | " + " | ".join(engines) + " |")
    print("|---|" + "---:|" * len(engines))
    complete = [b for b in benches if all(metric in d.get((e, b), {}) for e in engines)]
    if not common:
        # Each engine's geomean over what it ran, with how many it ran.
        g = {e: geomean([d[(e, b)][metric] * scale for b in benches if metric in d.get((e, b), {})]) for e in engines}
        n = {e: sum(metric in d.get((e, b), {}) for b in benches) for e in engines}
        for b in benches:
            print(f"| {b} | " + " | ".join(fmt(d.get((e, b), {}).get(metric, float('nan')) * scale) for e in engines) + " |")
        print("| **geomean** (of what ran) | " + " | ".join(f"**{fmt(g[e])}**" for e in engines) + " |")
        print("| ran | " + " | ".join(str(n[e]) for e in engines) + " |")
        return g
    for b in benches:
        print(f"| {b} | " + " | ".join(fmt(d.get((e, b), {}).get(metric, float('nan')) * scale) for e in engines) + " |")
    # (Counts and pauses can be 0: summed over the benchmarks, not a geomean.)
    f = {"geomean": geomean, "sum": sum, "max": max}[agg]
    g = {e: f([d[(e, b)][metric] * scale for b in complete]) for e in engines}
    print(f"| **{agg}** ({len(complete)} complete) | " + " | ".join(f"**{fmt(g[e])}**" for e in engines) + " |")
    valid = {e: v for e, v in g.items() if v is not None and not math.isnan(v) and (v > 0 or agg != "geomean")}
    if valid:
        best = max(valid.values()) if higher_better else min(valid.values())
        order = sorted(valid, key=lambda e: -valid[e] if higher_better else valid[e])
        print("| ratio to best | " + " | ".join(fmt(valid[e] / best) if e in valid and best else "—" for e in engines) + " |")
        print("| rank | " + " | ".join(str(order.index(e) + 1) if e in valid else "—" for e in engines) + " |")
    return g


if __name__ == "__main__":
    o = load("octane.tsv")
    gc = load("gcgen.tsv")
    print("## T4: Octane score (higher is better)")
    table("JIT engines", o, "score", JIT, True)
    table("Interpreters", o, "score", NOJIT, True)
    # cloison's two tiers against each engine's capped at a tier: V8's
    # Ignition (--jitless), Sparkplug, Maglev, all (TurboFan); JSC's
    # Baseline and DFG; SpiderMonkey's Baseline.
    table("Tiers", o, "score", ["cloison-nojit", "cloison", "v8-jitless"] + TIERS[:2] + ["v8"] + TIERS[2:], True)
    print("\n## T5: fixed work (the deterministic run), lower is better")
    table("Instructions (G), JIT engines", o, "instructions", JIT, False, 1e-9)
    table("Instructions (G), interpreters", o, "instructions", NOJIT, False, 1e-9)
    table("CPU time (s), JIT engines", o, "cpu_ms", JIT, False, 1e-3)
    table("Peak RSS (MB), JIT engines", o, "rss_mb", JIT, False)
    table("Peak RSS (MB), interpreters", o, "rss_mb", NOJIT, False)
    w, wst = load_status("webapps.tsv")
    if w:
        from webapps import APPS as apps
        print("\n## W1: the web apps (lower is better; — failed or did other work)")
        table("Wall time (s), JIT engines", w, "wall_s", JIT, False, benches=apps)
        table("Wall time (s), interpreters", w, "wall_s", NOJIT, False, benches=apps)
        table("Wall time (s), JIT engines, each over what it ran", w, "wall_s", JIT, False, benches=apps, common=False)
        table("Wall time (s), interpreters, each over what it ran", w, "wall_s", NOJIT, False, benches=apps, common=False)
        table("Peak RSS (MB), JIT engines", w, "rss_mb", JIT, False, benches=apps)
        table("Peak RSS (MB), interpreters", w, "rss_mb", NOJIT, False, benches=apps)
    if gc:
        gce = ["cloison", "v8", "jsc", "sm"]
        print("\n## M6: generations")
        table("Bytes allocated (MB)", gc, "alloc_mb", gce, False)
        table("Allocated young (%)", gc, "young_pct", gce, True)
        table("Young survival: promoted / allocated young (%)", gc, "survival_pct", gce, False)
        table("Minor collections", gc, "minors", gce, False, agg="sum")
        table("Major collections", gc, "majors", gce, False, agg="sum")
        table("Minor pauses, total (ms)", gc, "minor_ms", gce, False, agg="sum")
        table("Major pauses, total (ms)", gc, "major_ms", gce, False, agg="sum")
        table("Longest pause, minor (ms)", gc, "minor_max_ms", gce, False, agg="max")
        table("Longest pause, major (ms)", gc, "major_max_ms", gce, False, agg="max")
