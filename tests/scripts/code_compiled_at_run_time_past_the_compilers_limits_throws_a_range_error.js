// Code compiled at run time past what the compiler supports (here an
// expression needing more than 256 registers): an indirect `eval`'s, a
// direct one's, `Function`'s and a lazily compiled function's, thrown
// as a RangeError, an Error object. It was thrown as a string,
// "unsupported: in eval'd code: …", with no `name` or `message`. (V8,
// SpiderMonkey and JavaScriptCore have no such limit; they throw their
// own resource limits as Error objects too.)
// expect: RangeError true true,RangeError true true,RangeError true true,RangeError true true,SyntaxError

var r = [];
function show(f) {
  try {
    f();
    r.push("no error");
  } catch (e) {
    r.push(e.name + " " + (e instanceof RangeError) + " " + e.message.includes("more than 256 registers"));
  }
}
var expr = "g(1, 2, ".repeat(130) + "0" + ")".repeat(130);
show(() => (0, eval)("function g(a, b, c) { return c }" + expr));
show(() => eval("function g(a, b, c) { return c }" + expr));
show(() => Function("g", "return " + expr)((a, b, c) => c));
var lazy = (0, eval)("(function outer() { return function (g) { return " + expr + " } })");
show(() => lazy()((a, b, c) => c));
// (A syntax error is still one.)
try { eval("1 +"); } catch (e) { r.push(e.name); }
r.join();
