// A direct `eval`'s function declaration in a catch clause whose
// parameter has its name declares it in the variable scope (the
// function's, or the global one), not the catch parameter: its value is
// set there itself (EvalDeclarationInstantiation step 17,
// varEnv.SetMutableBinding or CreateGlobalFunctionBinding; B.3.4 only
// waives the SyntaxError). cloison set the binding the eval's code found
// first, the parameter. A `var`'s initializer still assigns the
// parameter (PutValue through the chain).
// The expected value is SpiderMonkey's and JavaScriptCore's.
// expect: string,function,string,undefined,e1,function,number,function,string,function

var r = [];
(function () {
  try { throw "c1"; } catch (c) { eval("function c() {}"); r.push(typeof c); }
  r.push(typeof c);
})();
// (Through an arrow, with parameter expressions: the arrow's.)
(function (x = 1) {
  try { throw "c1"; } catch (c) { (() => eval("function c() {}"))(); r.push(typeof c); }
  r.push(typeof c);
})();
(function () {
  try { throw "c1"; } catch (c) { eval("var c = 'e1'; function c() {}"); r.push(c); }
  r.push(typeof c);
})();
// (The script's: a global.)
try { throw 1; } catch (g) { eval("function g() {}"); r.push(typeof g); }
r.push(typeof g);
// (A nested eval's.)
(function () {
  try { throw "c1"; } catch (c) { eval("eval('function c() {}')"); r.push(typeof c); }
  r.push(typeof c);
})();
r.join();
