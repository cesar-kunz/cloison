// An identifier begins with a code point of Unicode's ID_Start, `$` or
// `_`, and goes on with ID_Continue, `$`, ZWNJ or ZWJ (§12.7:
// UnicodeIDStart, UnicodeIDContinue), the same whether written as is
// or as a `\u` escape (§12.7.1.1), in a name or a private name.
// U+0818 is a nonspacing mark (ID_Continue), U+1885 and U+2118 are
// Other_ID_Start, U+00B7 Other_ID_Continue, U+2E2F a letter (Lm) but
// Pattern_Syntax, so neither. SpiderMonkey's, JSC's and V8's answers.
// expect: ok E ok ok ok E ok E E E E E ok E E | ok E ok E

function check(src) {
  try { Function(src); return "ok"; } catch (e) { return e instanceof SyntaxError ? "E" : "?" + e; }
}
var c = String.fromCodePoint;
var hex = function (n) { return "\\u{" + n.toString(16) + "}"; };

var names = [
  "a" + c(0x818),
  c(0x818) + "a",
  "a" + hex(0x818),
  c(0x1885) + c(0x2118),
  "a" + c(0xb7),
  c(0xb7),
  "a" + c(0x200d) + c(0x200c),
  c(0x200d) + "a",
  c(0x2e2f),
  "a" + c(0x2e2f),
  hex(0x2e2f),
  "a" + hex(0x2e2f),
  hex(0x10000),
  hex(0x30) + "a",
  c(0x1f600),
];
var a = names.map(function (n) { return check("var " + n + " = 1;"); }).join(" ");

var privates = [
  "#" + c(0xe9),
  "#" + c(0x2e2f),
  "#a" + c(0x818),
  "#" + c(0x818),
];
var b = privates.map(function (n) { return check("class C { " + n + "; }"); }).join(" ");
a + " | " + b;
