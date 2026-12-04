// Typed arrays' elements read in compiled code at keys it doesn't know the
// type of (elements of an array of anything, a loop index from
// `Math.min`): int32 keys first, read as at a known int32, then doubles
// (1.5, -0, 2 as a product), strings ("1", "x"), keys out of range and
// negative ones, NaN; views of a resizable buffer resized under them, of a
// buffer transferred. Each kind at a site of its own.
// Expected value from V8.
// expect: Int8Array:56,-122,-45,31,84,-70/56,-122,-45,31,84,-70,undefined,56,-122,undefined,undefined,undefined,undefined,undefined,undefined,-70,8,109 Uint8Array:56,134,211,31,84,186/56,134,211,31,84,186,undefined,56,134,undefined,undefined,undefined,undefined,undefined,undefined,186,8,109 Uint8ClampedArray:0,0,0,32,255,186/0,0,0,32,255,186,undefined,0,0,undefined,undefined,undefined,undefined,undefined,undefined,186,8,109 Int16Array:-200,-122,-45,31,340,186/-200,-122,-45,31,340,186,undefined,-200,-122,undefined,undefined,undefined,undefined,undefined,undefined,186,8,109 Uint16Array:65336,65414,65491,31,340,186/65336,65414,65491,31,340,186,undefined,65336,65414,undefined,undefined,undefined,undefined,undefined,undefined,186,8,109 Int32Array:-200,-122,-45,31,340,186/-200,-122,-45,31,340,186,undefined,-200,-122,undefined,undefined,undefined,undefined,undefined,undefined,186,8,109 Uint32Array:4294967096,4294967174,4294967251,31,340,186/4294967096,4294967174,4294967251,31,340,186,undefined,4294967096,4294967174,undefined,undefined,undefined,undefined,undefined,undefined,186,8,109 Float32Array:-200,-122.75,-45.5,31.75,340.75,186.25/-200,-122.75,-45.5,31.75,340.75,186.25,undefined,-200,-122.75,undefined,undefined,undefined,undefined,undefined,undefined,186.25,8,109 Float64Array:-200,-122.75,-45.5,31.75,340.75,186.25/-200,-122.75,-45.5,31.75,340.75,186.25,undefined,-200,-122.75,undefined,undefined,undefined,undefined,undefined,undefined,186.25,8,109 Float16Array:-200,-122.75,-45.5,31.75,340.75,186.25/-200,-122.75,-45.5,31.75,340.75,186.25,undefined,-200,-122.75,undefined,undefined,undefined,undefined,undefined,undefined,186.25,8,109 23556.666669547558 NaN 0.5000000149011612 NaN 0.5,1.5,2.5,3.5,undefined|0,16128,0,16320,16416 0.5,undefined,undefined,undefined,undefined|undefined,undefined,undefined,undefined,undefined 0.5,0,0,0,0|0,16128,0,0,0 0.5,0,0,0,0|0,16128,0,0,0 200,201,202,203,205 undefined,undefined,undefined,undefined,undefined
function S(v) { return Object.is(v, -0) ? "-0" : String(v); }
var kinds = [Int8Array, Uint8Array, Uint8ClampedArray, Int16Array, Uint16Array, Int32Array, Uint32Array, Float32Array, Float64Array, Float16Array];
var keys = [0, 1, 2, 3, 7, 5, 1.5, -0, "1", -1, 8, 100, NaN, "x", 4294967296, 2.5 * 2, "length", 4];
var read = "var out = []; for (var j = 0; j < n; j++) out.push(S(a[ks[j]])); return out.join(',');";
var out = [];
for (var k = 0; k < kinds.length; k++) {
  var rd = new Function("a", "ks", "n", "S", read);
  var a = new kinds[k](8);
  for (var i = 0; i < 8; i++) a[i] = i * 77.25 - 200;
  var first, later;
  for (var r = 0; r < 60; r++) first = rd(a, keys, 6, S);
  for (var r = 0; r < 60; r++) later = rd(a, keys, keys.length, S);
  out.push(kinds[k].name + ":" + first + "/" + later);
}
// A loop's index joined from `Math.min`'s result, as an audio limiter's.
function sum(a, xs) {
  var s = 0, end = Math.min(a.length, xs[0]);
  for (var i = xs[1]; i < end; i++) s += a[i] * 0.5;
  return s;
}
var f = new Float32Array(64);
for (var i = 0; i < 64; i++) f[i] = i / 3;
var t = 0;
for (var r = 0; r < 200; r++) t += sum(f, [r % 70, r % 5, "pad"]);
out.push(S(t), S(sum(f, [10.5, 1.5, "pad"])), S(sum(f, [3, "1", "pad"])), S(sum(f, [3, -2, "pad"])));
// Length-tracking and fixed views of a resizable buffer, shrunk and grown
// back; a view of a buffer transferred.
function views(v, ks) { var o = []; for (var j = 0; j < ks.length; j++) o.push(S(v[ks[j]])); return o.join(","); }
var rab = new ArrayBuffer(16, { maxByteLength: 32 });
var track = new Float32Array(rab), fixed = new Int16Array(rab, 0, 8);
for (var i = 0; i < 4; i++) track[i] = i + 0.5;
var ks = [0, 1, 2, 3, 5, "pad"];
ks.pop();
var seen = [];
for (var r = 0; r < 100; r++) {
  if (r == 50) rab.resize(6);
  if (r == 70) rab.resize(32);
  if (r == 0 || r == 50 || r == 70 || r == 99) seen.push(views(track, ks) + "|" + views(fixed, ks));
}
var buf = new ArrayBuffer(8), u = new Uint8Array(buf);
for (var i = 0; i < 8; i++) u[i] = 200 + i;
for (var r = 0; r < 100; r++) {
  if (r == 60) buf.transfer();
  if (r == 0 || r == 60) seen.push(views(u, ks));
}
out.push(seen.join(" "));
out.join(" ");
