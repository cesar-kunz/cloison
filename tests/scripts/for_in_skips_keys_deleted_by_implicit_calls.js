// A `for … in` doesn't visit a key deleted before its turn (§14.7.5.9),
// whatever deletes it: a getter, a setter, `valueOf`, `toString` in a
// template, a proxy's trap, the loop target's setter. The check
// was only emitted where the body itself had a `delete` or a call. The
// last one loops in a function that gets compiled (`ForInHas`'s stencil).
// The expected value is SpiderMonkey's and JavaScriptCore's.
// expect: ad|ad|a|a|a|xa|3000

var out = [];
var o1 = { get a() { delete o1.b; }, b: 1, d: 2 }, s = "";
for (var k in o1) { o1[k]; s += k; }
out.push(s);

var o2 = { set a(v) { delete o2.b; }, b: 1, d: 2 };
s = "";
for (var k in o2) { o2[k] = 0; s += k; }
out.push(s);

var o3 = { a: { valueOf() { delete o3.b; return 1; } }, b: 1 };
s = "";
for (var k in o3) { +o3[k]; s += k; }
out.push(s);

var h4 = { a: 1, b: 2 }, p4 = new Proxy({}, { get() { delete h4.b; return 1; } });
s = "";
for (var k in h4) { p4[k]; s += k; }
out.push(s);

var o5 = { a: { toString() { delete o5.b; return "x"; } }, b: 1 };
s = "";
for (var k in o5) { `${o5[k]}`; s += k; }
out.push(s);

var o6 = { a: 1, b: 2 }, target = {};
s = "";
Object.defineProperty(target, "x", { set(v) { delete o6.b; s += v; } });
for (target.x in o6);
out.push("x" + s);

function visits(o) {
  var n = 0;
  for (var k in o) { o[k]; n++; }
  return n;
}
var hot = 0;
for (var i = 0; i < 3000; i++) {
  var o = { a: 1, b: 2, c: 3 };
  if (i % 2) Object.defineProperty(o, "a", { get() { delete o.b; return 1; }, enumerable: true });
  hot += visits(o) === (i % 2 ? 2 : 3) ? 1 : 0;
}
out.push(hot);
out.join("|");
