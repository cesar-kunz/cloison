// Decorators (proposal-decorators, stage 3). The lists a class's
// decoration keeps (each element's initializers, extra initializers) are
// spec Lists, which no code sees: a setter on Array.prototype's indexes
// must not be handed them (they hold the private names). Stacked field
// and auto-accessor decorators' initializers run outermost first
// (ApplyDecoratorsToElementDefinition prepends each), after the field's
// own initializer. A computed-key auto-accessor's anonymous initializer
// is named after the key (CreateFieldInitializerFunction's
// [[ClassFieldInitializerName]]). An anonymous decorated class under a
// computed key is named by NamedEvaluation before its decorators run
// (ClassDefinitionEvaluation's SetFunctionName, then the context's
// `name`), and a class they return is not renamed.
// expect: none hidden | vab wde a,b,d,e | "g" "sg" "comp" | "comp" "comp" "Symbol(sy)" "[sy]" "comp" "comp" "kk" "kk" "kk2" "kk2" | "" "" "" "" "" | comp,function,comp2,string,comp4,string,comp3,string function comp2 comp3 own

var out = [];

// The records.
var seen = "";
for (let i = 0; i < 8; i++)
  Object.defineProperty(Array.prototype, i, {
    configurable: true,
    set(v) { seen += i; Object.defineProperty(this, i, { value: v, writable: true, enumerable: true, configurable: true }); },
  });
var adds = (v, c) => { c.addInitializer(function () {}); };
class P {
  @adds #secret = "hidden";
  @adds m() {}
  @adds accessor #a = 1;
  @adds static accessor s = 2;
  static peek(o) { return o.#secret; }
}
var p = new P();
for (let i = 0; i < 8; i++) delete Array.prototype[i];
out.push((seen || "none") + " " + P.peek(p));

// Initializers' order.
var log = [];
function fi(n) { return () => (x) => (log.push(n), x + n); }
function ai(n) { return () => ({ init(x) { log.push(n); return x + n; } }); }
class C { @fi("a") @fi("b") f = "v"; @ai("d") @ai("e") accessor h = "w"; }
var c = new C();
out.push(c.f + " " + c.h + " " + log);

// A computed-key auto-accessor's initializer.
class N { accessor [("g")] = () => {}; static accessor [("sg")] = function () {}; @((v) => ({ init: (x) => x })) accessor [("comp")] = () => {}; }
var n = new N();
out.push([n.g.name, N.sg.name, n.comp.name].map((s) => JSON.stringify(s)).join(" "));

// Decorated classes under computed keys.
var names = [];
var k = "comp";
function d(v, cx) { names.push(String(cx.name), v.name); }
var o = { [k]: @d class {} };
var o2 = { [Symbol("sy")]: @d class {} };
class S { static [k] = @d class {}; @((v) => (x) => x) ["kk"] = @d class {}; accessor ["kk2"] = @d class {}; }
new S();
out.push(names.map((s) => JSON.stringify(s)).join(" "));
var replace = (v) => class {};
var o3 = { [k]: @replace class {} };
class R { static [k] = @replace class {}; [k] = @replace class {}; accessor ["a"] = @replace class {}; @((v) => (x) => x) ["b"] = @replace class {}; }
var r = new R();
out.push([o3.comp.name, R.comp.name, r.comp.name, r.a.name, r.b.name].map((s) => JSON.stringify(s)).join(" "));
// Named when made: its static code sees the name, its own static `name`
// replaces it (before its decorators run, a method's).
var seen = [];
function sd(v, cx) { seen.push(String(cx.name), typeof v.name); }
var o4 = { [k]: @sd class { static name() {} }, [k + 2]: @sd class { static s = this.name; } };
class Q { accessor [k + 3] = @sd class { static s = this.name; }; static [k + 4] = @sd class { static name = "own"; }; }
var q = new Q();
out.push([seen.join(), typeof o4.comp.name, o4.comp2.s, q.comp3.s, Q.comp4.name].join(" "));
out.join(" | ");
