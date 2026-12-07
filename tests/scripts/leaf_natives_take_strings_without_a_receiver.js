// Leaf natives of one or two arguments (`Math.atan2`) called with strings
// (converted to numbers, which runs no JS) and without a receiver
// (`isNaN(x)`, a `CallUndefined`), in the interpreter and compiled code:
// cons strings, strings that aren't numbers, and other cells (an object
// with `valueOf`, a symbol), which take the general call. Expected value
// from V8 (sm, jsc and qjs agree).
// expect: 1500,3000,206,4500,3000,3.141592653589793,2,NaN,1,true,9,TypeError,7

function f(s) { return isNaN(s) ? 1 : 0; }
function g(s) { return Math.floor(s); }
function h(s) { return isFinite(s); }
var a = 0, b = 0, c = 0, d = 0;
for (var i = 0; i < 3000; i++) {
    a += f(i & 1 ? "x" + i : "" + i);
    b += g(("" + i) + ".5") - i + 1;
    if (h(i % 3 ? "1e" + i : "-")) c++;
    d += Number.isNaN("x") ? 0 : g(i & 1 ? "1.5" : 2);
}
var e = 0;
function at2(y, x) { return Math.atan2(y, x); }
for (var i = 0; i < 3000; i++) e += at2(i & 1 ? "1" : 1, "" + (i & 3)) > 0 ? 1 : 0;
var sym;
try { f(Symbol()); } catch (e) { sym = e.constructor.name; }
var out = [a, b, c, d, e, at2("0", "-1"), g(" 2.9 "), g("x"), f("abc" + "def"), h("12"), g({ valueOf() { return 9.5; } }), sym];
out.concat(Math.max("7")).join()
