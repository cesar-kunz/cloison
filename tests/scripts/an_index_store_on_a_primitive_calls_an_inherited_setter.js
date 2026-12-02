// `v[5] = x` on a primitive is ToObject(v).[[Set]](5, x, v) (§6.2.5.6
// step 3.d): OrdinarySet finds a setter on the wrapper's prototype chain
// and calls it with the primitive as `this` (§10.1.9.2 step 3); an
// inherited data property or none at all fails, the receiver not being
// an object (step 2.c), and a strict store throws. SpiderMonkey's
// answers.
// expect: symbol 1 bigint 2 | symbol 1 bigint 2 | 2000 | TypeError TypeError | TypeError TypeError | ok

// (No array grows while an index setter is on Object.prototype.)
var out = "";
function log() { for (var i = 0; i < arguments.length; i++) out += (out ? " " : "") + arguments[i]; }
Object.defineProperty(Object.prototype, 5, { set(v) { "use strict"; log(typeof this, v); }, configurable: true });
var values = { 0: Symbol(), 1: 1n };
function sloppy() { values[0][5] = 1; values[1][5] = 2; }
function strict() { "use strict"; values[0][5] = 1; values[1][5] = 2; }
sloppy();
log("|");
strict();
log("|");
var n = 0;
Object.defineProperty(Object.prototype, 5, { set(v) { n++; }, configurable: true });
for (var i = 0; i < 1000; i++) strict();
log(n, "|");
function fails(v, k) { "use strict"; try { v[k] = 1; return "ok"; } catch (e) { return e.constructor.name; } }
Object.defineProperty(Object.prototype, 5, { get() { return 0; }, set: undefined });
log(fails(values[0], 5), fails(values[1], 5), "|");
delete Object.prototype[5];
Object.defineProperty(Symbol.prototype, 6, { value: 1, writable: true, configurable: true });
log(fails(values[0], 6), fails(values[1], 7), "|");
delete Symbol.prototype[6];
values[0][7] = 1;
values[1][7] = 1;
log("ok");
out;
