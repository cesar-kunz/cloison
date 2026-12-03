// Callees inlined into a hot loop that leave compiled code at each call,
// at an instruction it doesn't run (`typeof` of an undeclared global):
// a call, a call inlined into an inlined callee, and a getter. Their
// bails count toward the call sites, which are then given up (the
// callees called), not toward the loop's entry, which three such bails
// refused for good (the loop ran interpreted). What they compute stays
// the same.
// expect: 4493600 4493600 12000 12000 2400

var seen = 0;
function note(t, args) {
  seen += args.length + (t === "undefined" ? 1 : 0);
}
var o = {
  put: function () {
    note(typeof notDeclaredAnywhere, arguments);
  },
};
class G {
  get g() {
    return typeof alsoNotDeclared === "undefined" ? 2 : 0;
  }
}
var q = new G();
function outer(x) {
  o.put(x);
  return x + 1;
}
function loop(n) {
  var s = 0;
  for (var i = 0; i < n; i++) {
    s = (s + (i & 15)) | 0;
    if ((i & 255) === 0) {
      o.put(i, s);
      s = (s + outer(i) - i - 1) | 0;
    }
  }
  return s;
}
function getter(n) {
  var s = 0;
  for (var i = 0; i < n; i++) if ((i & 255) === 0) s += q.g;
  return s;
}
var t = 0, u = 0;
for (var f = 0; f < 200; f++) t = (t + loop(3000)) | 0;
var before = seen;
for (var f = 0; f < 100; f++) u += getter(3000);
var r = 0;
for (var f = 0; f < 200; f++) r = (r + loop(3000)) | 0;
[t, r, before, seen - before, u].join(" ");
