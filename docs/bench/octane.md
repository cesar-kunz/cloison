# Octane against other engines

Measured on one Linux x86-64 host (AMD EPYC 9454P, Zen 4, 96 cores,
shared): every engine on 2026-12-07 (cloison of that day), but ARK, run
on 2026-11-11. Made by `scripts/compare/octane.py`
(results in `bench/compare/octane.tsv`, tables by `scripts/compare/report.py`).

The engines, each run directly (not through a wrapper shell):

| engine | version | with a JIT | without |
|---|---|---|---|
| cloison | 2026-12-07 | default | `CLOISON_NO_JIT=1` |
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
times do (the load was about 15 to 20 during these runs). ARK compiles every
script as strict mode code (`es2abc`), so it runs Octane with the harness's
`alert` declared and only where a benchmark is strict-clean: six of the
fifteen. KetteVM runs two (DeltaBlue and Splay): it doesn't yet compile
`~`, regular expressions or some `finally` blocks, nor run typed arrays,
and two more stop at a TypeError or a declaration error. A geomean over fewer benchmarks says how many.

## In short

- **Without a JIT, cloison's interpreter is the fastest measured**: 1.36×
  V8's Ignition (`--jitless`), 1.77× JavaScriptCore's LLInt, 2.5× QuickJS,
  3.5× SpiderMonkey's interpreter, 1.9× ARK's asm interpreter (on its six),
  first on 13 of the 15 benchmarks, and it does the fixed work in the
  fewest instructions (0.59× V8's, 0.44× QuickJS's).
- **With its JIT**, cloison scores 0.39× V8, 0.42× JavaScriptCore, 0.64×
  SpiderMonkey and 6.0× ARK's JIT (on its six). Against V8's tiers it is
  3.2× Sparkplug and 0.49× Maglev, ahead of Maglev on DeltaBlue and level
  on Richards ([against each engine's tiers](#against-each-engines-tiers-higher-is-better)).
- Its peak RSS is close to V8's: see [memory.md](memory.md).

## Scores with a JIT (higher is better)

|  | cloison | V8 | JSC | SpiderMonkey | ARK JIT |
|---|---:|---:|---:|---:|---:|
| richards | 41,632 | 50,041 | 59,466 | 24,358 | 6,065 |
| deltablue | 62,065 | 139,965 | 71,011 | 28,523 | 4,529 |
| crypto | 25,723 | 51,684 | 63,652 | 29,562 | — |
| raytrace | 46,101 | 166,720 | 165,462 | 50,171 | 3,384 |
| earley-boyer | 27,814 | 115,194 | 95,824 | 62,238 | — |
| regexp | 5,121 | 13,987 | 14,971 | 11,819 | 728 |
| splay | 19,027 | 82,857 | 62,371 | 47,243 | 10,043 |
| navier-stokes | 21,941 | 47,245 | 41,469 | 30,657 | — |
| pdfjs | 21,241 | 79,907 | 64,285 | 62,153 | — |
| mandreel | 33,863 | 76,295 | 71,717 | 52,638 | — |
| gbemu | 72,520 | 123,309 | 145,758 | 114,410 | — |
| code-load | 21,286 | 51,188 | 48,250 | 54,171 | — |
| box2d | 40,162 | 134,464 | 129,455 | 78,232 | 15,416 |
| zlib | 41,492 | 71,711 | 99,231 | 75,241 | — |
| typescript | 47,137 | 140,890 | 114,870 | 95,510 | — |
| **geomean** | **30,205** | **77,018** | **72,414** | **47,115** | **4,678** (6) |

## Scores without a JIT (higher is better)

|  | cloison | V8 `--jitless` | JSC no JIT | SpiderMonkey no JIT | QuickJS | ARK | KetteVM |
|---|---:|---:|---:|---:|---:|---:|---:|
| richards | 3,124 | 1,963 | 1,954 | 482 | 1,165 | 1,837 | — |
| deltablue | 2,801 | 1,968 | 1,358 | 482 | 1,004 | 2,232 | 1,155 |
| crypto | 3,366 | 1,463 | 1,815 | 809 | 1,111 | — | — |
| raytrace | 7,319 | 5,550 | 2,754 | 1,473 | 2,126 | 4,534 | — |
| earley-boyer | 10,013 | 8,061 | 4,763 | 2,026 | 2,750 | — | — |
| regexp | 3,619 | 3,818 | 756 | 914 | 475 | 707 | — |
| splay | 13,695 | 12,868 | 12,093 | 6,274 | 6,352 | 9,358 | 2,902 |
| navier-stokes | 5,067 | 2,287 | 2,724 | 1,451 | 2,081 | — | — |
| pdfjs | 11,593 | 11,016 | 8,821 | 5,237 | 5,944 | — | — |
| mandreel | 5,386 | 3,291 | 2,746 | 1,209 | 2,882 | — | — |
| gbemu | 16,357 | 9,701 | 8,480 | 3,681 | 8,183 | — | — |
| code-load | 29,237 | 52,203 | 43,436 | 47,965 | 19,917 | — | — |
| box2d | 9,964 | 5,976 | 6,392 | 2,287 | 4,557 | 5,929 | — |
| zlib | 3,968 | 2,387 | 2,284 | 1,401 | 2,040 | — | — |
| typescript | 30,791 | 26,974 | 18,114 | 8,287 | 14,985 | — | — |
| **geomean** | **7,697** | **5,669** | **4,345** | **2,202** | **3,052** | **3,000** (6) | **1,831** (2) |

V8, JavaScriptCore and SpiderMonkey are ahead on CodeLoad, which measures
loading code: cloison compiles an `eval`'s functions to bytecode at their
first calls, but skims every one's tokens up front. V8 is ahead on RegExp.
With the JIT, CodeLoad scores less than on 2026-11-27 (21,286 here,
29,797 then), mostly the check that each for-in key still exists
("Check every for-in key still exists", 2026-11-30), a runtime call per
key; its fixed work, 10.7 G instructions, is that of 2026-12-03, so the
rest of the drop since then is the host's load.

## Against each engine's tiers (higher is better)

Octane's scores in cloison's two tiers and in each engine capped at one
of its own, from the same runs: V8's Ignition (`--jitless`, which also
turns off its regular expression compiler), Sparkplug (`--max-opt=1`),
Maglev (`--max-opt=2`) and all its tiers (TurboFan);
JavaScriptCore's Baseline JIT (`--useDFGJIT=false`) and DFG
(`--useFTLJIT=false`); SpiderMonkey's Baseline (`--no-ion`).

|  | cloison interp | cloison JIT | Ignition | Sparkplug | Maglev | TurboFan | JSC Baseline | JSC DFG | SM Baseline |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| richards | 3,124 | 41,632 | 1,963 | 3,382 | 42,380 | 50,041 | 6,347 | 22,646 | 3,767 |
| deltablue | 2,801 | 62,065 | 1,968 | 3,441 | 57,344 | 139,965 | 5,693 | 27,161 | 4,023 |
| crypto | 3,366 | 25,723 | 1,463 | 2,758 | 36,706 | 51,684 | 8,688 | 40,855 | 3,349 |
| raytrace | 7,319 | 46,101 | 5,550 | 8,468 | 96,347 | 166,720 | 10,191 | 49,825 | 9,867 |
| earley-boyer | 10,013 | 27,814 | 8,061 | 14,637 | 75,420 | 115,194 | 21,232 | 62,575 | 17,695 |
| regexp | 3,619 | 5,121 | 3,818 | 7,910 | 13,483 | 13,987 | 8,719 | 13,092 | 4,814 |
| splay | 13,695 | 19,027 | 12,868 | 12,585 | 86,667 | 82,857 | 41,387 | 85,755 | 26,940 |
| navier-stokes | 5,067 | 21,941 | 2,287 | 4,286 | 39,731 | 47,245 | 8,163 | 26,336 | 4,564 |
| pdfjs | 11,593 | 21,241 | 11,016 | 20,825 | 74,404 | 79,907 | 25,885 | 57,654 | 22,764 |
| mandreel | 5,386 | 33,863 | 3,291 | 5,047 | 53,895 | 76,295 | 8,998 | 46,307 | 6,190 |
| gbemu | 16,357 | 72,520 | 9,701 | 16,242 | 122,211 | 123,309 | 30,897 | 109,210 | 23,899 |
| code-load | 29,237 | 21,286 | 52,203 | 51,200 | 51,599 | 51,188 | 46,940 | 47,755 | 52,293 |
| box2d | 9,964 | 40,162 | 5,976 | 10,322 | 128,914 | 134,464 | 17,385 | 93,164 | 13,368 |
| zlib | 3,968 | 41,492 | 2,387 | 5,336 | 60,330 | 71,711 | 13,064 | 75,576 | 6,515 |
| typescript | 30,791 | 47,137 | 26,974 | 46,484 | 136,516 | 140,890 | 53,350 | 103,077 | 39,475 |
| **geomean** | **7,697** | **30,205** | **5,669** | **9,375** | **62,205** | **77,018** | **15,639** | **49,124** | **10,801** |

cloison's JIT, a baseline JIT that specializes on types, scores 3.2×
Sparkplug, 1.9× JavaScriptCore's Baseline and 2.8× SpiderMonkey's, and
0.49× Maglev and 0.61× DFG, the mid tiers. It is ahead of Maglev on
DeltaBlue, level on Richards, and furthest behind it on Splay (0.22×), PdfJS (0.29×),
Box2D (0.31×), TypeScript (0.35×), EarleyBoyer and RegExp (0.37× and
0.38×). cloison's interpreter is ahead of Ignition on 13 of 15 and of
Sparkplug on 5.

## Fixed work without a JIT: G instructions (lower is better)

|  | cloison | V8 `--jitless` | JSC no JIT | SpiderMonkey no JIT | QuickJS | ARK | KetteVM |
|---|---:|---:|---:|---:|---:|---:|---:|
| richards | 252 | 523 | 422 | 1,903 | 578 | 476 | — |
| deltablue | 271 | 495 | 549 | 1,821 | 617 | 441 | 832 |
| crypto | 318 | 1,157 | 614 | 1,690 | 1,133 | — | — |
| raytrace | 155 | 253 | 300 | 869 | 508 | 258 | — |
| earley-boyer | 268 | 382 | 424 | 1,442 | 825 | — | — |
| regexp | 37.8 | 38.4 | 175 | 142 | 278 | 168 | — |
| splay | 47.3 | 52.1 | 40.8 | 87.4 | 51.9 | 66.9 | 134 |
| navier-stokes | 146 | 446 | 259 | 613 | 280 | — | — |
| pdfjs | 31.0 | 36.5 | 32.0 | 66.5 | 53.4 | — | — |
| mandreel | 165 | 325 | 288 | 827 | 309 | — | — |
| gbemu | 44.2 | 87.5 | 76.1 | 204 | 78.6 | — | — |
| code-load | 9.42 | 6.36 | 5.57 | 6.32 | 18.1 | — | — |
| box2d | 39.6 | 79.6 | 56.4 | 202 | 77.9 | 63.8 | — |
| zlib | 406 | 1,000 | 819 | 1,541 | 871 | — | — |
| typescript | 40.5 | 61.0 | 69.6 | 191 | 78.0 | — | — |
| **geomean** | **92.8** | **157** | **150** | **361** | **213** | **184** (6) | **334** (2) |

## Fixed work with a JIT: G instructions (lower is better)

|  | cloison | V8 | JSC | SpiderMonkey | ARK JIT |
|---|---:|---:|---:|---:|---:|
| richards | 26.6 | 22.8 | 19.1 | 42.3 | 170 |
| deltablue | 17.3 | 8.75 | 12.4 | 36.5 | 200 |
| crypto | 92.6 | 39.7 | 34.6 | 66.6 | — |
| raytrace | 24.4 | 8.12 | 7.92 | 23.0 | 325 |
| earley-boyer | 99.2 | 31.2 | 25.1 | 49.1 | — |
| regexp | 28.1 | 11.1 | 10.2 | 10.9 | 165 |
| splay | 32.0 | 9.11 | 6.49 | 7.62 | 58.0 |
| navier-stokes | 43.4 | 14.3 | 11.1 | 19.1 | — |
| pdfjs | 15.6 | 7.07 | 6.63 | 5.73 | — |
| mandreel | 24.0 | 11.1 | 11.3 | 11.7 | — |
| gbemu | 12.3 | 8.68 | 7.10 | 6.23 | — |
| code-load | 10.7 | 6.40 | 5.57 | 5.24 | — |
| box2d | 10.2 | 5.19 | 6.58 | 6.18 | 29.0 |
| zlib | 61.7 | 34.7 | 22.4 | 29.6 | — |
| typescript | 19.9 | 12.9 | 15.5 | 10.2 | — |
| **geomean** | **26.7** | **12.5** | **11.5** | **15.6** | **120** (6) |

With the JIT, cloison runs about twice the instructions of the optimizing
engines for the same work: its stencils are per bytecode instruction, and
what isn't covered by stencils (newer instructions, most runtime calls)
runs in the interpreter or the runtime.
