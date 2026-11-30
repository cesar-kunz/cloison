// Valid programs cloison misparsed or rejected: in a class body,
// `get` or `set` then a line break then a name is an accessor (no
// [no LineTerminator here] there, and no semicolon inserted: `get x`
// goes on; `get` was made a field); and Annex B.3.5's initializer of a
// sloppy `for (var x = v in o)`, assigned once before `o` is evaluated
// (strict code, a pattern, `let`, `of` or two bindings still refused).
// The expected value is SpiderMonkey's, V8's and JavaScriptCore's.
// expect: 1,0,4,undefined,function,k,5;0,init;obj;a,f,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,a,b,x,stringa,1

var r = [];
class C1 { get
  x() { return 1 } }
r.push(new C1().x, Object.keys(new C1()).length);
class C2 { set
  x(v) { this.v = v } }
var c2 = new C2(); c2.x = 4; r.push(c2.v);
// (`get` then `*`: a field, then a generator method.)
class C3 { get
  *x() { yield 1 } }
r.push(typeof new C3().get, typeof C3.prototype.x);
function t(s) { try { r.push(String((0, eval)(s))); } catch (e) { r.push(e.name); } }
t("var o = { k: 1 }; for (var k = 1 in o) ; k");
t("var n = 0; for (var k2 = 5 in {}) n++; k2 + ';' + n");
t("var log = []; for (var k3 = (log.push('init'), 0) in (log.push('obj'), {a: 1})) log.push(k3); log.join(';')");
t("(function () { for (var f = function () {} in {}); return f.name })()");
t("'use strict'; for (var k = 1 in {});");
t("for (let k = 1 in {});");
t("for (var [a] = 1 in {});");
t("for (var k = 1 of []);");
t("for (var k = 1, j in {});");
t("out: for (var k4 = 0 in {a: 1, b: 2}) { r.push(k4); continue out; } 'x'");
t("(function () { for (var k = 'a' in {}); return typeof k + k })()");
t("var k5 = 1; for (var k5 = 1 in null); k5");
r.join();
