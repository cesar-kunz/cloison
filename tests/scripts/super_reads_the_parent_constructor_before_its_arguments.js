// `super(args)` gets the parent constructor (GetSuperConstructor) before
// it evaluates the arguments, and checks it is a constructor after them
// (13.3.7.1, steps 2-5): an argument changing the class's prototype
// changes nothing; a non-constructor set before is a TypeError thrown
// after the arguments ran. The same in an arrow and in a direct eval,
// and compiled.
// expect: A|A|arg,TypeError|A1,A2|A|A|A|A|A
var log = [];
class A { constructor(x) { log.push("A" + (typeof x == "number" ? x : "")); } }
class C { constructor() { log.push("C"); } }
class B extends A { constructor() { super(Object.setPrototypeOf(B, C)); } }
new B();
var r = [log.join()];
log = [];
class D extends A { constructor() { super(Object.setPrototypeOf(D, {})); } }
new D();
r.push(log.join());
log = [];
class E extends A { constructor() { super(log.push("arg")); } }
Object.setPrototypeOf(E, {});
try { new E(); } catch (e) { log.push(e.constructor.name); }
r.push(log.join());
log = [];
// (Arguments running no code.)
class F extends A { constructor(x) { var y = x; super(y); } }
new F(1);
new F(2);
r.push(log.join());
// In an arrow, in a direct eval, in a direct eval in an arrow.
function each(make) {
  log = [];
  var K = make();
  new K();
  r.push(log.join());
}
each(() => { class G extends A { constructor() { var f = () => super(Object.setPrototypeOf(G, C)); f(); } } return G; });
each(() => { class G extends A { constructor() { eval("super(Object.setPrototypeOf(G, C))"); } } return G; });
each(() => { class G extends A { constructor() { var f = () => eval("super(Object.setPrototypeOf(G, C))"); f(); } } return G; });
// Many constructions, each setting the prototype back; then in an arrow
// whose loop compiles it (a constructor isn't compiled).
var ok = true;
class H extends A { constructor() { super(Object.setPrototypeOf(H, C)); Object.setPrototypeOf(H, A); } }
for (var i = 0; i < 3000; i++) { log = []; new H(); if (log.join() != "A") ok = false; }
r.push(ok ? "A" : "C");
class I extends A {
  constructor(k) {
    var f = () => { var s = 0; for (var i = 0; i < 50; i++) s += i; super(k ? Object.setPrototypeOf(I, C) && "" : ""); };
    f();
    if (k) Object.setPrototypeOf(I, A);
  }
}
ok = true;
for (var i = 0; i < 3000; i++) { log = []; new I(i % 100 == 99); if (log.join() != "A") ok = false; }
r.push(ok ? "A" : "C");
r.join("|");
