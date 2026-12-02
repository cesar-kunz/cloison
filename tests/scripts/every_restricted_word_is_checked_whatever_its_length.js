// Each word an identifier may not be (ECMA-262 13.1.1, 12.7.2) is
// rejected, of every length and first and last letter: the reserved
// words, escaped (`\u0064o`, the shortest, `instanceof`, the longest);
// in strict code `implements` … `static`, `yield`, and the bindings
// `eval` and `arguments`; `await` in a class static block (15.7.1), its
// own and not a nested function's, where `arguments` and `return` are
// errors too, in an arrow as well. Words beside them (`dot`, `iff`,
// `evals`, `implement`) are fine. sm, V8 and QuickJS agree (JSC accepts
// `(\u0061wait) => 1` and `() => arguments` in a static block).
// expect: bad: all SyntaxError | fine: all accepted

function check(src) {
  try { Function(src); return "ok"; } catch (e) { return e instanceof SyntaxError ? "E" : "?" + e; }
}
// An escaped spelling: its first letter as `\uXXXX`.
function esc(w) {
  return "\\u" + w.charCodeAt(0).toString(16).padStart(4, "0") + w.slice(1);
}

var reserved = ["break", "case", "catch", "class", "const", "continue", "debugger", "default", "delete", "do",
  "else", "enum", "export", "extends", "false", "finally", "for", "function", "if", "import", "in", "instanceof",
  "new", "null", "return", "super", "switch", "this", "throw", "true", "try", "typeof", "var", "void", "while",
  "with"];
var strict = ["implements", "interface", "let", "package", "private", "protected", "public", "static", "yield"];

var bad = [];
for (var w of reserved) bad.push("var " + esc(w) + ";", "(" + esc(w) + ") => 1;", esc(w) + ": ;");
bad.push("var enum;");
for (var w of strict) bad.push("'use strict'; var " + w + ";", "'use strict'; " + esc(w) + " => 1;");
for (var w of ["eval", "arguments"]) bad.push("'use strict'; var " + w + ";", "'use strict'; (" + w + ") => 1;");
bad.push(
  "function* g() { var yield; }",
  "async function f() { var await; }",
  "class C { static { var await; } }",
  "class C { static { (\\u0061wait) => 1; } }",
  "class C { static { class D { static { await: ; } } } }",
  "class C { static { function f() {} var await; } }",
  "class C { static { arguments; } }",
  "class C { static { () => arguments; } }",
  "class C { static { return; } }",
  "class C { static { function f() {} return; } }",
  "class C { static {} m() { class D { static { arguments; } } } }",
  "var #x;",
);

var fine = [
  "var dot, iff, ins, evals, implement, interfaces, yields, awaits, Do, If, In, Let, $do, _if;",
  "'use strict'; var lets, packages, statics, Static, evaluate, argument, arguments_;",
  "var yield, await, let, static, l\\u0065t, \\u0079ield, \\u0061wait;",
  "class C { static { function f() { var await; arguments; return; } } }",
  "class C { static { (function () { await: ; }); } m() { var await; return arguments; } }",
  "class C { static {} } var await; function f() { return arguments; }",
  "class C { static { class D { m() { return arguments; } } } }",
  "async function f() { function g() { var await; } }",
  "function* g() { function h() { var yield; } }",
];

var badOut = bad.filter((s) => check(s) !== "E");
var fineOut = fine.filter((s) => check(s) !== "ok");
"bad: " + (badOut.length ? "accepted " + badOut.join(" ") : "all SyntaxError") +
  " | fine: " + (fineOut.length ? "rejected " + fineOut.join(" ") : "all accepted");
