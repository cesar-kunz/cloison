// `v[5] = x` on a number, string or boolean is ToObject(v).[[Set]](5, x,
// v) (§6.2.5.6 step 3.d): OrdinarySet finds a setter on the wrapper's
// prototype chain and calls it with the primitive as `this` (§10.1.9.2
// step 3); an inherited data property or none at all fails, the
// receiver not being an object (step 2.c), and so does a string's own
// read-only character (§10.4.3.5): a strict store throws. SpiderMonkey's
// answers.
// expect: number 1 string 2 boolean 3 | number 1 string 2 boolean 3 | 3000 | TypeError TypeError TypeError | TypeError TypeError TypeError | TypeError | number 4 boolean 5 | ok

// (No array grows while an index setter is on Object.prototype.)
var out = "";
function log() { for (var i = 0; i < arguments.length; i++) out += (out ? " " : "") + arguments[i]; }
Object.defineProperty(Object.prototype, 5, { set(v) { "use strict"; log(typeof this, v); }, configurable: true });
var values = { 0: 7, 1: "ab", 2: true };
function sloppy() { values[0][5] = 1; values[1][5] = 2; values[2][5] = 3; }
function strict() { "use strict"; values[0][5] = 1; values[1][5] = 2; values[2][5] = 3; }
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
log(fails(values[0], 5), fails(values[1], 5), fails(values[2], 5), "|");
delete Object.prototype[5];
Object.defineProperty(Number.prototype, 6, { value: 1, writable: true, configurable: true });
log(fails(values[0], 6), fails(values[1], 7), fails(values[2], 7), "|");
delete Number.prototype[6];
Object.defineProperty(String.prototype, 1, { set(v) { log("not called"); }, configurable: true });
log(fails(values[1], 1), "|");
delete String.prototype[1];
Object.defineProperty(Number.prototype, 8, { set(v) { "use strict"; log(typeof this, v); }, configurable: true });
Object.defineProperty(Boolean.prototype, 8, { set(v) { "use strict"; log(typeof this, v); }, configurable: true });
(function () { "use strict"; values[0][8] = 4; values[2][8] = 5; })();
log("|");
values[0][7] = 1;
values[1][7] = 1;
values[2][7] = 1;
log("ok");
out;
