// Early errors cloison missed: a static method, getter, setter,
// generator or async method named `prototype` (ECMA-262 15.7.1, not a
// computed key's, a TypeError when the class is made), a getter,
// setter, generator or async method named `constructor` (it was taken
// for the constructor), and a block-scoped declaration and a function
// declaration of one name at a script's or a function body's top level
// (16.1.1, 15.2.1: the function is a VarDeclaredName there).
// The expected value is SpiderMonkey's, V8's and JavaScriptCore's.
// expect: SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,ok,TypeError,ok,SyntaxError,SyntaxError,SyntaxError,ok,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,ok,ok,ok,ok

var r = [];
function tf(s) { try { Function(s); r.push("ok"); } catch (e) { r.push(e.name); } }
function t(s) { try { (0, eval)(s); r.push("ok"); } catch (e) { r.push(e.name); } }
tf("class C { static prototype(){} }");
tf("class C { static 'prototype'(){} }");
tf("class C { static get prototype(){} }");
tf("class C { static set prototype(v){} }");
tf("class C { static *prototype(){} }");
tf("class C { static async prototype(){} }");
tf("class C { static async *prototype(){} }");
tf("class C { prototype(){} }");
t("class C { static ['prototype'](){} }");
tf("class C { static constructor(){} }");
tf("class C { get constructor(){} }");
tf("class C { *constructor(){} }");
tf("class C { async constructor(){} }");
tf("class C { 'constructor'(){} }");
tf("let z; function z(){}");
tf("function z(){} let z;");
tf("const z = 1; function* z(){}");
tf("class z {} async function z(){}");
t("let z1; function z1(){}");
t("function z2(){} const z2 = 1;");
t("{ let z; function z(){} }");
tf("{ let z; } function z(){}");
tf("var z; function z(){}");
tf("function z(){} function z(){}");
t("(function () { let z; { function z(){} } })");
r.join();
