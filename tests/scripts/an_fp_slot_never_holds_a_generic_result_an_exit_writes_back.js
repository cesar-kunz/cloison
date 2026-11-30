// `x` is pinned double (an int32 after `x = … - 5`, a double after
// `x * 1.5`), which makes `x % 3` generic in the pinned types though it
// was an int32 one before. `t`, a double before the loop, is read after
// that only by the `catch`: its FP slot, chosen from the first types,
// took the generic result as an int32 and wrote `-0` back as `0` when
// `q.foo` threw.
// expect: -0 -0 -0 -0 -0 -0 -0 -0 -0 -0

function g(q, p) {
  var x = 0, t = 1.5, y = q ? 2 : 3, n = 0;
  y = y * t;
  try {
    for (var i = 0; i < 3; i++) {
      if (x > 100) n++;
      x = (i | 0) - 5;
      if (p) n++;
      t = x % 3;
      x = x * 1.5;
      y = y + x;
    }
    q.foo;
  } catch (e) { return t; }
  return y + n;
}
var out = [];
for (var k = 0; k < 2000; k++) {
  var r = g(k < 1990 ? {} : undefined, k & 1);
  if (k >= 1990) out.push(Object.is(r, -0) ? "-0" : r);
}
out.join(" ");
