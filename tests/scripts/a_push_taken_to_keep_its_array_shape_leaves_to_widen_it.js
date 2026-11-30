// Compiled code takes a push onto an array of numbers to keep them
// numbers, and so the array's shape and every register's type (`knc`): a
// value the elements don't take exits before the push, which is compiled
// to widen them from then on. Late in each loop a value they don't take:
// a double onto int32s, an object onto numbers, read back through the
// array and a copy of it; and an object of another shape onto objects of
// one, which widens them at once. A push whose value the elements take
// keeps registers' exact types, a push onto another array too.
// expect: -0.5 7:y 8994:z 3:hi 1:2

function doubles(n) {
  var r = 0;
  for (var k = 0; k < n; k++) {
    var a = [];
    a.push(k & 3);
    a.push(1);
    var b = a;
    var x = a[0];
    a.push(k == n - 1 ? 0.5 : 1);
    r += b[2] + a[1] - x;
  }
  return r - n * 1 + n / 2;
}
var o = {y: "y"};
var vals = [];
for (var k = 0; k < 2999; k++) vals.push(k & 1 ? 3 : "s");
vals.push(o);
function objects(n) {
  var r;
  for (var k = 0; k < n; k++) {
    var a = [];
    a.push(1.5);
    a.push(2);
    var x = a[0];
    var v = vals[k];
    a.push(typeof v == "string" ? 3 : v);
    r = a[2];
  }
  return a.length * 2 + 1 + ":" + r.y;
}
function P(z) { this.z = z; }
function Q(z) { this.q = 0; this.z = z; }
var objs = [];
for (var k = 0; k < 3000; k++) objs.push(k < 2997 ? new P(1) : new Q(-1));
function shapes(n) {
  var r = 0;
  var ps = [new P(1), new P(2)];
  for (var k = 0; k < n; k++) {
    var a = [new P(0)];
    var x = a[0].z;
    a.push(objs[k]);
    var b = a;
    r += b[1].z + ps[1].z - x;
  }
  return r + ":z";
}
// An array of strings onto which strings go, another of ints untouched.
function strings(n) {
  var s = ["a"], t = [1, 2];
  var r;
  for (var k = 0; k < n; k++) {
    s.push(k == n - 1 ? "hi" : "x");
    r = t[0] + t[1];
  }
  return r + ":" + s[n];
}
function both(n) {
  var a = [1], b = [2];
  for (var k = 0; k < n; k++) {
    a.push(k);
    b.push(k == n - 1 ? 1.5 : k);
  }
  return a[0] + ":" + b[0];
}
[doubles(3000), objects(3000), shapes(3000), strings(3000), both(3000)].join(" ");
