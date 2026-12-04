// `new.target` read in compiled code: the function for `new` (called
// directly, inlined, or through the runtime), `undefined` for a call,
// the target `Reflect.construct` passes; a `new` at a site that went
// through the runtime leaves no target for the next call reading it.
// expect: 9000,0,3000,3000,0,3000,3000

function F(k) { this.k = k; this.is = new.target === F; }
function G() { return new.target; }
function H(n) { if (n < 0) return new.target; var s = 0; for (var i = 0; i < n; i++) s = (s + i) | 0; return s; }
function K() { this.t = new.target; }
function Other() { this.o = 1; }
function J() { return new.target === undefined; }

function run() {
  var nF = 0, nG = 0, nH = 0, nR = 0, nK = 0, nJ = 0, nO = 0;
  for (var i = 0; i < 3000; i++) {
    var f = new F(i); if (f.is && f.k === i) nF++;
    if (F.call({}, i) === undefined) nF++;
    var o = {}; F.call(o, i); if (!o.is) nF++;
    if (new G() instanceof G) nF++;
    if (G() !== undefined) nG++;
    if (H(-1) === undefined) nH++;
    if (new H(-1) instanceof H) nH++;
    if (Reflect.construct(K, [], F).t === F) nR++;
    // A site seeing another constructor goes through the runtime; the
    // call after it reads no target left behind.
    var C = i % 100 === 99 ? Other : K;
    var x = new C(); if (C === K ? x.t !== K : x.o !== 1) nK++;
    if (J()) nJ++;
    if (new.target === undefined) nO++;
  }
  return [nF, nG, nH, nR, nK, nJ, nO].join();
}
run();
run();
