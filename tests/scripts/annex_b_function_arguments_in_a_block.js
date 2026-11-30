// A sloppy function declared `arguments` in a block has its Annex B
// `var` semantics like any other name: B.3.2.1 tests paramNames, which
// since ES2018 (FunctionDeclarationInstantiation step 22.f: a list
// parameterBindings of its own) no longer holds "arguments". Its "F is
// not "arguments"" only creates no new binding: evaluating the
// declaration assigns the function's `arguments` (with parameter
// expressions, the body's, apart from the one a parameter closure sees).
// test262's annexB/language/function-code/block-decl-func-skip-arguments.js
// predates that text. The expected values are SpiderMonkey's and V8's
// (JavaScriptCore's body shares the parameters' binding): where the spec
// has no `var` until the declaration is evaluated (A's and G's second
// value, "p" there; H's first, the enclosing function's object), they
// take one at the body's start.
// expect: A obj obj fn p|B obj obj fn p|C p fn p|E fn fn p|F obj fn|G obj fn p|H undefined fn obj|I fn fn2|K fn|N fn

var out = [];
function show(x) { return typeof x == "function" ? "fn" + (x.tag || "") : typeof x == "object" ? "obj" : String(x); }
function A(a = () => { arguments = "p" }, r = () => arguments) {
  var before = show(arguments);
  a();
  var mid = show(arguments);
  { function arguments() {} }
  return [before, mid, show(arguments), show(r())];
}
out.push(["A", ...A()]);
function B(a = () => { arguments = "p" }, r = () => arguments) {
  var arguments;
  var before = show(arguments);
  a();
  var mid = show(arguments);
  { function arguments() {} }
  return [before, mid, show(arguments), show(r())];
}
out.push(["B", ...B()]);
function C(a = () => { arguments = "p" }, b = a(), r = () => arguments) {
  var before = show(arguments);
  { function arguments() {} }
  return [before, show(arguments), show(r())];
}
out.push(["C", ...C()]);
function E(a = () => { arguments = "p" }, r = () => arguments) {
  a();
  { var inner = show(arguments); function arguments() {} }
  return [inner, show(arguments), show(r())];
}
out.push(["E", ...E()]);
function F(a) {
  var before = show(arguments);
  { function arguments() {} }
  return [before, show(arguments)];
}
out.push(["F", ...F()]);
function G(a = () => { arguments = "p" }, r = () => arguments) {
  a();
  eval("");
  var mid = show(arguments);
  { function arguments() {} }
  return [mid, show(arguments), show(r())];
}
out.push(["G", ...G()]);
function H() {
  var r = (() => { var b = show(arguments); { function arguments() {} } return [b, show(arguments)]; })();
  return [...r, show(arguments)];
}
out.push(["H", ...H()]);
function I() {
  var b = show(arguments);
  { function arguments() {} arguments.tag = 2; }
  return [b, show(arguments)];
  function arguments() {}
}
out.push(["I", ...I()]);
function K(a) { eval("{ function arguments() {} }"); return [show(arguments)]; }
out.push(["K", ...K()]);
function* N(a = 1) { { function arguments() {} } yield show(arguments); }
out.push(["N", N().next().value]);
out.map(r => r.join(" ")).join("|");
