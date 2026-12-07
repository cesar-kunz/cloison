# Memory and size against other engines

Measured on the host and engine builds of [octane.md](octane.md) (Octane and
the empty script: every engine on 2026-12-07, cloison of that day, but
ARK, on 2026-11-11; the web apps: cloison on 2026-12-07, the other
engines on 2026-11-11).
Peak RSS is `/usr/bin/time`'s maximum resident set, one run each; the
empty script's figures are by `scripts/compare/startup.py` (`bench/compare/startup.tsv`).

## In short

- **One 7.2 MB static binary, no other files**, against 36 to 45 MB plus ICU
  data or libraries for V8, JavaScriptCore, SpiderMonkey and ARK.
- **An empty script runs in 2.0 ms and 4.5 MB**, next to QuickJS (1.5 ms,
  3.0 MB) and 5 to 12 times faster and 3.7 to 14 times smaller than V8,
  JavaScriptCore, SpiderMonkey and ARK.
- **Octane's peak RSS with the JIT is 73 MB** (geomean), about V8's (66) and
  SpiderMonkey's (81), a third of JavaScriptCore's (219); **without a JIT
  51 MB**, below every engine but QuickJS, which counts references.
- On the web apps the peak is about 1.2 times V8's and SpiderMonkey's (JIT
  geomean 469 MB against 379 and 381, JavaScriptCore 715): objects take 2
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
  2026-12-03; 469 MB on 2026-12-07, with more of each app compiled.)

## Size and an empty script

| | cloison | V8 | JSC | SpiderMonkey | QuickJS | KetteVM | ARK |
|---|---:|---:|---:|---:|---:|---:|---:|
| binary, stripped, MB | 7.2 | 35.6 | 0.5 + 36.3 library | 44.7 | 2.9 | 4.7 | 0.03 + 45.2 library |
| other files it needs | — | 10.8 MB ICU data | 39 MB ICU libraries | 3 NSPR libraries | — | — | ICU data |
| linked | static | dynamic | dynamic | dynamic | dynamic (libc) | dynamic (libc) | dynamic |
| empty script: wall ms | 2.02 | 12.9 | 14.1 | 10.9 | 1.48 | 2.52 | 25.1 |
| empty script: million instructions | 6.8 | 30.4 | 79.1 | 49.4 | 4.0 | 9.3 | 88.5 |
| empty script: RSS MB | 4.5 | 16.5 | 32.2 | 19.5 | 3.0 | 5.2 | 62.2 |

cloison's `intl` build (`Intl.Collator` on ICU4X) is 7.5 MB, its locale
data a file read at run time. V8, JavaScriptCore and SpiderMonkey carry all
of `Intl`; cloison, QuickJS and KetteVM don't, much of the difference.

## Octane's fixed work, peak RSS in MB, with a JIT (lower is better)

| | cloison | V8 | JSC | SpiderMonkey | ARK JIT |
|---|---:|---:|---:|---:|---:|
| richards | 16.5 | 30.0 | 78.3 | 24.8 | 101 |
| deltablue | 57.8 | 35.8 | 319 | 50.3 | 125 |
| crypto | 21.8 | 33.0 | 172 | 31.5 | — |
| raytrace | 48.8 | 38.2 | 331 | 33.2 | 112 |
| earley-boyer | 119 | 94.4 | 345 | 172 | — |
| regexp | 52.5 | 50.0 | 353 | 36.4 | 153 |
| splay | 461 | 222 | 735 | 362 | 603 |
| navier-stokes | 11.2 | 33.0 | 49.5 | 26.2 | — |
| pdfjs | 164 | 136 | 377 | 201 | — |
| mandreel | 128 | 79.9 | 232 | 107 | — |
| gbemu | 89.0 | 67.5 | 117 | 70.5 | — |
| code-load | 178 | 104 | 202 | 144 | — |
| box2d | 42.2 | 52.3 | 103 | 75.2 | 119 |
| zlib | 66.7 | 52.9 | 210 | 135 | — |
| typescript | 313 | 184 | 444 | 253 | — |
| **geomean** | **73.3** | **65.7** | **219** | **81.1** | **158** (6) |

## Octane's fixed work, peak RSS in MB, without a JIT

| | cloison | V8 `--jitless` | JSC no JIT | SpiderMonkey no JIT | QuickJS | ARK | KetteVM |
|---|---:|---:|---:|---:|---:|---:|---:|
| richards | 14.2 | 18.0 | 57.8 | 21.0 | 12.0 | 65.2 | — |
| deltablue | 33.0 | 22.5 | 64.1 | 65.6 | 12.0 | 94.5 | 20.3 |
| crypto | 15.8 | 23.2 | 65.5 | 31.8 | 11.2 | — | — |
| raytrace | 20.2 | 35.2 | 294 | 75.8 | 11.2 | 78.8 | — |
| earley-boyer | 95.4 | 85.5 | 295 | 168 | 17.7 | — | — |
| regexp | 27.8 | 30.8 | 126 | 35.0 | 11.2 | 119 | — |
| splay | 379 | 243 | 302 | 386 | 144 | 523 | 780 |
| navier-stokes | 12.0 | 24.8 | 29.2 | 22.5 | 11.2 | — | — |
| pdfjs | 132 | 122 | 294 | 176 | 39.2 | — | — |
| mandreel | 128 | 64.9 | 117 | 90.0 | 57.0 | — | — |
| gbemu | 77.9 | 81.8 | 62.4 | 81.5 | 22.5 | — | — |
| code-load | 168 | 98.2 | 185 | 142 | 74.2 | — | — |
| box2d | 30.2 | 102 | 61.2 | 93.0 | 12.0 | 81.0 | — |
| zlib | 17.3 | 22.5 | 33.0 | 24.7 | 134 | — | — |
| typescript | 196 | 172 | 164 | 208 | 140 | — | — |
| **geomean** | **51.0** | **55.1** | **108** | **75.5** | **27.9** | **116** (6) | **126** (2) |

## The web apps, peak RSS in MB, with a JIT ([webapps.md](webapps.md))

| | cloison | V8 | JSC | SpiderMonkey | ARK JIT |
|---|---:|---:|---:|---:|---:|
| excalidraw | 574 | 636 | 1,120 | 420 | ✗ |
| pdfjs | 778 | 989 | 1,210 | 797 | ✗ |
| typescript | 1,244 | 726 | 2,785 | 1,262 | ✗ |
| jsnes | 146 | 196 | 285 | 269 | 196 |
| sass | 396 | 314 | 695 | 241 | 354 |
| sheetjs | 1,294 | 612 | 1,332 | 631 | 1,581 |
| echarts | 377 | 492 | 631 | 323 | 523 |
| mathjax | 485 | 212 | 486 | 215 | 351 |
| snap | 283 | 229 | 564 | 368 | ✗ |
| cyberchef | 713 | 514 | 944 | 398 | ✗ |
| beepbox | 164 | 133 | 236 | 157 | 242 |
| pcjs | 136 | 98.4 | 153 | 142 | 172 |
| univer | 852 | 772 | 2,100 | 907 | ✗ |
| siyuan | 531 | 348 | 736 | 308 | 306 |
| tiddlywiki | 770 | 653 | ≠ | 477 | ✗ |
| **geomean** | **469** | **379** | **715** (14) | **381** | **356** (8) |

## The web apps, peak RSS in MB, without a JIT

| | cloison | V8 `--jitless` | JSC no JIT | SpiderMonkey no JIT | QuickJS | ARK |
|---|---:|---:|---:|---:|---:|---:|
| excalidraw | 568 | 520 | 439 | 324 | ✗ | ≠ |
| pdfjs | 740 | 501 | 343 | 641 | 308 | ✗ |
| typescript | 941 | 794 | 426 | 648 | ✗ | 529 |
| jsnes | 129 | 168 | 184 | 216 | 35.1 | 122 |
| sass | 262 | 234 | 194 | 222 | 152 | 324 |
| sheetjs | 1,204 | 596 | 505 | 668 | 652 | 1,533 |
| echarts | 291 | 447 | 265 | 273 | ✗ | 394 |
| mathjax | 457 | 186 | 335 | 177 | 130 | 386 |
| snap | 212 | 221 | 363 | 313 | 183 | ✗ |
| cyberchef | 642 | 455 | 462 | 398 | 216 | ✗ |
| beepbox | 138 | 113 | 98.5 | 144 | 62.9 | 189 |
| pcjs | 100 | 78.7 | 113 | 127 | 28.1 | 134 |
| univer | 798 | 687 | 674 | 756 | ✗ | ✗ |
| siyuan | 382 | 254 | 266 | 226 | 180 | 236 |
| tiddlywiki | 785 | 485 | ≠ | 394 | ✗ | ✗ |
| **geomean** | **397** | **316** | **293** (14) | **316** | **133** (10) | **313** (9) |

TypeScript's peak varies from run to run with the concurrent collector's
timing (4.4 GB with the JIT and 2.5 GB without on 2026-11-13): these
runs have 1.24 and 0.94 GB. On Octane, TypeScript's interpreted peak
varies too: 196 MB in the table above, 263 MB on 2026-12-03 and 200 MB
in three runs after it (162 to 187 MB with the collector stopping the
world).
