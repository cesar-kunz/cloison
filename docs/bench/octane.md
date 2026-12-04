# Octane against other engines

Measured on one Linux x86-64 host (AMD EPYC 9454P, Zen 4, 96 cores,
shared): every engine on 2026-12-03 (cloison of that day), but ARK, run
on 2026-11-11. Made by `scripts/compare/octane.py`
(results in `bench/compare/octane.tsv`, tables by `scripts/compare/report.py`).

The engines, each run directly (not through a wrapper shell):

| engine | version | with a JIT | without |
|---|---|---|---|
| cloison | 2026-12-03 | default | `CLOISON_NO_JIT=1` |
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

- **Without a JIT, cloison's interpreter is the fastest measured**: 1.39×
  V8's Ignition (`--jitless`), 1.81× JavaScriptCore's LLInt, 2.6× QuickJS,
  3.5× SpiderMonkey's interpreter, 1.9× ARK's asm interpreter (on its six),
  first on 13 of the 15 benchmarks, and it does the fixed work in the
  fewest instructions (0.59× V8's, 0.44× QuickJS's).
- **With its JIT**, cloison scores 0.38× V8, 0.40× JavaScriptCore, 0.62×
  SpiderMonkey and 5.7× ARK's JIT (on its six). Against V8's tiers it is
  3.2× Sparkplug and 0.48× Maglev, ahead of Maglev on Richards and level
  on DeltaBlue ([against each engine's tiers](#against-each-engines-tiers-higher-is-better)).
- Its peak RSS is close to V8's: see [memory.md](memory.md).

## Scores with a JIT (higher is better)

| | cloison | V8 | JSC | SpiderMonkey | ARK JIT |
|---|---:|---:|---:|---:|---:|
| richards | 41,215 | 61,238 | 60,748 | 25,386 | 6,065 |
| deltablue | 60,511 | 137,982 | 74,125 | 28,411 | 4,529 |
| crypto | 25,225 | 51,477 | 63,291 | 29,877 | — |
| raytrace | 44,399 | 161,170 | 163,242 | 50,615 | 3,384 |
| earley-boyer | 27,546 | 119,088 | 95,363 | 61,480 | — |
| regexp | 4,479 | 14,141 | 14,638 | 11,570 | 728 |
| splay | 18,653 | 79,142 | 63,473 | 46,323 | 10,043 |
| navier-stokes | 21,284 | 47,245 | 41,469 | 30,719 | — |
| pdfjs | 19,872 | 78,270 | 70,733 | 60,568 | — |
| mandreel | 34,036 | 76,559 | 71,928 | 54,683 | — |
| gbemu | 72,164 | 130,658 | 149,694 | 116,665 | — |
| code-load | 23,383 | 52,169 | 47,357 | 54,219 | — |
| box2d | 36,906 | 130,669 | 131,473 | 79,160 | 15,416 |
| zlib | 39,446 | 72,219 | 100,010 | 74,909 | — |
| typescript | 43,310 | 137,844 | 119,611 | 86,094 | — |
| **geomean** | **29,256** | **77,866** | **73,413** | **46,933** | **4,678** (6) |

## Scores without a JIT (higher is better)

| | cloison | V8 `--jitless` | JSC no JIT | SpiderMonkey no JIT | QuickJS | ARK | KetteVM |
|---|---:|---:|---:|---:|---:|---:|---:|
| richards | 3,089 | 1,927 | 1,827 | 478 | 765 | 1,837 | — |
| deltablue | 2,889 | 1,970 | 1,384 | 484 | 998 | 2,232 | 1,139 |
| crypto | 3,483 | 1,403 | 1,720 | 826 | 1,174 | — | — |
| raytrace | 7,429 | 5,522 | 2,768 | 1,485 | 2,098 | 4,534 | — |
| earley-boyer | 10,226 | 8,058 | 4,695 | 1,928 | 2,721 | — | — |
| regexp | 3,387 | 3,792 | 750 | 928 | 478 | 707 | — |
| splay | 14,021 | 12,463 | 12,311 | 6,359 | 7,059 | 9,358 | 2,921 |
| navier-stokes | 5,702 | 2,283 | 2,658 | 1,469 | 2,360 | — | — |
| pdfjs | 11,716 | 10,824 | 8,637 | 5,242 | 5,927 | — | — |
| mandreel | 5,558 | 3,221 | 2,774 | 1,210 | 2,789 | — | — |
| gbemu | 16,593 | 9,755 | 8,313 | 3,664 | 8,312 | — | — |
| code-load | 28,962 | 52,517 | 44,736 | 50,062 | 20,285 | — | — |
| box2d | 9,935 | 5,894 | 6,455 | 2,327 | 4,548 | 5,929 | — |
| zlib | 4,044 | 2,401 | 2,285 | 1,427 | 2,056 | — | — |
| typescript | 30,286 | 26,753 | 17,891 | 8,154 | 14,768 | — | — |
| **geomean** | **7,806** | **5,613** | **4,308** | **2,213** | **3,018** | **3,000** (6) | **1,824** (2) |

V8, JavaScriptCore and SpiderMonkey are ahead on CodeLoad, which measures
loading code: cloison compiles an `eval`'s functions to bytecode at their
first calls, but skims every one's tokens up front. V8 is ahead on RegExp.
With the JIT, CodeLoad scores 22% less than on 2026-11-27 (29,797),
mostly the check that each for-in key still exists ("Check every for-in
key still exists", 2026-11-30), a runtime call per key; its functions
also exit and compile again more often (208 compiles, 91 before).

## Against each engine's tiers (higher is better)

Octane's scores in cloison's two tiers and in each engine capped at one
of its own, from the same runs: V8's Ignition (`--jitless`, which also
turns off its regular expression compiler), Sparkplug (`--max-opt=1`),
Maglev (`--max-opt=2`) and all its tiers (TurboFan);
JavaScriptCore's Baseline JIT (`--useDFGJIT=false`) and DFG
(`--useFTLJIT=false`); SpiderMonkey's Baseline (`--no-ion`).

| | cloison interp | cloison JIT | Ignition | Sparkplug | Maglev | TurboFan | JSC Baseline | JSC DFG | SM Baseline |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| richards | 3,089 | 41,215 | 1,927 | 1,906 | 29,347 | 61,238 | 6,425 | 17,192 | 3,484 |
| deltablue | 2,889 | 60,511 | 1,970 | 3,540 | 61,800 | 137,982 | 5,693 | 26,077 | 4,020 |
| crypto | 3,483 | 25,225 | 1,403 | 2,879 | 35,974 | 51,477 | 8,625 | 40,551 | 3,291 |
| raytrace | 7,429 | 44,399 | 5,522 | 8,533 | 98,049 | 161,170 | 10,466 | 48,839 | 9,876 |
| earley-boyer | 10,226 | 27,546 | 8,058 | 14,158 | 76,580 | 119,088 | 21,455 | 63,897 | 17,538 |
| regexp | 3,387 | 4,479 | 3,792 | 8,191 | 13,583 | 14,141 | 8,866 | 13,520 | 4,823 |
| splay | 14,021 | 18,653 | 12,463 | 12,127 | 91,245 | 79,142 | 42,190 | 84,304 | 27,277 |
| navier-stokes | 5,702 | 21,284 | 2,283 | 4,155 | 40,324 | 47,245 | 8,236 | 26,458 | 4,564 |
| pdfjs | 11,716 | 19,872 | 10,824 | 20,989 | 72,465 | 78,270 | 27,524 | 62,906 | 23,080 |
| mandreel | 5,558 | 34,036 | 3,221 | 4,911 | 54,236 | 76,559 | 9,637 | 48,017 | 6,244 |
| gbemu | 16,593 | 72,164 | 9,755 | 16,623 | 122,090 | 130,658 | 31,546 | 110,607 | 24,251 |
| code-load | 28,962 | 23,383 | 52,517 | 51,435 | 52,440 | 52,169 | 47,460 | 47,067 | 53,685 |
| box2d | 9,935 | 36,906 | 5,894 | 10,458 | 126,584 | 130,669 | 17,821 | 93,072 | 13,355 |
| zlib | 4,044 | 39,446 | 2,401 | 5,275 | 60,045 | 72,219 | 13,067 | 75,576 | 6,479 |
| typescript | 30,286 | 43,310 | 26,753 | 46,214 | 136,224 | 137,844 | 52,558 | 104,342 | 39,908 |
| **geomean** | **7,806** | **29,256** | **5,613** | **9,033** | **61,233** | **77,866** | **15,911** | **48,570** | **10,785** |

cloison's JIT, a baseline JIT that specializes on types, scores 3.2×
Sparkplug, 1.8× JavaScriptCore's Baseline and 2.7× SpiderMonkey's, and
0.48× Maglev and 0.60× DFG, the mid tiers. It is ahead of Maglev on
Richards, level on DeltaBlue, and furthest behind it on Splay (0.20×), PdfJS (0.27×),
Box2D (0.29×), TypeScript (0.32×), RegExp and EarleyBoyer (0.33× and
0.36×). cloison's interpreter is ahead of Ignition on 13 of 15 and of
Sparkplug on 5.

## Fixed work without a JIT: G instructions (lower is better)

| | cloison | V8 `--jitless` | JSC no JIT | SpiderMonkey no JIT | QuickJS | ARK | KetteVM |
|---|---:|---:|---:|---:|---:|---:|---:|
| richards | 252 | 523 | 422 | 1,903 | 578 | 476 | — |
| deltablue | 271 | 495 | 570 | 1,821 | 617 | 441 | 835 |
| crypto | 318 | 1,157 | 614 | 1,689 | 1,133 | — | — |
| raytrace | 154 | 253 | 300 | 869 | 508 | 258 | — |
| earley-boyer | 268 | 382 | 424 | 1,442 | 826 | — | — |
| regexp | 37.8 | 38.4 | 175 | 142 | 278 | 168 | — |
| splay | 47.2 | 52.8 | 40.9 | 87.4 | 51.9 | 66.9 | 134 |
| navier-stokes | 146 | 446 | 259 | 613 | 280 | — | — |
| pdfjs | 31.0 | 36.4 | 32.5 | 66.5 | 53.4 | — | — |
| mandreel | 165 | 325 | 287 | 827 | 309 | — | — |
| gbemu | 44.2 | 87.5 | 76.1 | 204 | 78.6 | — | — |
| code-load | 9.39 | 6.36 | 5.57 | 6.32 | 18.1 | — | — |
| box2d | 39.6 | 79.6 | 56.4 | 202 | 77.9 | 63.8 | — |
| zlib | 406 | 1000 | 819 | 1,541 | 871 | — | — |
| typescript | 40.8 | 61.0 | 69.3 | 191 | 78.0 | — | — |
| **geomean** | **92.9** | **157** | **150** | **361** | **213** | **184** (6) | **334** (2) |

## Fixed work with a JIT: G instructions (lower is better)

| | cloison | V8 | JSC | SpiderMonkey | ARK JIT |
|---|---:|---:|---:|---:|---:|
| richards | 26.6 | 22.8 | 19.2 | 42.1 | 170 |
| deltablue | 17.4 | 8.63 | 12.4 | 36.6 | 200 |
| crypto | 92.9 | 39.7 | 34.6 | 66.5 | — |
| raytrace | 25.2 | 8.13 | 7.92 | 23.0 | 325 |
| earley-boyer | 101 | 31.0 | 25.3 | 49.1 | — |
| regexp | 29.9 | 11.1 | 10.2 | 10.9 | 165 |
| splay | 32.6 | 9.02 | 6.50 | 7.60 | 58.0 |
| navier-stokes | 44.8 | 14.3 | 10.9 | 19.1 | — |
| pdfjs | 16.7 | 7.10 | 6.47 | 5.89 | — |
| mandreel | 24.5 | 11.3 | 11.3 | 11.7 | — |
| gbemu | 12.6 | 8.50 | 7.10 | 6.26 | — |
| code-load | 10.7 | 6.40 | 5.57 | 5.24 | — |
| box2d | 11.4 | 5.19 | 6.59 | 6.18 | 29.0 |
| zlib | 66.1 | 34.4 | 22.5 | 29.5 | — |
| typescript | 22.0 | 12.9 | 15.4 | 10.2 | — |
| **geomean** | **27.7** | **12.5** | **11.5** | **15.6** | **120** (6) |

With the JIT, cloison runs about twice the instructions of the optimizing
engines for the same work: its stencils are per bytecode instruction, and
what isn't covered by stencils (newer instructions, most runtime calls)
runs in the interpreter or the runtime.
