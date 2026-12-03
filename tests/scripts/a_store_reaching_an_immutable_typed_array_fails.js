// A store of a numeric key that reaches, up the prototype chain, a typed
// array on an immutable buffer fails (the immutable ArrayBuffer
// proposal's TypedArray [[Set]] step 1.b.ii), whatever the key: an index
// past its length or a non-integer one too, not only its elements. It was
// done silently for those, `Reflect.set` returning true.
// expect: false false false false | 0 0 0 | 4 TypeError TypeError TypeError

var ta = new Uint8Array(new ArrayBuffer(4).transferToImmutable());
var o = Object.create(ta), r = [];
r.push(Reflect.set(ta, "10", 1, o), Reflect.set(ta, 10, 1, o), Reflect.set(ta, "1.5", 1, o), Reflect.set(ta, "0", 1, o), "|");
function sloppy(x, k) { x[k] = 1; }
for (var n = 0; n < 2000; n++) { sloppy(o, 10); sloppy(o, "-0"); sloppy(o, 0); }
r.push(Object.keys(o).length, ta[0], ta.length === 4 ? 0 : 1, "|");
var t = 0;
for (var n = 0; n < 2000; n++) {
  try { (function () { "use strict"; o[10] = 1; })(); } catch (e) { t++; }
}
r.push(t === 2000 ? 4 : t);
for (var k of [10, "1.5", 0]) {
  try { (function () { "use strict"; o[k] = 1; })(); r.push("stored"); } catch (e) { r.push(e.constructor.name); }
}
r.join(" ");
