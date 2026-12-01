// Compiled code that relied on a prototype sees it change even after the
// prototype moved to another shape in a way that changes no lookup (its
// elements' type generalized, by a store or by a builtin, its out-of-line
// slots growing): the mark compiled code left on its shape goes with it.
// And `instanceof`'s cache, which takes a receiver's shape to fix its
// prototype chain, sees a prototype further up given another prototype,
// between calls or in a call made from the hot loop.
// stress slow: 600,000 cells made in loops of 300,000 rounds, a
// collection at every safepoint (nightly runs it)
// expect: 20000 20000 40000|40000 0 false|10000 10000 10000 10000 10000 10000 10000 10000 10000 10000|40000 40000 2|399980000 20000 20000|20000 20000 40000|10000 10000 50000 50000

var out = [];

// Array.prototype given an element, then a method called through it from
// Object.prototype shadowed on it.
(function () {
  Object.prototype.apFoo = function () { return 1; };
  var a = [1, 2, 3];
  function g() {
    var t = 0;
    for (var i = 0; i < 20000; i++) t += a.apFoo();
    return t;
  }
  var r = [g(), g()];
  Array.prototype[5] = 0.5;
  Array.prototype.apFoo = function () { return 2; };
  r.push(g());
  out.push(r.join(" "));
})();

// `instanceof`, the chain changed between runs of the compiled loop.
(function () {
  function A() {}
  function B() {}
  var P = Object.create(A.prototype);
  var o = Object.create(P);
  function g(x) {
    var t = 0;
    for (var i = 0; i < 20000; i++) if (x instanceof A) t++;
    return t;
  }
  var a = g(o) + g(o);
  Object.setPrototypeOf(P, B.prototype);
  out.push([a, g(o), o instanceof A].join(" "));
})();

// The same, the chain changed by a call the compiled loop makes.
(function () {
  function A() {}
  function B() {}
  var P = Object.create(A.prototype);
  var o = Object.create(P);
  var flip = false;
  function toggle() {
    flip = !flip;
    Object.setPrototypeOf(P, flip ? B.prototype : A.prototype);
  }
  function g(n) {
    var t = 0;
    for (var i = 0; i < n; i++) {
      if (i % 1000 == 999) toggle();
      if (o instanceof A) t++;
    }
    return t;
  }
  var r = [];
  for (var k = 0; k < 10; k++) r.push(g(20000));
  out.push(r.join(" "));
})();

// An element stored on a prototype (its elements' type changes, so its
// shape), then a property shadowing the one compiled code loads from
// further up.
(function () {
  var Q = { foo: 1 };
  var P = Object.create(Q);
  var o = Object.create(P);
  function g(x) {
    var t = 0;
    for (var i = 0; i < 20000; i++) t += x.foo;
    return t;
  }
  var a = g(o) + g(o);
  P[0] = 1.5;
  P.foo = 2;
  out.push([a, g(o), o.foo].join(" "));
})();

// An element on a prototype, then a setter for the name a compiled store
// adds.
(function () {
  var P = {};
  function C() {}
  C.prototype = P;
  var log = 0;
  function g() {
    var t = 0;
    for (var i = 0; i < 20000; i++) {
      var x = new C();
      x.bar = i;
      t += x.bar;
    }
    return t;
  }
  var a = g() + g();
  P[0] = "e";
  Object.defineProperty(P, "bar", { set(v) { log++; }, get() { return 1; } });
  out.push([a, g(), log].join(" "));
})();

// A prototype array's elements changed by a builtin, then a shadowing
// property.
(function () {
  var Q = { foo: 1 };
  var P = [1, 2, 3];
  Object.setPrototypeOf(P, Q);
  var o = Object.create(P);
  function g() {
    var t = 0;
    for (var i = 0; i < 20000; i++) t += o.foo;
    return t;
  }
  var r = [g(), g()];
  Array.prototype.fill.call(P, "s");
  P.foo = 2;
  r.push(g());
  out.push(r.join(" "));
})();

// A load from a prototype's out-of-line slot, its address compiled in: an
// element changes the prototype's shape, properties added move its
// out-of-line slots, then the property loaded is stored. Compiled code
// must not read the old slots (collections reuse them).
(function () {
  var P = { p0: 0, p1: 1, p2: 2, p3: 3, p4: 4, p5: 5 };
  P.foo = 0.25;
  P.foo = "x";
  P.foo = 0.5;
  var o = Object.create(P);
  function g(x) {
    var t = 0;
    for (var i = 0; i < 20000; i++) t += x.foo;
    return t;
  }
  var r = [g(o), g(o)];
  P[0] = 1.5;
  for (var k = 0; k < 40; k++) P["q" + k] = k;
  P.foo = 2.5;
  r.push(g(o));
  var junk = [];
  for (var k = 0; k < 300000; k++) junk.push({ a: k + 0.5, b: [k] });
  junk = null;
  for (var k = 0; k < 300000; k++) junk = [k + 0.25, "s" + k];
  r.push(g(o));
  out.push(r.join(" "));
})();

out.join("|");
