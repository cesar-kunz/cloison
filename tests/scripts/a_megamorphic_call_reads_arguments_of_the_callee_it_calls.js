// A compiled call site calling many callees (a megamorphic one, bound to
// one of them) looks the others up in a table of their own compiled code,
// entered directly: one making `arguments` or a rest parameter, or passing
// its arguments on, was entered so too. Such a function finds its
// arguments through its frame's header, which a direct call doesn't write:
// leaving its compiled code at once (a rest parameter), it read another
// call's arguments, or none. One interpreted only for its handlers stays
// in the table, and throws and catches there. Expected value from V8.
// expect: ok

var fs = [];
for (var k = 0; k < 8; k++) fs.push(new Function("a", "b", "return a + b + " + k + ";"));
function rest(...xs) { return xs.length + ":" + xs.join("|"); }
function rest1(a, ...xs) { return a + "/" + xs.length + ":" + xs.join("|"); }
function args() { return arguments.length + ":" + Array.prototype.join.call(arguments, "|"); }
function strict(a) { "use strict"; return arguments.length + ":" + a + "|" + arguments[1]; }
function three(a, b, c) { return a + "," + b + "," + c; }
function fwd() { return three.apply(null, arguments); }
function catcher(a, b) {
  try { if (a % 3 === 0) throw a; return "c" + (a + b); } catch (e) { return "t" + e; }
}
var special = [rest, rest1, args, strict, fwd, catcher];
function want(s, a, b) {
  if (s === 5) return a % 3 === 0 ? "t" + a : "c" + (a + b);
  return s === 1 ? a + "/1:" + b : s === 4 ? a + "," + b + ",undefined" : "2:" + a + "|" + b;
}
function call(f, a, b) { return f(a, b); }
function method(o, a, b) { return o.m(a, b); }
var bad = [];
function check(how, s, i, r, w) {
  if (r !== w && bad.length < 5) bad.push(how + " " + s + " " + i + ": " + r + ", not " + w);
}
for (var s = 0; s < special.length; s++) {
  for (var i = 0; i < 12000; i++) {
    var f = i % 10 === 9 ? special[s] : fs[i % 8];
    var w = f === special[s] ? want(s, i, 7) : i + 7 + fs.indexOf(f);
    check("call", s, i, call(f, i, 7), w);
    check("method", s, i, method({ m: f }, i, 7), w);
  }
}
bad.length ? bad.join("; ") : "ok";
