// A sloppy ordinary function's `caller`: ECMA-262's 17.1 (Forbidden
// Extensions) lets an implementation give non-strict functions one,
// never a strict function, and test262 keeps `Function.prototype`'s
// `caller` and `arguments` accessors %ThrowTypeError% (10.2.4
// AddRestrictedFunctionProperties). As in the proposal "Legacy reflection
// features for functions" the engines follow, `f.caller` is the function
// that called `f`'s innermost frame running (through a native's call
// too, as they do), null if strict, a generator or an async function, if
// a script or an `eval` called it, or if `f` isn't running. Strict and
// bound functions, arrows, methods, generators and `Function.prototype`
// throw; a store does nothing, even in strict code. `f.arguments` still
// throws.
// Where the frames can't tell (compiled code), null: the loop's results
// are each right or null. JSC's answers; V8's and SpiderMonkey's but
// for an `eval`'s call (the function calling `eval`), V8's generator's
// (the generator function), and their getter called itself (theirs isn't
// %ThrowTypeError%, which test262 asks for) and `f.arguments` (null for
// a function not running).
// expect: true true true true true true null null null null null | null null TypeError TypeError TypeError TypeError TypeError TypeError TypeError | undefined true true | ok

function g() { return g.caller; }
function f() { return g(); }
function viaCall() { return g.call(); }
function viaApply() { return g.apply(null, []); }
function viaNative() { return Reflect.apply(g, null, []); }
function viaMap() { var r; [1].map(function () { r = viaMap.caller; }); return r; }
function top() { return viaMap(); }
var o = { get p() { return g(); } };
function strict() { "use strict"; return g(); }
function* gen() { yield g(); }
var callers = [
  f() === f, viaCall() === viaCall, viaApply() === viaApply, viaNative() === viaNative,
  top() === top, o.p === Object.getOwnPropertyDescriptor(o, "p").get,
  strict(), gen().next().value, g(), eval("g()"), (function () { return eval("g()"); })(),
];

function throws(get) {
  try { return String(get()); } catch (e) { return e.constructor.name; }
}
function idle() {}
var receivers = [
  throws(() => idle.caller), throws(() => Function("return 1").caller), throws(() => f.bind().caller),
  throws(() => (() => 1).caller), throws(() => ({ m() {} }).m.caller), throws(() => gen.caller),
  throws(() => strict.caller), throws(() => Function.prototype.caller), throws(() => idle.arguments),
];

// The accessors themselves are %ThrowTypeError%.
var thrower = Object.getOwnPropertyDescriptor(Function.prototype, "caller").get;
var others = [
  throws(() => { "use strict"; idle.caller = 1; }),
  idle.caller === null,
  throws(() => thrower.call(f)) === "TypeError",
];

// Hot: compiled, inlined, and called directly; each right or null.
function inner() { return inner.caller; }
function outer() { return inner(); }
var bad = 0;
for (var i = 0; i < 20000; i++) {
  var c = outer();
  if (c !== outer && c !== null) bad++;
  var m = [i].map(function k() { return k.caller; })[0];
  if (m !== null) bad++;
}

[callers, receivers, others].map((l) => l.map(String).join(" ")).join(" | ") + " | " + (bad ? "bad " + bad : "ok");
