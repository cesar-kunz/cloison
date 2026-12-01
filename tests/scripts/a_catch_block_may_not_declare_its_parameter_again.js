// A catch clause's block may not declare a name its parameter binds,
// by `let`, `const`, `class` or a function declaration, even a plain
// function in sloppy code (ECMA-262 14.15.1: "It is a Syntax Error if
// any element of the BoundNames of CatchParameter also occurs in the
// LexicallyDeclaredNames of Block"); Annex B.3.4 lets only a `var` do it.
// A nested block may. cloison accepted the lot, also in a function whose
// body it skims, not compiling it until called.
// The expected value is SpiderMonkey's, V8's, JavaScriptCore's and
// engine262's.
// expect: SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,ok,ok,ok,ok,ok,ok,ok

var r = [];
function t(s) { try { (0, eval)(s); r.push("ok"); } catch (e) { r.push(e.name); } }
t("try {} catch (e) { function e() {} }");
t("try {} catch (e) { let e; }");
t("try {} catch (e) { const e = 1; }");
t("try {} catch (e) { class e {} }");
t("try {} catch (e) { async function e() {} }");
t("try {} catch ({ e }) { function* e() {} }");
t("try {} catch ([d, e]) { let e; }");
t("'use strict'; try {} catch (e) { function e() {} }");
// (In a function never called, whose body is skimmed.)
t("(function () { try {} catch (e) { function e() {} } })");
t("switch (0) { case 0: try {} catch (e) { let e; } }");
t("try {} catch (e) { var e; }");
t("try {} catch (e) { { let e; } }");
t("try {} catch (e) { { function e() {} } }");
t("try {} catch (e) { function f() {} let g; }");
t("(function () { try {} catch (e) { function f() {} } })");
t("(function () { try {} catch (e) { var g = function e() {}; } })");
// (Annex B.3.4's `var`: the initializer stores to the parameter.)
r.push((function () { try { throw 1; } catch (e) { var e = 2; return e; } })() === 2 ? "ok" : "no");
r.join();
