// A function with a direct `eval`, nested in another with one, sees what
// the outer function's `eval`s declare: its scope chain holds every
// enclosing function's variable environment, innermost first (ResolveBinding
// through each Environment Record's OuterEnv, PerformEval step 16 using the
// running context's LexicalEnvironment). From its own code, its `eval`s'
// code and the functions in it; through arrows, generators, async
// functions, functions between and `with` statements; with bodies whose
// `var`s are apart from their parameters' too.
// expect: 1|2|3|4|5|6|70|8|10|11|120|130|14|150|1,2,3,6|2|20|18|19|20|210|220,22|true,undefined|240|25|26|27|28

var out = [];
function t(f) { try { out.push(f()); } catch (e) { out.push(e.name); } }
t(function F(){ eval("var z = 1"); function H(){ eval(""); return z } return H() });
t(function F(){ eval("var z = 2"); var H = () => { eval(""); return z }; return H() });
t(function F(){ eval("var z = 3"); function H(){ eval(""); return eval("z") } return H() });
t(function F(){ eval("var z = 4"); function H(){ eval(""); return () => z } return H()() });
t(function F(){ eval("var z = 5"); function H(){ eval(""); function I(){ return z } return I() } return H() });
t(function F(){ eval("var z = 6"); function G(){ function H(){ eval(""); return z } return H() } return G() });
t(function F(){ eval("var z = 7"); function H(){ eval(""); z = 70; return z } H(); return z });
t(function F(){ eval("var z = 8"); function* H(){ eval(""); yield z } return H().next().value });
t(function F(){ eval("var z = 9"); function H(){ eval("var y = 1"); function I(){ eval(""); return z + y } return I() } return H() });
t(function F(){ eval("let q = 1; var z = 10"); function H(){ let w = 1; eval(""); return z + w } return H() });
// (`with` statements between, and in, them.)
t(function F(){ eval("var z = 12"); var o = {z: 120}; with (o) { var H = function(){ eval(""); return z } } return H() });
t(function F(){ eval("var z = 13"); var o = {}; with (o) { return (function H(){ eval(""); o.z = 130; return z })() } });
t(function F(){ var o = {}; with (o) { return (function G(){ eval("var z = 14"); return (function H(){ eval(""); o.z = 140; return z })() })() } });
t(function F(){ eval("var z = 15"); function H(){ eval(""); with ({z: 150}) { return z } } return H() });
// (Three levels, the nearest first.)
t(function F(){ eval("var a = 1"); function G(){ eval("var b = 2"); function H(){ eval("var c = 3"); return [a, b, c, eval("a+b+c")].join() } return H() } return G() });
t(function F(){ eval("var a = 1"); function G(){ eval("var a = 2"); function H(){ eval(""); return a } return H() } return G() });
// (Bodies' `var`s apart from their parameters'.)
t(function F(p = 1){ eval("var z = 17"); function H(q = 2){ eval("var y = 1"); return z + y + p + q - 1 } return H() });
t(function F(p = 1){ eval("var z = 18"); var H = (q = () => z) => { eval(""); return q() }; return H() });
t(function F(p = 1){ eval("var z = 19"); function H(q = z){ eval(""); return q } return H() });
t(function F(p = 1){ eval("var z = 20"); var g = function*(){ eval(""); yield z }; return g().next().value });
// (Shadowed by the inner function's own.)
t(function F(){ eval("var z = 21"); function H(){ let z = 210; eval(""); return z } return H() });
t(function F(){ eval("var z = 22"); function H(){ eval("var z = 220"); return z } return [H(), z].join() });
// (Deleted, assigned by the inner `eval`'s code, read by a function it
// makes; a class's method, an async arrow.)
t(function F(){ eval("var z = 23"); function H(){ eval(""); return delete z } return [H(), typeof z].join() });
t(function F(){ eval("var z = 24"); function H(){ eval(""); eval("z = 240") } H(); return z });
t(function F(){ eval("var z = 25"); function H(){ eval("function k(){ return z }"); return k() } return H() });
t(function F(){ eval("var z = 26"); return (function G(){ return () => function H(){ eval(""); return () => z }; })()()()() });
t(function F(){ eval("var z = 27"); class C { m(){ eval(""); return z } } return new C().m() });
t(function F(){ eval("var z = 28"); var seen; var a = async () => { eval(""); seen = z; await 0 }; a(); return seen });
out.join("|");
