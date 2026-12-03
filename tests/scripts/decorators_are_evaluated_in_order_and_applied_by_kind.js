// Decorators (proposal-decorators, stage 3, with decorator metadata):
// the class's and its elements' are evaluated in source order with the
// computed keys (DecoratorListEvaluation), then called innermost first:
// the static methods' and accessors', the instance ones', the static
// fields', the instance fields', the class's (ClassDefinitionEvaluation).
// A member decorator is called with its object as `this`. Each gets a
// context object (kind, access, static, private, name, addInitializer,
// metadata); a method's may return a replacement, a field's an
// initializer given the initial value, an accessor's {get, set, init},
// the class's a new class. Extra initializers run: the methods' before
// the fields, a field's after it, the static methods' before the static
// fields, the class's last. Not a function where one is due: a
// TypeError. A decorated computed field's anonymous function is named
// after its key before its decorators' initializers see it. A
// decorator on a static block or a constructor, or on
// anything but a class: a SyntaxError.
// expect: eval C,eval m,eval sm,eval f,key f,eval sf,eval a,eval pm,eval pf,sm:method:sm:true:false,m:method:m:false:false,a:accessor:a:false:false,pm:method:#pm:false:true,sf:field:sf:true:false,f:field:f:false:false,pf:field:#pf:false:true,C:class:C,init sm,init sf,init C,---,init m,init pm,init f,init a,init pf | wrapped m wrapped sm 20 30 105 wrapped pm 50 true | kind,access,static,private,name,addInitializer,metadata | true 1 true | 3 true 3 false TypeError | true | TypeError TypeError TypeError | SyntaxError SyntaxError SyntaxError SyntaxError SyntaxError ok | dk wk 5

var out = [];
var log = [];
function logged(tag) {
  return function (value, cx) {
    log.push(tag + ":" + cx.kind + ":" + String(cx.name) + (cx.kind === "class" ? "" : ":" + cx.static + ":" + cx.private));
    cx.addInitializer(function () { log.push("init " + tag); });
    if (cx.kind === "method") return function (...a) { return "wrapped " + value.apply(this, a); };
    if (cx.kind === "field") return function (v) { return v * 10; };
    if (cx.kind === "accessor") return { get() { return value.get.call(this) + 100; }, init(v) { return v + 1; } };
    if (cx.kind === "class") return class extends value { static tagged = true; };
  };
}
function k(x) { log.push("key " + x); return x; }
var dec = (t) => { log.push("eval " + t); return logged(t); };
@dec("C") class C {
  @dec("m") m() { return "m"; }
  @dec("sm") static sm() { return "sm"; }
  @dec("f") [k("f")] = 2;
  @dec("sf") static sf = 3;
  @dec("a") accessor a = 4;
  @dec("pm") #pm() { return "pm"; }
  @dec("pf") #pf = 5;
  get pm() { return this.#pm(); }
  get pf() { return this.#pf; }
}
log.push("---");
var c = new C();
out.push(log.join(","));
out.push([c.m(), C.sm(), c.f, C.sf, c.a, c.pm, c.pf, C.tagged].join(" "));

// The context object, `this`, metadata.
var cx, self;
var ns = { d(v, x) { cx = x; self = this; } };
class M { @ns.d static x = 1; }
out.push(Object.keys(cx).join(","));
out.push([self === ns, M[Symbol.metadata] === cx.metadata && Object.getPrototypeOf(cx.metadata) === null ? 1 : 0,
  (() => { class N extends M { @ns.d y; } return Object.getPrototypeOf(N[Symbol.metadata]) === M[Symbol.metadata]; })()].join(" "));

// Access to a private field; addInitializer once its decorator returned.
var access, add;
class P {
  @((v, x) => { access = x.access; add = x.addInitializer; }) #x = 2;
  static make() { return new P(); }
}
var p = P.make();
var e;
try { add(() => {}); } catch (x) { e = x.constructor.name; }
access.set(p, 3);
out.push([access.get(p), access.has(p), access.get(p), access.has({}), e].join(" "));

// A getter's decorator returning a function replaces it.
class G { @((g) => function () { return g.call(this) * 2 > 0; }) get v() { return 1; } }
out.push(new G().v);

// Results of the wrong type.
out.push([
  () => { class X { @(() => 1) m() {} } },
  () => { class X { @(() => 1) f; } },
  () => { @(() => ({})) class X {} },
].map((f) => { try { f(); return "ok"; } catch (x) { return x.constructor.name; } }).join(" "));

out.push([
  "function d() {} class X { @d static {} }",
  "function d() {} class X { @d constructor() {} }",
  "function d() {} @d function f() {}",
  "function d() {} ({ @d m() {} })",
  "function d() {} @d.x[0] class X {}",
  "var d = { x: [() => {}] }; @(d.x[0]) class X {}",
].map((s) => { try { eval(s); return "ok"; } catch (x) { return x.constructor.name; } }).join(" "));
var named = [];
class Named {
  @((v, x) => (f) => (named.push(f.name), f)) ["d" + "k"] = function () {};
  @((v, x) => (f) => f) ["w" + "k"] = class {};
  @((v, x) => (f) => f) ["n"] = 5;
}
var nm = new Named();
out.push([named[0], nm.wk.name, nm.n].join(" "));
out.join(" | ");
