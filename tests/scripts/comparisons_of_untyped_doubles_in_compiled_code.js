// Comparisons and sums in compiled code of values it knows no type of
// (elements of an array of anything) with doubles: `<`, `>`, `<=`, `>=`,
// `==`, `===`, `!=` against a register, a constant, a double kept
// unboxed and an int32 kept so, as tests and as jumps; then the values
// that need the runtime (strings, undefined, objects with `valueOf`).
// NaN unordered and unequal, -0 equal to 0. Each site warmed first on
// int32s, then given doubles.
// Expected value from V8.
// expect: falsefalsefalsefalsefalsefalsetruetrue,76,falsefalsetruetruetruefalsefalsetrue,204,truefalsetruefalsefalsefalsetruetrue,197,falsefalsefalsefalsefalsefalsetruetrue,220,falsetruefalsetruefalsefalsetruetrue,138,falsetruefalsetruefalsefalsetruetrue,138,truefalsetruefalsefalsefalsetruetrue,197,truefalsetruefalsefalsefalsetruetrue,139 falsefalsefalsefalsefalsefalsetruetrue,76,falsefalsetruetruetruefalsefalsetrue,204,truefalsetruefalsefalsefalsetruetrue,197,falsefalsefalsefalsefalsefalsetruetrue,220,falsetruefalsetruefalsefalsetruetrue,138,falsetruefalsetruefalsefalsetruetrue,138,truefalsetruefalsefalsefalsetruetrue,197,truefalsetruefalsefalsefalsetruetrue,139,truefalsetruefalsefalsefalsetruetrue,205,falsetruefalsetruefalsefalsetruetrue,232,truefalsetruefalsefalsefalsetruetrue,205,falsefalsefalsefalsefalsefalsetruetrue,76,falsefalsefalsefalsefalsefalsetruetrue,128,falsetruefalsetruefalsefalsetruetrue,138,truefalsetruefalsefalsefalsetruetrue,197,falsetruefalsetruefalsefalsetruetrue,220,falsetruefalsetruefalsefalsetruetrue,138,falsetruefalsetruefalsefalsetruetrue,200 falsefalsefalsefalsefalsefalsetruetrue,76,falsefalsetruetruetruefalsefalsetrue,204,truefalsetruefalsefalsefalsetruetrue,197,falsefalsefalsefalsefalsefalsetruetrue,220,falsetruefalsetruefalsefalsetruetrue,138,falsetruefalsetruefalsefalsetruetrue,138,truefalsetruefalsefalsefalsetruetrue,197,truefalsetruefalsefalsefalsetruetrue,139,truefalsetruefalsefalsefalsetruetrue,205,falsetruefalsetruefalsefalsetruetrue,232,truefalsetruefalsefalsefalsetruetrue,205,falsefalsefalsefalsefalsefalsetruetrue,76,falsefalsefalsefalsefalsefalsetruetrue,128,falsetruefalsetruefalsefalsetruetrue,138,truefalsetruefalsefalsefalsetruetrue,197,falsetruefalsetruefalsefalsetruetrue,220,falsetruefalsetruefalsefalsetruetrue,138,falsetruefalsetruefalsefalsetruetrue,200,truefalsetruefalsefalsefalsetruetrue,201,truefalsetruefalsefalsefalsetruetrue,201,falsefalsefalsefalsefalsefalsetruetrue,128,falsetruefalsetruefalsefalsetruetrue,204,falsefalsetruetruetruefalsefalsetrue,204,falsefalsefalsefalsefalsefalsetruetrue,128 1055 3.375:6;0.9375:4.375;3.34375:7.5;NaN:NaN;1.8984375:7;10000000002.847656:10000000000;11.271484375:8;9.4072265625:5;9.98583984375:3.375;16.916259765625:6.5; 1076 3.375:6;0.9375:4.375;3.34375:7.5;NaN:NaN;1.8984375:7;10000000002.847656:10000000000;11.271484375:8;s6.4072265625:s2;12.11083984375:5.5;17.416259765625:7;21.9993896484375:5.375;34.93658447265625:8.5; 1920
var calls = 0;
var obj = { valueOf() { calls++; return 2.5; } };
var ints = [0, 1, -1, 2, 3, 7, -5, 100];
var dbls = [0.5, 2.5, -0.5, -0, NaN, Infinity, -Infinity, 2, 1e300, 2.0000001];
var others = ["2.5", obj, undefined, null, true, "x"];
function S(v) { return Object.is(v, -0) ? "-0" : String(v); }
var body = [
  "var o = [];",
  "for (var j = 0; j < n; j++) {",
  "  var x = xs[j], y = ys[j];",
  "  o.push((x < y) + '' + (x > y) + (x <= y) + (x >= y) + (x == y) + (x === y) + (x != y) + (x !== y));",
  "  var c = 0;",
  "  if (x < y) c += 1; if (x > 2.5) c += 2; if (x <= 2) c += 4; if (x >= -0.5) c += 8;",
  "  if (x == 2) c += 16; if (x === 2.5) c += 32; if (x < 3) c += 64; if (x != 0) c += 128;",
  "  o.push(c);",
  "}",
  "return o.join(',');",
].join("\n");
var out = [];
var cmp = new Function("xs", "ys", "n", body);
var xs = ints.concat(dbls, others), ys = xs.slice().reverse();
var a, b, c;
for (var r = 0; r < 100; r++) a = cmp(xs, ys, ints.length);
for (var r = 0; r < 100; r++) b = cmp(xs, ys, ints.length + dbls.length);
for (var r = 0; r < 20; r++) c = cmp(xs, ys, xs.length);
out.push(a, b, c);
// A double kept unboxed (`d`, loop-carried) and an int32 kept so (`k`)
// against untyped values; their sums.
function slots(vs, n) {
  var d = 0.25, k = 3, s = 0, t = "";
  for (var i = 0; i < n; i++) {
    var v = vs[i % vs.length];
    d = d * 1.5;
    if (v < d) s += 1;
    if (v < k) s += 10;
    if (v == d) s += 100;
    if (v == k) s += 1000;
    t += S(v + d) + ":" + S(v + k) + ";";
    k = (k + 1) & 7;
    if (d > 100) d = 0.25;
  }
  return s + " " + t;
}
var sv = [3, 0.375, 2.5, NaN, -0, 1e10, 7];
var r1, r2;
for (var r = 0; r < 100; r++) r1 = slots(sv, 10);
for (var r = 0; r < 20; r++) r2 = slots(sv.concat(["s", obj]), 12);
out.push(r1, r2, calls);
out.join(" ");
