// Early errors of class bodies and private names. A PrivateIdentifier
// names a class element, a member after `.` (not `super.#x`, §13.3.7),
// or is the left operand of an `in` (§13.10: RelationalExpression :
// PrivateIdentifier `in` ShiftExpression), nothing else: not an object
// literal's or a pattern's property name, nor an operand of another
// operator. A getter has no parameters, a setter exactly one, not a rest
// one (§15.4). A static block has no `return` (§15.7.1). An arrow
// function is a whole AssignmentExpression (§13.15): not an operand, nor
// a ClassHeritage, a LeftHandSideExpression. SpiderMonkey's, JSC's and
// V8's answers.
// expect: E E E E E E E E E E E E E E E E E E E E E E E E E E E E E E E E E E E | ok ok ok ok ok ok ok ok ok ok ok ok ok ok

function check(src) {
  try { (0, eval)(src); return "ok"; } catch (e) { return e instanceof SyntaxError ? "E" : "?" + e; }
}

var errors = [
  "({ #m() {} })",
  "({ get #m() {} })",
  "({ set #m(v) {} })",
  "({ *#m() {} })",
  "({ async #m() {} })",
  "({ async *#m() {} })",
  "({ #m: 1 })",
  "({ #m })",
  "class C { #m; x = { #m() {} } }",
  "class C { #f; m() { const { #f: x } = this; } }",
  "class C { #f; m() { ({ #f: x } = this); } }",
  "class C { #f; m() { var #f; } }",
  "class C { #f; m() { return super.#f; } }",
  "class C { #f; m() { return super.#f(); } }",
  "class C { #f; m() { #f in #f in this; } }",
  "class C { #f; m() { 1 + #f in this; } }",
  "class C { #f; m() { !#f in this; } }",
  "class C { #f; m() { a < #f in this; } }",
  "class C { #f; m() { (#f) in this; } }",
  "class C { #f; m() { for (#f in []) ; } }",
  "class C { #f; m() { #f in () => {}; } }",
  "class C { #f; m() { #f; } }",
  "class C { m() { this.#g; } }",
  "this.#g",
  "({ get a(p) {} })",
  "({ get a(p = null) {} })",
  "class C { static get a(p) {} }",
  "({ set a() {} })",
  "({ set a(x, y) {} })",
  "({ set a(...x) {} })",
  "class C { set a(x, y) {} }",
  "function f() { class C { static { return; } } }",
  "a in () => {}",
  "class C extends () => {} {}",
  "class C extends async () => {} {}",
];
var fine = [
  "class C { #f; m() { return #f in this in {}; } }",
  "class C { #f; m() { return #f in this ? 1 : 2; } }",
  "class C { #f; m() { return 1 < 2 && #f in this; } }",
  "class C { #f; m() { return !(#f in this); } }",
  "class C { #f; m() { return this?.#f; } }",
  "class C { #m; x = { [this.#m]: 1 } }",
  "class C { #x; m() { class D { n() { this.#x; } } } }",
  "class C { get #x() {} set #x(v) {} }",
  "({ set a([x, y] = []) {} })",
  "({ set a({ x }) {} })",
  "class C { static { () => { return; }; (function () { return; }); } }",
  "() => class extends (() => {}) {}",
  "x => () => {}",
  "() => [...() => {}, async () => {}, f(() => {}, a = () => {})]",
];

[errors, fine].map((l) => l.map(check).join(" ")).join(" | ");
