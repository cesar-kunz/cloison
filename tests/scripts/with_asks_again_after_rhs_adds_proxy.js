// A sloppy assignment inside `with` asks the object again whether it has
// the name before the Set (SetMutableBinding, ECMA-262 2025 9.1.1.2.5 step
// 1). Code between HasBinding and that question (the right-hand side, a
// compound assignment's getter, an update's conversion) can put a proxy on
// the object's chain, whose `has` trap then sees the question: it's asked
// even if no proxy was there when the binding was found. JavaScriptCore
// agrees; SpiderMonkey and QuickJS skip the question.
// expect: has,set|has,set|has,set|has,set|set|has,set|4

function trap(log, target) {
  return new Proxy(target || {}, {
    has(t, k) { if (k === "x") log.push("has"); return Reflect.has(t, k); },
    set(t, k, v, r) { if (k === "x") log.push("set"); return Reflect.set(t, k, v, r); },
  });
}
var out = [];
// Added by the right-hand side.
var log = [], o = { x: 1 };
with (o) x = (delete o.x, Object.setPrototypeOf(o, trap(log)), 3);
out.push(log.join());
// Added by a compound assignment's getter.
log = [];
o = { get x() { delete o.x; Object.setPrototypeOf(o, trap(log)); return 1; } };
with (o) x += 1;
out.push(log.join());
// Added by an update's conversion.
log = [];
o = { x: { valueOf() { delete o.x; Object.setPrototypeOf(o, trap(log)); return 1; } } };
with (o) x++;
out.push(log.join());
// Replaced: a proxy there at first, another after.
log = [];
var first = [];
o = Object.setPrototypeOf({}, trap(first, { x: 1 }));
with (o) x = (Object.setPrototypeOf(o, trap(log)), 3);
out.push(log.join());
// Removed: the object without a proxy is asked unseen.
log = [];
first = [];
var p = trap(first, { x: 1 });
o = Object.create(p);
with (o) x = (first.length = 0, Object.setPrototypeOf(o, Object.prototype), log.push("set"), 3);
out.push(log.concat(first).join());
// A nested with: the proxy put on the outer object, found there.
log = [];
var outer = { x: 1 }, inner = {};
with (outer) with (inner) x = (delete outer.x, Object.setPrototypeOf(outer, trap(log)), 3);
out.push(log.join());
// A plain object, compiled: the value set.
var q = { x: 0 };
for (var i = 0; i < 2000; i++) with (q) x = x + 2 - 1.5 - 0.5 + (i === 1999 ? 4 : 0);
out.push(q.x);
out.join("|");
