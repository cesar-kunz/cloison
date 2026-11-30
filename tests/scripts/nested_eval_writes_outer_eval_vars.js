// A direct `eval` in a function nested in another with one writes the
// outer function's `var`s in place: the outer function's scope object is
// on the eval code's chain, and nothing copies an older value back over
// the write after the `eval` returns. Nor over the write of a
// closure the eval's code calls. Every assignment form, strict code,
// arrows, generators, methods, a nested `eval`, a body whose `var`s are
// apart from its parameters'.
// expect: plain,arrow,o+,p,destr,forof,strict,nested,logical,byg,gen,meth,apart,param,deep,with,args|byg2,direct2

var r = [];
function t(f) { try { r.push(f()); } catch (e) { r.push(e.name); } }
t(function () { var b = "o"; eval(""); (function () { eval("b = 'plain'"); })(); return b; });
t(function () { var b = "o"; eval(""); (() => { eval("b = 'arrow'"); })(); return b; });
t(function () { var b = "o"; eval(""); (function () { eval("b += '+'"); })(); return b; });
t(function () { var b = "o"; eval(""); (function () { eval("b++; b = 'p'"); })(); return b; });
t(function () { var b = "o"; eval(""); (function () { eval("[b] = ['destr']"); })(); return b; });
t(function () { var b = "o"; eval(""); (function () { eval("for (b of ['forof']);"); })(); return b; });
t(function () { var b = "o"; eval(""); (function () { "use strict"; eval("b = 'strict'"); })(); return b; });
t(function () { var b = "o"; eval(""); (function () { eval("eval('b = \"nested\"')"); })(); return b; });
t(function () { var b = "o"; eval(""); (function () { eval("b ??= 'x'; b ||= 'y'; b &&= 'logical'"); })(); return b; });
// (A closure of the outer function's, called from the eval's code.)
t(function () { var b = "o"; eval(""); function g() { b = "byg"; } (function () { eval("g()"); })(); return b; });
t(function () { var b = "o"; eval(""); (function* () { eval("b = 'gen'"); })().next(); return b; });
t(function () { var b = "o"; eval(""); ({ m() { eval("b = 'meth'"); } }).m(); return b; });
// (The outer function's body `var`s apart from its parameters'.)
t(function (a = 1) { var b = "o"; eval(""); (function () { eval("b = 'apart'"); })(); return b; });
t(function (b = "o", g = () => b) { eval(""); (function () { eval("b = 'param'"); })(); return g(); });
// (Two levels down, and through a `with`.)
t(function () { var b = "o"; eval(""); (function () { (function () { eval("b = 'deep'"); })(); })(); return b; });
t(function () { var b = "o"; eval(""); with ({}) { (function () { eval("b = 'with'"); })(); } return b; });
// (The outer function's `arguments`, from an arrow's `eval`.)
t(function (x) { eval(""); return (() => { eval("arguments = 'args'"); return arguments; })(); });
var s = [];
// (No `eval` in the outer function: its variable isn't in a scope object.)
(function () { var b = "o"; function g() { b = "byg2"; } (function () { eval("g()"); })(); s.push(b); })();
(function () { var b = "o"; (function () { eval("b = 'direct2'"); })(); s.push(b); })();
r.join() + "|" + s.join();
