# Memory and size against other engines

Measured on the host and engine builds of [octane.md](octane.md) (cloison
of 2026-11-27, KetteVM on 2026-12-02; the other engines on 2026-11-11).
Peak RSS is `/usr/bin/time`'s maximum resident set, one run each; the
empty script's figures are by `scripts/compare/startup.py` (`bench/compare/startup.tsv`).

## In short

- **One 6.5 MB static binary, no other files**, against 36 to 45 MB plus ICU
  data or libraries for V8, JavaScriptCore, SpiderMonkey and ARK.
- **An empty script runs in 2.2 ms and 4.5 MB**, next to QuickJS (1.5 ms,
  3.0 MB) and 5 to 12 times faster and 3.7 to 14 times smaller than V8,
  JavaScriptCore, SpiderMonkey and ARK.
- **Octane's peak RSS with the JIT is 72 MB** (geomean), about V8's (67) and
  SpiderMonkey's (82), a third of JavaScriptCore's (218); **without a JIT
  50 MB**, below every engine but QuickJS, which counts references.
- On the web apps the peak is about 1.2 times V8's and SpiderMonkey's (JIT
  geomean 464 MB against 379 and 381, JavaScriptCore 715): objects take 2
  to 4 times V8's bytes (V8 compresses pointers to 4 bytes), and the
  collector's blocks stay fragmented. Evacuation of fragmented blocks
  (`docs/gc.md`) took 5 to 24% off the peaks of the apps that fragment most.
- Over the 11 apps that ran on 2026-11-13 that geomean was 765 MB then
  and 477 MB on 2026-11-15. Full collections now hold the
  cells that compiled code and inline caches embed weakly, and retire
  the code whose cells died (`docs/gc.md`, "Compiled code's cells"):
  TypeScript's peak went from 4.4 GB to 1.6 GB, ECharts' from 1.26 GB to
  0.37 GB, Excalidraw's from 1.09 GB to 0.73 GB, Sass's from 646 MB to
  468 MB, at the same run times. Then a full collection starts when the
  heap grew by half its live size, big keyed tables are dictionary
  objects (no shape per key), and the front end's memory goes back to
  the system before the run (`docs/gc.md`, "Pacing";
  `docs/object-model.md`, "Deletes and dictionary mode"): 554 MB to
  489 MB, Univer's peak from 1.10 GB to 0.79 GB, pdf.js's from 1.05 GB
  to 0.75 GB, CyberChef's from 857 MB to 682 MB. (489 MB on 2026-11-14;
  the builtins' changes since are within the runs' spread, as are the
  JIT's frame changes of 2026-11-26: 464 MB on 2026-11-27.)

## Size and an empty script

| | cloison | V8 | JSC | SpiderMonkey | QuickJS | KetteVM | ARK |
|---|---:|---:|---:|---:|---:|---:|---:|
| binary, stripped, MB | 6.5 | 35.6 | 0.5 + 36.3 library | 44.7 | 2.9 | 4.7 | 0.03 + 45.2 library |
| other files it needs | — | 10.8 MB ICU data | 39 MB ICU libraries | 3 NSPR libraries | — | — | ICU data |
| linked | static | dynamic | dynamic | dynamic | dynamic (libc) | dynamic (libc) | dynamic |
| empty script: wall ms | 2.15 | 13.1 | 15.0 | 11.4 | 1.45 | 2.48 | 25.1 |
| empty script: million instructions | 6.6 | 30.8 | 79.2 | 49.5 | 4.0 | 9.3 | 88.5 |
| empty script: RSS MB | 4.5 | 16.5 | 31.5 | 19.5 | 3.0 | 5.2 | 62.2 |

cloison's `intl` build (`Intl.Collator` on ICU4X) is 6.7 MB, its locale
data a file read at run time. V8, JavaScriptCore and SpiderMonkey carry all
of `Intl`; cloison, QuickJS and KetteVM don't, much of the difference.

## Octane's fixed work, peak RSS in MB, with a JIT (lower is better)

| | cloison | V8 | JSC | SpiderMonkey | ARK JIT |
|---|---:|---:|---:|---:|---:|
| richards | 15.8 | 30.8 | 78.5 | 25.5 | 101 |
| deltablue | 58.5 | 38.9 | 319 | 49.6 | 125 |
| crypto | 19.5 | 34.5 | 170 | 34.5 | — |
| raytrace | 48.0 | 35.2 | 333 | 32.5 | 112 |
| earley-boyer | 118 | 98.1 | 345 | 175 | — |
| regexp | 51.0 | 47.1 | 354 | 36.3 | 153 |
| splay | 458 | 247 | 728 | 361 | 603 |
| navier-stokes | 11.2 | 33.0 | 48.0 | 26.2 | — |
| pdfjs | 155 | 137 | 378 | 202 | — |
| mandreel | 128 | 80.7 | 236 | 110 | — |
| gbemu | 87.6 | 70.8 | 117 | 69.4 | — |
| code-load | 166 | 106 | 200 | 144 | — |
| box2d | 42.3 | 52.8 | 102 | 73.3 | 119 |
| zlib | 65.1 | 53.3 | 210 | 135 | — |
| typescript | 309 | 180 | 446 | 251 | — |
| **geomean** | **71.5** | **66.7** | **218** | **81.6** | **158** (6) |

## Octane's fixed work, peak RSS in MB, without a JIT

| | cloison | V8 `--jitless` | JSC no JIT | SpiderMonkey no JIT | QuickJS | ARK | KetteVM |
|---|---:|---:|---:|---:|---:|---:|---:|
| richards | 13.5 | 18.8 | 57.0 | 21.0 | 11.2 | 65.2 | — |
| deltablue | 32.2 | 23.2 | 65.2 | 64.9 | 11.2 | 94.5 | 16.5 |
| crypto | 15.8 | 21.8 | 65.6 | 29.5 | 11.2 | — | — |
| raytrace | 19.5 | 36.8 | 291 | 74.2 | 11.2 | 78.8 | — |
| earley-boyer | 95.0 | 85.5 | 294 | 170 | 17.0 | — | — |
| regexp | 27.0 | 30.8 | 128 | 37.3 | 11.2 | 119 | — |
| splay | 369 | 274 | 303 | 389 | 144 | 523 | 786 |
| navier-stokes | 12.0 | 24.8 | 29.2 | 22.5 | 11.2 | — | — |
| pdfjs | 130 | 122 | 298 | 177 | 38.9 | — | — |
| mandreel | 128 | 62.2 | 115 | 89.2 | 56.8 | — | — |
| gbemu | 77.4 | 81.8 | 62.5 | 80.5 | 23.2 | — | — |
| code-load | 165 | 101 | 185 | 143 | 74.2 | — | — |
| box2d | 29.8 | 103 | 61.1 | 93.0 | 12.0 | 81.0 | — |
| zlib | 16.0 | 24.0 | 33.0 | 25.3 | 134 | — | — |
| typescript | 195 | 168 | 173 | 207 | 137 | — | — |
| **geomean** | **49.9** | **55.9** | **108** | **75.5** | **27.6** | **116** (6) | **114** (2) |

## The web apps, peak RSS in MB, with a JIT ([webapps.md](webapps.md))

| | cloison | V8 | JSC | SpiderMonkey | ARK JIT |
|---|---:|---:|---:|---:|---:|
| excalidraw | 552 | 636 | 1,120 | 420 | ✗ |
| pdfjs | 740 | 989 | 1,210 | 797 | ✗ |
| typescript | 1,184 | 726 | 2,785 | 1,262 | ✗ |
| jsnes | 136 | 196 | 285 | 269 | 196 |
| sass | 412 | 314 | 695 | 241 | 354 |
| sheetjs | 1,311 | 612 | 1,332 | 631 | 1,581 |
| echarts | 469 | 492 | 631 | 323 | 523 |
| mathjax | 478 | 212 | 486 | 215 | 351 |
| snap | 335 | 229 | 564 | 368 | ✗ |
| cyberchef | 650 | 514 | 944 | 398 | ✗ |
| beepbox | 171 | 133 | 236 | 157 | 242 |
| pcjs | 138 | 98.4 | 153 | 142 | 172 |
| univer | 767 | 772 | 2,100 | 907 | ✗ |
| siyuan | 457 | 348 | 736 | 308 | 306 |
| tiddlywiki | 691 | 653 | ≠ | 477 | ✗ |
| **geomean** | **464** | **379** | **715** (14) | **381** | **356** (8) |

## The web apps, peak RSS in MB, without a JIT

| | cloison | V8 `--jitless` | JSC no JIT | SpiderMonkey no JIT | QuickJS | ARK |
|---|---:|---:|---:|---:|---:|---:|
| excalidraw | 580 | 520 | 439 | 324 | ✗ | ≠ |
| pdfjs | 746 | 501 | 343 | 641 | 308 | ✗ |
| typescript | 1,268 | 794 | 426 | 648 | ✗ | 529 |
| jsnes | 122 | 168 | 184 | 216 | 35.1 | 122 |
| sass | 304 | 234 | 194 | 222 | 152 | 324 |
| sheetjs | 1,237 | 596 | 505 | 668 | 652 | 1,533 |
| echarts | 308 | 447 | 265 | 273 | ✗ | 394 |
| mathjax | 469 | 186 | 335 | 177 | 130 | 386 |
| snap | 280 | 221 | 363 | 313 | 183 | ✗ |
| cyberchef | 646 | 455 | 462 | 398 | 216 | ✗ |
| beepbox | 151 | 113 | 98.5 | 144 | 62.9 | 189 |
| pcjs | 101 | 78.7 | 113 | 127 | 28.1 | 134 |
| univer | 762 | 687 | 674 | 756 | ✗ | ✗ |
| siyuan | 409 | 254 | 266 | 226 | 180 | 236 |
| tiddlywiki | 775 | 485 | ≠ | 394 | ✗ | ✗ |
| **geomean** | **422** | **316** | **293** (14) | **316** | **133** (10) | **313** (9) |

TypeScript's peak varies from run to run with the concurrent collector's
timing (4.4 GB with the JIT and 2.5 GB without on 2026-11-13): these
runs have 1.18 and 1.27 GB.
