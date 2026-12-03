// A function with exception handlers (a `try`, a `for … of`'s closing,
// an array pattern's) called directly from compiled code: what is thrown
// in it is caught by its own handlers, then by the caller's when it
// throws on, its iterators closed on the way, as in the interpreter.
// expect: 111300,150,150|750|2099400

var closes = 0;
function It(n) { this.i = 0; this.n = n; }
It.prototype[Symbol.iterator] = function () { return this; };
It.prototype.next = function () {
  if (this.i === 3 && this.n < 0) throw new Error("next");
  return this.i < Math.abs(this.n) ? { value: this.i++, done: false } : { value: 0, done: true };
};
It.prototype.return = function () { closes++; return {}; };
function inner(x) {
  try {
    if (x % 5 === 0) throw x;
    return x;
  } catch (e) {
    return -e;
  }
}
function loop(it, stop) { var s = 0; for (var v of it) { if (v === stop) throw "stop"; s += v; } return s; }
function pick(p) { var [a, b = 1] = p; return a * b; }
function outer(n) {
  var s = 0, caught = 0, stopped = 0;
  for (var i = 1; i <= n; i++) {
    s += inner(i) + pick([i % 3, i % 2 || undefined]);
    try { s += loop(new It(i % 2 ? 5 : -5), i % 4 === 0 ? 2 : 9); } catch (e) { if (e === "stop") stopped++; else caught++; }
  }
  return [s, caught, stopped];
}
var r;
for (var k = 0; k < 5; k++) r = outer(600);
// An array pattern whose nested pattern throws (`5` isn't iterable), in
// a function called directly: its handler closes the outer iterator, the
// caller's catches.
function d(p) { var [a, [b] = [2]] = p; return a + b; }
function h(n) {
  var s = 0;
  for (var i = 0; i < n; i++) {
    try { s += d([i, i % 50 ? [1] : 5]); } catch (e) { s += e instanceof TypeError ? 1000 : 1; }
  }
  return s;
}
var t = 0;
for (var k = 0; k < 300; k++) t += h(100);
[r.join(), closes, t].join("|")
