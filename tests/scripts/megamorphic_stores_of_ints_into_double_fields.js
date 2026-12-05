// Megamorphic stores of int32s into fields that hold doubles (SiYuan's
// coordinates), in place and adding the field: stored as doubles by the
// table's entry, read back as the same numbers, still doubles to code
// that took them for doubles; `-0` and fractions as they are.
// expect: 1200.5|-1199.5|600|Infinity,-Infinity|2.5,3|ok
function make(i) {
  var o = {};
  o["k" + (i % 13)] = i;
  o.x = 0.5; // a double field
  return o;
}
function setx(o, v) { o.x = v; }
function setxi(o, i) { o.x = i | 0; }
function addy(o, v) { o.y = v; }
function sumx(a) { var s = 0; for (var i = 0; i < a.length; i++) s += a[i].x; return s; }
var objs = [];
for (var i = 0; i < 26; i++) objs.push(make(i));
var r = [];
for (var it = 0; it < 400; it++) for (var i = 0; i < objs.length; i++) setx(objs[i], it % 2 ? 0.5 : 1.5);
for (var it = 0; it < 400; it++) for (var i = 0; i < objs.length; i++) setxi(objs[i], i * 2);
r.push(sumx(objs) + 550.5); // 2 * (0 + … + 25) = 650
for (var i = 0; i < objs.length; i++) setx(objs[i], -i * 2);
r.push(sumx(objs) + 0.5 - 550);
// The field added, double first, then int32s.
var fresh = [];
for (var it = 0; it < 300; it++) {
  for (var i = 0; i < 26; i++) {
    var o = make(i);
    addy(o, it < 2 ? 0.25 : i);
    if (it == 299) fresh.push(o);
  }
}
var t = 0;
for (var i = 0; i < fresh.length; i++) t += fresh[i].y * 2 - fresh[i].y;
r.push(t + 275);
var z = make(1);
setx(z, -0);
var w = make(2);
setxi(w, 0);
r.push([1 / w.x, 1 / z.x].join());
var u = make(3);
setx(u, 2.5);
var v = make(4);
setxi(v, 3);
r.push([u.x, v.x].join());
r.push(objs.every(function (o, i) { return o.x === -i * 2; }) ? "ok" : "bad");
r.join("|");
