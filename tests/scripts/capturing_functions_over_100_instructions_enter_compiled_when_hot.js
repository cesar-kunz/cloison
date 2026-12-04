// A function of more than 100 instructions whose registers its closures
// capture (as TypeScript's checkers): its calls enter compiled code once
// it is hot, from the interpreter and from compiled callers. Its closures
// read and write those registers in the middle of a call, one escapes
// and runs after the call returned, one throws out of a `try` around the
// call, and a register captured is a parameter.
// expect: 517404:1219:-1599:6400:8/4/4

var kept = [];
function check(node, depth, mode) {
  var count = 0, total = 0, seen = "";
  var add = function (v) { count++; total += v; return total; };
  var bump = function () { depth = depth + 1; return depth; };
  var label = function (s) { seen = seen + s; return seen.length; };
  var a = node.a, b = node.b, c = node.c;
  if (a > 0) add(a); else add(-a);
  if (b > 0) add(b * 2); else add(b);
  if (c !== undefined) add(c.length);
  if (mode === 1) {
    bump();
    if (depth > 3) add(depth);
    label("x");
  } else if (mode === 2) {
    label("yy");
    add(seen.length);
    bump(); bump();
  } else if (mode === 3) {
    kept.push(function () { return count * 100 + depth; });
    if (kept.length > 8) kept.shift();
  } else if (mode === 4) {
    var boom = function () { if (total > 10) throw new RangeError("t" + total); return total; };
    boom();
  }
  var x = 0, y = 1, z = 2;
  x = a + b; y = x * 2 + depth; z = y - count;
  if (z > 100) { z = z % 97; } else { z = z + 3; }
  x = x + z; y = y + x; z = z + y;
  if (x & 1) { y = y + 1; } else { y = y - 1; }
  x = x + y + z + total + depth;
  if (node.d) { x = x + node.d.length; label(node.d); }
  if (count > 2) { x = x - count; } else { x = x + count; }
  if (seen.length > 1) { x = x + seen.length; }
  y = add(1) + bump() + label("z");
  return x + y + total + depth + count;
}

function drive(n) {
  var t = 0, thrown = 0, last = 0;
  for (var i = 0; i < n; i++) {
    var node = { a: i % 7 - 3, b: i % 5, c: i % 3 ? "abc" : undefined, d: i % 11 ? null : "dd" };
    try {
      t += check(node, i % 4, i % 5);
    } catch (e) {
      thrown++;
      last = e instanceof RangeError ? -1 : -2;
    }
  }
  return [t, thrown, last];
}

// Called from the interpreter's loop (tiering up at its back edges, then
// calling it directly) and from a loop-free caller the interpreter runs.
function once(i) { return check({ a: i, b: -i, c: "q", d: null }, 1, 0); }
var r = drive(8000);
var s = 0;
for (var i = 0; i < 6400; i++) s += once(i % 3) > 0 ? 1 : 0;
var k = kept.map(function (f) { return f(); });
r[0] + ":" + r[1] + ":" + (r[2] * 1599) + ":" + s + ":" + k.length + "/" + (k[0] % 100) + "/" + Math.floor(k[0] / 100);
