// A function's, method's or arrow's body may not declare a parameter's
// name with `let`, `const` or `class` (§15.2.1, §15.3.1: BoundNames of
// the parameters vs. LexicallyDeclaredNames of the body), only with a
// function or `var`; a nested block may. And, the same rule for a
// catch clause (§14.15.1, B.3.4), its block may not declare its
// parameter's names but with `var` over a plain identifier. Both kinds
// of sources: an indirect eval's and Function's. SpiderMonkey's, JSC's
// and V8's answers.
// expect: E E E E E E E E E E E E E E E E E E E E | ok ok ok ok ok ok ok ok ok ok ok ok ok | E E E E E E E | ok ok ok | undefined function 2

function check(src) {
  var a, b;
  try { (0, eval)(src); a = "ok"; } catch (e) { a = e instanceof SyntaxError ? "E" : "?" + e; }
  try { Function(src); b = "ok"; } catch (e) { b = e instanceof SyntaxError ? "E" : "?" + e; }
  return a === b ? a : a + "/" + b;
}

var errors = [
  "try {} catch ({ a }) { function a() {} }",
  "try {} catch ([ a ]) { function a() {} }",
  "try {} catch ({ a }) { async function a() {} }",
  "try {} catch ({ a }) { let a; }",
  "try {} catch ({ a }) { class a {} }",
  "try {} catch ({ a: [b] }) { let b; }",
  "try {} catch ({ ...a }) { const a = 1; }",
  "try {} catch ({ a }) { var a; }",
  "try {} catch ({ a }) { for (var a of []); }",
  "try {} catch ({ a }) { for (var a in {}); }",
  "try {} catch (a) { function a() {} }",
  "try {} catch (a) { function* a() {} }",
  "try {} catch (a) { async function a() {} }",
  "try {} catch (a) { let a; }",
  "try {} catch (a) { class a {} }",
  "'use strict'; try {} catch ({ a }) { function a() {} }",
  "'use strict'; try {} catch (a) { function a() {} }",
  "'use strict'; try {} catch ({ a }) { var a; }",
  "try {} catch ({ a, a }) {}",
  "try {} catch ({ a }) { { } let a; }",
];
var fine = [
  "try {} catch ({ a }) { { function a() {} } }",
  "try {} catch ({ a }) { { let a; } }",
  "try {} catch ({ a }) { if (1) function a() {} }",
  "try {} catch ({ a }) { switch (0) { case 0: let a; } }",
  "try {} catch (a) { var a; }",
  "try {} catch (a) { for (var a of []); }",
  "try {} catch (a) { for (var a in {}); }",
  "try {} catch (a) { { function a() {} } }",
  "'use strict'; try {} catch (a) { var a; }",
  "try {} catch ({ b = class b {} }) {}",
  "try {} catch ({ b = () => { let b; } }) {}",
  "try {} catch (a) {} finally { let a; }",
  "try {} catch (a) {} let a;",
];
var params = [
  "function f(a) { class a {} }",
  "(a) => { let a; }",
  "a => { const a = 1; }",
  "(a) => { class a {} }",
  "({ a }) => { let a; }",
  "async (a) => { let a; }",
  "({ m(a) { class a {} } })",
];
var paramsFine = [
  "function f(a) { { class a {} } }",
  "(a) => { { let a; } }",
  "(a, b) => { var a; function b() {} }",
];

var runs = [];
// (Annex B's `var` of a nested function is skipped where a pattern's
// name blocks it, kept for a plain parameter's.)
runs.push((function () { try { throw { a: 1 }; } catch ({ a }) { { function a() {} } } return typeof a; })());
runs.push((function () { try { throw 1; } catch (a) { { function a() {} } } return typeof a; })());
runs.push((function () { try { throw 1; } catch (a) { var a = 2; return a; } })());

[errors, fine, params, paramsFine].map((l) => l.map(check).join(" ")).concat(runs.join(" ")).join(" | ");
