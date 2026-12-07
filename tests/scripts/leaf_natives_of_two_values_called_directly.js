// Natives compiled code calls directly: `Math.imul` (inline), leaf natives
// of two arguments (`Math.atan2`, `Math.hypot`), `isNaN` without a
// receiver (strings too), and natives of a receiver and one argument
// (`Map.prototype.get` and `has`, `Set.prototype.has`, `Array.isArray`,
// `String.prototype.codePointAt`), at the edges: doubles past 2^31 and
// 2^63, NaN, -0, conversions that run code, wrong receivers, surrogates.
// Expected value from V8 (sm, jsc and qjs agree).
// expect: -386302060|-559038737,0,0,0,0,6,0,-6,1,7,3|1.5707963267948966,2.356194490192345,5,1,NaN,13|1500,false,true,true,true,true,true,TypeError|0,1,1,0,2,3,,3,3,v,true|false,TypeError,2250,1000,true,false,true,true|128512,56832,,97,,55357,1000,97,TypeError,98,TypeError

var out = [];
function imul(a, b) { return Math.imul(a, b); }
var n = 0;
for (var i = 0; i < 3000; i++) n = (n + imul(i, 0x5bd1e995)) | 0;
var o = { valueOf() { return 7; } };
out.push(n + "|" + [imul(0xdeadbeef, 1), imul(NaN, 3), imul(Infinity, 3), imul(2 ** 64, 3), imul(-0.5, 3),
    imul("2", 3), imul(undefined, 1), imul(-2, 3.9), imul(true, 1), imul(o, 1), imul(2 ** 32 + 3, 1)].join());
function atan2(a, b) { return Math.atan2(a, b); }
function hypot(a, b) { return Math.hypot(a, b); }
var x = 0;
for (var i = 0; i < 3000; i++) x += atan2(i, 1) + hypot(i, 1);
out.push([atan2(1, 0), atan2(1, -1), hypot(3, 4), hypot("1", 0), atan2(NaN, 1),
    hypot({ valueOf() { return 5; } }, 12)].join());
function nan(v) { return isNaN(v); }
n = 0;
for (var i = 0; i < 3000; i++) if (nan(i & 1 ? "x" + i : "" + i)) n++;
var sym;
try { nan(Symbol()); } catch (e) { sym = e.constructor.name; }
out.push([n, nan("12"), nan("1e"), nan({ valueOf() { return NaN; } }), nan(undefined), nan("x".repeat(3) + "y"),
    nan(NaN), sym].join());
var m = new Map([[0, 0], [NaN, 1], ["ab", 2], [o, 3]]);
function get(m, k) { return m.get(k); }
x = 0;
for (var i = 0; i < 3000; i++) x += get(m, i & 1 ? 0 : "a" + "b");
var s = new Set(["k"]);
var subGet = new (class extends Map { get(k) { return "v"; } })();
out.push([get(m, -0), get(m, NaN), get(m, 0 / 0), get(m, +0), get(m, "a" + "b"), get(m, o), get(m, {}),
    x / 1000, x / 1000, get(subGet, 1), s.has("k")].join());
function has(m, k) { return m.has(k); }
function tryHas(m, k) { try { return has(m, k); } catch (e) { return e.constructor.name; } }
n = 0;
for (var i = 0; i < 3000; i++) if (has(i & 1 ? m : s, i & 1 ? NaN : "k" + (i & 2 ? "" : "x"))) n++;
var n2 = 0;
for (var i = 0; i < 2000; i++) if (has(s, "k".concat(i & 1 ? "" : "x"))) n2++;
out.push([tryHas(new WeakMap(), {}), tryHas(Object.create(Map.prototype), 1), n, n2, has(m, -0),
    has(new Set([-0]), 1), has(new Set([-0]), 0), Map.prototype.has.call(m, "ab")].join());
function cp(s, i) { return s.codePointAt(i); }
function tryCp(s, i) { try { return cp(s, i); } catch (e) { return e.constructor.name; } }
var str = "a\u{1F600}b\uD83D";
n = 0;
for (var i = 0; i < 2000; i++) if (cp(str, i & 3) !== undefined) n++;
out.push([cp(str, 1), cp(str, 2), cp(str, 5), cp(str, -0), cp(str, -1), cp(str, 4), n / 2,
    cp(new String("abc"), 0), tryCp(null, 0), cp(str, { valueOf() { return 3; } }),
    tryCp(str, Symbol())].join());
out.join("|")
