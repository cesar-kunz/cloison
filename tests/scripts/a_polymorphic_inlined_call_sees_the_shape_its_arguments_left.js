// `o.m(…)` inlined for two callees, each found under one receiver shape:
// the cases assumed the receiver had that shape at the call. Its
// arguments changed it (`o.x = v` adds a property, `o[0] = v` generalizes
// the elements), so the inlined `this.x` read the prototype's, `this.y =`
// took the transition of the old shape and lost `x`, and `this[0]` read
// a pointer's or a double's low bits as an int32. The shape is assumed now
// only with nothing but moves between the callee's load and the call.
// expect: 0 0 0

function A() { this.a = 1; }
A.prototype.x = "proto";
A.prototype.m = function () { return this.x; };
A.prototype.n = function () { this.y = "y"; };
function B() { this.b = 1; }
B.prototype.x = "proto";
B.prototype.m = function () { return this.x; };
B.prototype.n = function () { this.y = "y"; };
function get(o) { return o.m(o.x = "own"); }
function set(o, v) { o.n(o.x = v); return o; }

function C() { this[0] = 1; this.k = 1; }
C.prototype.e = function () { return this[0]; };
function D() { this[0] = 2; this.j = 1; }
D.prototype.e = function () { return this[0]; };
function elem(o, v) { return o.e(o[0] = v); }

var gets = 0, sets = 0, elems = 0;
var odd = [1.5, "str", 2.5, {}, 3.5, "x", 1e300, null, -0.5, true];
for (var i = 0; i < 3000; i++) {
  new A().m(); new B().m(); new A().n(); new B().n();
  if (get(i & 1 ? new A() : new B()) !== "own") gets++;
  var o = set(i & 1 ? new A() : new B(), "x" + i);
  if (o.x !== "x" + i || o.y !== "y") sets++;
  var v = i < 2990 ? i : odd[i - 2990];
  if (elem(i & 1 ? new C() : new D(), v) !== v) elems++;
}
[gets, sets, elems].join(" ");
