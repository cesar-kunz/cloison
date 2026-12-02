# Octane against other engines

Measured on one Linux x86-64 host (AMD EPYC 9454P, Zen 4, 96 cores,
shared): cloison of 2026-11-27, KetteVM on 2026-12-02, the other engines on
2026-11-11. Made by `scripts/compare/octane.py`
(results in `bench/compare/octane.tsv`, tables by `scripts/compare/report.py`).

The engines, each run directly (not through a wrapper shell):

| engine | version | with a JIT | without |
|---|---|---|---|
| cloison | 2026-11-27 | default | `CLOISON_NO_JIT=1` |
| V8 (`d8`) | 15.8.30 | default | `--jitless` |
| JavaScriptCore | 323696 (GTK port) | default | `--useJIT=false` |
| SpiderMonkey | 159.0b1 | default | `--no-blinterp --no-baseline --no-ion --no-native-regexp` |
| QuickJS (Bellard's) | 2026-06-04 (19d6bd8) | — | interpreter only |
| KetteVM | 24aa9eb (2026-12-01), `--features fast` | — | interpreter only |
| ARK (OpenHarmony, `ark_js_vm`) | ets_runtime 362b88477a, es2abc a7487a1105 | `--compiler-enable-jit=true` | its asm interpreter |

Each benchmark is Octane's own harness and file (the `-score.js` scripts
`scripts/octane.sh` makes), one run per engine; the "fixed work" tables run
the deterministic `-run.js` (the same work for every engine) under
`perf stat`. Instruction counts don't depend on the host's load; scores and
times do (the load was 2 to 20 during these runs). ARK compiles every
script as strict mode code (`es2abc`), so it runs Octane with the harness's
`alert` declared and only where a benchmark is strict-clean: six of the
fifteen. KetteVM runs two (DeltaBlue and Splay): it doesn't yet compile
`~`, regular expressions or some `finally` blocks, nor run typed arrays,
and two more stop at a TypeError or a declaration error. A geomean over fewer benchmarks says how many.

## In short

- **Without a JIT, cloison's interpreter is the fastest measured**: 1.38×
  V8's Ignition (`--jitless`), 1.78× JavaScriptCore's LLInt, 2.6× QuickJS,
  3.9× SpiderMonkey's interpreter, 1.9× ARK's asm interpreter (on its six),
  first on 13 of the 15 benchmarks, and it does the fixed work in the
  fewest instructions (0.59× V8's, 0.44× QuickJS's).
- **With its JIT**, cloison scores 0.38× V8, 0.41× JavaScriptCore, 0.63×
  SpiderMonkey and 5.7× ARK's JIT (on its six). Against V8's tiers it is
  3.0× Sparkplug and 0.56× Maglev, ahead of Maglev on DeltaBlue and
  Richards ([octane-tiers.md](../octane-tiers.md)).
- Its peak RSS is close to V8's: see [memory.md](memory.md).

## Scores with a JIT (higher is better)

| | cloison | V8 | JSC | SpiderMonkey | ARK JIT |
|---|---:|---:|---:|---:|---:|
| richards | 42,440 | 51,509 | 60,349 | 24,207 | 6,065 |
| deltablue | 59,447 | 134,061 | 71,460 | 27,842 | 4,529 |
| crypto | 25,339 | 51,762 | 63,655 | 29,716 | — |
| raytrace | 44,355 | 161,392 | 165,684 | 49,949 | 3,384 |
| earley-boyer | 29,257 | 120,186 | 94,783 | 62,651 | — |
| regexp | 4,628 | 14,036 | 15,031 | 11,682 | 728 |
| splay | 19,132 | 82,404 | 58,708 | 46,935 | 10,043 |
| navier-stokes | 20,693 | 46,996 | 41,428 | 30,540 | — |
| pdfjs | 18,080 | 81,442 | 69,445 | 63,281 | — |
| mandreel | 34,116 | 75,508 | 70,359 | 56,836 | — |
| gbemu | 72,448 | 132,612 | 145,613 | 117,011 | — |
| code-load | 29,797 | 51,980 | 47,365 | 54,199 | — |
| box2d | 36,796 | 129,042 | 132,838 | 79,239 | 15,416 |
| zlib | 39,396 | 72,117 | 99,038 | 75,278 | — |
| typescript | 43,355 | 141,988 | 116,550 | 88,978 | — |
| **geomean** | **29,760** | **77,321** | **72,564** | **47,163** | **4,678** (6) |

## Scores without a JIT (higher is better)

| | cloison | V8 `--jitless` | JSC no JIT | SpiderMonkey no JIT | QuickJS | ARK | KetteVM |
|---|---:|---:|---:|---:|---:|---:|---:|
| richards | 3,082 | 2,060 | 1,931 | 471 | 1,140 | 1,837 | — |
| deltablue | 2,860 | 1,990 | 1,541 | 492 | 1,006 | 2,232 | 1,164 |
| crypto | 3,495 | 1,452 | 1,718 | 808 | 1,099 | — | — |
| raytrace | 7,422 | 5,579 | 2,738 | 1,461 | 2,243 | 4,534 | — |
| earley-boyer | 10,423 | 8,050 | 4,737 | 1,965 | 2,740 | — | — |
| regexp | 3,490 | 3,844 | 750 | 921 | 467 | 707 | — |
| splay | 13,953 | 11,358 | 12,117 | 3,940 | 6,532 | 9,358 | 2,814 |
| navier-stokes | 5,087 | 2,270 | 2,748 | 797 | 2,174 | — | — |
| pdfjs | 11,638 | 10,930 | 8,629 | 4,780 | 5,892 | — | — |
| mandreel | 5,423 | 3,338 | 2,794 | 977 | 2,946 | — | — |
| gbemu | 16,623 | 9,718 | 8,439 | 3,621 | 8,209 | — | — |
| code-load | 29,967 | 50,877 | 44,123 | 49,720 | 19,958 | — | — |
| box2d | 9,868 | 5,847 | 6,287 | 2,316 | 4,578 | 5,929 | — |
| zlib | 4,016 | 2,402 | 2,281 | 1,342 | 1,462 | — | — |
| typescript | 29,735 | 26,575 | 18,288 | 8,192 | 14,866 | — | — |
| **geomean** | **7,750** | **5,625** | **4,359** | **2,002** | **3,003** | **3,000** (6) | **1,810** (2) |

V8, JavaScriptCore and SpiderMonkey are ahead on CodeLoad, which measures
loading code: cloison compiles an `eval`'s functions to bytecode at their
first calls, but skims every one's tokens up front. V8 is ahead on RegExp.

## Fixed work without a JIT: G instructions (lower is better)

| | cloison | V8 `--jitless` | JSC no JIT | SpiderMonkey no JIT | QuickJS | ARK | KetteVM |
|---|---:|---:|---:|---:|---:|---:|---:|
| richards | 254 | 523 | 422 | 1,902 | 582 | 476 | — |
| deltablue | 271 | 495 | 570 | 1,821 | 612 | 441 | 833 |
| crypto | 319 | 1,157 | 614 | 1,690 | 1,133 | — | — |
| raytrace | 155 | 253 | 300 | 869 | 499 | 258 | — |
| earley-boyer | 268 | 382 | 424 | 1,443 | 824 | — | — |
| regexp | 38.8 | 38.4 | 175 | 142 | 278 | 168 | — |
| splay | 47.2 | 52.4 | 40.9 | 87.6 | 51.8 | 66.9 | 134 |
| navier-stokes | 147 | 446 | 259 | 613 | 280 | — | — |
| pdfjs | 31.1 | 36.5 | 32.0 | 66.5 | 53.3 | — | — |
| mandreel | 166 | 325 | 287 | 827 | 309 | — | — |
| gbemu | 44.3 | 87.5 | 76.1 | 204 | 78.6 | — | — |
| code-load | 9.22 | 6.36 | 5.57 | 6.32 | 18.1 | — | — |
| box2d | 40.0 | 79.6 | 56.4 | 202 | 77.8 | 63.8 | — |
| zlib | 410 | 1000 | 819 | 1,541 | 871 | — | — |
| typescript | 40.5 | 61.0 | 69.6 | 191 | 78.0 | — | — |
| **geomean** | **93.1** | **157** | **150** | **361** | **213** | **184** (6) | **334** (2) |

## Fixed work with a JIT: G instructions (lower is better)

| | cloison | V8 | JSC | SpiderMonkey | ARK JIT |
|---|---:|---:|---:|---:|---:|
| richards | 26.6 | 22.8 | 19.1 | 42.6 | 170 |
| deltablue | 17.4 | 8.74 | 12.4 | 36.6 | 200 |
| crypto | 94.2 | 39.6 | 34.6 | 66.5 | — |
| raytrace | 25.3 | 8.13 | 7.92 | 22.8 | 325 |
| earley-boyer | 101 | 31.1 | 25.1 | 49.0 | — |
| regexp | 30.7 | 11.1 | 10.2 | 10.9 | 165 |
| splay | 32.4 | 8.50 | 6.46 | 7.61 | 58.0 |
| navier-stokes | 44.9 | 14.3 | 10.9 | 19.1 | — |
| pdfjs | 17.9 | 7.10 | 6.67 | 5.78 | — |
| mandreel | 24.8 | 11.0 | 11.2 | 11.7 | — |
| gbemu | 12.5 | 8.45 | 7.11 | 6.26 | — |
| code-load | 9.26 | 6.40 | 5.57 | 5.24 | — |
| box2d | 11.4 | 5.15 | 6.60 | 6.20 | 29.0 |
| zlib | 66.1 | 34.2 | 22.3 | 29.9 | — |
| typescript | 21.7 | 13.0 | 15.7 | 10.2 | — |
| **geomean** | **27.6** | **12.4** | **11.5** | **15.6** | **120** (6) |

With the JIT, cloison runs about twice the instructions of the optimizing
engines for the same work: its stencils are per bytecode instruction, and
what isn't covered by stencils (newer instructions, most runtime calls)
runs in the interpreter or the runtime.
