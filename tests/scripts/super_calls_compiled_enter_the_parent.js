// `super(…)` in compiled code enters the parent constructor's code: its
// `this` of `new.target`'s prototype through a chain of classes, a parent
// returning an object or (derived) a primitive, throwing, swapped for
// another, a plain function, one taking fewer parameters or a rest, and
// a constructor recursing until the stack runs out.
// expect: 3000|3000|3000|3000|3000|3000|3000|3000|3000|3000|RangeError
class A { constructor(x) { this.x = x; this.nt = new.target; } }
class B extends A { constructor(x) { super(x); this.b = 1; } }
class C extends B { constructor(x) { super(x + 1); this.c = 2; } }
class D extends C { constructor(x) { super(x + 1); } }
class Obj { constructor() { return { from: "obj" }; } }
class FromObj extends Obj { constructor() { super(); this.after = 1; } }
class Prim extends A { constructor() { super(1); return 7; } }
class PrimChild extends Prim { constructor() { super(); } }
class Thrower { constructor(t) { if (t) throw new Error("t"); this.ok = 1; } }
class Catches extends Thrower { constructor(t) { try { super(t); } catch (e) { return { caught: e.message }; } } }
function Plain(x) { this.p = x; }
class FromPlain extends Plain { constructor(x) { super(x, 1, 2); } }
function NT() { this.nt = new.target; }
class FromNT extends NT { constructor() { super(); } }
class Rest { constructor(...a) { this.n = a.length; } }
class FromRest extends Rest { constructor(a, b) { super(a, b); } }
class Other { constructor(x) { this.other = x; } }
class Swapped extends A { constructor(x) { super(x); } }
class Deep extends A { constructor(n) { super(n); this.next = new Deep(n + 1); } }

function run(i) {
  var n = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
  var d = new D(i), c = new C(i), b = new B(i);
  if (d.x === i + 2 && d.nt === D && Object.getPrototypeOf(d) === D.prototype && d.b === 1 && d.c === 2) n[0]++;
  if (c.x === i + 1 && c.nt === C && b.x === i && b.nt === B && !("c" in b)) n[1]++;
  var o = new FromObj(); if (o.from === "obj" && o.after === 1 && !(o instanceof FromObj)) n[2]++;
  try { new PrimChild(); } catch (e) { if (e instanceof TypeError) n[3]++; }
  if (new Catches(i % 2 === 0).caught === (i % 2 === 0 ? "t" : undefined)) n[4]++;
  if (new FromPlain(i).p === i) n[5]++;
  if (new FromNT().nt === FromNT) n[6]++;
  if (new FromRest(1, 2).n === 2) n[7]++;
  Object.setPrototypeOf(Swapped, i % 50 === 49 ? Other : A);
  var s = new Swapped(i); if (i % 50 === 49 ? s.other === i : s.x === i) n[8]++;
  if (Reflect.construct(C, [i], D).nt === D) n[9]++;
  return n;
}
var t = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
for (var i = 0; i < 3000; i++) { var r = run(i); for (var k = 0; k < r.length; k++) t[k] += r[k]; }
var deep;
try { new Deep(0); deep = "none"; } catch (e) { deep = e.constructor.name; }
t.concat(deep).join("|");
