// Compiling a function compiles the direct callees it binds, theirs in
// turn: a chain of distinct hot functions, each calling the next, nested
// a compile a function and overflowed the native stack, aborting, at
// tiers 1 and 2. Past the compiled calls' native stack, a callee now
// waits to be bound, as one being compiled does.
// expect: 79800

var N = 5000;
var src = "";
for (var i = 0; i < N; i++) {
  src += "function f" + i + "(x) { return " + (i + 1 < N ? "f" + (i + 1) + "(x) + 1" : "x") + "; }\n";
}
src += "var s = 0; for (var k = 0; k < 400; k++) s += f0(k) - N + 1; s;";
(0, eval)(src);
