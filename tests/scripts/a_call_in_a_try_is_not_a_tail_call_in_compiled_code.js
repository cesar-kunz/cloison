// A self call returned from inside a `try` is not in tail position: an
// exception in the callee goes to this frame's handler. Compiled code
// made it a jump to the function's start, reusing the frame: a deep
// recursion catching the stack overflow ran on in constant space without
// end (here up to the bound, which no stack reaches), and an exception
// thrown at the bottom skipped every handler. Also through a method, with
// more arguments, and recursing again from the `catch`.
// expect: ok,ok,ok,ok,0
function rec(n) { if (n > 1e6) return -1; try { return rec(n + 1) } catch (e) { return n } }
function args(n, a, b) { if (n > 1e6) return -1; try { return args(n + 1, a, b) } catch (e) { return n + a + b } }
var o = { rec(n) { if (n > 1e6) return -1; try { return o.rec(n + 1) } catch (e) { return n } } };
var again = 0;
function retry(n) {
  if (n > 1e6) return -1;
  try { return retry(n + 1) } catch (e) { if (again++ < 20) return retry(n + 1); return n }
}
function small(n, lim) { if (n > lim) throw lim; try { return small(n + 1, lim) } catch (e) { return n } }
var wrong = 0;
for (var k = 0; k < 300; k++) if (small(0, k) !== k) wrong++;
var deep = [rec(0), args(0, 1, 2), o.rec(0), retry(0)].map(function (d) { return d > 100 ? "ok" : d });
deep.concat([wrong]).join();
