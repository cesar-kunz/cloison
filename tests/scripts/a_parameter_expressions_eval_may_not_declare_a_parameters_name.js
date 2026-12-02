// A sloppy direct eval in a function's parameter expressions runs with
// the parameters (and `arguments`) bound in an environment of their own,
// between its code and the function's VariableEnvironment (ECMA-262
// 10.2.11 FunctionDeclarationInstantiation, with parameter
// expressions): a `var` or function its code declares by one of their
// names is a SyntaxError (19.2.1.3 EvalDeclarationInstantiation step
// 3.d), a parameter's name after the eval's or a pattern's too, in every
// kind of function; and Annex B's `var` of a function in a block by such
// a name is not made (B.3.2.3: the binding exists). Strict code's, an
// arrow's `arguments`, an indirect eval's and an eval in a closure in
// the defaults declare their own. So for an eval in that eval's code,
// outside its functions (in a `with` too): its varEnv the same, past the
// same parameters; not under strict eval code, which has its own.
// SpiderMonkey's and JSC's answers.
// expect: E E E E E E E E E E E E | 1 3 0 0 0 0 | number,0 number,0,1 3,0,3,1 | E E E | E E E E E | number,0 5 6 6 3

function run(src) {
  try {
    return String((0, eval)(src));
  } catch (e) {
    return e instanceof SyntaxError ? "E" : "?" + e;
  }
}

var errors = [
  'function f(z, p = eval("var z = 1")) { return z }; f(0)',
  'function f(p = eval("var z = 1"), z) { return z }; f(undefined, 0)',
  'function f({z}, p = eval("var z = 1")) { return z }; f({z:0})',
  'function f([z], p = eval("var z = 1")) { return z }; f([0])',
  'var f = (z, p = eval("var z = 1")) => z; f(0)',
  'function f(z, p = eval("function z(){}")) { return z }; f(0)',
  'function f(z, p = eval("var arguments")) {}; f(0)',
  'var f = (arguments, p = eval("var arguments")) => 1; f(0)',
  'var o = { m(z, p = eval("var z")) {} }; o.m(0)',
  'function* g(z, p = eval("var z")) {}; g(0).next()',
  'var o = { *m(z, p = eval("var z")) {} }; o.m(0).next()',
  'function o() { let w = 1; function f(z, p = eval("var z")) { return w } return f(0) } o()',
];
var fine = [
  'function f(z, p = eval("var y = 1")) { return y }; f(0)',
  'var f = (z, p = eval("var arguments = 3")) => arguments; f(0)',
  'function f(z, p = eval("\'use strict\'; var z = 1")) { return z }; f(0)',
  'function f(z, p = () => eval("var z = 1")) { p(); return z }; f(0)',
  'function f(z, p = (0, eval)("var z = 1")) { return z }; f(0)',
  'class C { m(z, p = eval("var z")) { return z } }; new C().m(0)',
];
var annexB = [
  'function f(z, p = eval("{ function z(){} } typeof z")) { return [p, z] }; f(0)',
  'function o() { let w = 1; function f(z, p = eval("{ function z(){} } typeof z")) { return [p, z, w] } return f(0) } o()',
  'function o() { var w = 1; function f(z, p = eval("var w = 3; w")) { return [p, z, w] } return [f(0), w] } o()',
];
// (Each again, the eval's code then kept: the same errors.)
var again = [errors[0], errors[0], errors[11]];
var nested = [
  'function f(a, b = eval("eval(\'var a = 1\')")) { return a }; f(5)',
  'function f(a, b = eval("eval(\'function a(){}\')")) { return a }; f(5)',
  'function f(b = eval("eval(\'var arguments\')")) {}; f()',
  'function f(a, b = eval("with ({}) eval(\'var a = 1\')")) { return a }; f(5)',
  'function f(a, b = eval("eval(\'eval(`var a`)\')")) { return a }; f(5)',
];
var nestedFine = [
  'function f(a, b = eval("eval(\'{ function a(){} } typeof a\')")) { return [b, a] }; f(0)',
  'function f(a, b = eval("\'use strict\'; eval(\'var a = 1\')")) { return a }; f(5)',
  'function f(a, b = eval("(function () { eval(\'var a = 1\'); return a })()")) { return a + b }; f(5)',
  'function f(a, b = eval("(() => { eval(\'var a = 1\'); return a })()")) { return a + b }; f(5)',
  'function f(a) { eval("eval(\'var a = 3\')"); return a }; f(5)',
];

[errors, fine, annexB, again, nested, nestedFine].map((l) => l.map(run).join(" ")).join(" | ");
