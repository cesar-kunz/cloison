// A compiled function whose versions are dropped while it runs (an exit
// widening clears them, and calls lower it anew) runs on: its `instanceof`
// cache, keyed by receivers' shapes, is still compared with. A receiver's
// shape that dies there must not be freed while that code runs: a plain
// object made next, whose shape took the freed one's place, passed for an
// instance of `C`. `make` and `run` hold `eval` to stay interpreted,
// so that no compiled call site keeps `A`'s versions.
// stress slow: 80,000 shapes made, a collection at every safepoint
// expect: 0
function C() {}
let bad = 0;
const GC = $262.gc;
// An int32 overflow exits and drops `A`'s versions; calls past the cooling
// window lower it again, its new snapshot replacing the one running.
function drop(k2) {
  eval("");
  if (k2 === 1) return;
  A(2, k2, 1, 0, false, Math.abs);
  for (let m = 0; m < 2000; m++) A(2, 1, 1, 0, false, Math.abs);
}
// Shapes enough that the dead ones are freed.
function churn(i, heavy) {
  if (!heavy) return;
  eval("");
  for (let m = 0; m < 20000; m++) {
    const t = {};
    t["c" + i + "_" + m] = 1;
  }
}
const WP = {};
const keepW = Object.create(WP);
Object.defineProperty(keepW, "w", { value: 1 });
// An instance of `C` of a new shape (the last made), or an object of a
// shape that stays: the same calls, the stack slots that held the first
// overwritten.
function mk(i, c) {
  const x = Object.create(c ? C.prototype : WP);
  Object.defineProperty(x, c ? "x" + i : "w", { value: 1 });
  return x;
}
// A plain object of a new shape: the first made after the collections.
function mky(i) {
  const y = {};
  Object.defineProperty(y, "y" + i, { value: 1 });
  return y;
}
function make(j, i) {
  eval("");
  return j < 2 ? mk(i, j === 0) : mky(i);
}
function A(n, k, k2, depth, heavy, f) {
  let r = 0;
  for (let i = 0; i < n; i++) {
    r += k * 2;
    if (depth > 0 && i === 0) drop(k2);
    churn(i, heavy);
    for (let j = 0; j < 3; j++) {
      if (j === 2) {
        f();
        f();
      }
      let v = make(j, i);
      if ((v instanceof C) !== (j === 0)) bad++;
      v = null;
    }
  }
  return r;
}
const NATS = [Math.abs, Math.sign, Math.floor, Math.ceil, Math.round, Math.trunc];
function run(rounds) {
  eval("");
  for (let i = 0; i < 3000; i++) A(20, 1, 1, 1, false, NATS[i % 6]);
  A(rounds, 1, 0x40000000, 1, true, GC);
}
run(4);
bad;
