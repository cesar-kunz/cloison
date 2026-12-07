// Natives a compiled call site's cache saw are called directly, past the
// generic call's cases: with their receiver (`Call`) or without one
// (`CallUndefined`), throwing (caught in compiled code), running JS that
// throws, bound, and at sites that later see another native, a bytecode
// method of a subclass, or `f.call`. Expected value from V8 (sm, jsc and
// qjs agree).
// expect: 2997,2625,3000,true,500,TypeError,3000,cb,500,1000,1500,1500,3000,2001

var out = [];
var m = new Map();
for (var i = 0; i < 1000; i += 2) m.set(i, i);
function has(m, k) { return m.has(k); }
var n = 0;
for (var i = 0; i < 3000; i++) if (has(m, i % 1000) || has(m, i % 1000 + 1)) n++;
out.push(n);
// The same site, another native (`Set.prototype.has`), then a Map again.
var s = new Set([1, 3, 5]);
n = 0;
for (var i = 0; i < 3000; i++) if (has(i & 1 ? s : m, i & 7)) n++;
out.push(n);
// No receiver: `isNaN` through a local.
var f = isNaN;
function nan(x) { return f(x); }
n = 0;
for (var i = 0; i < 3000; i++) if (nan(i & 1 ? NaN : "x")) n++;
out.push(n, nan(undefined));
// A native that throws, caught where it is called.
function tryHas(o, k) {
    try { return o.has(k) ? 1 : 0; } catch (e) { return e.constructor.name; }
}
n = 0;
for (var i = 0; i < 2000; i++) { var r = tryHas(m, i); if (r === 1) n++; }
out.push(n, tryHas(Object.create(Map.prototype), 1));
// A native running a callback, which throws once.
function each(a, cb) { a.forEach(cb); }
var count = 0;
function cb(x) { count += x; if (x === 7) throw "cb"; }
for (var i = 0; i < 1000; i++) each([1, 2], cb);
out.push(count);
try { each([7], cb); } catch (e) { out.push(e); }
// Bound: the bound function is what the cache sees.
var bh = m.has.bind(m);
function bound(k) { return bh(k); }
n = 0;
for (var i = 0; i < 2000; i++) if (bound(i)) n++;
out.push(n);
// A subclass overriding `has`: a bytecode method at the same site.
class M2 extends Map { has(k) { return k === 1 || super.has(k); } }
var m2 = new M2([[2, 2]]);
n = 0;
for (var i = 0; i < 3000; i++) if (has(i % 3 ? m : m2, i % 3)) n++;
out.push(n);
// `Map.prototype.has` replaced after the site compiled.
var orig = Map.prototype.has;
n = 0;
for (var i = 0; i < 3000; i++) {
    if (i === 1500) Map.prototype.has = function (k) { return true; };
    if (has(m, 1)) n++;
}
Map.prototype.has = orig;
out.push(n);
// `f.call` and natives at one site.
function call(g, t, k) { return g.call(t, k); }
n = 0;
for (var i = 0; i < 2000; i++) if (call(i & 1 ? orig : function (k) { return k > 0; }, m, i & 3 ? 2 : 0)) n++;
out.push(n);
// `Math.max` of the arguments with spread-free calls, the window past
// many registers.
function many(a, b, c, d, e, g, h) { return Math.max(a, b, c, d, e, g, h); }
n = 0;
for (var i = 0; i < 3000; i++) n += many(0, 0, 0, 0, 0, 0, 1);
out.push(n);
// A native called with fewer arguments than it reads.
function get0(m) { return m.get(); }
var mu = new Map([[undefined, 1]]);
n = 0;
for (var i = 0; i < 2000; i++) n += get0(mu);
out.push(n + 1);
out.join()
