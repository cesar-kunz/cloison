// An inlined `push` may widen the array's elements (int32 to double or
// any, objects of a shape to any), which changes its shape. The array's
// register kept its exact type: the load after it read a double as an
// int32, a pointer's low bits as a number, an int32 as an object's address
// (a crash), and a store's transition, unchecked, gave the array the shape
// of int32 elements holding an object.
// expect: 1500 object:true 3 object:true

function doubles() {
  var r = 0;
  for (var k = 0; k < 3000; k++) {
    var a = [1, 2, 3];
    var x = a[0];
    a.push(0.5);
    r += a[3];
  }
  return r;
}
var o = {tag: "obj", y: 1};
function objects() {
  var r;
  for (var k = 0; k < 3000; k++) {
    var a = [1, 2, 3];
    var x = a[0];
    a.push(k < 2990 ? 7 : o);
    r = a[3];
  }
  return typeof r + ":" + (r === o);
}
function ints() {
  var r = 0;
  for (var k = 0; k < 3000; k++) {
    var a = [o, o];
    var x = a[0].y;
    a.push(k < 2997 ? o : 64);
    var v = a[2];
    if (typeof v.y === "number") r += v.y;
  }
  return r - 2994;
}
function store(n, last) {
  var a;
  for (var k = 0; k < n; k++) {
    a = [1, 2, 3];
    var x = a[0];
    a.push(k < n - 1 ? 4 : last);
    a.foo = 1;
  }
  return a;
}
var a = store(3000, o);
function rd(b, i) { return b[i]; }
var w = [1, 2, 3, 4];
w.foo = 1;
var t;
for (var k = 0; k < 3000; k++) t = rd(k < 2999 ? w : a, 3);
[doubles(), objects(), ints(), typeof t + ":" + (t === o)].join(" ");
