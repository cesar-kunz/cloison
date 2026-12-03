// A sloppy function's legacy `caller` (ECMA-262 17.1, Forbidden
// Extensions; the proposal "Legacy reflection features for functions"),
// through every [[Get]] and [[Set]] that finds `Function.prototype`'s
// accessor, not only `f.caller`'s: `Reflect.get` (10.1.8.1
// OrdinaryGet's step 7, the getter called with the receiver),
// `super.caller` (13.3.7.3 MakeSuperPropertyReference, then the same
// [[Get]]), a proxy's target's (10.5.8 [[Get]] with no trap), and
// `Reflect.set` and `super.caller = v` (10.1.9.2 OrdinarySetWithOwn
// Descriptor's step 7: the setter, which does nothing, and true).
// Strict functions and a non-function receiver still throw: a proxy of
// a sloppy function is not one. V8's, SpiderMonkey's and JSC's answers.
// expect: true true true true true true | true true 1 | TypeError TypeError TypeError TypeError

function viaReflect() { return Reflect.get(viaReflect, "caller"); }
function viaReceiver() { return Reflect.get(Function.prototype, "caller", viaReceiver); }
function viaSuper() {
  var o = { __proto__: Function.prototype, m() { return super.caller; } };
  return o.m.call(viaSuper);
}
var target = function viaTarget() { return Reflect.get(new Proxy(viaTarget, {}), "caller", viaTarget); };
function a() { return viaReflect(); }
function b() { return viaReceiver(); }
function c() { return viaSuper(); }
function d() { return target(); }
function e() { return Reflect.get(e, "caller"); }
var gets = [a() === a, b() === b, c() === c, d() === d, e() === null, Reflect.get(e, "caller") === null];

function idle() {}
function superSet() {
  var o = { __proto__: Function.prototype, m() { super.caller = 2; return 1; } };
  return o.m.call(superSet);
}
var sets = [Reflect.set(idle, "caller", 1), idle.caller === null, superSet()];

function throws(f) {
  try { return String(f()); } catch (err) { return err.constructor.name; }
}
function strict() { "use strict"; }
var still = [
  throws(() => Reflect.get(strict, "caller")),
  throws(() => Reflect.set(strict, "caller", 1)),
  throws(() => Reflect.get(Function.prototype, "caller", {})),
  throws(() => new Proxy(idle, {}).caller),
];

[gets, sets, still].map((l) => l.map(String).join(" ")).join(" | ");
