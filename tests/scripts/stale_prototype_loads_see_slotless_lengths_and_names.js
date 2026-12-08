// A prototype load cached, then an object put on the chain that answers
// for the name without a slot: an array's or a string's `length`, a
// function's `name`. The interpreter doesn't cache such a load; compiled
// code mustn't take the old cache as still holding once the prototype
// epoch moved (it read the prototype's slot, or `undefined` for a miss).
// expect: 0,3 0,3 0,3 0,4 0,4 0,foo 0,foo

function array_spliced() {
  var P2 = { length: 5 };
  var P1 = Object.create(P2);
  var o = Object.create(P1);
  o.x = 1;
  function g(o, f) { if (f) return o.length; return 0; }
  function warm(n, f) { var t = 0; for (var i = 0; i < n; i++) t += g(o, f); return t; }
  warm(200000, 1);
  var arr = [1, 2, 3]; Object.setPrototypeOf(arr, P2); Object.setPrototypeOf(P1, arr);
  for (var k = 0; k < 50; k++) warm(20000, 0);
  var seen = {};
  for (var k = 0; k < 100000; k++) seen[g(o, (k & 255) == 255 ? 1 : 0)] = 1;
  return Object.keys(seen).join(",");
}
function array_hold() {
  var P2 = {}; P2.length = 5;
  var P1 = Object.create(P2);
  var o = Object.create(P1);
  o.x = 1;
  function g(o, f) { if (f) return o.length; return 0; }
  for (var i = 0; i < 200000; i++) g(o, 1);
  var arr = [1, 2, 3]; Object.setPrototypeOf(arr, P2); Object.setPrototypeOf(P1, arr);
  var t = 0;
  for (var i = 0; i < 200000; i++) t += g(o, 0);
  var seen = {};
  for (var i = 0; i < 200000; i++) seen[String(g(o, (i & 1023) == 1023 ? 1 : 0))] = 1;
  return Object.keys(seen).join(",");
}
function array_miss() {
  var P2 = {};
  var P1 = Object.create(P2);
  var o = Object.create(P1);
  o.x = 1;
  function g(o, f) { if (f) return o.length; return 0; }
  for (var i = 0; i < 200000; i++) g(o, 1);
  var arr = [1, 2, 3]; Object.setPrototypeOf(arr, P2); Object.setPrototypeOf(P1, arr);
  var t = 0;
  for (var i = 0; i < 200000; i++) t += g(o, 0);
  var seen = {};
  for (var i = 0; i < 200000; i++) seen[String(g(o, (i & 1023) == 1023 ? 1 : 0))] = 1;
  return Object.keys(seen).join(",");
}
function string_hold() {
  var P2 = {}; P2.length = 5;
  var P1 = Object.create(P2);
  var o = Object.create(P1);
  o.x = 1;
  function g(o, f) { if (f) return o.length; return 0; }
  for (var i = 0; i < 200000; i++) g(o, 1);
  var s = new String('abcd'); Object.setPrototypeOf(s, P2); Object.setPrototypeOf(P1, s);
  var t = 0;
  for (var i = 0; i < 200000; i++) t += g(o, 0);
  var seen = {};
  for (var i = 0; i < 200000; i++) seen[String(g(o, (i & 1023) == 1023 ? 1 : 0))] = 1;
  return Object.keys(seen).join(",");
}
function string_miss() {
  var P2 = {};
  var P1 = Object.create(P2);
  var o = Object.create(P1);
  o.x = 1;
  function g(o, f) { if (f) return o.length; return 0; }
  for (var i = 0; i < 200000; i++) g(o, 1);
  var s = new String('abcd'); Object.setPrototypeOf(P1, s);
  var t = 0;
  for (var i = 0; i < 200000; i++) t += g(o, 0);
  var seen = {};
  for (var i = 0; i < 200000; i++) seen[String(g(o, (i & 1023) == 1023 ? 1 : 0))] = 1;
  return Object.keys(seen).join(",");
}
function function_hold() {
  var P2 = {}; P2.name = 'p2';
  var P1 = Object.create(P2);
  var o = Object.create(P1);
  o.x = 1;
  function g(o, f) { if (f) return o.name; return 0; }
  for (var i = 0; i < 200000; i++) g(o, 1);
  var fn = function foo() {}; Object.setPrototypeOf(fn, P2); Object.setPrototypeOf(P1, fn);
  var t = 0;
  for (var i = 0; i < 200000; i++) t += g(o, 0);
  var seen = {};
  for (var i = 0; i < 200000; i++) seen[String(g(o, (i & 1023) == 1023 ? 1 : 0))] = 1;
  return Object.keys(seen).join(",");
}
function function_miss() {
  var P2 = {};
  var P1 = Object.create(P2);
  var o = Object.create(P1);
  o.x = 1;
  function g(o, f) { if (f) return o.name; return 0; }
  for (var i = 0; i < 200000; i++) g(o, 1);
  var fn = function foo() {}; Object.setPrototypeOf(P1, fn);
  var t = 0;
  for (var i = 0; i < 200000; i++) t += g(o, 0);
  var seen = {};
  for (var i = 0; i < 200000; i++) seen[String(g(o, (i & 1023) == 1023 ? 1 : 0))] = 1;
  return Object.keys(seen).join(",");
}
[array_spliced(), array_hold(), array_miss(), string_hold(), string_miss(), function_hold(), function_miss()].join(' ');
