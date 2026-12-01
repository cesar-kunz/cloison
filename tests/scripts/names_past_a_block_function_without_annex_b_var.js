// A function declared in a block that gets no Annex B `var` (strict
// code's, a generator's, an async function's, or one with a block-scoped
// binding of its name between: B.3.2.1) is bound in its block only: past
// the block, its name is the enclosing scope's, a `let`, `const` or
// parameter of an enclosing function too. The second pass took
// every name a block function declares for a variable of the function,
// so such a name past the block missed the enclosing renamed binding and
// went to the global (or threw a ReferenceError).
// The expected value is SpiderMonkey's and JavaScriptCore's.
// expect: l1|l1|l1|c1|fl|param|fv|l1|l1|function|function|l1|l1|l1|l1|function|l1|setset|l1|v1|true|true

var a = "global";
var r = [];
function t(f) { try { r.push(String(f())); } catch (e) { r.push(e.name); } }
t(() => { let a = "l1"; return (function () { "use strict"; { function a() {} } return a; })(); });
t(() => { let a = "l1"; return (function () { { function* a() {} } return a; })(); });
t(() => { let a = "l1"; return (function () { { async function a() {} } return a; })(); });
t(() => { const a = "c1"; return (() => { { function* a() {} } return a; })(); });
t(() => (function () { let a = "fl"; return (function () { { function* a() {} } return a; })(); })());
t(() => (function (a) { return (function () { { function* a() {} } return a; })(); })("param"));
t(() => (function () { var a = "fv"; return (function () { { function* a() {} } return a; })(); })());
// (A block-scoped binding between; parameter expressions; others too.)
t(() => { let a = "l1"; return (function () { { let a = 1; { function a() {} } } return a; })(); });
t(() => { let a = "l1"; return (function (x = 1) { { function* a() {} } return a; })(); });
t(() => { let a = "l1"; return (function (x = 1) { { function a() {} } return typeof a; })(); });
t(() => { let a = "l1"; return (function () { { function* a() {} } { function a() {} } return typeof a; })(); });
t(() => { let a = "l1"; return (function () { var g = () => a; { function* a() {} } return g(); })(); });
t(() => { let a = "l1"; return (function () { { function* a() {} } return eval("a"); })(); });
t(() => { let a = "l1"; return (function () { "use strict"; switch (1) { case 1: function a() {} } return a; })(); });
t(() => { let a = "l1"; return (function () { for (let a of [1]) { { function a() {} } } return a; })(); });
t(() => { let a = "l1"; return (function () { try { throw 0 } catch (a) { { function a() {} } } return typeof a; })(); });
t(() => { let a = "l1"; class C { m() { { function* a() {} } return a; } } return new C().m(); });
t(() => { let a = "l1"; return (function () { { async function a() {} } a = "set"; return a; })() + a; });
t(() => { let a = "l1"; return (() => { { function* a() {} } return a; })(); });
// (A class method's arrow, a parameter default between.)
t(() => new (class { m(p, q = 1) { var c = "v1"; return (() => { { function c() {} } return c; })(); } })().m());
// (The function's own name, past its block's generator, with parameter
// expressions too.)
t(() => { let a = "l1"; var f = function a() { { function* a() {} } return a; }; return f() === f; });
t(() => { let a = "l1"; var f = function a(x = 1) { { function* a() {} } return a; }; return f() === f; });
r.join("|");
