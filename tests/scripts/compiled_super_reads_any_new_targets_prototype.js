// A compiled `super()` (its parent entered directly) whose `new.target`
// is a proxy or a bound function reads its `prototype` through the
// runtime, which may run a trap or a getter.
// expect: true,true,true,true,true,true 6
class A { constructor(x) { this.x = x; } }
class B extends A { constructor(x) { super(x); this.b = 1; } }
function mk(i) { return new B(i); }
for (var i = 0; i < 20000; i++) mk(i);
function NT() {}
var P = { p: 1 };
var trapped = 0;
var px = new Proxy(NT, { get(t, k) { if (k === "prototype") { trapped++; return P; } return t[k]; } });
var res = [];
for (var i = 0; i < 3; i++) {
  try { var o = Reflect.construct(B, [i], px); res.push(Object.getPrototypeOf(o) === P && o.x === i && o.b === 1); }
  catch (e) { res.push(String(e)); }
}
var bnt = NT.bind(null);
Object.defineProperty(Function.prototype, "prototype", { get() { trapped++; return P; }, configurable: true });
for (var i = 0; i < 3; i++) {
  try { var o = Reflect.construct(B, [i], bnt); res.push(Object.getPrototypeOf(o) === P); }
  catch (e) { res.push(String(e)); }
}
res.join(",") + " " + trapped;
