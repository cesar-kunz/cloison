// A named function expression calling itself by its own name, compiled
// and called directly or inlined: the name is the function the frame
// runs, whether its code made one closure or one per call, and after a
// second closure (its maker called again) of code compiled for the first,
// whose self tail call was a jump to its start. Expected value from V8.
// expect: 75025 17500 24400 12000 7 8 4 9 1 true true 10 20

var out = [];
var fib = function f(n) { return n < 2 ? n : f(n - 1) + f(n - 2); };
out.push(fib(25));
var t = 0;
for (var i = 0; i < 5000; i++) t = (t + (function g(n) { return n > 0 ? g(n - 1) + 1 : 0; })(i % 8)) | 0;
out.push(t);
// (One closure per call of `make`.)
var make = function () { return function h(n) { return n <= 1 ? n : h(n - 1) + h(n - 2); }; };
var s = 0;
for (var i = 0; i < 40; i++) s += make()(15);
out.push(s);
// Several closures of one code, each finding itself.
function mk(k) {
  var f = function me(n) { return n == 0 ? me.k : me(n - 1); };
  f.k = k;
  return f;
}
var a = mk(4);
var u = 0;
for (var i = 0; i < 3000; i++) u += a(i & 15);
out.push(u);
// Compiled for its only closure, then a second one.
function maker(k) {
  var f = function only(n) { return n == 0 ? only.k : only(n - 1); };
  f.k = k;
  return f;
}
var one = maker(7);
for (var i = 0; i < 3000; i++) one(i & 7);
var two = maker(8);
for (var i = 0; i < 3000; i++) two(i & 7);
out.push(one(3), two(3));
var b = mk(9);
out.push(a(3), b(3), mk(1)(0));
// The function itself, not a copy.
var self = function s2() { return s2; };
var same = true;
for (var i = 0; i < 3000; i++) same = same && self() === self;
out.push(same);
var c = mk(1);
out.push(c(0) === 1, mk(10)(2), mk(20)(9));
out.join(" ");
