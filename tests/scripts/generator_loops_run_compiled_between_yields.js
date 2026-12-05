// A generator's or an async function's loops tier up as any function's:
// the frame a resume builds enters compiled code at a hot loop, which
// leaves at a `yield` or an `await` for the interpreter to suspend it.
// What it leaves with holds: values yielded from inside and after the
// loops, a `return` from inside one, an exception thrown in compiled
// code and caught by the generator's own `catch`, its `finally` run on
// `return()` and on `throw()`, a done generator, and variables a closure
// shares with it, read and written in the loop. (Each loop past the
// 1,000 back edges a frame tiers up at, a few rounds: the evacuation
// stress runs it interpreted, collecting at every safepoint.)
// expect: ok

function check(got, want, what) {
  if (got !== want) throw new Error(what + ": got " + got + ", want " + want);
}
function* rows(buf, n, w) {
  for (let r = 0; r < n; r++) {
    let s = 0;
    for (let c = 0; c < w; c++) s = (s + buf[r * w + c]) | 0;
    yield s;
  }
  let t = 0;
  for (let i = 0; i < n * w; i++) t ^= buf[i];
  return t;
}
function* early(limit) {
  let x = 0;
  for (let i = 0; i < 100000; i++) {
    x += i & 7;
    if (i === limit) return x;
  }
  yield -1;
}
function* catching(o, n) {
  let s = 0;
  try {
    for (let i = 0; i < n; i++) s += o.items[i].v;
  } catch (e) {
    yield "caught " + (e instanceof TypeError) + " " + s;
  }
  yield s;
}
function* cleanup(log) {
  let k = 0;
  try {
    for (;;) {
      for (let i = 0; i < 1500; i++) k = (k + i) | 0;
      yield k;
    }
  } finally {
    log.push("finally " + k);
  }
}
function* sharing() {
  let acc = 0;
  const peek = () => acc;
  for (let r = 0; r < 4; r++) {
    for (let i = 0; i < 1200; i++) acc += i & 1;
    yield peek();
  }
}

const buf = new Uint8Array(4 * 1500);
for (let i = 0; i < buf.length; i++) buf[i] = (i * 7) & 255;
let want = [];
let wantT = 0;
for (let r = 0; r < 4; r++) {
  let s = 0;
  for (let c = 0; c < 1500; c++) s += buf[r * 1500 + c];
  want.push(s);
}
for (let i = 0; i < buf.length; i++) wantT ^= buf[i];

for (let round = 0; round < 4; round++) {
  const g = rows(buf, 4, 1500);
  const got = [];
  let r;
  while (!(r = g.next()).done) got.push(r.value);
  check(got.join(), want.join(), "rows");
  check(r.value, wantT, "rows' return");
  check(g.next().done, true, "done");

  const e = early(1500 + round);
  const er = e.next();
  check(er.done, true, "early done");
  let x = 0;
  for (let i = 0; i <= 1500 + round; i++) x += i & 7;
  check(er.value, x, "early value");

  const items = [];
  for (let i = 0; i < 1500; i++) items.push({ v: 1 });
  items[1200 + round] = null;
  check([...catching({ items }, 1500)].join(), "caught true " + (1200 + round) + "," + (1200 + round), "catch");

  const log = [];
  const c = cleanup(log);
  c.next();
  c.next();
  check(JSON.stringify(c.return(9)), '{"value":9,"done":true}', "return()");
  check(log.length, 1, "finally on return()");
  const t = cleanup(log);
  t.next();
  let thrown = null;
  try {
    t.throw(new SyntaxError("in"));
  } catch (err) {
    thrown = err.message;
  }
  check(thrown, "in", "throw()");
  check(log.length, 2, "finally on throw()");

  check([...sharing()].join(), "600,1200,1800,2400", "shared");
}
"ok"
