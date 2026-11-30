// `sym == obj` converts `obj` to a primitive (IsLooselyEqual steps 11-12):
// equal if that gives `sym`. Compiled, a symbol and an object were
// compared by identity, unequal.
// expect: 400 400 400 400 0 400 0 400 400

var sym = Symbol("s"), other = Symbol("t");
var y = {};
y[Symbol.toPrimitive] = function () { return sym; };
var z = { valueOf: function () { return sym; } };
function f(a, b) { return a == b; }
function g(a, b) { if (a == b) return 1; return 0; }
function h(a, b) { return a != b; }
var n = [0, 0, 0, 0, 0, 0, 0, 0, 0];
for (var i = 0; i < 400; i++) {
  if (sym == y) n[0]++;
  if (f(y, sym)) n[1]++;
  n[2] += g(sym, z);
  n[3] += g(z, sym);
  if (h(sym, y)) n[4]++;
  if (h(other, y)) n[5]++;
  if (f(other, y)) n[6]++;
  if (f(sym, sym)) n[7]++;
  if (f(y, y)) n[8]++;
}
n.join(" ");
