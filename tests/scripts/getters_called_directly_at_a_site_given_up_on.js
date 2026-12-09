// A named load given up on (receivers of many shapes) that kept leaving
// at bytecode getters is made a call of the getter the runtime's path
// finds, or the megamorphic table has for the receiver's shape, made
// directly. It must load as `Vm::get` does: a getter replaced, deleted,
// made a data property, made a native's, a bound function's or none (a
// setter alone); a prototype swapped; receivers that are proxies,
// primitives (a sloppy getter's `this` boxed), `arguments`; names a
// getter can't answer this way (`name`); getters that collect, recurse
// through the load, throw, or read their `arguments`; prototypes in
// dictionary mode redefining theirs in place. Expected value from
// V8 (sm and jsc agree; qjs doesn't box a sloppy getter's `this`, nor sees
// a mapped `arguments` written through another reference).
// expect: 234000,34800|37400,100|7900,100|undefined,TypeError,bound:300,200,240|120,7800,300|boolean,0,0|1650|100,7800,1800|named,78000|12300|8000|107300|8200|107300|107300

var classes = [];
for (var c = 0; c < 13; c++) {
  classes.push(new Function("k",
    "return class C" + c + " { constructor(x) { this.x = x; this['f' + k] = 1; } get kind() { return k; } }")(c));
}
var objs = [];
for (var i = 0; i < 130; i++) objs.push(new classes[i % 13](i));
var t = 0;
// (Too large to inline: the load is the root's own.)
function kindOf(n, a) {
  var k = n.kind;
  if (a > 1000000) {
    t += a * 2 + a * 3 + a * 4 + a * 5 + a * 6 + a * 7 + a * 8 + a * 9;
    t += a * 2 + a * 3 + a * 4 + a * 5 + a * 6 + a * 7 + a * 8 + a * 9;
    t += a * 2 + a * 3 + a * 4 + a * 5 + a * 6 + a * 7 + a * 8 + a * 9;
    t += a * 2 + a * 3 + a * 4 + a * 5 + a * 6 + a * 7 + a * 8 + a * 9;
  }
  return k;
}
function sum(rounds, list) {
  var s = 0;
  for (var r = 0; r < rounds; r++) for (var i = 0; i < list.length; i++) s += kindOf(list[i], i);
  return s;
}
var out = [];
// Warm: the site given up on, made a call, then calling directly.
out.push(sum(300, objs));

// A getter replaced on its prototype (by another bytecode getter), then
// deleted (the load finds nothing), then made a data property.
var P = classes[4].prototype;
Object.defineProperty(P, "kind", { get: function () { return 100; }, configurable: true });
var a = sum(20, objs);
Object.defineProperty(P, "kind", { get: function () { return 300; }, configurable: true });
out.push(a + "|" + sum(10, objs));
delete P.kind;
var b = 0;
for (var r = 0; r < 10; r++) for (var i = 0; i < 130; i++) if (kindOf(objs[i], i) === undefined) b++;
Object.defineProperty(P, "kind", { value: 5, configurable: true, writable: true });
out.push(b + "|" + sum(10, objs));

// None (a setter alone), then a native's getter (throwing for these
// receivers), then a bound function's.
Object.defineProperty(P, "kind", { set: function (v) {}, configurable: true });
var u = 0;
for (var r = 0; r < 10; r++) for (var i = 0; i < 130; i++) if (kindOf(objs[i], i) === undefined) u++;
out.push(u + "|" + kindOf(objs[4], 4));
Object.defineProperty(P, "kind", { get: Object.getOwnPropertyDescriptor(Map.prototype, "size").get, configurable: true });
var e = "";
for (var r = 0; r < 10; r++) {
  try { kindOf(objs[4], 4); e = "none"; } catch (x) { e = x.constructor.name; }
}
var self = 0;
Object.defineProperty(P, "kind", { get: function () { return this === objs[4] ? 1 : 0; }.bind(objs[4]), configurable: true });
for (var r = 0; r < 300; r++) self += kindOf(objs[4], r);
out.push(e);
out.push("bound:" + self);
Object.defineProperty(P, "kind", { get: function () { return 4; }, configurable: true });

// A prototype swapped under a receiver: another class's getter, then a
// plain object's data property.
var o = new classes[2](0);
var s = 0;
for (var r = 0; r < 300; r++) {
  if (r == 100) Object.setPrototypeOf(o, classes[7].prototype);
  if (r == 200) Object.setPrototypeOf(o, { kind: -7 });
  s += kindOf(o, r) + kindOf(objs[r % 130], r) - kindOf(objs[r % 130], r);
}
out.push(s);

// Proxies: one as the receiver (its `get` trap), one in a prototype
// chain (the target's getter, `this` the receiver).
var trapped = 0;
var px = new Proxy(new classes[1](0), { get: function (tg, k, rc) { trapped++; return Reflect.get(tg, k, rc) + 1; } });
var under = Object.create(new Proxy(classes[3].prototype, {}));
under.own = 1;
s = 0;
for (var r = 0; r < 120; r++) s += kindOf(px, r) + kindOf(under, r) - 3;
out.push(s + "|" + trapped, sum(10, objs));

// Primitives: a number's getter, sloppy (`this` boxed) and strict.
Object.defineProperty(Number.prototype, "kind", { get: function () { return typeof this == "object" ? 1 : 0; }, configurable: true });
s = 0;
for (var r = 0; r < 300; r++) s += kindOf(r, r) + kindOf(objs[r % 130], r) - kindOf(objs[r % 130], r);
Object.defineProperty(Boolean.prototype, "kind", { get: function () { "use strict"; return typeof this; }, configurable: true });
var ty = "";
for (var r = 0; r < 150; r++) ty = kindOf(r % 2 == 0, r);
out.push(s + "|" + ty);

// `arguments` objects (a mapped one), whose prototype's getter reads the
// first argument back through it after a store.
Object.defineProperty(Object.prototype, "kind", { get: function () { this[0] = 7; return 0; }, configurable: true });
function viaArgs(x) { var k = kindOf(arguments, 1); return x + k; }
s = 0;
for (var r = 0; r < 150; r++) s += viaArgs(r) - 7;
out.push(s);
delete Object.prototype.kind;

// A getter that collects (allocates a lot), one that recurses through
// the load itself, one reading its arguments, one that throws.
class Alloc { get kind() { var l = []; for (var i = 0; i < 200; i++) l.push({ i: i, s: "x" + i }); return l[199].i - 199; } }
class Rec { constructor(d) { this.d = d; } get kind() { return this.d == 0 ? 1 : 1 + kindOf(new Rec(this.d - 1), this.d); } }
class Args { get kind() { return arguments.length; } }
class Throws { get kind() { throw new RangeError("no"); } }
var al = new Alloc(), args = new Args(), th = new Throws();
s = 0;
var n = 0, caught = 0;
for (var r = 0; r < 300; r++) {
  s += kindOf(al, r) + kindOf(objs[r % 130], r) - kindOf(objs[r % 130], r);
  n += kindOf(new Rec(r % 10), r);
  s += kindOf(args, r);
  if (r % 3 == 0) try { kindOf(th, r); } catch (x) { if (x instanceof RangeError) caught++; }
}
out.push(s + "|" + n + "|" + caught, sum(10, objs));

// Getters a load of `name` finds (a class's own `name` getter on its
// prototype): the same, through the runtime.
class Named { get name() { return "named"; } }
function nameOf(n, a) {
  var k = n.name;
  if (a > 1000000) {
    t += a * 2 + a * 3 + a * 4 + a * 5 + a * 6 + a * 7 + a * 8 + a * 9;
    t += a * 2 + a * 3 + a * 4 + a * 5 + a * 6 + a * 7 + a * 8 + a * 9;
  }
  return k;
}
var named = [];
for (var i = 0; i < 12; i++) { var x = new Named(); x["n" + i] = i; named.push(x); }
var nm = 0, last = "";
for (var r = 0; r < 150; r++) for (var i = 0; i < 12; i++) { last = nameOf(named[i], i); if (last == "named") nm++; }
out.push(nm + "|" + last);

// Prototypes in dictionary mode (properties added, then deleted), whose
// getter is redefined in place: a data property, a getter, a string, a
// value stored, deleted, a setter alone.
var dict = [];
for (var c = 0; c < 13; c++) {
  dict.push(new Function("k",
    "return class D" + c + " { constructor(x) { this.x = x; this['d' + k] = 1; } get kind() { return k; } }")(c));
  for (var j = 0; j < 80; j++) dict[c].prototype["junk" + j] = j;
  for (var j = 0; j < 80; j += 2) delete dict[c].prototype["junk" + j];
}
var dobjs = [];
for (var i = 0; i < 130; i++) dobjs.push(new dict[i % 13](i));
function dsum(rounds) {
  var s = 0;
  for (var r = 0; r < rounds; r++) {
    for (var i = 0; i < dobjs.length; i++) { var v = kindOf(dobjs[i], i); s += typeof v == "number" ? v : 1000; }
  }
  return s;
}
var d = [dsum(100)];
var Q = dict[5].prototype;
Object.defineProperty(Q, "kind", { value: 50, writable: true, configurable: true });
d.push(dsum(10));
Object.defineProperty(Q, "kind", { get: function () { return 7; }, configurable: true });
d.push(dsum(10));
Object.defineProperty(Q, "kind", { value: "s", writable: true, configurable: true });
d.push(dsum(10));
Q.kind = 9;
d.push(dsum(10));
delete Q.kind;
d.push(dsum(10));
Object.defineProperty(Q, "kind", { get: undefined, set: function () {}, configurable: true });
d.push(dsum(10));
out.push(d.join("|"));
out.join(",");
