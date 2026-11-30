// TypedArray [[Set]], [[Get]] and [[HasProperty]] (ES2025 10.4.5.2,
// 10.4.5.4, 10.4.5.5) for a numeric key that isn't a valid index (`5` past
// the length, "-0", "1.5"): a typed array met on the receiver's
// prototype chain ends the lookup (a store does nothing and succeeds, a
// read is undefined), Reflect.set on the typed array itself is true, and
// a valid index for another receiver defines the receiver's own
// property. A proxy on the chain doesn't change that.
// expect: true,true,true,0|true,0|true,1,7|0,1|x||0,1,0,0|5,true|1,0|true,true,true,4|2|u,u,u,u,u,u,false,false,false|u,u,false|u,u|x|7,0,1,0|0,7|4,0

var r = [];
function t(f) { try { r.push(String(f())); } catch (e) { r.push(e.name); } }
var ta = new Uint8Array(2), o = Object.create(ta);
o[5] = 1; o["-0"] = 1; o["1.5"] = 1;
t(() => [Reflect.set(ta, 5, 1), Reflect.set(ta, "-0", 1), Reflect.set(ta, "1.5", 1), Object.keys(o).length]);
var rec = {};
t(() => [Reflect.set(ta, "5", 1, rec), Object.keys(rec).length]);
t(() => [Reflect.set(ta, "1", 7, rec), Object.keys(rec).length, rec[1]]);
var own = new Uint8Array(2); own["-0"] = 1; own["1.5"] = 2;
t(() => Object.getOwnPropertyNames(own));
var p = Object.create(ta); p["1.5"] = 1; p[-1] = 2; p["Infinity"] = 3; p.x = 1;
t(() => Object.keys(p));
var q = Object.create(Object.create(ta));
for (var i = 0; i < 3; i++) q["-0"] = i;
t(() => Object.keys(q));
var s = Object.create(ta); s[0] = 9; s[1] = 8;
t(() => [Object.keys(s), ta[0], ta[1]]);
// The typed array itself the receiver: the value converted, then stored.
var log = [];
t(() => [Reflect.set(ta, 0, { valueOf() { return 5; } }, ta) && ta[0], Reflect.set(ta, 9, { valueOf() { log.push("v"); return 1; } }) && log.length === 1]);
// Through a proxy on the chain.
var b = new Uint8Array(2), pr = new Proxy(b, {}), c = Object.create(pr);
c[5] = 1; c["-0"] = 1; c[1] = 3;
t(() => [Object.keys(c), b[1]]);
t(() => [Reflect.set(pr, 5, 1), Reflect.set(pr, "-0", 1, {}), Reflect.set(pr, 0, 4), b[0]]);
var w = Object.create(ta);
Object.defineProperty(w, "-0", { value: 1, writable: true }); w["-0"] = 2;
t(() => w["-0"]);
// Reads and `in`: no prototype's property past the typed array.
Object.prototype[5] = "op"; Object.prototype["-0"] = "op"; Object.prototype["1.5"] = "op";
var u = x => x === undefined ? "u" : x;
t(() => [ta[5], ta["-0"], ta["1.5"], o[5], o["-0"], o["1.5"], 5 in o, "-0" in o, 5 in ta].map(u));
t(() => [Reflect.get(ta, 5), Reflect.get(ta, "-0", {}), Reflect.has(o, 5)].map(u));
var g = [];
for (var k = 0; k < 2000; k++) g = [o[5], o["-0"]];
t(() => g.map(u));
delete Object.prototype[5]; delete Object.prototype["-0"]; delete Object.prototype["1.5"];
// A typed array whose prototype is a proxy: its own valid indices
// stored, the others not passed on to the proxy's `set` trap.
var trapped = [];
var tp = new Uint8Array(2);
Object.setPrototypeOf(tp, new Proxy({}, { set(t, k) { trapped.push(String(k)); return true; } }));
tp[5] = 1; tp["-0"] = 1; tp[0] = 7; tp["1.5"] = 3; tp.x = 1;
t(() => trapped);
t(() => [tp[0], Object.keys(tp).length - 2, Reflect.set(tp, 5, 1) ? 1 : 0, trapped.length - 1]);
var tq = Object.create(tp); tq[5] = 1; tq[0] = 2;
t(() => [Object.keys(tq), tp[0]]);
// Hot stores to an object inheriting from a typed array.
var hot = Object.create(new Float64Array(4));
for (var k = 0; k < 2000; k++) { hot[k & 7] = k; hot["-0"] = k; }
t(() => [Object.keys(hot).length, hot[7] === undefined ? 0 : 1]);
r.join("|");
