// Keyed stores at sites given up on (receivers of many kinds) go through
// the runtime: a symbol's key on arrays and objects (Sass's
// `target[init.arrayRti] = rti`), an index far past a plain object's
// elements (hash tables of `Object.create(null)` keyed by hash codes), a
// double naming an index (typed arrays indexed by sums of doubles). The
// runtime leaves to the interpreter where it can't store as it would:
// frozen or non-extensible receivers, a setter on the prototype, a
// prototype receiver, a key that names no index.
// expect: 6000,600,true,7,,3000,1500,2,600,9,0,1,9,,,755

"use strict";
var K = Symbol("rti");
var H = Symbol("hash");
var out = [];
var pad = 0;
// (Too large to inline: the store is the root's own.)
function set(o, k, v) {
  o[k] = v;
  if (v === pad) {
    pad += v * 2 + v * 3 + v * 4 + v * 5 + v * 6 + v * 7 + v * 8 + v * 9;
    pad += v * 2 + v * 3 + v * 4 + v * 5 + v * 6 + v * 7 + v * 8 + v * 9;
    pad += v * 2 + v * 3 + v * 4 + v * 5 + v * 6 + v * 7 + v * 8 + v * 9;
    pad += v * 2 + v * 3 + v * 4 + v * 5 + v * 6 + v * 7 + v * 8 + v * 9;
  }
  return o;
}
// Receivers of many kinds first: the site is given up on.
var kinds = [[1], {a: 1}, new Int8Array(4), [1, 2, 3], {b: 2, c: 3}, new Float64Array(2), Object.create(null)];
for (var r = 0; r < 50; r++) for (var j = 0; j < kinds.length; j++) set(kinds[j], r & 3, r + 1);
pad = -1;

// Symbols' keys on fresh arrays and objects.
var s = 0;
for (var i = 0; i < 2000; i++) {
  var a = set([i], K, 1);
  var o = set({x: i}, H, 2);
  s += a[K] + o[H];
}
out.push(s);
// Not stored by the runtime: a frozen array (a strict store throws), a
// setter on `Array.prototype` for the symbol.
var thrown = 0;
for (var i = 0; i < 600; i++) {
  try { set(Object.freeze([i]), K, 1); } catch (e) { thrown++; }
}
out.push(thrown);
var seen = 0;
var S = Symbol("set");
Object.defineProperty(Array.prototype, S, { set: function (v) { seen += v; }, configurable: true });
for (var i = 0; i < 7; i++) set([i], S, 1);
out.push(Object.getOwnPropertySymbols([]).length == 0, seen);
delete Array.prototype[S];
var ne = Object.preventExtensions([1]);
try { set(ne, K, 1); } catch (e) { out.push(ne[K]); }

// Hash tables keyed by 30-bit numbers.
function table() { var t = Object.create(null); t["<x>"] = t; delete t["<x>"]; return t; }
var t = table();
var n = 0;
for (var i = 0; i < 3000; i++) {
  var h = (i * 2654435761) & 0x3fffffff;
  if (t[h] === undefined) n++;
  set(t, h, i);
}
out.push(n);
var hits = 0;
for (var i = 0; i < 3000; i++) if (t[(i * 2654435761) & 0x3fffffff] === i) hits++;
out.push(hits >> 1);
// A frozen table and a prototype take no store from the runtime.
var ft = Object.freeze(table());
try { set(ft, 123456789, 1); } catch (e) { out.push(2); }
var proto = table();
var child = Object.create(proto);
for (var i = 0; i < 600; i++) set(proto, 100000 + i * 1000, i);
var m = 0;
for (var i = 0; i < 600; i++) if (child[100000 + i * 1000] === i) m++;
out.push(m);

// Doubles naming indices; ones that don't.
var ta = new Int32Array(10);
for (var i = 0; i < 2000; i++) set(ta, (i % 10) * 1.0 + 0.0 * i / 7, i);
var arr = [0, 0, 0, 0];
for (var i = 0; i < 600; i++) set(arr, (i % 4) / 1, i);
out.push(ta[9] % 10, -0 in ta ? 0 : 1 - 1, ta[0] === 1990 ? 1 : 0, arr[3] % 10);
set(arr, 1.5, 7);
set(ta, 1.5, 7);
set(ta, 2 ** 31, 7);
out.push(ta[1.5], ta[2 ** 31], arr.length + Object.keys(arr).length * 150 + (arr[1.5] == 7 ? 1 : 0));
out.join(",");
