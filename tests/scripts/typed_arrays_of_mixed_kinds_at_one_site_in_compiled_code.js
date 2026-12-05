// Loads and stores in compiled code at sites that meet typed arrays of
// every kind (their caches give up on a kind): each kind's elements read
// and written back, int32s and doubles, at keys in and out of range, with
// a plain array and a string at the same site, and a view whose buffer gets
// detached. Then a typed array read at keys that are
// doubles naming indices (`n / 2`), and some that don't.
// Expected value from V8.
// expect: Int8Array>213,127,0,0,0,127,201,255,0,0,0,0 Uint8Array>212,127,255,0,0,127,200,254,255,0,255,0 Uint8ClampedArray>0,0,0,0,0,128,200,254,255,255,255,255 Int16Array>65237,65408,0,0,0,127,200,254,0,0,0,58369 Uint16Array>65236,65407,65535,0,0,127,200,254,65535,0,65535,58368 Int32Array>4294966997,4294967168,0,0,0,127,200,254,65535,2147483649,0,1410065408 Uint32Array>4294967040,4294967040,4294967296,0.25,0.25,127.25,200.25,254.25,65535.25,2147483648,4294967296,1410065408 Float32Array>-300.5,-128.75,-1.25,0.25,0.75,127.75,200.25,254.75,65535.25,2147483648.25,4294967296.25,10000000000.25 Float64Array>-300.5,-128.75,-1.25,0.25,0.75,127.75,200.25,254.75,Infinity,Infinity,Infinity,Infinity TypeError Float16Array>0,0,0,0,0,0,0,0,0,0,0,0 TypeError BigInt64Array>0,0,0,0,0,0,0,0,0,0,0,0 2,3.5,x1 a1,b1,c1 60,60,0,0,0,0,0,0/59.5,59.5 NaN,NaN  0 16248 25248
function S(v) { return Object.is(v, -0) ? "-0" : String(v); }
var kinds = [Int8Array, Uint8Array, Uint8ClampedArray, Int16Array, Uint16Array, Int32Array, Uint32Array, Float32Array, Float64Array, Float16Array, BigInt64Array];
function copy(src, dst, n, add) {
  for (var i = 0; i < n; i++) dst[i] = src[i] + add;
  return dst;
}
function show(a) { var o = []; for (var i = 0; i < a.length; i++) o.push(S(a[i])); return o.join(","); }
var init = [-300.75, -129, -1.5, 0, 0.5, 127.5, 200, 254.5, 65535, 2147483648, 4294967295, 1e10];
var out = [];
for (var r = 0; r < 40; r++) {
  for (var k = 0; k < kinds.length; k++) {
    var big = kinds[k] === BigInt64Array;
    var a = new kinds[k](init.length);
    for (var i = 0; i < init.length; i++) a[i] = big ? BigInt(Math.trunc(init[i])) : init[i];
    var b = new kinds[(k + 1) % kinds.length](init.length);
    var bigB = kinds[(k + 1) % kinds.length] === BigInt64Array;
    try {
      copy(a, b, init.length + 2, big || bigB ? (big && bigB ? 1n : 0) : (r & 1 ? 0.25 : 1));
    } catch (e) {
      if (r == 39) out.push(e.constructor.name);
    }
    if (r == 39) out.push(kinds[k].name + ">" + show(b));
  }
}
var plain = copy([1, 2.5, "x"], [0, 0, 0], 3, 1);
var str = copy("abc", [0, 0, 0], 3, 1);
out.push(plain.join(","), str.join(","));
// A view of a buffer detached under the site.
var buf = new ArrayBuffer(8), u = new Uint8Array(buf), f = new Float32Array(2);
for (var r = 0; r < 60; r++) { copy(u, f, 2, 0.5); copy(f, u, 2, 1); }
var before = show(u) + "/" + show(f);
buf.transfer();
out.push(before, show(copy(u, f, 2, 0.5)), show(copy(f, u, 2, 1)), u.length);
// Keys that are doubles naming indices, and some that don't.
function halves(t, ns, n) { var s = 0; for (var i = 0; i < n; i++) { var k = ns[i] / 2; s += t[k] === undefined ? 1000 : t[k]; } return s; }
var t = new Int16Array(16), ns = [];
for (var i = 0; i < 16; i++) t[i] = i * 3 - 7;
for (var i = 0; i < 40; i++) ns.push(i);
ns.push("pad");
var h;
for (var r = 0; r < 200; r++) h = halves(t, ns, 32);
out.push(h, halves(t, ns, 41));
out.join(" ");
