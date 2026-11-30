// A compound assignment or an update of a computed super property converts
// its key once (GetValue keeps the property key for PutValue, ECMA-262
// 6.2.5.5 step 3), and every assignment to a super property stores through
// the base the reference was made with (MakeSuperPropertyReference), not
// the home's prototype after the right-hand side. A null base throws after
// the value, before the key's conversion (PutValue step 3.a, test262's
// target-super-computed-reference-null). SpiderMonkey, JavaScriptCore and
// QuickJS agree but on the null base's order.
// expect: key,get,set:2|key,get,set:2|key,set:4|n,get:a,set:a=NaN|b2:1,b2:2|rhs,TypeError|rhs,TypeError|5

var log = [];
function keyed(name) {
  return { [Symbol.toPrimitive]() { log.push("key"); return name; } };
}
var base = {
  get x() { log.push("get"); return 1; },
  set x(v) { log.push("set:" + v); },
};
var o = {
  __proto__: base,
  add(k) { return super[k] += 1; },
  pre(k) { return ++super[k] + 1; },
  post(k) { super[k]++; super[k] = 4; },
};
var out = [];
function run(f) {
  log = [];
  f();
  out.push(log.join());
}
run(() => o.add(keyed("x")));
run(() => o.pre(keyed("x")));
// (The second statement's conversion is PutValue's alone.)
log = [];
o.post(keyed("x"));
out.push(log.slice(3).join());
// A key converted to a different name each time: one name read and written.
var n = 0;
var sliding = { toString() { log.push("n"); return n++ ? "b" : "a"; } };
var b2 = {
  get a() { log.push("get:a"); return undefined; },
  set a(v) { log.push("set:a=" + v); },
  set b(v) { log.push("set:b=" + v); },
};
var o2 = { __proto__: b2, f(k) { super[k]++; } };
run(() => o2.f(sliding));
// The base kept across a right-hand side that changes the prototype.
var log2 = [];
var b3 = { set y(v) { log2.push("b2:" + v); } }, other = { set y(v) { log2.push("other:" + v); } };
var o3 = {
  __proto__: b3,
  f() { super.y = (Object.setPrototypeOf(o3, other), 1); },
  g() { super["y"] = (Object.setPrototypeOf(o3, b3), 2); },
};
o3.f();
Object.setPrototypeOf(o3, b3);
o3.g();
out.push(log2.join());
// A null base: the value, then ToObject's TypeError.
log = [];
try {
  ({ __proto__: null, f() { super[keyed("x")] = (log.push("rhs"), 1); } }).f();
} catch (e) {
  log.push(e.constructor.name);
}
out.push(log.join());
log = [];
try {
  ({ __proto__: null, f() { "use strict"; super.x = (log.push("rhs"), 1); } }).f();
} catch (e) {
  log.push(e.constructor.name);
}
out.push(log.join());
// In a loop, compiled.
var o4 = { __proto__: { x: 0 }, f(k) { return super[k] += 5; } };
var r;
for (var i = 0; i < 2000; i++) r = o4.f(keyed("x"));
out.push(r);
out.join("|");
