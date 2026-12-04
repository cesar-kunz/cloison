// A function passing its arguments on (`g.apply(this, arguments)`) reads
// them as it calls, after its body ran. Called through the runtime from a
// compiled call site bound to another callee, its arguments were the
// call site's registers, which are its own parameters' too: one it
// assigned was passed on with its new value, though an unmapped
// `arguments` (strict, or with non-simple parameters) keeps the values
// passed. A generator passing its arguments on after a `yield` passes its
// own, not its resumer's. Expected value from V8.
// expect: ok

function j() { return Array.prototype.join.call(arguments, "|"); }
var fs = []; for (var k = 0; k < 8; k++) fs.push(new Function("a", "b", "c", "return a + " + k + ";"));
function S(a, b, c) { "use strict"; a = 9; return j.apply(this, arguments); }
function N(a, b, c = 0) { a = 9; return j.apply(this, arguments); }
function G(a, b, c) { "use strict"; a = 9; var q = arguments; return Array.prototype.join.call(q, "|"); }
function* Y(a) { "use strict"; yield 1; return j.apply(this, arguments); }
function* Y0() { yield 1; return j.apply(this, arguments); }
var sp = [S, N, G];
function call(f, i) { return f(i, "x", "y"); }
var bad = [];
for (var i = 0; i < 20000; i++) {
  var s = (i / 10 | 0) % sp.length, special = i % 10 >= 8;
  var f = special ? sp[s] : fs[i % 8];
  var r = call(f, i);
  if (special && r !== i + "|x|y" && bad.length < 6) bad.push(f.name + " " + i + ": " + r);
}
// (Resumed by a call with arguments of its own.)
function resume(g, u, w) { "use strict"; return g.next().value; }
var g = Y(1, 2, 3); g.next(); var y = resume(g, "U", "W");
if (y !== "1|2|3") bad.push("gen-forward after yield: " + y);
var g0 = Y0(4, 5); g0.next(); var y0 = resume(g0, "U", "W");
if (y0 !== "4|5") bad.push("gen-forward after yield, no parameters: " + y0);
bad.length ? bad.join("; ") : "ok";
