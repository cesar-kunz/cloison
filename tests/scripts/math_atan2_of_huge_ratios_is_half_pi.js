// Math.atan2(y, x) with |y/x| past 2^60 is +-pi/2 by y's sign, whatever
// x's: fdlibm's e_atan2.c (V8's, FreeBSD's) drops x's sign there
// (`m &= 1`), which cloison's port missed, giving pi - (pi/2 - pi_lo)
// for a negative x, a bit off Math.PI / 2. The bits, as V8 and sm
// give them (jsc and qjs, through their C library, differ on some at
// 2^60 and below, which take the general path).
// expect: 3ff921fb54442d18 bff921fb54442d18 3ff921fb54442d18 bff921fb54442d18 3ff921fb54442d18 bff921fb54442d18 3ff921fb54442d18 3ff921fb54442d18 3ff921fb54442d19 400921fb54442d18

var f = new Float64Array(1), b = new BigUint64Array(f.buffer);
function bits(v) { f[0] = v; return b[0].toString(16); }
var cases = [[1e20, -2], [-1e20, -2], [1e20, 2], [-1e20, 2], [2 ** 62, -1], [-(2 ** 62), -1e-300],
  [1e300, -1e-300], [2 ** 61, -1], [2 ** 60, -1], [1e-20, -2]];
var out;
// Interpreted, then hot.
for (var r = 0; r < 2000; r++) out = cases.map(([y, x]) => bits(Math.atan2(y, x)));
out.join(" ");
