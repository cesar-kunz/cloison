// Class constructors and functions reading `new.target`, run often
// enough to compile (called directly, inlined, entered from the
// interpreter): `super()` twice or never, an object or a primitive
// returned, `new.target` in arrows and through `Reflect.construct`,
// fields after `super()`, `extends null`, built-ins extended, a class
// called without `new`, `this` before `super()`.
// expect: 2,true,true,1,2,true,true,ReferenceError,ReferenceError,1,2,TypeError,1,true,7,true,,true,3,4,true,true,TypeError,3,1,true,true,m,2,true,true,3,true,function,true,true,Plain,true,true,true,true,false,TypeError,TypeError,ReferenceError,5,true

class A { constructor(x) { this.x = x; this.nt = new.target; } }
class B extends A { constructor(x, y) { super(x); this.y = y; } }
class C extends B { constructor() { super(1, 2); this.c = new.target === C; } }
class Twice extends A { constructor() { super(1); super(2); } }
class None extends A { constructor() { } }
class RetObj extends A { constructor() { super(1); return { o: 1 }; } }
class RetObjNoSuper extends A { constructor() { return { o: 2 }; } }
class RetPrim extends A { constructor() { super(1); return 5; } }
class RetUndef extends A { constructor() { super(1); return undefined; } }
class Arrow extends A { constructor() { var f = () => new.target; var g = () => super(7); g(); this.a = f(); } }
class Fields extends A { f1 = this.x + 1; f2 = new.target; constructor(x) { super(x); this.after = this.f1; } }
class Implicit extends B { }
class Null extends null { constructor() { return Object.create(Null.prototype); } }
class NullBad extends null { constructor() { super(); } }
class Arr extends Array { constructor(n) { super(n); this.tag = 1; } }
class Err extends Error { constructor(m) { super(m); this.k = 2; } }
class Prom extends Promise { constructor(f) { super(f); this.p = 3; } }
class Base { constructor() { this.b = new.target && new.target.name; } }
function Plain() { this.nt = new.target; }
function Called() { return new.target; }
class ThisBefore extends A { constructor() { this.z = 1; super(1); } }
class Spread extends A { constructor(...a) { super(...a); } }

function run(i) {
  var r = [];
  var b = new B(i, 2); r.push(b.x + b.y, b.nt === B, b instanceof A);
  var c = new C(); r.push(c.x, c.y, c.c, c.nt === C);
  try { new Twice(); r.push("no"); } catch (e) { r.push(e.constructor.name); }
  try { new None(); r.push("no"); } catch (e) { r.push(e.constructor.name); }
  r.push(new RetObj().o, new RetObjNoSuper().o);
  try { new RetPrim(); r.push("no"); } catch (e) { r.push(e.constructor.name); }
  r.push(new RetUndef().x);
  var a = new Arrow(); r.push(a.a === Arrow, a.x);
  var f = new Fields(i); r.push(f.f1 === i + 1, f.f2, f.after === i + 1);
  var im = new Implicit(3, 4); r.push(im.x, im.y, im.nt === Implicit);
  r.push(new Null() instanceof Null);
  try { new NullBad(); r.push("no"); } catch (e) { r.push(e.constructor.name); }
  var ar = new Arr(3); r.push(ar.length, ar.tag, Array.isArray(ar), ar instanceof Arr);
  var er = new Err("m"); r.push(er.message, er.k, er instanceof Err, er instanceof Error);
  var pr = new Prom(function (res) { res(1); }); r.push(pr.p, pr instanceof Prom, typeof pr.then);
  r.push(Reflect.construct(B, [1, 2], C).nt === C, Object.getPrototypeOf(Reflect.construct(B, [1, 2], C)) === C.prototype);
  r.push(Reflect.construct(Base, [], Plain).b, Reflect.construct(Plain, [], Base).nt === Base);
  r.push(new Plain().nt === Plain, Plain.call({}) === undefined, Called() === undefined, new Called() instanceof Called);
  try { A(); r.push("no"); } catch (e) { r.push(e.constructor.name); }
  try { B.call({}); r.push("no"); } catch (e) { r.push(e.constructor.name); }
  try { new ThisBefore(); r.push("no"); } catch (e) { r.push(e.constructor.name); }
  r.push(new Spread(5).x, new Spread(5).nt === Spread);
  return r.join(",");
}
var first = run(0), out = first;
for (var i = 0; i < 3000; i++) { var s = run(0); if (s !== first) { out = "differs at " + i + ": " + s; break; } }
out;
