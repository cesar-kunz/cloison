// An Object Environment Record asks its object for the name twice:
// HasBinding picks the scope, then GetBindingValue and SetMutableBinding
// ask again before the Get or the Set (ES2025 9.1.1.2.6, 9.1.1.2.5). A
// proxy's `has` trap sees both; a binding gone by the second question
// reads as undefined, or in strict code throws a ReferenceError. An
// object no proxy is on the chain of can't tell, and isn't asked.
// expect: 2|2|3,3|3,4|true,3|2|undefined|ReferenceError|ReferenceError|200030000,20001|has w,has w,has w,get w,has w,set w|a|undefined,undefined|3

var r = [];
var n = 0, p = new Proxy({ x: 1, f() { return this === p; } }, { has(t, k) { n++; return k in t; } });
with (p) { x; } r.push(n);
n = 0; with (p) { x = 2; } r.push(n);
n = 0; with (p) { x += 1; } r.push([n, p.x]);
n = 0; with (p) { x++; } r.push([n, p.x]);
n = 0; var called; with (p) { called = f(); } r.push([called, n]);
n = 0; with (p) { typeof x; } r.push(n);
var first = true, q = new Proxy({ y: 1 }, { has(t, k) { if (k !== "y") return false; var v = first; first = false; return v; }, get() { return "got"; } });
with (q) { r.push(String(y)); }
first = true;
with (q) { (function () { "use strict"; try { y; r.push("no"); } catch (e) { r.push(e.name); } })(); }
first = true;
with (q) { (function () { "use strict"; try { y = 3; r.push("no"); } catch (e) { r.push(e.name); } })(); }
// Hot, on a plain object.
var o = { z: 1 }, s = 0;
for (var i = 0; i < 20000; i++) with (o) { z = z + 1; s += z; }
r.push([s, o.z]);
var log = [];
var w = new Proxy({ w: 1 }, {
  has(t, k) { log.push("has " + String(k)); return k in t; },
  set(t, k, v) { log.push("set " + k); t[k] = v; return true; },
  get(t, k) { if (k !== Symbol.unscopables) log.push("get " + String(k)); return t[k]; },
});
with (w) { w = w + 1; }
r.push(log.join());
with (o) { for (z in { a: 1 }); }
r.push(o.z);
// Deleted by the `Symbol.unscopables` getter: a sloppy read finds nothing.
var d = { v: 2, get [Symbol.unscopables]() { delete this.v; return undefined; } };
var got = [];
with (d) { got.push(v); }
with (d) { got.push(typeof v === "undefined" ? undefined : v); }
r.push(got.map(String));
// A proxy on the object's prototype chain sees the second question.
var hp = 0, child = Object.create(new Proxy({ u: 1 }, { has(t, k) { if (k === "u") hp++; return k in t; } }));
with (child) { u; u = 4; u; }
r.push(hp - 1);
r.join("|");
