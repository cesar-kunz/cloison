// A strict function passing its arguments on (`g.apply(x, arguments)`)
// makes no `arguments` object when that is its only use of them. An arrow
// in it (at any depth, in a parameter's default too) or a direct `eval`'s
// code reads the same binding (FunctionDeclarationInstantiation: an arrow
// has none of its own), so then it must make one: those reads threw a
// ReferenceError, and `typeof arguments` gave "undefined". In a strict
// script and a class body. V8, SpiderMonkey, JSC and QuickJS agree.
// expect: 4 4 4 4 object2 4 | 4 4 4 4 object2 4 | 4
"use strict";
function g() { return arguments.length; }
function t(f) { try { return String(f(undefined, 2)); } catch (e) { return e.name; } }
function f1() { var n = (() => arguments.length)(); return n + g.apply(null, arguments); }
function f2() { return (() => arguments.length)() + g.apply(this, arguments); }
function f3() { return (() => () => arguments.length)()() + g.apply(null, arguments); }
function f5(a = () => arguments) { return a().length + g.apply(null, arguments); }
function f4() { var q = () => typeof arguments; return q() + g.apply(null, arguments); }
function f6() { var n = eval("arguments.length"); return n + g.apply(null, arguments); }
class C {
  m1() { var n = (() => arguments.length)(); return n + g.apply(null, arguments); }
  m2() { return (() => arguments.length)() + g.apply(this, arguments); }
  m3() { return (() => () => arguments.length)()() + g.apply(null, arguments); }
  m5(a = () => arguments) { return a().length + g.apply(null, arguments); }
  m4() { var q = () => typeof arguments; return q() + g.apply(null, arguments); }
  m6() { var n = eval("arguments.length"); return n + g.apply(null, arguments); }
}
var c = new C();
var fs = [f1, f2, f3, f5, f4, f6].map(t);
var ms = ["m1", "m2", "m3", "m5", "m4", "m6"].map(m => t((a, b) => c[m](a, b)));
// (An arrow's own direct `eval`.)
function f7() { return (() => eval("arguments.length"))() + g.apply(null, arguments); }
fs.join(" ") + " | " + ms.join(" ") + " | " + t(f7);
