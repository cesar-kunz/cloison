// `Math.cbrt`, the hyperbolics, `expm1`, `log1p`, `log2` and `log10` are
// fdlibm's (and FreeBSD's, as V8 has them), not the platform's libm:
// exact cubes give their root back, and `atanh` doesn't cancel for
// negative arguments, which made it up to 2% off and not odd. The
// expected value is Node's (18; a recent V8 build differs from it in
// the last bit of every fdlibm function, `sin` and `exp` too).
// expect: 3,0.5,0.00390625,0.14370460224383486,-320.5672118781983,-18.714973875118524,18.714973875118524,-0.5493061443340548,0,0,1.1752011936438014,1.5430806348152437,0.7615941559557649,0.881373587019543,1.3169578969248166,1.718281828459045,0.6931471805599453,1.584962500721156,0.47712125471966244

var misses = 0, odd = 0;
for (var i = 1; i <= 100000; i++) if (Math.cbrt(i * i * i) !== i) misses++;
for (var i = 1; i < 100000; i++) if (Math.atanh(-i / 100000) !== -Math.atanh(i / 100000)) odd++;
[
  Math.cbrt(27), Math.cbrt(0.125), Math.cbrt(2 ** -24), Math.log10(1.392209529876709), Math.sinh(-6.4632415771484375),
  Math.atanh(-0.9999999999999999), Math.atanh(0.9999999999999999), Math.atanh(-0.5), misses, odd,
  Math.sinh(1), Math.cosh(1), Math.tanh(1), Math.asinh(1), Math.acosh(2), Math.expm1(1), Math.log1p(1), Math.log2(3), Math.log10(3),
].join();
