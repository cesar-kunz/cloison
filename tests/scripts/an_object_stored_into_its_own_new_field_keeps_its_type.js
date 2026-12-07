// An object stored into the field it is getting (GopherJS's
// `this.$val = this`) gives the field its shape from before the store:
// compiled transitions check the value before the shape changes, and that
// check holds. Loads of the field give an object of at least that
// shape; other objects stored there later (one of the shape after, one
// of an unrelated shape, a number) generalize the field, and code that
// read it as such is dropped.
// expect: 135000600000|44999850000|12374950|-1|7|,1

function typ() {
  return function (a, b) { this.$high = a; this.$low = b >>> 0; this.$val = this; };
}
var types = [];
for (var k = 0; k < 6; k++) { var f = typ(); f.prototype.k = k; types.push(f); }
function Self(a) { this.a = a; this.$val = this; }
function mk(T, i) { return new T(i, i * 3); }

var t = 0;
for (var i = 0; i < 300000; i++) {
  var x = mk(types[i % 6], i), y = new Self(i);
  t += x.$val.$low - x.$val.$high + x.$val.k + y.$val.a + (y.$val.$val === y ? 1 : 0);
}

// A field read as an object of `Self`'s shape before its `$val`.
function sum(objs) {
  var s = 0;
  for (var i = 0; i < objs.length; i++) s += objs[i].$val.a;
  return s;
}
var objs = [];
for (var i = 0; i < 300000; i++) objs.push(new Self(i));
var s1 = sum(objs);

// Another `Self`, whole, stored into a new `Self`'s field: the shape
// after, not the one before.
function Pair(a, other) { this.a = a; this.$val = other; }
var whole = new Self(-1);
var p = new Pair(0, whole);
objs = [];
for (var i = 0; i < 5000; i++) objs.push(i % 100 == 0 ? new Pair(i, whole) : new Self(i));
var s2 = sum(objs);

// One of an unrelated shape, then a number.
var q = new Pair(0, { a: 7 });
var r = new Pair(0, 3);
[t, s1, s2, p.$val.a, q.$val.a, [r.$val.a, r.$val.$val === undefined ? 1 : 0]].join("|");
