// An arrow's `arguments` is its enclosing function's (FunctionDeclaration-
// Instantiation steps 15-16: an arrow has no object). A function declared
// `arguments` in a block of an arrow with parameter expressions, and with
// no Annex B `var` (a generator, an async function, or a `let` of the
// name between: B.3.2.1), is the block's alone, so past the block the
// arrow's `arguments` is still the enclosing function's object. The
// arrow's body took a `var` of its own for it, never assigned: undefined,
// or a ReferenceError past a `let`. A function's own block generator of
// the name leaves its `arguments` the parameters' binding, which a
// parameter closure assigns. sm, jsc and v8 agree.
// expect: obj|obj|obj|obj|obj|obj|obj|obj|obj|fn|undefinedfn|p|p|p|object|object|object|object|function|function|fnfn|fn0

var r = [];
function t(f) { try { r.push(String(f())); } catch (e) { r.push(e.name); } }
function show(x) { return typeof x == "function" ? "fn" : typeof x == "object" ? "obj" : String(x); }
t(function () { return ((a = 1) => { { function* arguments() {} } return show(arguments) })() });
t(function () { return ((a = () => 1) => { { async function arguments() {} } return show(arguments) })() });
t(function () { return ((a = 1) => { { async function* arguments() {} } return show(arguments) })() });
t(function () { return (([a] = [1]) => { { function* arguments() {} } return show(arguments) })() });
t(function () { return (({a} = {}) => { { function* arguments() {} } return show(arguments) })() });
t(function () { return ((y = 1) => { { let arguments = 52; { function arguments(){} } } return show(arguments) })() });
t(function () { return ((y = 1) => { { function* arguments() {} } return eval("show(arguments)") })() });
t(function () { return ((y = 1) => { { function* arguments() {} } return (() => show(arguments))() })() });
t(function () { return (() => { { function* arguments() {} } return show(arguments) })() });
// (A plain function has its `var`.)
t(function () { return ((a = 1) => { { function arguments() {} } return show(arguments) })() });
t(function () { return ((a = 1) => { var b = show(arguments); { function arguments() {} } return b + show(arguments) })() });
// (A function's own: its parameters' binding.)
t(function (a = () => { arguments = "p" }) { a(); { function* arguments() {} } return show(arguments) });
t(function (a = () => { arguments = "p" }) { { function* arguments() {} } a(); return show(arguments) });
t(function (a = () => { arguments = "p" }) { { let arguments; { function arguments() {} } } a(); return show(arguments) });
// (Indirect eval, direct eval, Function.)
t(function () { return (0, eval)("(function(){ return ((a = 1) => { { function* arguments() {} } return typeof arguments })() })()") });
t(function () { return eval("((a = 1) => { { function* arguments() {} } return typeof arguments })()") });
t(Function("return ((a = 1) => { { function* arguments() {} } return typeof arguments })()"));
t(Function("a = 1", "{ function* arguments() {} } return typeof arguments"));
t(Function("a = 1", "{ function arguments() {} } return typeof arguments"));
t(function () { { function arguments(){} } return typeof arguments });
t(function () { return function (a = 1) { var c = () => arguments; { function arguments(){} } return show(arguments) + show(c()) }() });
t(function () { return function (a) { { function arguments(){} } return show(arguments) + arguments.length }(1, 2) });
r.join("|");
