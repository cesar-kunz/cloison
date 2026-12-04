// `Math.abs` compiled inline: of int32s (-2**31's is 2**31, a double),
// of doubles (-0's is +0, NaN stays NaN), of boxed values, and of values
// to convert (strings, `valueOf` with its side effects and throws,
// `undefined`), for which the code leaves. Calls with no argument or
// more than one, and through `call` and `apply`, aren't inlined: they
// check the generic call gives the same. The expected value is Node's.
// expect: 200000000,2147483648,74995000,18403934957652,1/1/0/Infinity/NaN/Infinity/Infinity/2.5/0.1/1.7976931348623157e+308/5e-324/2147483648/2147483647,3/0/NaN/NaN/4/NaN/NaN/0/1/2147483648,3000,2,boom,13000,0,true,60000,60000

// Int32s, around -2**31 too (`x | 0` is an int32).
function fi(x) { return Math.abs(x | 0); }
var s = 0;
for (var i = 0; i < 20000; i++) s += fi(i - 10000) + fi(10000 - i);
var big = 0;
for (var i = 0; i < 20000; i++) big = fi(i === 19999 ? -2147483648 : i);
// Doubles (`x * 0.5` is one).
function fd(x) { return Math.abs(x * 0.5); }
var d = 0;
for (var i = 0; i < 10000; i++) d += fd(i - 5000) * 2 + fd(-i) * 2;
// Boxed numbers of both kinds.
var vals = [-1, 2, -3.5, 4.5, -0, 0, -2147483648];
var b = 0;
for (var i = 0; i < 30000; i++) b += Math.abs(vals[i % 7]) * 2;
// One of each, in a compiled loop.
function each(x) { var r; for (var i = 0; i < 3000; i++) r = Math.abs(x); return r; }
var nums = [each(-1), each(1), each(-0) === 0 && 0, 1 / each(-0), each(NaN), each(-Infinity), each(Infinity),
    each(-2.5), each(-0.1), each(-Number.MAX_VALUE), each(-Number.MIN_VALUE), each(-2147483648), each(-2147483647)];
// To convert: strings, objects, `undefined`, none, extra arguments.
var count = 0;
var o = { valueOf: function () { count++; return -4; } };
var thrower = { valueOf: function () { throw "boom"; } };
function conv(x) { var r; for (var i = 0; i < 3000; i++) r = Math.abs(x); return r; }
function none() { var r; for (var i = 0; i < 3000; i++) r = Math.abs(); return r; }
function extra(x) { var r; for (var i = 0; i < 3000; i++) r = Math.abs(x, o); return r; }
count = 0;
var conv1 = [conv("-3"), conv(" "), conv("abc"), conv(undefined), conv(o), conv({}), none(), conv(null), conv(true), conv("-2147483648")];
var calls = count;
count = 0;
var ex = extra(-2);
var errs = [];
function throws(x) { for (var i = 0; i < 3000; i++) { try { Math.abs(x); } catch (e) { if (i === 2999) return e; } } }
errs.push(throws(thrower));
var mixed = [1, -2, thrower];
function mix() { var r = 0; for (var i = 0; i < 3000; i++) { try { r += Math.abs(mixed[i % 3]); } catch (e) { r += 10; } } return r; }
errs.push(mix());
// Through `call` and `apply`.
function viaCall(x) { var r = 0; for (var i = 0; i < 30000; i++) r += Math.abs.call(null, x) + Math.abs.apply(null, [x]); return r; }
[s, big, d, b, nums.join("/"), conv1.join("/"), calls, ex, errs.join(), count, Object.is(each(-0), 0), viaCall(-1), viaCall(1)].join();
