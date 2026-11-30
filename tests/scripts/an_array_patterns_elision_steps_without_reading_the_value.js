// An array pattern's elision steps its iterator with IteratorStep, which
// reads the result's `done`, not its `value` (ECMA-262 8.6.2,
// IteratorBindingInitialization and 13.15.5.5 `Elision`); a binding
// element, IteratorStepValue, reads both. cloison read `value` for
// elisions too. Arrays, strings and maps (whose steps nothing sees) and
// a generator closed after its pattern. The builtin array iterators and
// matchAll's, stepped by a shortcut, took the elision's step for the
// end of the iteration, and the elements after it were undefined.
// The expected value is V8's and engine262's (SpiderMonkey,
// JavaScriptCore and QuickJS read `value` too).
// expect: reads 4,1,1,1,1,1,,2,1,2,4,b,3:4,ok,closed,2,20,1,1,2,3,6,4501500

var r = [];
var n = 0;
var it = { [Symbol.iterator]() { return { next() {
  return { done: false, get value() { n++; return 1; } } } }; } };
var [, a] = it;
var b; [, b] = it;
var [, , c, , d] = it;
r.push("reads " + n, a, b, c, d);
var steps = 0, done = { [Symbol.iterator]() { var i = 0; return { next() { steps++; return { done: i++ >= 1, get value() { n++; return i } } } } } };
n = 0;
var [x, , , y] = done;
r.push(x, y, steps, n);
var [, e1, , e2] = [1, 2, 3, 4];
var [, s1] = "ab";
var [, m1] = new Map([[1, 2], [3, 4]]);
r.push(e1, e2, s1, m1.join(":"));
var [,] = it;
r.push("ok");
function* g() { try { yield 1; yield 2; yield 3 } finally { r.push("closed") } }
var [, g2] = g();
r.push(g2);
var [, v1] = [10, 20].values();
var [, k1] = [10, 20].keys();
var [, ...en] = [1, 2].entries();
var [, ma] = "aXbXc".matchAll(/X/g);
var [, , v3, ...vr] = [4, 5, 6].values();
r.push(v1, k1, en.join(";"), ma.index, v3 + vr.length);
// (Compiled too.)
var sum = 0;
for (var i = 0; i < 3000; i++) { var [, hot] = [i, i + 1].values(); sum += hot; }
r.push(sum);
r.join();
