// Loop-free functions too small for their calls to count, but not tiny,
// that natives call (array callbacks, a getter the runtime runs, `call`
// and `apply`, `Reflect.construct`) or compiled code calls through the
// runtime, are compiled after enough such calls and entered compiled
// from then on: their results, their exits when what they see changes,
// what they throw and the objects they make stay as interpreted. (Each
// pads its body with `z`, past the size such calls compile from.)
// expect: 999000000|abcabc|3,4,5|101|[object Object]|undefined|caught 7 at 7|42|90,64|5|true|99:x|5994,3996,1998|1.5,a
var z = { a: 1, b: 2, c: 3 };
var sum = 0;
var add = function (x) { var p = z.a + z.b + z.c + z.a + z.b + z.c; sum += x * 2 + p - 12; };
var a = [];
for (var i = 0; i < 1000; i++) a.push(i);
for (var k = 0; k < 1000; k++) a.forEach(add);
var r1 = sum;
// The callback's operand turns from numbers to strings: it exits and
// goes on.
var cat = function (acc, x) { var p = z.a + z.b + z.c + z.a + z.b + z.c; return p === 12 ? acc + x : 0; };
var n = 0;
for (var k = 0; k < 500; k++) n = [1, 2, 3].reduce(cat, 0);
var r2 = ["a", "b", "c"].reduce(cat, "") + ["a", "b", "c"].reduce(cat, "");
// It allocates, and the objects outlive many collections.
var box = function (x) { var p = z.a + z.b + z.c + z.a + z.b + z.c; return { v: x + p - 10 }; };
var kept;
for (var k = 0; k < 2000; k++) kept = [1, 2, 3].map(box);
var r3 = kept.map(function (o) { return o.v; }).join();
// A getter the runtime calls.
var o = {};
Object.defineProperty(o, "g", {
    get: function () { var p = z.a + z.b + z.c + z.a + z.b + z.c; return this.base + p - 11; },
});
o.base = 100;
var g = 0;
for (var k = 0; k < 2000; k++) g = Reflect.get(o, "g");
var r4 = g;
// `call` and `apply` from natives, with a sloppy `this`.
var self = function () { var p = z.a + z.b + z.c + z.a + z.b + z.c + z.a + z.b + z.c - z.a - z.b - z.c; return p === 12 ? this : null; };
var t;
for (var k = 0; k < 2000; k++) t = self.call(undefined);
var r5 = String(Object.prototype.toString.call(t === this ? {} : t));
var strict = function () { "use strict"; var p = z.a + z.b + z.c + z.a + z.b + z.c + z.a + z.b + z.c - z.a - z.b - z.c; return p === 12 ? this : null; };
for (var k = 0; k < 2000; k++) t = strict.apply(undefined, []);
var r6 = String(t);
// It throws once it is compiled.
var thrower = function (x) { var p = z.a + z.b + z.c + z.a + z.b + z.c; if (x === 7) throw x; return x + p; };
var caught = "";
for (var k = 0; k < 2000; k++) {
    try {
        [1, 2, k % 1000 === 999 ? 7 : 3].forEach(thrower);
    } catch (e) {
        caught = "caught " + e + " at " + (k % 1000 === 999 ? 7 : -1);
    }
}
var r7 = caught;
// Constructed by the runtime.
var P = function (x) { var p = z.a + z.b + z.c + z.a + z.b + z.c; this.x = x + p - 12; };
var q;
for (var k = 0; k < 2000; k++) q = Reflect.construct(P, [42]);
var r8 = q.x;
// A comparison function for `sort`.
var cmp = function (x, y) { var p = z.a + z.b + z.c + z.a + z.b + z.c; return y - x + p - 12; };
var s;
for (var k = 0; k < 2000; k++) s = [5, 90, 64, 1].sort(cmp);
var r9 = s.slice(0, 2).join();
// A callback of `filter`, a predicate of `some`.
var odd = function (x) { var p = z.a + z.b + z.c + z.a + z.b + z.c; return (x + p) & 1; };
var f;
for (var k = 0; k < 2000; k++) f = [1, 2, 3, 4, 5, 6, 7, 8, 9].filter(odd);
var r10 = f.length;
var big = function (x) { var p = z.a + z.b + z.c + z.a + z.b + z.c; return x + p > 20; };
var some;
for (var k = 0; k < 2000; k++) some = [1, 9].some(big);
var r11 = some;
// More arguments than parameters, and fewer.
var two = function (x, y) { var p = z.a + z.b + z.c + z.a + z.b + z.c + z.a + z.b + z.c - z.a - z.b - z.c; return x + p - 12 + ":" + y; };
var r12 = "";
for (var k = 0; k < 2000; k++) r12 = two.call(null, 99, "x", "extra");
// Callbacks a JS function calls from a call site that sees several;
// one of them gets a double, then a string.
function each(a, cb) { for (var i = 0; i < a.length; i++) cb(a[i]); }
var t1 = 0, t2 = 0, t3 = 0;
var cbs = [
    function (x) { var p = z.a + z.b + z.c + z.a + z.b + z.c; t1 += x * 3 + p - 12; },
    function (x) { var p = z.a + z.b + z.c + z.a + z.b + z.c; t2 += x * 2 + p - 12; },
    function (x) { var p = z.a + z.b + z.c + z.a + z.b + z.c; t3 += x + p - 12; },
];
for (var k = 0; k < 999; k++) for (var j = 0; j < 3; j++) each([1, 1], cbs[j]);
var r13 = [t1, t2, t3].join();
var last = [];
var keep = function (x) { var p = z.a + z.b + z.c + z.a + z.b + z.c; last.push(x + p - 11.5); };
for (var k = 0; k < 2000; k++) { last = []; each([1, 2], keep); }
each([7], keep);
last.length = 1;
each(["a"], function (x) { last.push(x); });
var r14 = last.join();
[r1, r2, r3, r4, r5, r6, r7, r8, r9, r10, r11, r12, r13, r14].join("|")
