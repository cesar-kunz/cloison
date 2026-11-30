// A far array (an element at 1e8) with an accessor or a read-only
// element, kept as a named property, made dense again by a truncation:
// it got the shape of an array whose elements take the fast stores, which
// wrote the element's hole, skipping the setter or the read-only check
// and leaving the property a data one.
// expect: G G 3001 acc | 0:TypeError R

var log = 0;
var a = [0, 1, 2, 3, 4, 5, 6, 7];
a[1e8] = 1;
Object.defineProperty(a, 5, {
  get() { return "G"; }, set(v) { log++; }, configurable: true, enumerable: true,
});
a.length = 10;
function st(x, i, v) { x[i] = v; }
function rd(x, i) { return x[i]; }
var r = [];
a[5] = "direct";
r.push(a[5]);
for (var k = 0; k < 3000; k++) st(a, 5, k);
r.push(rd(a, 5), log, Object.getOwnPropertyDescriptor(a, 5).get ? "acc" : "data");

var b = [0, 1, 2, 3, 4, 5, 6, 7];
b[1e8] = 1;
Object.defineProperty(b, 5, { value: "R", writable: false, configurable: true, enumerable: true });
b.length = 10;
var s = "none";
for (var k = 0; k < 3000; k++) {
  try { (function () { "use strict"; b[5] = k; })(); } catch (e) { s = k + ":" + e.constructor.name; break; }
}
r.join(" ") + " | " + s + " " + b[5];
