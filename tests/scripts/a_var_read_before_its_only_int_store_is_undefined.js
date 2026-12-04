// A `var` whose only store is an int32 literal, read on a path before
// that store, holds `undefined` there, compiled too: in a function
// returning it early, and in one calling itself in tail position (a
// call compiled as a jump to the start, which sets it to `undefined`
// again), read as it is, in an addition, in an array literal and by
// `typeof`. Expected value from V8.
// expect: undefined undefined NaN 1 undefined undefined

function early(n) { var x; if (!n) return x; x = 1; return 0; }
function u(n) { var x; if (!n) return x; x = 1; return u(n - 1); }
function plus(n) { var x; if (!n) return x + 1; x = -1; return plus(n - 1); }
function arr(n) { var x; if (!n) return [x]; x = 1; return arr(n - 1); }
function type(n) { var x; if (!n) return typeof x; x = 7; return type(n - 1); }
var out = [];
var e, a, b, c, d;
for (var i = 0; i < 100000; i++) {
  e = early(i & 7);
  if ((i & 7) == 0) out[0] = e;
  a = u(i & 7 | 1);
  b = plus(i & 7 | 1);
  c = arr(i & 7 | 1);
  d = type(i & 7 | 1);
}
out.push(a, b, c.length, c[0], d);
out.map(String).join(" ");
