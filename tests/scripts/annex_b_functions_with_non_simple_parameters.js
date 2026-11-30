// (In a sloppy function whose parameters aren't simple, a block's
// function declaration's Annex B `var` is the body's (B.3.2.1, created in
// varEnv, apart from the parameters' scope where they have expressions):
// cloison declared it in the parameters' scope by its name while the
// body's references went to a renamed `var` nothing declared, a global.
// Also: no Annex B `var` for a name a parameter's pattern or an arrow's
// parameter binds (step a.ii's parameterNames), and the parameters'
// expressions see block-scoped bindings outside the function past the
// body's `var`s of their names. V8, JSC and SpiderMonkey agree.)
// expect: function,undefined,string,function|number,function,number,function,function,undefined,string,function,string,function,2,functionstring,function,functionstring,function,undefinedfunctionfunction,number,number|outer,outer|3000,function

var x = "g";
var r = [];
function f(a = 0) { { function x() {} } return typeof x; }
function k(a = 0) { var r = typeof x; { function x() {} } return r; }
function h(a = () => x) { { function x() {} } return typeof a(); }
function d({ a }) { { function x() {} } return typeof x; }
r.push([f(), k(), h(), d({})].join());
var s = [];
function t(f) { try { s.push(String(f())); } catch (e) { s.push(e.name); } }
t(() => (function ({ x }) { { function x() {} } return typeof x; })({ x: 1 }));
t(() => (function ({ a } = {}, b = 1) { { function x() {} } return typeof x; })());
t(() => (function (p = 1) { { function p() {} } return typeof p; })());
t(() => (function (...r) { { function x() {} } return typeof x; })());
t(() => ((a = 0) => { { function x() {} } return typeof x; })());
t(() => ((a = 0) => { var r = typeof x; { function x() {} } return r; })());
t(() => ((a = () => x) => { { function x() {} } return typeof a(); })());
t(() => (function* (a = 0) { { function x() {} } yield typeof x; })().next().value);
t(() => (function (a = 0) { { let x; { function x() {} } } return typeof x; })());
t(() => (function (a = 0) { try { throw 1; } catch (x) { { function x() {} } } return typeof x; })());
t(() => (function (a = 0) { { function x() { return 1; } } { function x() { return 2; } } return x(); })());
t(() => (function (a = () => x) { { function x() {} } var g = () => typeof x; return g() + typeof a(); })());
t(() => (function (a = 0) { { function x() {} } return eval("typeof x"); })());
t(() => (function (a = () => eval("typeof x")) { { function x() {} } return typeof x + a(); })());
t(() => (function (a = 0) { eval(""); { function x() {} } return typeof x; })());
t(() => (function (a = 0) { var r = []; for (var i = 0; i < 3; i++) { r.push(typeof x); { function x() {} } } return r.join(""); })());
t(() => ((a) => { var a; { function a() {} } return typeof a; })(1));
t(() => (({ a }) => { { function a() {} } return typeof a; })({ a: 1 }));
r.push(s.join());
{
    let y = "outer";
    function o1(a = () => y) { var y = "body"; return a(); }
    function o2(a = () => y) { { function y() {} } return a(); }
    r.push([o1(), o2()].join());
}
var n = 0;
for (var i = 0; i < 3000; i++) n += (function (a = 0) { { function y() { return 1; } } return y(); })();
// (An async function's body runs up to its first `await` in the call.)
async function q(a = 0) { { function x() {} } r.push([n, typeof x].join()); }
q();
r.join("|");
