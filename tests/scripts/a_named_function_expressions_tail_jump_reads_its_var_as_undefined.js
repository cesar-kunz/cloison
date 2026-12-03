// A named function expression calling itself in tail position by its
// own name, compiled (the call a jump to its start): a `var` whose only
// store is an int32 literal, read before that store, holds `undefined`
// at each call, read as it is, in an addition, in an array literal and
// by `typeof`. Expected value from V8.
// expect: undefined NaN 1 undefined undefined

var u = function self(n) { var x; if (!n) return x; x = 1; return self(n - 1); };
var plus = function self(n) { var x; if (!n) return x + 1; x = -1; return self(n - 1); };
var arr = function self(n) { var x; if (!n) return [x]; x = 1; return self(n - 1); };
var type = function self(n) { var x; if (!n) return typeof x; x = 7; return self(n - 1); };
var a, b, c, d;
for (var i = 0; i < 100000; i++) {
  a = u(i & 7 | 1);
  b = plus(i & 7 | 1);
  c = arr(i & 7 | 1);
  d = type(i & 7 | 1);
}
[a, b, c.length, c[0], d].map(String).join(" ");
