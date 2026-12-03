# Memory and size against other engines

Measured on the host and engine builds of [octane.md](octane.md) (Octane and
the empty script: every engine on 2026-12-03, cloison of that day, but
ARK, on 2026-11-11; the web apps: cloison on 2026-12-03, the other
engines on 2026-11-11).
Peak RSS is `/usr/bin/time`'s maximum resident set, one run each; the
empty script's figures are by `scripts/compare/startup.py` (`bench/compare/startup.tsv`).

## In short

- **One 7.1 MB static binary, no other files**, against 36 to 45 MB plus ICU
  data or libraries for V8, JavaScriptCore, SpiderMonkey and ARK.
- **An empty script runs in 2.2 ms and 4.5 MB**, next to QuickJS (1.5 ms,
  3.0 MB) and 5 to 11 times faster and 3.7 to 14 times smaller than V8,
  JavaScriptCore, SpiderMonkey and ARK.
- **Octane's peak RSS with the JIT is 73 MB** (geomean), about V8's (67) and
  SpiderMonkey's (81), a third of JavaScriptCore's (218); **without a JIT
  51 MB**, below every engine but QuickJS, which counts references.
- On the web apps the peak is about 1.2 times V8's and SpiderMonkey's (JIT
  geomean 449 MB against 379 and 381, JavaScriptCore 715): objects take 2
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
  JIT's frame changes of 2026-11-26: 464 MB on 2026-11-27, 449 MB on
  2026-12-03.)

## Size and an empty script

| | cloison | V8 | JSC | SpiderMonkey | QuickJS | KetteVM | ARK |
|---|---:|---:|---:|---:|---:|---:|---:|
| binary, stripped, MB | 7.1 | 35.6 | 0.5 + 36.3 library | 44.7 | 2.9 | 4.7 | 0.03 + 45.2 library |
| other files it needs | — | 10.8 MB ICU data | 39 MB ICU libraries | 3 NSPR libraries | — | — | ICU data |
| linked | static | dynamic | dynamic | dynamic | dynamic (libc) | dynamic (libc) | dynamic |
| empty script: wall ms | 2.21 | 14.3 | 17.1 | 12.1 | 1.47 | 2.72 | 25.1 |
| empty script: million instructions | 6.7 | 30.5 | 79.1 | 49.5 | 4.0 | 9.4 | 88.5 |
| empty script: RSS MB | 4.5 | 16.5 | 31.5 | 19.5 | 3.0 | 6.0 | 62.2 |

cloison's `intl` build (`Intl.Collator` on ICU4X) is 7.3 MB, its locale
data a file read at run time. V8, JavaScriptCore and SpiderMonkey carry all
of `Intl`; cloison, QuickJS and KetteVM don't, much of the difference.

## Octane's fixed work, peak RSS in MB, with a JIT (lower is better)

| | cloison | V8 | JSC | SpiderMonkey | ARK JIT |
|---|---:|---:|---:|---:|---:|
| richards | 15.8 | 29.2 | 77.1 | 24.8 | 101 |
| deltablue | 58.5 | 37.4 | 316 | 48.3 | 125 |
| crypto | 21.0 | 33.0 | 171 | 33.8 | — |
| raytrace | 48.0 | 36.7 | 334 | 32.9 | 112 |
| earley-boyer | 120 | 97.4 | 347 | 173 | — |
| regexp | 51.8 | 50.1 | 351 | 36.2 | 153 |
| splay | 446 | 214 | 733 | 358 | 603 |
| navier-stokes | 12.0 | 33.0 | 48.8 | 26.2 | — |
| pdfjs | 159 | 133 | 370 | 205 | — |
| mandreel | 128 | 81.4 | 233 | 108 | — |
| gbemu | 88.9 | 73.5 | 118 | 71.9 | — |
| code-load | 174 | 104 | 202 | 145 | — |
| box2d | 41.8 | 62.2 | 100 | 75.3 | 119 |
| zlib | 66.0 | 55.8 | 210 | 136 | — |
| typescript | 311 | 178 | 440 | 245 | — |
| **geomean** | **72.7** | **66.8** | **218** | **81.4** | **158** (6) |

## Octane's fixed work, peak RSS in MB, without a JIT

| | cloison | V8 `--jitless` | JSC no JIT | SpiderMonkey no JIT | QuickJS | ARK | KetteVM |
|---|---:|---:|---:|---:|---:|---:|---:|
| richards | 14.2 | 20.2 | 57.0 | 21.0 | 11.2 | 65.2 | — |
| deltablue | 33.0 | 23.2 | 63.6 | 61.8 | 11.2 | 94.5 | 18.4 |
| crypto | 15.8 | 22.5 | 62.6 | 31.3 | 12.0 | — | — |
| raytrace | 18.8 | 37.5 | 295 | 75.0 | 12.0 | 78.8 | — |
| earley-boyer | 93.6 | 85.5 | 294 | 169 | 17.9 | — | — |
| regexp | 28.5 | 30.8 | 126 | 35.0 | 12.0 | 119 | — |
| splay | 362 | 274 | 304 | 379 | 144 | 523 | 785 |
| navier-stokes | 12.0 | 24.0 | 29.2 | 22.5 | 12.0 | — | — |
| pdfjs | 131 | 121 | 290 | 188 | 39.9 | — | — |
| mandreel | 128 | 63.9 | 115 | 90.7 | 57.0 | — | — |
| gbemu | 78.4 | 81.8 | 63.4 | 80.5 | 23.2 | — | — |
| code-load | 165 | 99.8 | 184 | 142 | 74.2 | — | — |
| box2d | 30.6 | 104 | 62.2 | 93.0 | 12.0 | 81.0 | — |
| zlib | 16.5 | 23.2 | 33.8 | 25.3 | 134 | — | — |
| typescript | 263 | 168 | 172 | 206 | 140 | — | — |
| **geomean** | **51.4** | **56.2** | **108** | **75.4** | **28.3** | **116** (6) | **120** (2) |

## The web apps, peak RSS in MB, with a JIT ([webapps.md](webapps.md))

| | cloison | V8 | JSC | SpiderMonkey | ARK JIT |
|---|---:|---:|---:|---:|---:|
| excalidraw | 620 | 636 | 1,120 | 420 | ✗ |
| pdfjs | 759 | 989 | 1,210 | 797 | ✗ |
| typescript | 1,234 | 726 | 2,785 | 1,262 | ✗ |
| jsnes | 127 | 196 | 285 | 269 | 196 |
| sass | 407 | 314 | 695 | 241 | 354 |
| sheetjs | 1,248 | 612 | 1,332 | 631 | 1,581 |
| echarts | 377 | 492 | 631 | 323 | 523 |
| mathjax | 487 | 212 | 486 | 215 | 351 |
| snap | 273 | 229 | 564 | 368 | ✗ |
| cyberchef | 671 | 514 | 944 | 398 | ✗ |
| beepbox | 159 | 133 | 236 | 157 | 242 |
| pcjs | 134 | 98.4 | 153 | 142 | 172 |
| univer | 780 | 772 | 2,100 | 907 | ✗ |
| siyuan | 435 | 348 | 736 | 308 | 306 |
| tiddlywiki | 673 | 653 | ≠ | 477 | ✗ |
| **geomean** | **449** | **379** | **715** (14) | **381** | **356** (8) |

## The web apps, peak RSS in MB, without a JIT

| | cloison | V8 `--jitless` | JSC no JIT | SpiderMonkey no JIT | QuickJS | ARK |
|---|---:|---:|---:|---:|---:|---:|
| excalidraw | 544 | 520 | 439 | 324 | ✗ | ≠ |
| pdfjs | 723 | 501 | 343 | 641 | 308 | ✗ |
| typescript | 965 | 794 | 426 | 648 | ✗ | 529 |
| jsnes | 128 | 168 | 184 | 216 | 35.1 | 122 |
| sass | 278 | 234 | 194 | 222 | 152 | 324 |
| sheetjs | 1,226 | 596 | 505 | 668 | 652 | 1,533 |
| echarts | 292 | 447 | 265 | 273 | ✗ | 394 |
| mathjax | 444 | 186 | 335 | 177 | 130 | 386 |
| snap | 203 | 221 | 363 | 313 | 183 | ✗ |
| cyberchef | 648 | 455 | 462 | 398 | 216 | ✗ |
| beepbox | 134 | 113 | 98.5 | 144 | 62.9 | 189 |
| pcjs | 99.6 | 78.7 | 113 | 127 | 28.1 | 134 |
| univer | 717 | 687 | 674 | 756 | ✗ | ✗ |
| siyuan | 365 | 254 | 266 | 226 | 180 | 236 |
| tiddlywiki | 771 | 485 | ≠ | 394 | ✗ | ✗ |
| **geomean** | **391** | **316** | **293** (14) | **316** | **133** (10) | **313** (9) |

TypeScript's peak varies from run to run with the concurrent collector's
timing (4.4 GB with the JIT and 2.5 GB without on 2026-11-13): these
runs have 1.23 and 0.96 GB. On Octane, TypeScript's interpreted peak
in the table above (263 MB) was 200 MB in three runs again (162 to
187 MB with the collector stopping the world).
