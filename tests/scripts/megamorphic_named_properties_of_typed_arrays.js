// Named properties of typed arrays at megamorphic sites (SheetJS's
// buffers keep their read offset in `l`, `this.l += size`): kept in
// slots as a plain object's, loaded and stored through the tables, while
// canonical numeric names (`Infinity`, `NaN`, `-0`) stay elements, which
// these arrays lack, and `length` the getter.
// expect: 240000|16000|48000|undefined,undefined,undefined|3,4,5|8|setter:600

var kinds = [Uint8Array, Int16Array, Float64Array, Uint32Array, Int8Array, Float32Array];
function make(k, i) {
  var a = new kinds[k % kinds.length](3 + (i % 3));
  if (i % 2) a.tag = i; // another shape
  a.l = 0;
  return a;
}
function adv(a, n) { a.l += n; return a.l; }
function getl(a) { return a.l; }
function inf(a) { a.Infinity = 9; a.NaN = 9; return a.Infinity; }
function len(a) { return a.length; }

var arrs = [];
for (var i = 0; i < 24; i++) arrs.push(make(i, i));
// and a few plain objects at the same sites
for (var i = 0; i < 6; i++) arrs.push({ l: 0, ["k" + i]: i });
var sum = 0, lens = 0, infs = 0;
for (var it = 0; it < 2000; it++) {
  for (var i = 0; i < arrs.length; i++) {
    var a = arrs[i];
    if (it < 1000) adv(a, 4);
    sum += getl(a) > 0 ? 4 : 0;
    if (a.BYTES_PER_ELEMENT) lens += len(a) > 4 ? 1 : 0;
    if (inf(a) === undefined) infs++;
  }
}
var t = arrs[0];
var odd = [t.Infinity, t.NaN, t["-0"]];
var lengths = [arrs[0].length, arrs[1].length, arrs[2].length];
// A setter on a typed array prototype: the stores call it.
var calls = 0;
Object.defineProperty(Uint8Array.prototype, "l", { set: function (v) { calls++; }, get: function () { return 8; }, configurable: true });
var fresh = new Uint8Array(4);
for (var it = 0; it < 600; it++) adv(fresh, 1);
[sum, lens, infs, odd.map(String), lengths, getl(fresh), "setter:" + calls].join("|");
