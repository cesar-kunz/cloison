// An inlined callee's frame, placed past its caller's registers, must end
// within the 256 registers instructions can name, counting the registers
// past its own: the three a call of a getter found in a prototype takes,
// or the window of a call passing the callee's arguments on; and leaving
// one for the scratch register a move keeping `acc` takes, numbered past
// them all once the function is lowered, which a case of a polymorphic
// call may need after the cases were all checked. The callers declare
// enough variables (most get registers, the others a scope object) and
// make a call with enough arguments to come near 256 registers; the fit
// was checked without those registers, and compiling the callers indexed
// past the compiler's register sets.
// expect: 201490000 201490000 55200 536130000 315000

class C { get g() { return 1; } }
var o = new C();
function h() { return arguments.length; }
var vars = [], args = [];
for (var i = 0; i < 200; i++) vars.push("v" + i);
for (var i = 0; i < 71; i++) args.push("k");
function caller(call) {
  return new Function("k", "arr",
    "var " + vars.join(",") + ";\n" +
    "return " + call + " + k + h(" + args.join(",") + ");");
}
function run(f, n) {
  var t = 0, A = [1, 2, 3];
  for (var j = 0; j < n; j++) t += f(j, A);
  return t;
}

// A getter read from a prototype.
function g(a) {
  var s = o.g;
  var x = a[0], y = a[1], z1 = a[2], z2 = x + y, z3 = z2 * x, z4 = z3 + 1;
  x = x + z4 - z4;
  return s + x + y;
}
var r1 = run(caller("g(arr)"), 20000);

// The same, the array destructured (inlined once iterators' operations
// are).
function d(a) {
  var s = o.g;
  var [x, y] = a;
  return s + x + y;
}
var r2 = run(caller("d(arr)"), 20000);

// A method passing its arguments on to another of `this`.
var p = {
  m(a, b, c, e) { return a + b + c + e; },
  fw() { return this.m.apply(this, arguments); },
};
var r3 = run(caller("p.fw(arr[0], arr[1], arr[2], k, k, k, k, k, k, k, k, k, k, k, k, k, k, k, k, k)"), 200);

// A polymorphic call, its first case moving a value with `acc` live (the
// scratch register), its second's frame ending at the last register: for
// a range of the second's sizes.
var r4 = 0, sink = 0;
function k3(a, b, c) { sink += a + c + 1; return b; }
for (var nb = 74; nb < 81; nb++) {
  var bs = [];
  for (var i = 0; i < nb; i++) bs.push("b" + i);
  var A = function (v) { k3(0, v, 0); return 1; };
  var B = new Function("v", "var " + bs.join(",") + "; return v + 2;");
  var o1 = { m: A }, o2 = { m: B, z: 1 };
  var R = new Function("n", "o1", "o2",
    "var " + vars.join(",") + ";\n" +
    "var me = this, s = 0, t = 0;\n" +
    "for (var i = 0; i < n; i++) { var o = i & 1 ? o1 : o2; s += o.m(i); t += me.q; }\n" +
    "return s + t;");
  var self = { q: 100, R: R };
  for (var j = 0; j < 30; j++) r4 += self.R(3000, o1, o2);
}

r1 + " " + r2 + " " + r3 + " " + r4 + " " + sink;
