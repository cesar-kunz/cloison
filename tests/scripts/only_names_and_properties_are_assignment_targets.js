// An assignment's, an update's or a `for` head's target is a name or a
// property reference, or an object or array literal refined into a
// pattern (ECMA-262 8.6.4 AssignmentTargetType, 13.15.1, 13.4.1); not
// `new.target` (13.3.12.1), an arrow function, a tagged template (Annex
// B's web-compat call targets are plain calls only), nor a literal in
// parentheses (`({}) = 1`). A pattern's element is a literal refined in
// turn, with its default (`[{} = 1] = a`), or a simple target, in
// parentheses or not, but not a literal or an assignment in them
// (13.15.5.1); a rest element is last, no comma after it (13.15.5). A
// name in parentheses is no IdentifierRef: no NamedEvaluation (13.15.2).
// `delete name` is an error in strict code, the name in parentheses or
// not (13.5.1.1), and `delete new.target` is true (13.5.1.2).
// SpiderMonkey's and JSC's answers.
// expect: E E E E E E E E E E E E E E E E E E E E E E E E E E E E E E E E | ok ok ok ok ok ok ok ok ok ok ok ok ok ok | 1 5 5 3 4 4 1 7 9 | true true | "" "" b hn

function check(src) {
  var a, b;
  try { (0, eval)(src); a = "ok"; } catch (e) { a = e instanceof SyntaxError ? "E" : "?" + e; }
  try { Function(src); b = "ok"; } catch (e) { b = e instanceof SyntaxError ? "E" : "?" + e; }
  return a === b ? a : a + "/" + b;
}

// (In a function, for `new.target`.)
var errors = [
  "function f() { new.target = 1; }",
  "function f() { (new.target) = 1; }",
  "function f() { new.target += 1; }",
  "function f() { new.target ??= 1; }",
  "function f() { new.target++; }",
  "function f() { --new.target; }",
  "function f() { (new.target)--; }",
  "function f() { for (new.target in {}); }",
  "function f() { for (new.target of []); }",
  "function f() { [new.target] = []; }",
  "function f() { ({ a: new.target } = {}); }",
  "() => ({}) = 1;",
  "async () => ({}) = 1;",
  "o.f()`` = 1;",
  "f`` = 1;",
  "(o.f``) = 1;",
  "f``++;",
  "for (f`` in {});",
  "({}) = 1;",
  "([a]) = 1;",
  "({ a = 1 }) = {};",
  "[({ a: b })] = [{}];",
  "[([b])] = [[]];",
  "[(a = 1)] = [];",
  "({ a: (b = 1) } = {});",
  "[...x,] = [];",
  "({ ...r, } = {});",
  "for ([...x,] of []);",
  "for ({ ...r, } in {});",
  "for (({ x }) of []);",
  "'use strict'; delete x;",
  "'use strict'; delete ((x));",
];
var fine = [
  "var a; (a) = 1;",
  "var o = {}; (o.a) = 1; (o['b']) += 1;",
  "var a; [(a)] = [1];",
  "var o = {}; [(o.a), (o['b'])] = [1, 2];",
  "var a; ({ x: (a) } = {});",
  "var a; [{} = 1] = [];",
  "var a; [{ a } = { a: 1 }, [a] = [2]] = [];",
  "var y; ({ a: [y] = [5] } = {});",
  "var r; ({ ...r } = {}); [...r] = [];",
  "var r; for ([...r] of []); for ({ ...r } in {});",
  "if (0) f() = 1;",
  "if (0) f()++;",
  "var x; delete x; delete ((x));",
  "var a = [...[1],], o = { ...{},};",
];

var runs = [];
var a, b, o = {}, x, y, r;
[a = 1] = [];
runs.push(a);
[(a)] = [5];
runs.push(a);
[(o.x)] = [5];
runs.push(o.x);
[{ x } = { x: 3 }] = [];
runs.push(x);
({ a: { x } = { x: 4 } } = {});
runs.push(x);
({ y = 4 } = {});
runs.push(y);
({ ...r } = { a: 1 });
runs.push(r.a);
[...[x]] = [7];
runs.push(x);
for ([x] of [[9]]);
runs.push(x);

function nt() { return delete (new.target); }

var fn, gn, hn;
(fn) = function () {};
(gn) = () => {};
[b = function () {}] = [];
hn = function () {};
var names = [JSON.stringify(fn.name), JSON.stringify(gn.name), b.name, hn.name];

[errors.map(check).join(" "), fine.map(check).join(" "), runs.join(" "), [nt(), new nt() instanceof nt].join(" "), names.join(" ")].join(" | ");
