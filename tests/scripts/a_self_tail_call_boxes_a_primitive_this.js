// A sloppy method that calls itself in tail position on a primitive
// receiver (`"x".f(…)`), compiled as a jump to its start, passed the
// string itself as `this`: a sloppy function sees it boxed
// (OrdinaryCallBindThis, step 6.b: ToObject).
// expect: object:true object:true object:true object:true

String.prototype.f = function (n) {
  if (n == 0) return typeof this + ":" + (this instanceof String);
  return "x".f(n - 1);
};
Number.prototype.g = function (n) {
  if (n == 0) return typeof this + ":" + (this instanceof Number);
  return n.g(n - 1);
};
var r = [];
for (var i = 0; i < 300; i++) {
  var a = "y".f(i % 7), b = (1).g(i % 7);
  if (i >= 298) r.push(a, b);
}
r.join(" ");
