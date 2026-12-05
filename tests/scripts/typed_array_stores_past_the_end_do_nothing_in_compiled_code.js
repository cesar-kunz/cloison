// Typed array stores past the end (and at negative keys) do nothing, in
// compiled code too, without giving the site up (SheetJS's inflate fills
// its small Huffman tables past their ends, then large ones within
// them); a buffer detached or resized after, the stores still as the
// spec says.
// expect: 15,15,undefined|true|32768|0,7|9,0|1.5,undefined
function fill(map, n, shift) {
  for (var i = 0; i < n; i++) map[i << shift] = i & 15;
}
function neg(map, k) { map[k] = 7; }
var small = new Uint16Array(32), big = new Uint16Array(32768), f = new Float64Array(8);
var t = 0;
for (var it = 0; it < 300; it++) {
  if (it % 50 == 5) fill(small, 64, 0);
  fill(big, 32768, 0);
  neg(small, -1);
  neg(small, 1 << 20);
  t += big[it % 32768] & 1;
}
var r = [[small[31], big[32767], String(small[32])].join()];
r.push(Object.keys(small).length == 32);
var n = 0;
for (var i = 0; i < big.length; i++) if (big[i] === (i & 15)) n++;
r.push(n);
// A resizable buffer's view: its length followed.
var rab = new ArrayBuffer(8, { maxByteLength: 64 });
var v = new Uint8Array(rab);
for (var it = 0; it < 300; it++) { neg(v, 12); neg(v, 3); }
var a = v[12];
rab.resize(16);
neg(v, 12);
r.push([a === undefined ? 0 : 1, v[12]].join());
// Detached: nothing stored, nothing thrown.
var d = new Uint8Array(16);
neg(d, 2);
var keep = d[2] + 2;
d.buffer.transfer();
neg(d, 2);
r.push([keep, d.length].join());
function setf(m, k, x) { m[k] = x; }
for (var it = 0; it < 300; it++) { setf(f, it % 16, 1.5); }
r.push([f[7], String(f[9])].join());
r.join("|");
