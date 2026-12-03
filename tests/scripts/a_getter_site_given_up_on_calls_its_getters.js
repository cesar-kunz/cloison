// A named load whose site is given up on (receivers of many shapes),
// reached by bytecode getters of many classes: past a few exits, compiled
// code calls a native that loads, the getter run from it, and goes on.
// What it gives agrees with the interpreter: data properties among the
// getters, a getter that throws, one that changes shapes and prototypes
// as it runs, primitive receivers, `undefined`'s error. A sloppy
// getter's `caller` is the function loading, or null as for any function
// compiled code calls (a frame it can't tell), never the native between.
// expect: 1394400,3700,100,300,325,300,300,0,TypeError: Cannot read properties of undefined (reading 'kind')

var classes = [];
for (var c = 0; c < 12; c++) {
  classes.push(new Function("k",
    "return class C" + c + " { constructor(x) { this.x = x; this['f' + k] = 1; } get kind() { return k + this.x; } }")(c));
}
// Plain objects with `kind` a data property, of shapes of their own.
function Plain(i) { this['g' + (i % 5)] = 0; this.kind = 1; }
var objs = [];
for (var i = 0; i < 120; i++) objs.push(i % 10 == 9 ? new Plain(i) : new classes[i % 12](i));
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
var out = [];
var s = 0;
for (var r = 0; r < 200; r++) for (var i = 0; i < objs.length; i++) s += kindOf(objs[i], i);
out.push(s);

// A getter that throws, now and then: caught by the caller.
class Thrower { get kind() { if (this.n++ % 3 == 0) throw new Error("no"); return 2; } }
var th = new Thrower();
th.n = 0;
var caught = 0;
s = 0;
for (var r = 0; r < 300; r++) {
  for (var i = 0; i < 12; i++) s += kindOf(objs[i], i) > 0 ? 1 : 0;
  try { s += kindOf(th, r); } catch (e) { caught++; }
}
out.push(s, caught, th.n);

// A getter that adds properties to its receiver and to a prototype, so
// the code after the call must see shapes and prototypes anew.
var added = 0;
class Changer {
  get kind() { this["p" + (added++ % 7)] = added; classes[3].prototype["q" + (added % 5)] = added; return 1; }
}
s = 0;
for (var r = 0; r < 300; r++) {
  var ch = new Changer();
  s += kindOf(ch, r);
  s += kindOf(objs[r % 12], r) > 0 ? 0 : 1;
}
out.push(s);

// Primitive receivers: a string's and a number's (their prototypes' getters).
Object.defineProperty(String.prototype, "kind", { get: function () { return this.length; }, configurable: true });
Object.defineProperty(Number.prototype, "kind", { get: function () { "use strict"; return typeof this == "number" ? 1 : 0; }, configurable: true });
s = 0;
for (var r = 0; r < 300; r++) s += kindOf(r % 2 ? "x" : 5, r);
out.push(s);
s = 0;
for (var r = 0; r < 300; r++) s += kindOf(objs[r % 12], r) - kindOf(objs[r % 12], r) + 1;
out.push(s);

var callers = [];
function gk() { callers.push(gk.caller); return 1; }
var holders = [];
for (var c = 0; c < 12; c++) {
  var h = Object.create(null);
  Object.defineProperty(h, "kind", { get: gk });
  h["h" + c] = c;
  holders.push(h);
}
for (var r = 0; r < 200; r++) kindOf(holders[r % 12], r);
var other = 0;
for (var i = 0; i < callers.length; i++) if (callers[i] !== kindOf && callers[i] !== null) other++;
out.push(other);

try { kindOf(undefined, 0); } catch (e) { out.push(String(e)); }
out.join(",");
