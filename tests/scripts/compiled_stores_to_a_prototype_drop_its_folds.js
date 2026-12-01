// A prototype's field folded by one compiled function (a value, a method
// a call found on it), then stored by another's compiled code, which
// took the prototype for an object of the shape it was made from (the
// type of the global holding it, set before it became a prototype): the
// store goes through the runtime, which drops the folding code.
// expect: 100000 100000 100000 140000|20000 20000 20000 40000

var out = [];

var P = { k: 5 };
var o = Object.create(P);
function r() { var t = 0; for (var i = 0; i < 20000; i++) t += P.k; return t; }
function w(x) { for (var i = 0; i < 20000; i++) P.k = x; }
var res = [r(), r()];
w(5);
w(5);
res.push(r());
w(7);
res.push(r());
out.push(res.join(" "));

var M = { m: function () { return 1; } };
var mo = Object.create(M);
function rm() { var t = 0; for (var i = 0; i < 20000; i++) t += mo.m(); return t; }
var f1 = M.m, f2 = function () { return 2; };
function wm(x) { for (var i = 0; i < 20000; i++) M.m = x; }
res = [rm(), rm()];
wm(f1);
wm(f1);
res.push(rm());
wm(f2);
res.push(rm());
out.push(res.join(" "));

out.join("|");
