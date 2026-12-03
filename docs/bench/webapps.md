# Real web applications against other engines

Fifteen real, open-source applications, each bundled into one script that
runs headless (a small DOM and canvas of its own), boots, renders, and then
goes through a scripted session through its own APIs and input events. For
example: the TypeScript 6 compiler and language service (Apache-2.0) checking
a project, pdf.js (Apache-2.0) rendering documents, Excalidraw (MIT) panning
and restyling a large scene, Apache ECharts (Apache-2.0) drawing charts,
Sass (MIT) building Bootstrap, SheetJS CE (Apache-2.0) reading workbooks,
MathJax (Apache-2.0) typesetting formulas, JSNES (Apache-2.0) emulating a
console, CyberChef (Apache-2.0), PCjs (MIT) booting FreeDOS, TiddlyWiki
(BSD-3-Clause). Each app reports a hash of the work it did, checked against
a reference run.

Measured on the host and engine builds of [octane.md](octane.md) (cloison
of 2026-12-03, KetteVM on 2026-12-02, the other engines on 2026-11-11),
by `scripts/compare/webapps.py` (results in `bench/compare/webapps.tsv`):
one run per engine and app, the process's wall time from start to exit and
its peak RSS. cloison's runs are at a load of 15 to 22 (the interpreter's
and the JIT's runs side by side); the other engines' at
15 to 40 (other users' jobs on the shared host), so their times may be
somewhat pessimistic. cloison runs its `intl` build (TypeScript's
completions need `Intl.Collator`, Univer `Intl.Segmenter`).

✗ marks a run that failed (an exception, a crash, a missing feature),
≠ one that finished but did other work than the reference; neither counts
in a geomean, and a geomean over fewer apps says how many.

## In short

- cloison runs the 15 apps correctly, with or without its JIT.
- **Interpreted, it is the fastest interpreter measured**: 1.10× V8's
  Ignition, 1.39× JavaScriptCore's LLInt, 1.8× QuickJS, 1.7× ARK, 2.9×
  SpiderMonkey's interpreter (each over the apps both run), and first of
  all the interpreters on pdf.js, JSNES, ECharts, CyberChef, BeepBox,
  PCjs and SiYuan.
- **With its JIT it is 2.5 times as fast as ARK's JIT**, and 4 to 5
  times slower than V8, JavaScriptCore and SpiderMonkey (4.1 to 4.9; Univer
  4.7 to 6.6).
- The JIT gains less here than on Octane (1.42× over the interpreter,
  geomean): compiled code exits to the interpreter at an instruction that
  has no stencil, and generators and async functions run interpreted.

## Wall time with a JIT, seconds (lower is better)

| | cloison | V8 | JSC | SpiderMonkey | ARK JIT |
|---|---:|---:|---:|---:|---:|
| excalidraw | 54.4 | 9.77 | 9.40 | 9.81 | ✗ |
| pdfjs | 62.0 | 11.8 | 9.70 | 12.2 | ✗ |
| typescript | 79.7 | 12.5 | 16.9 | 19.1 | ✗ |
| jsnes | 46.5 | 9.00 | 9.07 | 15.0 | 125 |
| sass | 50.1 | 7.23 | 8.05 | 10.7 | 73.3 |
| sheetjs | 52.3 | 13.6 | 14.6 | 13.8 | 684 |
| echarts | 37.2 | 8.28 | 9.83 | 10.3 | 88.1 |
| mathjax | 16.4 | 3.23 | 3.65 | 3.77 | 24.4 |
| snap | 52.2 | 10.2 | 8.34 | 11.0 | ✗ |
| cyberchef | 18.0 | 7.18 | 9.60 | 6.80 | ✗ |
| beepbox | 14.8 | 2.24 | 2.91 | 2.33 | 29.2 |
| pcjs | 20.8 | 4.10 | 2.89 | 5.57 | 36.9 |
| univer | 439 | 76.3 | 66.1 | 93.6 | ✗ |
| siyuan | 37.5 | 9.09 | 8.85 | 10.1 | 79.2 |
| tiddlywiki | 32.2 | 8.22 | ≠ | 9.80 | ✗ |
| **geomean** | **42.9** | **8.73** | **9.01** (14) | **10.4** | **76.3** (8) |

## Wall time without a JIT, seconds (lower is better)

| | cloison | V8 `--jitless` | JSC no JIT | SpiderMonkey no JIT | QuickJS | ARK |
|---|---:|---:|---:|---:|---:|---:|
| excalidraw | 60.3 | 59.0 | 64.9 | 150 | ✗ | ≠ |
| pdfjs | 96.0 | 141 | 142 | 320 | 197 | ✗ |
| typescript | 83.7 | 75.7 | 96.7 | 201 | ✗ | 91.8 |
| jsnes | 142 | 262 | 250 | 665 | 326 | 276 |
| sass | 65.2 | 58.0 | 74.2 | 175 | 140 | 69.6 |
| sheetjs | 68.8 | 54.4 | 94.0 | 132 | 105 | 533 |
| echarts | 98.9 | 206 | 185 | 435 | ✗ | 157 |
| mathjax | 13.8 | 14.6 | 13.8 | 47.7 | 15.1 | 11.5 |
| snap | 46.5 | 43.9 | 66.4 | 146 | 89.3 | ✗ |
| cyberchef | 36.8 | 57.3 | 80.2 | 96.0 | 79.2 | ✗ |
| beepbox | 28.8 | 38.7 | 43.7 | 91.1 | 54.6 | 61.9 |
| pcjs | 43.1 | 48.7 | 52.2 | 155 | 68.4 | 73.3 |
| univer | 551 | 442 | 663 | 1,473 | ✗ | ✗ |
| siyuan | 41.5 | 43.4 | 66.8 | 110 | 84.5 | 61.6 |
| tiddlywiki | 30.1 | 16.9 | ≠ | 44.3 | ✗ | ✗ |
| **geomean** | **61.1** | **66.9** | **89.6** (14) | **175** | **89.2** (10) | **92.1** (9) |

KetteVM (of 2026-12-01) runs none of the apps yet: thirteen stop at their
first regular expression, which it doesn't compile, and Excalidraw and
Univer at a bytecode operand too large for its two bytes.

## Since the runs of 2026-11-11

Since the runs of 2026-11-11 (cloison of 2026-11-09), the interpreter's
geomean over the 11 apps that ran then went from 101 s to 61 s and the
JIT's from 97 s to 47 s: array
destructuring, `for…of` and spread skip the iterator protocol while
arrays' iteration is untouched (Excalidraw 164 s → 66 s), for-in is
linear on large objects (SheetJS 13 minutes → 70 s), string slices share
their text (CyberChef), and compiled code keeps typed-array and indexed
stores on fast paths after a buffer is detached or an array frozen
(ECharts with the JIT 110 s → 54 s).

On 2026-11-14 the four other apps came to do the reference's work: a
loop's block-scoped variables that closures use are a binding per
iteration in functions with more variables than registers too (Snap!),
`Math.pow` is correctly rounded but for one ulp (BeepBox's audio),
`localeCompare` goes through `Intl.Collator` (TiddlyWiki), and
`Intl.Segmenter` is there (Univer). Over the 15 apps the geomeans are
64 s interpreted and 51 s with the JIT.

On 2026-11-15 they are 61 s and 47 s: the builtins' common paths (key
lists and JSON, strings, arrays' results, typed arrays' bulk copies),
regular expression searches that skip where no match can start
(CyberChef 24 s → 17 s with the JIT, 44 s → 36 s without) and bound
functions as native objects. Interpreted, cloison is 1.09× V8's Ignition
(1.04× before).

On 2026-11-27 they are 61 s and 46 s. The JIT's entries and its calls
through the runtime take less native stack, so ECharts' deep calls run
compiled past where they used to hit the compiled calls' limit (ECharts
with the JIT 50 s → 38 s), and `instanceof` walks a prototype chain
inline unless a proxy is on it. (pdf.js's 83 s → 70 s with the JIT is the
host's load: its instructions are within 0.2%.)

On 2026-12-03 they are 61 s and 43 s. With the JIT, PCjs went from 33 s
to 21 s and SheetJS from 63 s to 52 s, with the JIT's changes since
2026-11-27. Interpreted, Sass (61 s → 65 s) and
PCjs (40 s → 43 s) look slower: run again at a lower load, they took
60 s and 42 s.

## Open issues

- **Univer** is the slowest against the JIT engines (439 s, V8 76 s): its
  hot paths are in functions with exception handlers, which compiled code
  doesn't call directly, and in object spread and iterator instructions
  without stencils.
- Peak memory is about 1.2 times V8's and SpiderMonkey's here: see
  [memory.md](memory.md).
