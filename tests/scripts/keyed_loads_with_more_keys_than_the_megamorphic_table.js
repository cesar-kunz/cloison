// Keyed loads with string keys given up to the runtime, with more
// (shape, key) pairs than the megamorphic table has entries, mostly
// absent: entries noted on a key's second miss only; the answers stay
// right as a prototype gains and loses properties, an object gains one,
// and a megamorphic named load shares the table.
// expect: 18024|30016|x,y|own|v,undefined,p
function P() {}
var keys = [];
for (var i = 0; i < 3000; i++) keys.push("k" + i);
var objs = [];
for (var i = 0; i < 64; i++) {
  var o = new P();
  o["p" + i] = i;
  o.v = i;
  o["k" + i * 7] = 1;
  objs.push(o);
}
function get(o, k) { return o[k]; }
function rv(o) { return o.v; }
function round() {
  var n = 0;
  for (var j = 0; j < keys.length; j++) {
    var o = objs[j & 63];
    if (get(o, keys[j]) !== undefined) n++;
    if (get(o, "k5") !== undefined) n += 2;
    n += rv(o) & 1;
  }
  return n;
}
var total = 0;
for (var r = 0; r < 12; r++) total += round();
var r1 = [total];
P.prototype.k7 = "x";
P.prototype.k5 = "y";
var s = 0;
for (var r = 0; r < 4; r++) s += round();
r1.push(s);
r1.push([get(objs[5], "k7"), get(objs[5], "k5")].join());
objs[5].k5 = "own";
r1.push(get(objs[5], "k5"));
delete P.prototype.k5;
P.prototype.p0 = "p";
r1.push([get(objs[1], "v") === 1 ? "v" : "?", String(get(objs[6], "k5")), get(objs[1], "p0")].join());
r1.join("|");
