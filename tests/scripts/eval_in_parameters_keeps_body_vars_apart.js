// In a function with parameter expressions and a direct `eval`, the
// body's `var`s live in a scope of their own, apart from the parameters'
// (FunctionDeclarationInstantiation steps 20 and 28): a closure made in
// the parameter list sees neither them nor what the body's `eval`s
// declare, and an `eval` in the parameter list declares its `var`s
// outside the body's. Generators, async functions and arrows alike.
// expect: p|,p|g|g,e|1,1|2,1|ReferenceError|p,body|gu,e|p,body|p,body|1,pe,bv|undefined|3,1|v1w2|5,1|900

var out = [];
function t(f) { try { out.push(f()); } catch (e) { out.push(e.name); } }
var y = "g", u = "gu";
t(() => (function (a = eval('var x = "p"'), b = () => x) { var x = "body"; return b(); })());
t(() => (function (a = eval('var x = "p"'), b = () => x) { var x; return [x, b()].join(); })());
t(() => (function (a = () => y) { var y = "body"; eval(""); return a(); })());
t(() => (function (a = () => y) { eval("var y = 'e'"); return [a(), y].join(); })());
// (An `eval` in the parameter list sees a parameter the body declares again.)
t(() => (function (x = 1, y = eval("x")) { var x; return [x, y].join(); })());
// (One in the body declares a `var` the parameter list doesn't see.)
t(() => (function (a, b = () => a) { eval("var a = 2"); return [a, b()].join(); })(1));
t(() => (function (a = () => g) { function g() {} eval(""); return typeof a(); })());
t(() => [...(function* (a = eval('var x = "p"'), b = () => x) { var x = "body"; yield b(); yield x; })()].join());
t(() => [...(function* (a = () => u) { eval("var u = 'e'"); yield a(); yield u; })()].join());
t(() => ((a = eval('var x = "p"'), b = () => x) => { var x = "body"; return [b(), x].join(); })());
var r;
(async function (a = eval('var x = "p"'), b = () => x) { var x = "body"; r = [b(), x].join(); })();
t(() => r);
t(() => (function (a = 1, b = eval("var pe = 'pe'")) { var bv = "bv"; return eval("[a, pe, bv].join()"); })());
t(() => (function (a = 1, b = eval("typeof bv")) { var bv = "bv"; return b; })());
t(() => (function (a = 1, f = () => a) { eval("var a = 2"); a = 3; return [a, f()].join(); })());
// (Closures in the body, through a function with scope objects of its own.)
t(() => (function (a = 1) { var v = "v"; eval(""); return (function (b = 2) { var w = "w"; eval(""); return (() => v + a + w + b)(); })(); })());
t(() => (function (a, b = () => a) { var a; eval("a = 5"); return [a, b()].join(); })(1));
// (Compiled: called enough to tier up.)
function hot(a = 1, b = () => typeof v) { var v = a; eval(""); return b() === "undefined" ? v : -1; }
var sum = 0;
for (var i = 0; i < 300; i++) sum += hot(3);
t(() => sum);
out.join("|");
