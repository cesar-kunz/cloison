// An auto-accessor (`accessor x = 1`, proposal-decorators: FieldDefinition
// : `accessor` [no LineTerminator here] ClassElementName Initializer?)
// is a getter and a setter on the prototype (on the class, a static
// one), not enumerable, of a private field of each instance (of the
// class) its initializer sets: a subclass's instance has it, a
// subclass's constructor doesn't (a TypeError). Private ones are a
// private getter and setter; a computed key is evaluated once. A
// getter or setter defined after it replaces its own; `accessor` on
// its own line is a field of that name.
// expect: 1 2 3 4 5 | 10 30 40 50 | x,setZ,getZ,constructor | get x set x 0 1 false true | get [k] 1 | 1 TypeError | 7 | 3 undefined | true true | SyntaxError SyntaxError SyntaxError

var out = [];
var keys = 0;
var sym = Symbol("k");
function key() { keys++; return sym; }
class C {
  accessor x = 1;
  static accessor y = 2;
  accessor #z = 3;
  static accessor #w = 4;
  accessor [key()] = 5;
  getZ() { return this.#z; }
  setZ(v) { this.#z = v; }
  static getW() { return C.#w; }
  static setW(v) { C.#w = v; }
}
var c = new C();
out.push([c.x, C.y, c.getZ(), C.getW(), c[sym]].join(" "));
c.x = 10; c.setZ(30); C.setW(40); c[sym] = 50;
out.push([c.x, c.getZ(), C.getW(), c[sym]].join(" "));
out.push(Object.getOwnPropertyNames(C.prototype).sort().reverse().join(","));
var d = Object.getOwnPropertyDescriptor(C.prototype, "x");
out.push([d.get.name, d.set.name, d.get.length, d.set.length, d.enumerable, d.configurable].join(" "));
out.push(Object.getOwnPropertyDescriptor(C.prototype, sym).get.name + " " + keys);
class D extends C {}
var e;
try { D.y; } catch (x) { e = x.constructor.name; }
out.push([new D().x, e].join(" "));
class E {
  get v() { return 0; }
  accessor v = 7;
}
out.push(new E().v);
class F {
  accessor
  a = 3;
}
out.push(new F().a + " " + new F().accessor);
var o = new C();
out.push(["x", "y"].map((k) => !Object.keys(o).includes(k)).join(" "));
out.push([
  "class G { accessor *m() {} }",
  "class G { accessor #a; accessor #a; }",
  "class G { static accessor prototype; }",
].map((s) => { try { eval(s); return "ok"; } catch (x) { return x.constructor.name; } }).join(" "));
out.join(" | ");
