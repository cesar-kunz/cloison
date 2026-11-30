// A call without a receiver that compiled code makes through the runtime
// passes `undefined` as `this`, as the interpreter does: a built-in method
// called unbound throws (and pushes nothing onto the global object), a
// proxy's `apply` trap gets `undefined`, and so does a strict function
// that runs interpreted (one with a `try`, or a computed-key method). A
// sloppy one still gets the global object.
// expect: 2000 0 undefined|U U U U|[object Undefined]|U U U U G G

function h(v) { return v; }
var a = [];
function f(v) { return h(a.push)(v); }
var n = 0;
for (var i = 0; i < 2000; i++) { try { f(i); } catch (e) { if (e instanceof TypeError) n++; } }
var r1 = [n, a.length, typeof globalThis.length].join(" ");

function kind(t) { return t === undefined ? "U" : t === globalThis ? "G" : typeof t; }
var p = new Proxy(function () {}, { apply: function (target, thisArg) { return kind(thisArg); } });
function call(g) { return g(); }
var seen = {};
for (var i = 0; i < 200; i++) seen[[call(p), h(p)(), p(), call(h(p))].join(" ")] = 1;
var r2 = Object.keys(seen).join(",");

var toStr = Object.prototype.toString;
seen = {};
for (var i = 0; i < 200; i++) seen[h(toStr)()] = 1;
var r3 = Object.keys(seen).join(",");

function st() { "use strict"; try { var x = 1; } catch (e) {} return kind(this); }
function sk() { "use strict"; var o = { ["g"]() {} }; return kind(this); }
function sl() { try { var x = 1; } catch (e) {} return kind(this); }
seen = {};
for (var i = 0; i < 200; i++) seen[[st(), sk(), h(st)(), call(sk), sl(), call(sl)].join(" ")] = 1;
var r4 = Object.keys(seen).join(",");

[r1, r2, r3, r4].join("|");
