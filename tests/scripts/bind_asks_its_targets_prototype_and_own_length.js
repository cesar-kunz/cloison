// `bind` gives the bound function its target's [[GetPrototypeOf]]
// (BoundFunctionCreate), then asks HasOwnProperty(target, "length")
// before reading it (20.2.3.2, steps 4-5): a proxy target's
// `getPrototypeOf`, `getOwnPropertyDescriptor`, then `get` traps, in
// that order; with no own `length`, the bound one is 0.
// expect: true|getPrototypeOf,getOwnPropertyDescriptor,get,get|1|getPrototypeOf,getOwnPropertyDescriptor,get|0

var r = [];
function f() {}
var P = Object.create(Function.prototype);
Object.setPrototypeOf(f, P);
r.push(Object.getPrototypeOf(f.bind()) === P);
var log = [];
var handler = new Proxy({}, { get(t, k) { log.push(k); return Reflect[k]; } });
var p = new Proxy(function g(a, b) {}, handler);
var b = Function.prototype.bind.call(p, null, 1);
r.push(log.join(), b.length);
log = [];
var q = new Proxy(function h(a, b) {}, new Proxy({
  getOwnPropertyDescriptor(t, k) { return k === "length" ? undefined : Reflect.getOwnPropertyDescriptor(t, k); },
}, { get(t, k) { log.push(k); return t[k] || Reflect[k]; } }));
var c = Function.prototype.bind.call(q);
r.push(log.join(), c.length);
r.join("|");
