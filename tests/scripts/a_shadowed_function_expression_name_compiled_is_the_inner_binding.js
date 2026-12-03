// A named function expression whose own name a closure in it captures,
// or a parameter, a `var` or a block's `let` shadows, compiled: the
// captured name is the function, the shadowing bindings their own
// values, and assigning the name in sloppy code does nothing. Expected
// value from V8.
// expect: 3000 3000 9000 7500 function 4498500

var out = [];
// Captured by an inner closure (made at each call).
var outer = function rec(n) {
  var get = function () { return rec; };
  return n == 0 ? get() : get()(n - 1);
};
var ok = 0;
for (var i = 0; i < 3000; i++) if (outer(i & 7) === outer) ok++;
out.push(ok);
// Shadowed by a parameter, a `var`, a `let` in a block.
var p = function sh(sh) { return typeof sh; };
var v = function sv() { var sv = 3; return sv; };
var l = function sl(n) { var t = 0; { let sl = n; t += sl; } return t + (sl === l ? 1 : 0); };
var a = 0, b = 0, c = 0;
for (var i = 0; i < 3000; i++) {
  if (p(i) == "number") a++;
  b += v();
  c += l(i & 3);
}
out.push(a, b, c);
// Assigned in sloppy code: still the function.
var asg = function nm(n) { nm = 5; return n == 0 ? typeof nm : nm(n - 1); };
var s = "";
for (var i = 0; i < 3000; i++) s = asg(i & 3);
out.push(s);
// A closure reading the name, kept and called after its maker's frame.
var keep = [];
var maker = function mkr(k) { keep.push(function () { return mkr === maker ? k : -1; }); return k; };
for (var i = 0; i < 3000; i++) maker(i);
var sum = 0;
for (var i = 0; i < keep.length; i++) sum += keep[i]();
out.push(sum);
out.join(" ");
