// One `instanceof` site seeing a plain function and one of another shape
// (a property of its own) in turn: both answered, for objects and for
// primitives, and again once the functions' `prototype`s are reassigned
// (the shapes stay; the slots change).
// expect: 2000,1000,0|0,2000,0|1000,0

function A() {}
function B() {}
B.extra = 1;
var a = new A(), b = new B();
function io(v, f) { return v instanceof f; }
function run() {
  var x = 0, y = 0, z = 0;
  for (var i = 0; i < 2000; i++) {
    if (io(a, A)) x++;
    if (io(b, (i & 1) ? B : A)) y++;
    if (io(i, (i & 1) ? B : A)) z++;
    if (io("s", A) || io(null, B)) z++;
  }
  return [x, y, z].join();
}
var r = [run()];
A.prototype = B.prototype;
r.push(run());
B.prototype = {};
var u = 0, w = 0;
for (var i = 0; i < 2000; i++) {
  if (io(b, (i & 1) ? B : A)) u++;
  if (io(a, (i & 1) ? A : B)) w++;
}
r.push([u, w].join());
r.join("|");
