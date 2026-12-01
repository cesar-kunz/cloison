// An async arrow with parameter expressions keeps its body's `var`s, its
// block functions and `arguments` apart from its parameters' closures,
// as other functions do (FunctionDeclarationInstantiation steps 27-28:
// varEnv a new environment). And an async arrow's parameter shadows an
// enclosing block's binding of its name. The second pass looked its
// first pass's function up by the `(` (or the parameter) where the arrow
// starts at `async`, found none, and so renamed nothing. The body
// runs at the call, before any `await`.
// The expected value is SpiderMonkey's, JavaScriptCore's and QuickJS's.
// expect: 1 g|2 string|5 1|7 g|8 inner|9 inner|10 param|11 ReferenceError|12 g,body|13 1,2

var r = [];
var x = "g";
(async (a = () => x) => { var x = "body"; r.push("1 " + a()); })();
(async (a = () => x) => { { function x() {} } r.push("2 " + typeof a()); })();
(async (y, a = () => y) => { var y = 2; r.push("5 " + a()); })(1);
(async (a = () => x) => { var x = "body"; eval(""); r.push("7 " + a()); })();
{ let z = "outer"; (async () => { var z = "inner"; r.push("8 " + z); })(); }
{ let z = "outer"; (async (q = 1) => { var z = "inner"; r.push("9 " + z); })(); }
{ let z = "outer"; (async z => { r.push("10 " + z); })("param"); }
(async (a = () => arguments) => {
  var arguments = 1;
  try { r.push("11 " + typeof a()); } catch (e) { r.push("11 " + e.name); }
})();
(async ({ b } = {}, a = () => x) => { var x = "body"; r.push("12 " + a() + "," + x); })();
(async (y, a = () => y) => { var y; r.push("13 " + y + "," + (y = 2, a() + 1)); })(1);
r.join("|");
