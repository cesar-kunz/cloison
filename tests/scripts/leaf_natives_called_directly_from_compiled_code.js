// Math's leaf natives of one argument called from compiled code: each on
// int32s, doubles (halves, -0, NaN, the infinities, past 2**31), then on
// values to convert (a string, an object's `valueOf`, undefined, null, a
// boolean), each conversion once; Math.random's results in range; a
// function replaced at a site that called a leaf native, and one deleted.
// Expected value from V8.
// expect: floor:0,1,-1,7,-7,0,-1,1,2,-3,-0,NaN,Infinity,-Infinity,2147483648,-2147483650,0,1e+300,3,2,NaN,0,1,NaN ceil:0,1,-1,7,-7,1,-0,2,3,-2,-0,NaN,Infinity,-Infinity,2147483649,-2147483649,1,1e+300,4,3,NaN,0,1,NaN round:0,1,-1,7,-7,1,-0,2,3,-2,-0,NaN,Infinity,-Infinity,2147483649,-2147483649,0,1e+300,4,3,NaN,0,1,NaN trunc:0,1,-1,7,-7,0,-0,1,2,-2,-0,NaN,Infinity,-Infinity,2147483648,-2147483649,0,1e+300,3,2,NaN,0,1,NaN sign:0,1,-1,1,-1,1,-1,1,1,-1,-0,NaN,1,-1,1,-1,1,1,1,1,NaN,0,1,NaN fround:0,1,-1,7,-7,0.5,-0.5,1.5,2.5,-2.5,-0,NaN,Infinity,-Infinity,2147483648,-2147483648,0.10000000149011612,Infinity,3.5,2.5,NaN,0,1,NaN clz32:32,31,0,29,0,32,32,31,30,0,32,32,32,32,0,1,32,32,30,30,32,32,31,32 atan:0,0.7853981633974483,-0.7853981633974483,1.4288992721907328,-1.4288992721907328,0.4636476090008061,-0.4636476090008061,0.982793723247329,1.1902899496825317,-1.1902899496825317,-0,NaN,1.5707963267948966,-1.5707963267948966,1.5707963263292353,-1.5707963263292353,0.09966865249116204,1.5707963267948966,1.2924966677897853,1.1902899496825317,NaN,0,0.7853981633974483,NaN log:-Infinity,0,NaN,1.9459101490553132,NaN,-0.6931471805599453,NaN,0.4054651081081644,0.9162907318741551,NaN,-Infinity,NaN,Infinity,NaN,21.487562597591136,NaN,-2.3025850929940455,690.7755278982137,1.252762968495368,0.9162907318741551,NaN,-Infinity,0,NaN exp:1,2.718281828459045,0.36787944117144233,1096.6331584284585,0.0009118819655545162,1.6487212707001282,0.6065306597126334,4.4816890703380645,12.182493960703473,0.0820849986238988,1,NaN,Infinity,0,Infinity,0,1.1051709180756477,Infinity,33.11545195869231,12.182493960703473,NaN,1,2.718281828459045,NaN 30 1000 TypeError 11115 -2
function S(v) { return Object.is(v, -0) ? "-0" : String(v); }
var calls = 0;
var obj = { valueOf() { calls++; return 2.5; } };
// (Those whose results the engines agree on here: the others are
// approximations, whose last bits differ between engines.)
var names = ["floor", "ceil", "round", "trunc", "sign", "fround", "clz32", "atan", "log", "exp"];
var nums = [0, 1, -1, 7, -7, 0.5, -0.5, 1.5, 2.5, -2.5, -0, NaN, Infinity, -Infinity, 2147483648.5, -2147483649.5, 0.1, 1e300];
var others = ["3.5", obj, undefined, null, true, "x"];
var vals = nums.concat(others);
var out = [];
for (var k = 0; k < names.length; k++) {
  var f = new Function("vs", "n", "S", "var o = []; for (var j = 0; j < n; j++) o.push(S(Math." + names[k] + "(vs[j]))); return o.join(',');");
  var a, b;
  for (var r = 0; r < 80; r++) a = f(vals, nums.length, S);
  for (var r = 0; r < 3; r++) b = f(vals, vals.length, S);
  out.push(names[k] + ":" + (a === b.slice(0, a.length) ? "" : a + "|") + b);
}
out.push(calls);
function rnd(n) { var ok = 0; for (var i = 0; i < n; i++) { var x = Math.random(); if (x >= 0 && x < 1) ok++; } return ok; }
var ok = 0;
for (var r = 0; r < 50; r++) ok += rnd(20);
out.push(ok);
// The callee replaced, then deleted, under a compiled site.
function fl(x) { return Math.floor(x); }
var s = 0;
for (var i = 0; i < 300; i++) s += fl(i / 4);
var saved = Math.floor;
Math.floor = function (x) { return x * 10; };
s += fl(1.5);
delete Math.floor;
try { fl(1.5); } catch (e) { out.push(e.constructor.name); }
Math.floor = saved;
out.push(s, fl(-1.5));
out.join(" ");
