// Early errors cloison missed: legacy octal and non-octal decimal
// literals and escapes in strict code (ECMA-262 12.9.3.1, 12.9.4.1; also
// before a function's "use strict", and in a skimmed function's body),
// `??` mixed with `&&` or `||` without parentheses (13.13), and object
// literals that are only patterns, `__proto__: v` twice and `{a = 1}`
// (13.2.5.1, CoverInitializedName), not in a pattern; and `arguments`
// in a class field's initializer or a static block (15.7.1), and in a
// direct eval's code in such an initializer (PerformEval step 11.h; a
// static block's isn't one, as JavaScriptCore has it: V8 and
// SpiderMonkey reject that too).
// The expected value is SpiderMonkey's, V8's and JavaScriptCore's.
// expect: SyntaxError,SyntaxError,SyntaxError,SyntaxError,ok,ok,SyntaxError,SyntaxError,ok,SyntaxError,ok,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,ok,ok,ok,ok,ok,SyntaxError,SyntaxError,SyntaxError,SyntaxError,ok,ok,ok,ok,SyntaxError,ok,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,ok,SyntaxError,SyntaxError,1,SyntaxError,2,object

var r = [];
function t(s) { try { (0, eval)(s); r.push("ok"); } catch (e) { r.push(e.name); } }
function v(s) { try { r.push((0, eval)(s)); } catch (e) { r.push(e.name); } }
t("'use strict'; 010");
t("'use strict'; 08");
t("'use strict'; '\\01'");
t("'use strict'; '\\8'");
t("'use strict'; '\\0'");
t("'use strict'; 0.5 + 0e1 + 0");
t("function f() { '\\01'; 'use strict'; }");
t("function f() { 'use strict'; return 010 }");
t("010; '\\01'; '\\8'");
t("'use strict'; ({ 010: 1 })");
t("'use strict'; '\\\\1'");
t("class C { m() { return 08 } }");
t("1 || 2 ?? 3");
t("1 ?? 2 && 3");
t("1 && 2 ?? 3");
t("1 ?? 2 || 3");
t("(1 || 2) ?? 3");
t("1 ?? (2 && 3)");
t("1 ?? 2 ?? 3");
t("1 || 2 && 3 || 4");
t("1 ?? 2 | 3");
t("({ __proto__: null, __proto__: null })");
t("({ __proto__: null, '__proto__': null })");
t("[{ a: { __proto__: 1, __proto__: 2 } }]");
t("f({ __proto__: x, __proto__: y })");
t("({ __proto__: null, ['__proto__']: null, __proto__, __proto__() {} })");
t("var x, y; ({ __proto__: x, __proto__: y } = {})");
t("({ __proto__: x, __proto__: y }) => 1");
t("var x, y; for ({ __proto__: x, __proto__: y } of [{}]);");
t("({a = 1})");
t("var a; ({a = 1} = {}); [{a = 2}] = [{}]; (({a = 3}) => a)({}); for ({a = 4} of [{}]);");
t("[{a = 1}]");
t("class C { x = arguments }");
t("class C { x = () => arguments }");
t("class C { static x = arguments }");
t("class C { static { arguments } }");
t("class C { x = function () { arguments } }");
t("class C { x = eval('arguments') } new C()");
t("class C { x = () => eval('arguments') } new C().x()");
v("class C { x = eval('eval(\"1\")') } new C().x");
t("class C { x = eval('if (0) arguments') } new C()");
v("class C { x = eval('(function () { return arguments.length })(1, 2)') } new C().x");
v("var s; class C { static { s = eval('typeof arguments') } } s");
r.join();
