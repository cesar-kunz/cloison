// Annex B's block functions are plain function declarations only
// (ECMA-262 B.3.2, "each FunctionDeclaration"): a generator or async
// declaration in a block (or a `switch`'s clause) gets no function-level
// `var`, and sloppy code may declare a name twice in a block only when
// both are plain functions (14.2.1, 14.12.1: "only bound by
// FunctionDeclarations"). cloison treated all four kinds alike.
// The expected value is SpiderMonkey's, V8's and JavaScriptCore's.
// expect: undefined,undefined,undefined,function,undefined,function,SyntaxError,SyntaxError,ok,SyntaxError,ReferenceError,ok,SyntaxError,SyntaxError

var r = [];
function t(s) { try { (0, eval)(s); r.push("ok"); } catch (e) { r.push(e.name); } }
r.push((function () { { function* g() {} } return typeof g })());
r.push((function () { { async function g() {} } return typeof g })());
r.push((function () { { async function* g() {} } return typeof g })());
r.push((function () { { function g() {} } return typeof g })());
// (At a script's top level.)
(0, eval)("{ function* topGen() {} } { function topFn() {} }");
r.push(typeof topGen, typeof topFn);
t("{ function* g(){} function* g(){} }");
t("{ async function g(){} function g(){} }");
t("{ function g(){} function g(){} }");
t("{ function f() {} function* f() {} }");
t("switch (0) { default: function* x() {} } x;");
t("switch (0) { case 1: function x() {} default: function x() {} }");
t("switch (0) { case 1: function* x() {} default: function x() {} }");
t("switch (0) { case 1: async function x() {} default: async function x() {} }");
r.join();
