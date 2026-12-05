// `instanceof` at sites that see many receiver shapes (Snap!'s morphs):
// the receiver's chain walked inline past the site's two cached shapes,
// true at the prototype, false at a chain's plain end; primitives false;
// a proxy on the way, a `prototype` that is no object, a prototype
// changed and a null-prototype chain still as the spec says.
// expect: 16000,10000,24000,0|true,false|TypeError|8000|5000|true,false,true|1000

function A() {}
function B() {}
B.prototype = Object.create(A.prototype);
function C() {}
C.prototype = Object.create(B.prototype);
function U() {}
function isA(o) { return o instanceof A; }
function isB(o) { return o instanceof B; }
function isU(o) { return o instanceof U; }

var objs = [];
for (var i = 0; i < 16; i++) {
  var o = i % 3 == 0 ? new A() : i % 3 == 1 ? new B() : new C();
  o["k" + i] = i; // a shape of its own
  objs.push(o);
}
var prims = [1, 2.5, "s", true, null, undefined, Symbol("x"), 10n];
var a = 0, b = 0, p = 0, u = 0;
for (var it = 0; it < 1000; it++) {
  for (var i = 0; i < objs.length; i++) {
    if (isA(objs[i])) a++;
    if (isB(objs[i])) b++;
    if (isU(objs[i])) u++;
  }
  for (var i = 0; i < prims.length; i++) if (!isA(prims[i]) && !isU(prims[i])) p += 3;
}
var r = [[a, b, p, u].join()];

// A proxy at the end of a chain: its getPrototypeOf trap answers.
var trapped = Object.create(new Proxy({}, { getPrototypeOf: function () { return A.prototype; } }));
var plain = Object.create(null);
r.push([isA(trapped), isA(plain)].join());

// A prototype that is no object.
var thrown = "";
U.prototype = 5;
try { isU(objs[0]); } catch (e) { thrown = e.constructor.name; }
r.push(thrown);
U.prototype = A.prototype;
var n = 0;
for (var it = 0; it < 500; it++) for (var i = 0; i < objs.length; i++) if (isU(objs[i])) n++;
r.push(n);

// The chain changed under the site.
Object.setPrototypeOf(B.prototype, Object.prototype);
var m = 0;
for (var it = 0; it < 500; it++) for (var i = 0; i < objs.length; i++) if (!isA(objs[i])) m++;
r.push(m);

// A proxy receiver, and a proxy made a prototype on the chain.
var pr = new Proxy({}, { getPrototypeOf: function () { return B.prototype; } });
Object.setPrototypeOf(C.prototype, new Proxy({}, { getPrototypeOf: function () { return B.prototype; } }));
r.push([isB(pr), isA(pr), isB(objs[2])].join());
var q = 0;
for (var it = 0; it < 1000; it++) if (isB(objs[2 + 3 * (it % 4)])) q++;
r.push(q);
r.join("|");
