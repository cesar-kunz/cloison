// The builtin prototypes are the kind of object the spec makes them.
// `Array.prototype` is an Array exotic object (§23.1.3), its `length` 0,
// writable, neither enumerable nor configurable, which follows its
// elements. `Object.prototype` is an immutable prototype exotic object
// (§10.4.7): its prototype can be set to null alone, so
// Object.setPrototypeOf and `__proto__` throw and Reflect.setPrototypeOf
// is false. `Object.prototype.toString` (§20.1.3.6) takes its builtinTag
// from internal slots only: a Map, a Promise, a symbol or a bigint with
// its prototype's @@toStringTag deleted or not a string is
// `[object Object]`. `AggregateError`'s prototype is `Error`
// (§20.5.7.2). `Object(value)` constructed by a subclass makes a new
// object, the value ignored (§20.1.1.1 step 1). A base constructor whose
// `new.target` is a proxy revoked while its `prototype` is read throws
// (GetFunctionRealm, §7.3.24 step 4.a). SpiderMonkey's and JSC's answers.
// expect: true 0 true false false false | 3 0 | 1 | T T false true | [object Object] [object Object] [object Object] [object Object] [object Map] | true | true false true | T

var out = [];
var d = Object.getOwnPropertyDescriptor(Array.prototype, "length");
out.push(Array.isArray(Array.prototype), Array.prototype.length, d.writable, d.enumerable, d.configurable,
  Object.prototype.toString.call(Array.prototype) !== "[object Array]", "|");
Array.prototype[2] = "x";
var n = Array.prototype.length;
Array.prototype.length = 0;
out.push(n, Array.prototype.length, "|");
out.push(Object.create(Array.prototype).length + 1, "|");

function t(f) {
  try { f(); return "ok"; } catch (e) { return e instanceof TypeError ? "T" : "?" + e; }
}
out.push(t(() => Object.setPrototypeOf(Object.prototype, {})), t(() => { Object.prototype.__proto__ = {}; }),
  Reflect.setPrototypeOf(Object.prototype, {}), Reflect.setPrototypeOf(Object.prototype, null), "|");

var tag = (C) => Object.getOwnPropertyDescriptor(C.prototype, Symbol.toStringTag);
var map = tag(Map);
for (var C of [Map, Promise, Symbol, BigInt]) delete C.prototype[Symbol.toStringTag];
Object.defineProperty(Set.prototype, Symbol.toStringTag, { value: 1, configurable: true });
out.push(Object.prototype.toString.call(new Map), Object.prototype.toString.call(Promise.resolve()),
  Object.prototype.toString.call(Symbol()), Object.prototype.toString.call(Object(1n)));
Object.defineProperty(Map.prototype, Symbol.toStringTag, map);
out.push(Object.prototype.toString.call(new Map), "|");

out.push(Object.getPrototypeOf(AggregateError) === Error, "|");

var arg = {};
class O extends Object { constructor(v) { super(v); } }
var o = new O(arg);
out.push(o instanceof O, o === arg, Object.getPrototypeOf(arg) === Object.prototype, "|");

var handle = Proxy.revocable(function () {}, { get() { handle.revoke(); } });
out.push(t(() => new handle.proxy()));
out.join(" ");
