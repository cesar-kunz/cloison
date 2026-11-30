// An async disposal's run (the resources left, the error so far, what
// it awaits next) is only the stepping frame's: disposers that collect,
// throw (suppressing the errors before) and return fresh promises leave
// it whole, in an `await using` statement list's end and in
// `disposeAsync`. (The disposals run in the jobs after the script's
// value is taken: a run freed shows as a crash, or the heap check
// failing.)
// expect: ran
function churn() { $262.gc(); var junk = []; for (var i = 0; i < 2000; i++) junk.push({ i }); return junk.length; }
var log = [];
function res(n, kind) {
  var o = { n, pad: [] };
  for (var i = 0; i < 20; i++) o.pad.push({ i });
  if (kind === "async") o[Symbol.asyncDispose] = function () { churn(); log.push(this.n); return Promise.resolve(this.n); };
  else if (kind === "throw") o[Symbol.dispose] = function () { churn(); log.push(this.n); throw new Error(this.n); };
  else o[Symbol.dispose] = function () { churn(); log.push(this.n); };
  return o;
}
async function block(k) {
  await using a = res("a" + k, "throw");
  using b = res("b" + k);
  await using c = null;
  await using d = res("d" + k, "async");
  await using e = res("e" + k, "throw");
  throw new Error("body" + k);
}
function depth(e) { return e instanceof SuppressedError ? 1 + depth(e.suppressed) : 0; }
(async function () {
  for (var k = 0; k < 3; k++) {
    try { await block(k); } catch (e) { log.push(depth(e)); }
    var s = new AsyncDisposableStack();
    s.use(res("s" + k, "throw"));
    s.defer(() => { churn(); });
    s.use(res("t" + k, "async"));
    try { await s.disposeAsync(); } catch (e) { log.push(e.message); }
  }
  if (log.join() !== "e0,d0,b0,a0,2,t0,s0,s0,e1,d1,b1,a1,2,t1,s1,s1,e2,d2,b2,a2,2,t2,s2,s2") throw new Error(log.join());
})();
"ran";
