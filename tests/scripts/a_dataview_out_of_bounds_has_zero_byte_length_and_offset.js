// `byteLength` and `byteOffset` of a DataView whose buffer is detached or
// was shrunk below it are 0, as a typed array's: they threw a TypeError
// until the spec changed (ecma262 pull request 3972, merged 2026-10-31).
// Reading or writing through it still throws.
// expect: 0 0 | 2 2 2 1 | 0 0 0 0 | 1 2 2 1 | TypeError

var r = [];
var dv = new DataView(new ArrayBuffer(8), 4);
dv.buffer.transfer();
r.push(dv.byteLength, dv.byteOffset, "|");
var ab = new ArrayBuffer(4, { maxByteLength: 8 });
var auto = new DataView(ab, 2), fixed = new DataView(ab, 1, 2);
r.push(auto.byteLength, fixed.byteLength, auto.byteOffset, fixed.byteOffset, "|");
ab.resize(1);
r.push(auto.byteLength, auto.byteOffset, fixed.byteLength, fixed.byteOffset, "|");
ab.resize(3);
r.push(auto.byteLength, auto.byteOffset, fixed.byteLength, fixed.byteOffset, "|");
ab.resize(0);
try { fixed.getInt8(0); } catch (e) { r.push(e.constructor.name); }
r.join(" ");
