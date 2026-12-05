// `instanceof` with functions of shapes other than the plain function's
// (Snap!'s constructors carry an `uber`; a class; a function whose
// `prototype` was redefined): cached by the function's shape while it
// has no `Symbol.hasInstance` of its own nor a prototype other than
// `Function.prototype`; one given either later, or a static one on a
// parent class, is asked.
// expect: 3500,3250,250,4000|0,250|yes,no|3500,0

function Morph() {}
Morph.uber = Object.prototype;
Morph.prototype.draw = function () {};
function Box() {}
Box.prototype = Object.create(Morph.prototype);
Box.uber = Morph.prototype;
Box.count = 0;
class K {}
class L extends K {}
function isM(o) { return o instanceof Morph; }
function isB(o) { return o instanceof Box; }
function isK(o) { return o instanceof K; }
function isL(o) { return o instanceof L; }
var objs = [new Morph(), new Box(), new L(), new K()];
for (var i = 0; i < 12; i++) { var o = new Box(); o["p" + i] = i; objs.push(o); }
var m = 0, b = 0, l = 0, k = 0;
for (var it = 0; it < 250; it++) {
  for (var i = 0; i < objs.length; i++) {
    if (isM(objs[i])) m++;
    if (isB(objs[i])) b++;
    if (isL(objs[i])) l++;
    if (isK(objs[i]) || isM(objs[i])) k++;
  }
}
var r = [[m, b, l, k].join()];
// L's parent, a function L's shape has for prototype, gets a static
// `Symbol.hasInstance`: asked.
Object.defineProperty(K, Symbol.hasInstance, { value: function (v) { return typeof v == "number"; } });
var kl = 0, kk = 0;
for (var it = 0; it < 250; it++) {
  for (var i = 0; i < objs.length; i++) { if (isL(objs[i])) kl++; }
  if (isK(it)) kk++;
}
r.push([kl, kk].join());
// Box gets a `Symbol.hasInstance` of its own.
Object.defineProperty(Box, Symbol.hasInstance, { value: function (v) { return v === 1; } });
r.push([isB(1) ? "yes" : "no", isB(objs[5]) ? "yes" : "no"].join());
// A `prototype` made read-only (another shape).
function N() {}
Object.defineProperty(N, "prototype", { value: Morph.prototype, writable: false });
var n = 0, z = 0;
for (var it = 0; it < 250; it++) for (var i = 0; i < objs.length; i++) { if (objs[i] instanceof N) n++; if (isB(objs[i])) z++; }
r.push([n, z].join());
r.join("|");
