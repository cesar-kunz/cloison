// ToPropertyKey (§7.1.19) of an object whose ToPrimitive gives a symbol
// is that symbol (hasOwnProperty, defineProperty, __lookupGetter__);
// ToString (§7.1.17) of a symbol throws a TypeError, a `Symbol` wrapper's
// too, as its @@toPrimitive gives its symbol (String.prototype.indexOf,
// RegExp.prototype[@@search] and [@@split], step 3). A strict store of
// an element on a symbol or a bigint throws, as a primitive gets no own
// property (§10.1.9.2 step 2.c), as a named one's. SpiderMonkey's and
// JSC's answers.
// expect: true true false true 1 true | T T T T T T | T T T T | ok ok

"use strict";
var out = [];
var o = { [Symbol.iterator]: 1 };
var viaToString = { toString() { return Symbol.iterator; } };
var viaValueOf = { valueOf() { return Symbol.iterator; }, toString: null };
var viaToPrimitive = { [Symbol.toPrimitive]() { return Symbol.iterator; } };
out.push(o.hasOwnProperty(viaToString), o.hasOwnProperty(viaValueOf), o.hasOwnProperty({ toString() { return "x"; } }),
  o.hasOwnProperty(viaToPrimitive));
var p = {};
Object.defineProperty(p, viaToString, { get() { return 1; } });
out.push(p[Symbol.iterator], p.__lookupGetter__(viaValueOf) !== undefined, "|");

function t(f) {
  try { f(); return "ok"; } catch (e) { return e instanceof TypeError ? "T" : "?" + e; }
}
var wrapper = Object(Symbol("1"));
out.push(t(() => "".indexOf(Symbol("1"))), t(() => "".indexOf(wrapper)), t(() => "".lastIndexOf(wrapper)),
  t(() => /./[Symbol.search](Symbol.search)), t(() => /./[Symbol.split](wrapper)), t(() => "" + wrapper), "|");

var sym = Symbol("66");
out.push(t(() => { sym[62] = 0; }), t(() => { sym["1"] = 0; }), t(() => { sym.a = 0; }), t(() => { (1n)[3] = 0; }), "|");
// (Sloppy code's stores fail silently.)
out.push(Function("var s = Symbol(); s[0] = 1; return s[0] === undefined ? 'ok' : 'no'")(),
  Function("var s = 1n; s[0] = 1; return s[0] === undefined ? 'ok' : 'no'")());
out.join(" ");
