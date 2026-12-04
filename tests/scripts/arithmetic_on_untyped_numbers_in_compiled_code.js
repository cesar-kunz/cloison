// Arithmetic on values compiled code doesn't know the type of (elements
// of an array of anything): `-`, `*` and `/` of two numbers, int32s or
// doubles, computed in the stencils' slow pieces, and of an int32 or a
// double and a small integer constant; -0, NaN, the infinities, int32
// overflow, division by zero, and values that aren't numbers. The
// results are hashed (FNV-1a of their text) to keep this line short.
// Expected value from V8.
// expect: c6d7e030:15795 1c4ca74e:1742 -166620.57006147836/1.558945682096447 -1529.259315478127/3.1172427686236897
function S(v) { return Object.is(v, -0) ? "-0" : String(v); }
var vals = [0, -0, 1, -1, 3, 1.5, -2.5, 0.1, NaN, Infinity, -Infinity, 2147483647, -2147483648, 65536, 46341, 1e300, 5e-324, 9007199254740993, "2", null, undefined, true, { valueOf: function () { return 7; } }];
function bin(xs) {
  var out = [];
  for (var i = 0; i < xs.length; i++) for (var j = 0; j < xs.length; j++) {
    var a = xs[i], b = xs[j];
    out.push(S(a - b) + "," + S(a * b) + "," + S(a / b) + "," + S(a + b));
  }
  return out.join(";");
}
function smi(xs) {
  var out = [];
  for (var i = 0; i < xs.length; i++) {
    var a = xs[i];
    out.push([a + 1, a - 1, a + -1, a * 2, a * -3, a * 0, a * -1, a / 2, a / -1, a / 0, a * 65536, a - -2147483648].map(S).join(","));
  }
  return out.join(";");
}
// A double accumulated in a loop, as an audio limiter: the values never
// known to be numbers.
function limiter(xs, n) {
  var limit = xs[0], volume = xs[1];
  var s = 0;
  for (var k = 0; k < n; k++) {
    var x = xs[2 + (k & 3)];
    var abs = x < 0 ? -x : x;
    limit += (abs - limit) * (limit < abs ? 0.5 : 0.25 * (1 + limit));
    var lv = volume / (limit >= 1 ? limit * 1.05 : limit * 0.8 + 0.25);
    s = s + x * lv - k / 3;
  }
  return S(s) + "/" + S(limit);
}
var r1, r2, r3, r4;
for (var r = 0; r < 30; r++) {
  r1 = bin(vals);
  r2 = smi(vals);
  r3 = limiter([0.5, 0.9, 0.25, -0.75, 1.5, -2, "pad"], 1000);
  r4 = limiter([0, 1, 1, 2, 3, 4, "pad"], 100);
}
function hash(t) {
  var h = 0x811c9dc5;
  for (var i = 0; i < t.length; i++) h = Math.imul(h ^ t.charCodeAt(i), 16777619);
  return (h >>> 0).toString(16) + ":" + t.length;
}
[hash(r1), hash(r2), r3, r4].join(" ");
