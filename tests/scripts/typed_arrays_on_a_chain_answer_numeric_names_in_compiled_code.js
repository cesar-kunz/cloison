// A typed array put on a chain answers for canonical numeric names
// (`Infinity`, `NaN`: TypedArray [[Get]], no element there, `undefined`)
// before a prototype's property of that name. Compiled code's runtime
// loads, through the megamorphic table, read the prototype's slot after
// it went on the chain; a stale cache of that load mustn't hold either.
// expect: 0,undefined 0,undefined

function typed_infinity() {
  var P2 = {}; P2.Infinity = 7;
  var P1 = Object.create(P2);
  var o = Object.create(P1);
  o.x = 1;
  function g(o, f) { if (f) return o.Infinity; return 0; }
  for (var i = 0; i < 200000; i++) g(o, 1);
  var ta = new Int8Array(2); Object.setPrototypeOf(ta, P2); Object.setPrototypeOf(P1, ta);
  var t = 0;
  for (var i = 0; i < 200000; i++) t += g(o, 0);
  var seen = {};
  for (var i = 0; i < 200000; i++) seen[String(g(o, (i & 1023) == 1023 ? 1 : 0))] = 1;
  return Object.keys(seen).join(",");
}
function typed_nan() {
  var P2 = {}; P2.NaN = 7;
  var P1 = Object.create(P2);
  var o = Object.create(P1);
  o.x = 1;
  function g(o, f) { if (f) return o.NaN; return 0; }
  for (var i = 0; i < 200000; i++) g(o, 1);
  var ta = new Int8Array(2); Object.setPrototypeOf(ta, P2); Object.setPrototypeOf(P1, ta);
  var t = 0;
  for (var i = 0; i < 200000; i++) t += g(o, 0);
  var seen = {};
  for (var i = 0; i < 200000; i++) seen[String(g(o, (i & 1023) == 1023 ? 1 : 0))] = 1;
  return Object.keys(seen).join(",");
}
[typed_infinity(), typed_nan()].join(' ');
