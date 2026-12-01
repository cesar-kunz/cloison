// As instanceof_in_dropped_running_code_sees_new_shapes.js, a compiled
// function's versions dropped while it runs, here by a prototype's change
// in a call from its loop: an array prototype going far moves the
// prototype epoch but not the code epoch, so the running code goes on past
// the call while the next entry lowers the function anew (`refresh`), its
// versions cleared. Its `instanceof` cache, keyed by receivers' shapes, is
// still compared with: a dead receiver's shape freed under it, a plain
// object of the next shape made passed for an instance of `C`.
// (In a function: compiled global loads would exit at the epoch's move.)
// stress slow: 80,000 shapes made, a collection at every safepoint
// expect: 0
function main() {
  function C() {}
  const PP = [1, 2, 3];
  Object.create(PP);
  let bad = 0;
  const GC = $262.gc;
  // The prototype goes far, once; calls past the cooling window lower `A`
  // again, its new snapshot replacing the one running.
  function bump(k2) {
    eval("");
    if (k2 === 1) return;
    PP[5000000] = 1;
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
  // shape that stays.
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
      if (depth > 0 && i === 0) bump(k2);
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
  eval("");
  for (let i = 0; i < 3000; i++) A(20, 1, 1, 1, false, NATS[i % 6]);
  A(4, 1, 2, 1, true, GC);
  return bad;
}
main();
