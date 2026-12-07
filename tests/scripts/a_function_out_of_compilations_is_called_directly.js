// A function out of compilations (a large one, compiled for four kinds
// of arguments) is still called directly from compiled code, bound to a
// version it has; its exits, rare (a branch taken once in 700 calls) or
// at every call, leave it called through the runtime for a while, then
// bound again to the same code; a prototype method it inlined, replaced,
// and a field it read, made a double then a string, drop that code: the
// calls must see each change. Expected value from V8.
// expect: ok

var body = "var t = 0;\n";
for (var k = 0; k < 400; k++) body += "t = (t + o.x * " + (k % 7) + " + o.m()) | 0;\n";
body += "if (n % 700 === 699) t += o.rare ? o.rare.length : -1;\n";
body += "if (n < 0) t += String(n).length;\n";
body += "return t + n;";
var big = new Function("o", "n", body);

function P(x) { this.x = x; }
P.prototype.m = function () { return 1; };
// Out of compilations: compiled for ints, doubles, strings and objects.
var warm = [1, 1.5, "s", {}];
for (var w = 0; w < warm.length; w++) {
  for (var i = 0; i < 3000; i++) big(new P(warm[w]), i);
}

function expect(x, n) {
  var t = 0;
  for (var k = 0; k < 400; k++) t = (t + x * (k % 7) + P.prototype.m.call(null)) | 0;
  if (n % 700 === 699) t += -1;
  if (n < 0) t += String(n).length;
  return t + n;
}
function run(o, n) { return big(o, n); }
var bad = [];
function check(phase, o, n) {
  var r = run(o, n), w = expect(o.x, n);
  if (r !== w && bad.length < 5) bad.push(phase + " " + n + ": " + r + ", not " + w);
}
var o = new P(3);
for (var n = 0; n < 60000; n++) check("bound", o, n);
// Exits at every call (a negative `n`, never seen), then none.
for (var n = -1; n > -3000; n--) check("exits", o, n);
for (var n = 0; n < 20000; n++) check("again", o, n);
// The method it inlined replaced.
P.prototype.m = function () { return 2; };
for (var n = 0; n < 20000; n++) check("method", o, n);
// Its field's type generalized.
var d = new P(2.5);
for (var n = 0; n < 20000; n++) check("double", n % 2 ? o : d, n);
bad.length ? bad.join("; ") : "ok";
