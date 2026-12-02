// The body of an `if`, a loop, `with` or a label is a Statement, not a
// declaration (§14.6, §14.7, §14.11, §14.13): no function, class, `let`
// or `const` there. Annex B relaxes it for a plain function as an `if`'s
// branch (B.3.3) and as a label's body (B.3.1), in sloppy code only, but
// a labelled function may not be an `if`'s, a loop's or `with`'s body
// (IsLabelledFunction, §14.6.1, §14.7.1.1, §14.11.1). An
// ExpressionStatement doesn't start with `let [` (§14.5), even across a
// line break, while `let` and a line break before a name is the
// identifier `let` in sloppy code. `for (async of` isn't a `for … of`'s
// head (§14.7.5), `for await (async of` is; and `let` is reserved in
// strict code (§13.1.1). Both kinds of sources: an indirect eval's and
// Function's. SpiderMonkey's and V8's answers (JSC rejects `for (let in`
// and `for await (async of`, which the grammar allows).
// expect: E E E E E E E E E E E E E E E E E E E E E E E E E E E E | ok ok ok ok ok ok ok ok ok ok ok ok ok | function function 1

function check(src) {
  var a, b;
  try { (0, eval)(src); a = "ok"; } catch (e) { a = e instanceof SyntaxError ? "E" : "?" + e; }
  try { Function(src); b = "ok"; } catch (e) { b = e instanceof SyntaxError ? "E" : "?" + e; }
  return a === b ? a : a + "/" + b;
}

var errors = [
  "while (0) function f() {}",
  "do function f() {} while (0)",
  "for (;0;) function f() {}",
  "for (var x in {}) function f() {}",
  "for (var x of []) function f() {}",
  "with ({}) function f() {}",
  "while (0) async function f() {}",
  "while (0) function* f() {}",
  "while (0) class C {}",
  "while (0) const x = 1;",
  "while (0) let x;",
  "if (0) l: function f() {}",
  "if (0) ; else l: function f() {}",
  "while (0) l: function f() {}",
  "do l: function f() {} while (0)",
  "for (;0;) l: m: function f() {}",
  "for (var x in {}) l: function f() {}",
  "with ({}) l: function f() {}",
  "l: while (0) function f() {}",
  "'use strict'; l: function f() {}",
  "'use strict'; if (0) function f() {}",
  "if (0) let\n[a] = [];",
  "while (0) let\n[a] = [];",
  "l: let\n[a] = [];",
  "var async; for (async of []);",
  "'use strict'; for (let in {});",
  "'use strict'; let = 1;",
  "'use strict'; ({ let });",
];
var fine = [
  "if (0) function f() {}",
  "if (0) function f() {} else function g() {}",
  "l: function f() {}",
  "a: b: function f() {}",
  "l: { function f() {} }",
  "while (0) { function f() {} }",
  "var let; if (0) let\nx = 1;",
  "var let; l: let\nx = 1;",
  "var let; for (let in {});",
  "var async; for ((async) of []);",
  "for (async of => {}; 0;);",
  "async function f() { var async; for await (async of []); }",
  "if (0) let\n{}",
];

var runs = [];
runs.push((function () { if (1) function f() {} return typeof f; })());
runs.push((function () { l: function f() {} return typeof f; })());
runs.push((function () { var let = 0; if (1) let
  x = 1; return x; })());

[errors, fine].map((l) => l.map(check).join(" ")).concat(runs.join(" ")).join(" | ");
