// Compiled calls passing more arguments than the callee's parameters:
// called directly when the callee can't tell (the extra ones land in its
// registers past the parameters, which it writes before reading), through
// the runtime when it reads one of those registers first (a `var` read
// before written, `undefined`), or reads its arguments (`arguments`, a
// rest parameter). Another callee at the same site (called through the
// runtime from the window the call set up) still gets every argument.
// Also a sloppy method reading `this`, called at a polymorphic site whose
// cases are bound with a primitive receiver now and then: boxed.
// Expected value from V8.
// expect: ok

// (Too large to inline.)
var body = "var s = a * 2;\n";
for (var k = 0; k < 40; k++) body += "if (s === " + -k + ") s = 0;\n";
var add = new Function("a", body + "return s + 1;");
function late(a) { var s; if (a < 0) s = 5; return s === undefined ? a : s; }
function args(a) { return arguments.length + a; }
function rest(a, ...r) { return r.length + a; }
function call(f, n) { return f(n, n + 1, n + 2); }
function method(o, n) { return o.f(n, n + 1, n + 2); }
var bad = [];
function check(how, n, r, w) {
  if (r !== w && bad.length < 5) bad.push(how + " " + n + ": " + r + ", not " + w);
}
for (var n = 0; n < 40000; n++) {
  check("add", n, call(add, n), 2 * n + 1);
  check("late", n, call(late, n), n);
  check("method", n, method({ f: add }, n), 2 * n + 1);
  var f = n % 50 === 49 ? (n % 100 === 99 ? rest : args) : add;
  var w = f === add ? 2 * n + 1 : f === args ? 3 + n : 2 + n;
  check("varied", n, call(f, n), w);
}

function A() {}
A.prototype.kind = function () { return typeof this + this.constructor.name; };
function B() {}
B.prototype.kind = function () { return typeof this + "B"; };
String.prototype.kind = function () { return typeof this + "S"; };
Number.prototype.kind = function () { return typeof this + "N"; };
var xs = [new A(), new B(), "s", 1];
function kinds(o) { return o.kind(); }
var want = ["objectA", "objectB", "objectS", "objectN"];
for (var n = 0; n < 40000; n++) {
  var k = n % 1000 === 999 ? 2 + (n / 1000 & 1) : n & 1;
  check("this", n, kinds(xs[k]), want[k]);
}
bad.length ? bad.join("; ") : "ok";
