// A compiled call site bound to one callee lays its arguments out as that
// callee's frame; another callee it calls goes through the runtime, which
// built the new frame over the same registers: it set the registers past
// the callee's parameters to `undefined`, and with them the arguments
// past those, which the callee's `arguments` or rest parameter then read
// (calls, methods and `new`; `arguments` strict, sloppy and mapped; fewer
// parameters than arguments and more). Expected value from V8.
// expect: ok

var fs = [], cs = [];
for (var k = 0; k < 8; k++) {
  fs.push(new Function("a", "b", "return a + b + " + k + ";"));
  cs.push(new Function("a", "b", "this.v = a + b + " + k + ";"));
}
function args() { return arguments.length + ":" + Array.prototype.join.call(arguments, "|"); }
function strict(a) { "use strict"; return arguments.length + ":" + a + "|" + arguments[1]; }
function mapped(a) { arguments[0] = a + 1; return arguments.length + ":" + a + "|" + arguments[1]; }
function three(a, b, c) { return a + "," + b + "," + c; }
var calls = [args, strict, mapped, three];
function R(...xs) { this.v = xs.length + ":" + xs.join("|"); }
function A() { this.v = arguments.length + ":" + Array.prototype.join.call(arguments, "|"); }
function M(a) { arguments[0] = a + 1; this.v = arguments.length + ":" + a + "|" + arguments[1]; }
function S(a) { "use strict"; this.v = arguments.length + ":" + a + "|" + arguments[1]; }
function T(a, b, c) { this.v = a + "," + b + "," + c; }
var ctors = [R, A, S, M, T];
function want(s, a, b) {
  return s === 2 ? "2:" + (a + 1) + "|" + b : s === 3 ? a + "," + b + ",undefined" : "2:" + a + "|" + b;
}
function call(f, a, b) { return f(a, b); }
function method(o, a, b) { return o.m(a, b); }
function make(C, a, b) { return new C(a, b).v; }
var bad = [];
function check(how, s, i, r, w) {
  if (r !== w && bad.length < 5) bad.push(how + " " + s + " " + i + ": " + r + ", not " + w);
}
for (var i = 0; i < 20000; i++) {
  var s = (i / 10 | 0) % calls.length;
  var f = i % 10 >= 8 ? calls[s] : fs[i % 8];
  var w = f === calls[s] ? want(s, i, 7) : i + 7 + fs.indexOf(f);
  check("call", s, i, call(f, i, 7), w);
  check("method", s, i, method({ m: f }, i, 7), w);
}
for (var s = 0; s < ctors.length; s++) {
  for (var i = 0; i < 6000; i++) {
    var C = i % 10 === 9 ? ctors[s] : cs[i % 8];
    var w = C === ctors[s] ? want(s === 3 ? 2 : s === 4 ? 3 : 0, i, 7) : i + 7 + cs.indexOf(C);
    check("new", s, i, make(C, i, 7), w);
  }
}
bad.length ? bad.join("; ") : "ok";
