// Keyed loads with string keys (`this[selector]`, option tables) given up
// to the runtime read the megamorphic table as named loads do: own slots
// in and out of the object, a prototype's, absent ones; a prototype
// changed, an own property added, a getter, `length` of strings and
// arrays, numeric strings as indices.
// expect: 26400|m1,m2|g|5,3,2|x,undefined|own
function P() {}
P.prototype.m = "m1";
function make(i) {
  var o = new P();
  o["k" + (i % 19)] = i;
  if (i % 4 == 0) for (var j = 0; j < 10; j++) o["w" + j] = j; // out of line
  o.v = i;
  return o;
}
function get(o, k) { return o[k]; }
var objs = [];
for (var i = 0; i < 38; i++) objs.push(make(i));
var keys = ["v", "w9", "m", "nope", "k3"];
var sum = 0;
for (var it = 0; it < 300; it++) {
  for (var i = 0; i < objs.length; i++) {
    for (var j = 0; j < keys.length; j++) {
      var x = get(objs[i], keys[j]);
      if (typeof x == "number") sum += 1;
      else if (x === "m1") sum += 1;
    }
  }
}
var r = [sum];
var before = get(objs[1], "m");
P.prototype.m = "m2";
r.push([before, get(objs[1], "m")].join());
Object.defineProperty(P.prototype, "nope", { get: function () { return "g"; }, configurable: true });
r.push(get(objs[2], "nope"));
r.push([get("hello", "length"), get([1, 2, 3], "length"), get(["a", "b", 2], "2")].join());
var s1 = "x";
r.push([get({ a: s1 }, "a"), String(get(objs[3], "a"))].join());
objs[3].nope2 = 1;
delete P.prototype.nope;
objs[6].nope = "own";
r.push(get(objs[6], "nope"));
r.join("|");
