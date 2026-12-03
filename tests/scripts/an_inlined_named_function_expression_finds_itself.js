// A small named function expression reading its own name, inlined into
// compiled callers: a call site with one callee (the function a constant),
// one turning between closures of one code (inlined by its code: the
// function where its guard wrote it), and a polymorphic one. Each call
// finds the function it called. Expected value from V8.
// expect: 4798500 11250000 21000 cbacba 3000

var out = [];
var one = function me(x) { return me.k + x; };
one.k = 100;
function callOne(n) { var t = 0; for (var i = 0; i < n; i++) t += one(i); return t; }
out.push(callOne(3000));
// Closures of one code, one per call of `mk`.
function mk(k) {
  var f = function self(x) { return self.k * x; };
  f.k = k;
  return f;
}
var fs = [mk(1), mk(2), mk(3), mk(4)];
function callMany(n) { var t = 0; for (var i = 0; i < n; i++) t += fs[i & 3](i); return t; }
out.push(callMany(3000));
// A new closure at each iteration.
function callFresh(n) { var t = 0; for (var i = 0; i < n; i++) t += mk(i & 7)(2); return t; }
out.push(callFresh(3000));
// Functions of other code at one site.
var gs = [function a() { return a.name; }, function b() { return b.name; }, function c() { return c.name; }];
function callPoly(n) { var s = ""; for (var i = 0; i < n; i++) s = gs[i % 3]() + s.slice(0, 5); return s; }
out.push(callPoly(3000));
// The callee itself, compared with what was called.
function same(n) {
  var ok = 0;
  for (var i = 0; i < n; i++) {
    var f = fs[i & 3];
    var g = function who() { return who; };
    if (g() === g && f.k === (i & 3) + 1) ok++;
  }
  return ok;
}
out.push(same(3000));
out.join(" ");
