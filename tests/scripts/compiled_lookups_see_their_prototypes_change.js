// Compiled code keeps its versions across changes to prototypes it never
// looked through (a class set up, an object given a prototype), but a
// change to one it did look through still takes effect: a property
// shadowing the one found, a setter or a read-only property on the way of
// a store adding one, a prototype's own prototype replaced, a prototype
// frozen. Each after the code is hot, the change made from a call it
// makes (so the code notices on its return) or between calls.
// expect: 0,0,0,0,0,0,0,0,0,0,0

var out = [];

// A load found on a grandparent; a class set up on the side (nothing
// compiled looked through it), then the parent shadows the property.
(function () {
  function A() {}
  A.prototype.m = 1;
  function B() {}
  B.prototype = Object.create(A.prototype);
  var b = new B();
  function get(o) { return o.m; }
  var bad = 0;
  for (var i = 0; i < 20000; i++) {
    if (i === 10000) {
      class Fresh extends A { f() { return 2; } }
      Object.setPrototypeOf(new Fresh(), B.prototype);
    }
    if (i === 15000) B.prototype.m = 2;
    if (get(b) !== (i < 15000 ? 1 : 2)) bad++;
  }
  out.push(bad);
})();

// The same, the shadowing made in a call from the hot loop.
(function () {
  function A() {}
  A.prototype.m = 1;
  function B() {}
  B.prototype = Object.create(A.prototype);
  var b = new B();
  function change(i) { if (i === 15000) B.prototype.m = 2; }
  var bad = 0;
  for (var i = 0; i < 20000; i++) {
    var x = b.m;
    change(i);
    var y = b.m;
    if (x !== (i <= 15000 ? 1 : 2)) bad++;
    if (y !== (i < 15000 ? 1 : 2)) bad++;
  }
  out.push(bad);
})();

// A load through a prototype whose own prototype is replaced, in a call.
(function () {
  function A() {}
  A.prototype.v = 1;
  function C() {}
  C.prototype.v = 3;
  function B() {}
  B.prototype = Object.create(A.prototype);
  var b = new B();
  function change(i) { if (i === 15000) Object.setPrototypeOf(B.prototype, C.prototype); }
  var bad = 0;
  for (var i = 0; i < 20000; i++) {
    change(i);
    if (b.v !== (i < 15000 ? 1 : 3)) bad++;
  }
  out.push(bad);
})();

// A load through a prototype that gets the property, defined, in a call.
(function () {
  function A() {}
  A.prototype.v = 1;
  function B() {}
  B.prototype = Object.create(A.prototype);
  var b = new B();
  function change(i) { if (i === 15000) Object.defineProperty(B.prototype, "v", { value: 4 }); }
  var bad = 0;
  for (var i = 0; i < 20000; i++) {
    change(i);
    if (b.v !== (i < 15000 ? 1 : 4)) bad++;
  }
  out.push(bad);
})();

// A store adding a property, then a setter for it on the prototype.
(function () {
  var P = { base: 0 };
  var hits = 0;
  function set(o) { o.x = 1; return o; }
  var bad = 0;
  for (var i = 0; i < 20000; i++) {
    if (i === 15000) Object.defineProperty(P, "x", { set: function () { hits++; }, configurable: true });
    var o = set(Object.create(P));
    if (i < 15000 ? !Object.prototype.hasOwnProperty.call(o, "x") : Object.prototype.hasOwnProperty.call(o, "x")) bad++;
  }
  out.push(bad + (hits === 5000 ? 0 : 1));
})();

// A store adding a property, then the prototype's property of that name
// made read-only (its attributes changed: the store does nothing).
(function () {
  var P = { y: 0 };
  function set(o) { o.y = 1; return o; }
  var bad = 0;
  for (var i = 0; i < 20000; i++) {
    if (i === 15000) Object.defineProperty(P, "y", { writable: false });
    var o = set(Object.create(P));
    if (o.y !== (i < 15000 ? 1 : 0)) bad++;
  }
  out.push(bad);
})();

// A method found on a prototype's prototype, which is then replaced.
(function () {
  function A() {}
  A.prototype.m = function () { return 1; };
  function C() {}
  C.prototype.m = function () { return 3; };
  function B() {}
  B.prototype = Object.create(A.prototype);
  var b = new B();
  function call(o) { return o.m(); }
  var bad = 0;
  for (var i = 0; i < 20000; i++) {
    if (i === 15000) Object.setPrototypeOf(B.prototype, C.prototype);
    if (call(b) !== (i < 15000 ? 1 : 3)) bad++;
  }
  out.push(bad);
})();

// A store adding a property, then the prototype holding it frozen.
(function () {
  var P = { z: 0 };
  function set(o) { o.z = 1; return o; }
  var bad = 0;
  for (var i = 0; i < 20000; i++) {
    if (i === 15000) Object.freeze(P);
    var o = set(Object.create(P));
    if (o.z !== (i < 15000 ? 1 : 0)) bad++;
  }
  out.push(bad);
})();

// A load from a class's prototype; subclasses set up meanwhile (their
// prototypes new, the code kept), then the method redefined on the class.
(function () {
  class K { m() { return 1; } }
  var k = new K();
  function call(o) { return o.m(); }
  var bad = 0;
  for (var i = 0; i < 20000; i++) {
    if (i % 1000 === 0) {
      class S extends K { n() { return i; } }
      if (new S().m() !== (i <= 15000 ? 1 : 4)) bad++;
    }
    if (i === 15000) Object.defineProperty(K.prototype, "m", { value: function () { return 4; } });
    if (call(k) !== (i < 15000 ? 1 : 4)) bad++;
  }
  out.push(bad);
})();

// An object a native constructor made for a subclass gets the subclass's
// prototype: its methods, not the base's, though code compiled for the
// base's objects runs.
(function () {
  class M extends Map { get(k) { return "sub"; } }
  function g(m) { return m.get(1); }
  var plain = new Map([[1, "base"]]);
  var bad = 0;
  for (var i = 0; i < 20000; i++) {
    if (g(plain) !== "base") bad++;
    if (i % 1000 === 0 && g(new M()) !== "sub") bad++;
  }
  out.push(bad);
})();

// Not prototypes: an object's property made a getter, another's made
// read-only, a third object given another prototype, each in a call.
var gp = { a: 1 }, ro = { b: 0 }, sw = Object.create({ c: 1 });
(function () {
  function change(i) {
    if (i !== 15000) return;
    Object.defineProperty(gp, "a", { get: function () { return 7; } });
    Object.defineProperty(ro, "b", { writable: false });
    Object.setPrototypeOf(sw, { c: 9 });
  }
  var bad = 0;
  for (var i = 0; i < 20000; i++) {
    change(i);
    if (gp.a !== (i < 15000 ? 1 : 7)) bad++;
    ro.b = i;
    if (ro.b !== (i < 15000 ? i : 14999)) bad++;
    if (sw.c !== (i < 15000 ? 1 : 9)) bad++;
  }
  out.push(bad);
})();

out.join();
