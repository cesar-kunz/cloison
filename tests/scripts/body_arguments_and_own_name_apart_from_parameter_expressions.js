// (With parameter expressions, the body's `var`s are bindings of an
// environment of their own, inside the parameters' (ECMA-262
// FunctionDeclarationInstantiation step 28), each initialized from a
// parameter binding of its name, `arguments` among them (step 22.f's
// parameterBindings), else `undefined`. cloison renamed every body `var`
// apart but `arguments` and a function expression's own name: a closure in
// a default then saw the body's. Also: a parameter the body declares
// again, in a function with a direct `eval`, was read and set in the
// parameter list and copied into the body's `var` from the body's binding.
// V8 and SpiderMonkey agree; JSC shares the body's `var arguments`.)
// expect: object,object,object|object,number|object,true|object,number|object,function|object,number,7,9,1,object,number,object|number,object,object,object,object|object,number,undefined|function,function,undefined,number,function|1,1,1,1,1,3,3|object,object,true,5,object

var r = [];
function h(a = () => arguments) { var arguments = 5; return typeof a(); }
function g(a = () => arguments) { function arguments() {} return typeof a(); }
function h3(a = () => arguments) { return typeof arguments; }
r.push([h(), g(), h3()].join());
function h1(a = () => arguments) { var arguments = 5; return [typeof a(), typeof arguments]; }
function h2(a = () => arguments) { var arguments; return [typeof a(), arguments === a()]; }
r.push(h1().join(), h2().join());
function h5(a = () => arguments) { function arguments() {} return [typeof a(), typeof arguments]; }
function h6(a = () => arguments) { var arguments; arguments = 7; return [typeof a(), typeof arguments, arguments]; }
function h8(b, a = () => arguments) { var arguments; return [arguments[0], arguments.length, typeof a()]; }
function h9(a = () => arguments, b = () => (arguments = 3)) { var arguments; b(); return [typeof a(), typeof arguments]; }
r.push(h1().join(), h5().join(), [...h6(), ...h8(9), ...h9()].join());
function e1(a = () => arguments) { var arguments = 5; return [eval("typeof arguments"), typeof a()]; }
function e2(a = () => arguments) { var arguments; eval(""); return [typeof arguments, typeof a()]; }
function e3(a = arguments) { var arguments; eval(""); return typeof a; }
r.push([...e1(), ...e2(), e3()].join());
// An arrow's `arguments` is its function's: a body's `var` of the name
// starts `undefined`.
function o1() { return ((a = () => arguments) => { var arguments = 5; return [typeof a(), typeof arguments]; })(); }
function o2() { return ((a = () => arguments) => { var arguments; return [typeof arguments]; })(1); }
r.push([...o1(1), ...o2()].join());
// A function expression's own name is outside its parameters' scope.
r.push([
    typeof (function f(a = () => f) { var f = 1; return a(); })(),
    typeof (function f(a = () => f) { function f() {} return a(); })(),
    typeof (function f(a = () => f) { var f; return f; })(),
    typeof (function f(a = () => f) { var f = 1; return f; })(),
    typeof (function f(a = () => f) { { function f() {} } return a(); })(),
].join());
// A parameter the body declares again, with a direct `eval`.
function p1(x, a = () => x) { var x = 2; eval(""); return a(); }
function p2(x, a = () => x) { var x; eval(""); return x; }
function p3(x, a = () => eval("x")) { var x = 2; return a(); }
function p4(x, a = () => x) { var x = 2; return eval("a()"); }
function p5(x, a = x) { var x; eval(""); return a; }
function p6(x, a = (x = 3, () => x)) { var x; eval(""); return [x, a()]; }
r.push([p1(1), p2(1), p3(1), p4(1), p5(1), ...p6(1)].join());
function f3(a = () => arguments) { var arguments; eval(""); return [typeof arguments, typeof a(), arguments === a()]; }
function f4(b, a = () => arguments) { var arguments; return eval("arguments[0]"); }
var n = 0;
for (var i = 0; i < 3000; i++) n += h1()[0] === "object" ? 1 : 0;
r.push([...f3(), f4(5), n === 3000 ? "object" : n].join());
r.join("|");
