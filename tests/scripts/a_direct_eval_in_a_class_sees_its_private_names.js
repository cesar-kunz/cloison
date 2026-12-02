// A direct eval's code in a class sees the class's private names, its
// fields', methods', accessors', static ones', in a method, a field's
// initializer, an arrow, an eval in the eval's code (PerformEval,
// §19.2.1.1: the privateIdentifiers of the running context's
// PrivateEnvironment, against which AllPrivateIdentifiersValid checks the
// code): a class in the code may declare the name again, and its own
// shadows the caller's. Another name is a SyntaxError, as is one outside
// a class, the same source elsewhere (not a cached code of the first
// place), and an indirect eval's or a Function's. SpiderMonkey's, JSC's
// and V8's answers.
// expect: 4 1 4 11 true 1 10 107 2 9 TypeError | 1 4 11 true 1 10 107 2 9 TypeError | S S S S S S

class C {
  #x = 1;
  static #s = 2;
  get #g() { return 3; }
  #m() { return 4; }
  v = eval("this.#x + this.#g");
  a() { return eval("this.#x"); }
  b() { return eval("(() => this.#m())()"); }
  c() { return eval("eval('this.#x + 10')"); }
  d() { return eval("#x in this"); }
  e() { return eval("(function (o) { return o.#x; })")(this); }
  f() { return eval("class D { #y = 5; get() { return this.#y + eval('this.#y'); } } new D().get()"); }
  g() { return eval("var o = this; class E { #x = 7; h() { return eval('this.#x') + (#x in o ? 1 : 100); } } new E().h()"); }
  static s() { return eval("this.#s"); }
  i() { var o = new C(); eval("o.#x = 9"); return o.#x; }
  j(s) { return eval(s); }
}

function S(f) {
  try { f(); return "ok"; } catch (e) { return e instanceof SyntaxError ? "S" : "?" + e; }
}

var c = new C();
var runs = [];
for (var k = 0; k < 2; k++) {
  var r = k ? [] : [c.v];
  r.push(c.a(), c.b(), c.c(), c.d(), c.e(), c.f(), c.g(), C.s(), c.i());
  try { C.prototype.a.call({}); r.push("no error"); } catch (e) { r.push(e.constructor.name); }
  runs.push(r.join(" "));
}
var errors = [
  S(() => c.j("this.#nope")),
  S(() => eval("this.#x")),
  S(() => (function () { return eval("this.#x"); })()),
  S(() => c.j("(0, eval)('this.#x')")),
  S(() => c.j("new Function('return this.#x')")),
  S(() => c.j("({ #x: 1 })")),
];
runs.concat(errors.join(" ")).join(" | ");
