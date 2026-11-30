// A logical assignment to a computed super property converts its key once:
// GetValue converts the reference's name and keeps the property key, which
// PutValue then uses (ECMA-262 6.2.5.5 step 3, 6.2.5.6 step 3), so a key
// whose conversion changes reads and writes the same property. The base is
// the home's prototype when the reference is made (MakeSuperPropertyReference),
// not when it's stored to. A destructuring or for-of target converts it in
// PutValue only, after the value. SpiderMonkey, JavaScriptCore and QuickJS
// agree.
// expect: key,get,set:7|key,get|key,get,set:3|key,get|key,get,set:s|n,get:a,set:a=1|thrown,boom|b,b=5|d:,key,set:1|f:,key,set:2|TypeError:none|7

var log = [];
function keyed(name) {
  return { [Symbol.toPrimitive]() { log.push("key"); return name; } };
}
var base = {
  get x() { log.push("get"); return this.v; },
  set x(v) { log.push("set:" + v); },
};
var o = {
  __proto__: base,
  nullish(k, v) { return super[k] ??= v; },
  and(k, v) { return super[k] &&= v; },
  or(k, v) { return super[k] ||= v; },
};
var out = [];
function run(f) {
  log = [];
  f();
  out.push(log.join());
}
run(() => o.nullish(keyed("x"), 7));
o.v = 1;
run(() => o.nullish(keyed("x"), 7)); // short-circuits
run(() => o.and(keyed("x"), 3));
o.v = 0;
run(() => o.and(keyed("x"), 3)); // short-circuits
run(() => o.or(keyed("x"), "s"));
// A key converted to a different name each time: one name read and written.
var n = 0;
var sliding = { toString() { log.push("n"); return n++ ? "b" : "a"; } };
var b2 = {
  get a() { log.push("get:a"); return undefined; },
  set a(v) { log.push("set:a=" + v); },
  set b(v) { log.push("set:b=" + v); },
};
var o2 = { __proto__: b2, f(k) { return super[k] ??= 1; } };
run(() => o2.f(sliding));
// A throwing conversion: nothing read.
log = [];
try {
  o.or({ toString() { throw "boom"; } }, 1);
} catch (e) {
  log.push("thrown", e);
}
out.push(log.join());
// A symbol key; the base taken before the value changes the prototype.
var s = Symbol("s");
var b3 = { set [s](v) { log.push("b=" + v); } }, other = { set [s](v) { log.push("other=" + v); } };
var o3 = { __proto__: b3, f() { return super[s] ||= (Object.setPrototypeOf(o3, other), 5); } };
Object.defineProperty(b3, s, { get() { log.push("b"); return 0; }, set(v) { log.push("b=" + v); } });
run(() => o3.f());
Object.setPrototypeOf(o3, b3);
// Destructuring and for-of targets: converted once, after the value.
var o4 = {
  __proto__: base,
  d() { [super[keyed("x")]] = (log.push("d:"), [1]); },
  f() { for (super[keyed("x")] of (log.push("f:"), [2])); },
};
log = [];
o4.d();
out.push(log.join());
log = [];
o4.f();
out.push(log.join());
// A null base throws before the key's conversion (GetValue's ToObject).
var o5 = { __proto__: null, f() { return super[keyed("x")] ??= 1; } };
log = [];
try {
  o5.f();
} catch (e) {
  log.push(e.constructor.name + ":" + (log.length ? "key" : "none"));
}
out.push(log.join());
// In a loop, compiled.
var o6 = { __proto__: { x: undefined }, f(k) { return super[k] ??= 7; } };
var r;
for (var i = 0; i < 2000; i++) r = o6.f(keyed("x"));
out.push(r);
out.join("|");
