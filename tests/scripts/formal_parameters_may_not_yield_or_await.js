// A YieldExpression or an AwaitExpression in formal parameters is an
// early error: a generator's, an async function's or an async
// generator's own (ECMA-262 15.5.1, 15.8.1, 15.6.1: "FormalParameters
// Contains YieldExpression/AwaitExpression"), an arrow's in a generator
// or an async function, whose parameters take [?Yield, ?Await] from the
// code around them (15.3.1), an async arrow's (15.9.1), and in a class
// static block, which is [+Await] (15.7.1). Where the grammar has [Yield]
// or [Await], `yield` or `await` is no identifier either (13.1.1): an
// arrow's parameter in a static block, or nested in an async arrow's
// parameters; a generator or async generator expression's own name. But
// a plain function expression's name has neither, even in a generator,
// and a function's parameters nested in a generator's are its own. The
// GeneratorFunction and AsyncGeneratorFunction constructors parse their
// parameters as a generator's. SpiderMonkey's, JSC's and V8's answers.
// expect: E E E E E E E E E E E E E E E E E E E E E E E | ok ok ok ok ok ok ok ok ok ok ok ok | E E E | ok ok

function check(src) {
  try { (0, eval)(src); return "ok"; } catch (e) { return e instanceof SyntaxError ? "E" : "?" + e; }
}

var errors = [
  "function* g(x = yield) {}",
  "function* g(x = yield 1) {}",
  "(function* (x = yield) {})",
  "class C { *g(x = yield) {} }",
  "class C { static *g(x = yield) {} }",
  "({ *g(x = yield) {} })",
  "function* g({ x = yield }) {}",
  "function* g(...[x = yield]) {}",
  "function* g(x = class { [yield]() {} }) {}",
  "async function f(x = await 1) {}",
  "async function* g(x = await 1) {}",
  "async function* g(x = yield) {}",
  "async (x = await 1) => {}",
  "function* g() { (x = yield) => {}; }",
  "function* g() { (a, b = yield 1) => {}; }",
  "async function f() { (x = await 1) => {}; }",
  "class C { static { (await => 0); } }",
  "class C { static { ((x = await) => 0); } }",
  "async (a = (await) => {}) => {}",
  "async (a = (...await) => {}) => {}",
  "(async function* await() {})",
  "(async function* yield() {})",
  "(function* yield() {})",
];
var fine = [
  "(function* () { (function yield() {}); })",
  "(async function () { (function await() {}); })",
  "function* yield() {}",
  "function* g() { function f(x = yield) {} }",
  "function* g(x = function* () { yield 1; }) {}",
  "async function f(x = async () => { await 1; }) {}",
  "function* g() { () => yield; }",
  "function f(x = yield) {}",
  "(x = await) => x",
  "class C { static { function f(await) {} } }",
  "function* g() { (a, b = (yield)); }",
  "function* g() { class C extends (yield) {} }",
];
var result = errors.map(check).join(" ") + " | " + fine.map(check).join(" ");

function construct(F, params) {
  try { F(params, ""); return "ok"; } catch (e) { return e instanceof SyntaxError ? "E" : "?" + e; }
}
var GeneratorFunction = Object.getPrototypeOf(function* () {}).constructor;
var AsyncGeneratorFunction = Object.getPrototypeOf(async function* () {}).constructor;
result += " | " + [
  construct(GeneratorFunction, "x = yield"),
  construct(AsyncGeneratorFunction, "x = yield"),
  construct(AsyncGeneratorFunction, "x = await 42"),
].join(" ") + " | " + [
  construct(GeneratorFunction, "x = 1"),
  construct(AsyncGeneratorFunction, "x = 1"),
].join(" ");
result;
