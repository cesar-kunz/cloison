// A generator's or an async function's variables no nested function
// names live in registers, kept across each `yield` and `await`; those a
// closure names stay shared with it (each loop iteration's binding its
// own), and a sloppy generator's `arguments` still aliases its
// parameters, as a nested direct `eval` sees them all. (Async
// functions: `cli.rs`, which sees what their jobs print.)
// expect: ok

function check(got, want, what) {
  if (got !== want) throw new Error(what + ": got " + got + ", want " + want);
}
function* plain(a, b) {
  let s = 0;
  var v = a;
  for (let i = 0; i < b; i++) {
    const x = yield s;
    s += i + (x | 0);
    v++;
  }
  return s + v;
}
function* shared(n) {
  let count = 0;
  const bump = () => ++count;
  const fs = [];
  for (let i = 0; i < n; i++) {
    fs.push(() => i);
    yield bump();
  }
  yield count;
  yield fs.map((f) => f()).join();
}
function* sloppyArguments(a) {
  arguments[0] = "changed";
  yield a;
  a = "again";
  yield arguments[0];
}
function* withEval(a) {
  let b = a * 2;
  yield (() => eval("a + b"))();
  b = 100;
  yield (() => eval("b"))();
}
function* withThis() {
  const f = () => this.k;
  yield f();
  this.k = 2;
  yield f();
}
function* defaults(a, f = () => a) {
  a = 5;
  yield f();
}
function* apart(a, f = () => a) {
  var a = 5;
  yield f();
}
function* guarded(log) {
  let state = "start";
  try {
    state = "first";
    yield state;
    state = "second";
    yield state;
  } finally {
    log.push(state);
  }
}
let many = "function* many() {";
for (let i = 0; i < 200; i++) many += `let v${i} = ${i};`;
many += "yield v0 + v199; v0 = 7; yield v0 + v150; }";
const manyVars = (0, eval)("(" + many + ")");

function round() {
  const p = plain(10, 4);
  const got = [];
  for (let r = p.next(), x = 1; !r.done; r = p.next(x++)) got.push(r.value);
  check(got.join(), "0,1,4,9", "plain");
  check(p.next().value, undefined, "plain done");
  check([...shared(3)].join(";"), "1;2;3;3;0,1,2", "shared");
  check([...sloppyArguments("a")].join(), "changed,again", "arguments");
  check([...withEval(3)].join(), "9,100", "eval");
  check([...withThis.call({ k: 1 })].join(), "1,2", "this");
  check(defaults(1).next().value, 5, "defaults");
  check(apart(1).next().value, 1, "apart");
  const log = [];
  for (const x of guarded(log)) if (x === "first") break;
  check(log.join(), "first", "finally");
  check([...manyVars()].join(), "199,157", "many");
}
for (let r = 0; r < 300; r++) round();

"ok"
