// A for-of, a spread or a destructuring over a generator whose `next` is
// the builtin resumes it with no iterator result made: what code can see
// stays as the spec's. Its `return` and `throw`, its `finally` on a
// `break`, a done generator, one resumed while it runs, a `yield*`'s
// inner results yielded as they are (their `done` and `value` read by
// the loop, getters included), a `next` replaced on the prototype or on
// the generator; warmed past the compiler's thresholds.
// expect: ok

function check(got, want, what) {
  if (got !== want) throw new Error(what + ": got " + got + ", want " + want);
}
function* count(n) {
  for (let i = 0; i < n; i++) yield i;
  return "end";
}
function* guarded(log) {
  try {
    yield 1;
    yield 2;
    yield 3;
  } finally {
    log.push("finally");
  }
}
function* reentrant() {
  let g = yield 1;
  try {
    for (const x of g) yield x;
  } catch (e) {
    yield e instanceof TypeError ? "running" : "other";
  }
}
function* delegating(log) {
  const inner = {
    [Symbol.iterator]() { return this; },
    k: 0,
    next() {
      const k = this.k++;
      return {
        get done() { log.push("done" + k); return k >= 2; },
        get value() { log.push("value" + k); return k * 10; },
      };
    },
  };
  yield* inner;
}
function* throwing() {
  yield 1;
  throw new RangeError("inside");
}

function sum(n) {
  let s = 0;
  for (const x of count(n)) s += x;
  return s;
}
function round(r) {
  check(sum(10), 45, "sum");
  check([...count(4)].join(), "0,1,2,3", "spread");
  const [a, , b, ...rest] = count(6);
  check(a + "," + b + "," + rest.join(), "0,2,3,4,5", "destructuring");
  check(Array.from(count(3)).join(), "0,1,2", "Array.from");

  // `break` closes the generator: its `finally` runs, it's done.
  const log = [];
  const g = guarded(log);
  for (const x of g) if (x === 2) break;
  check(log.join(), "finally", "finally on break");
  check(JSON.stringify(g.next()), '{"done":true}', "closed");
  // A done generator steps to nothing.
  const d = count(1);
  for (const x of d) check(x, 0, "one");
  let n = 0;
  for (const x of d) n++;
  check(n, 0, "done generator");
  check(JSON.stringify(d.next()), '{"done":true}', "done next");
  // `return` and `throw` of a generator stepped by a loop.
  const c = count(5);
  for (const x of c) if (x === 1) check(JSON.stringify(c.return(7)), '{"value":7,"done":true}', "return");
  const t = count(5);
  let caught = null;
  try {
    for (const x of t) if (x === 1) t.throw(new SyntaxError("thrown"));
  } catch (e) {
    caught = e.constructor.name;
  }
  check(caught, "SyntaxError", "throw");
  // An exception inside the generator, through the loop.
  caught = null;
  try {
    for (const x of throwing()) {}
  } catch (e) {
    caught = e.message;
  }
  check(caught, "inside", "thrown inside");
  // A generator stepped while it runs: a TypeError, its own.
  const re = reentrant();
  re.next();
  check(re.next(re).value, "running", "re-entrancy");
  // `yield*`'s inner results as they are: their getters, in order.
  const dl = [];
  const got = [];
  for (const x of delegating(dl)) got.push(x);
  check(got.join(), "0,10", "yield* values");
  // (`yield*` reads `done`, the loop `done` and `value`; the last
  // `value` is `yield*`'s.)
  check(dl.join(), "done0,done0,value0,done1,done1,value1,done2,value2", "yield* reads");
}

for (let r = 0; r < 300; r++) round(r);

// `next` replaced: called, its results read.
const proto = Object.getPrototypeOf(count).prototype;
const builtinNext = proto.next;
let calls = 0;
proto.next = function () { calls++; return builtinNext.call(this); };
check(sum(4), 6, "patched sum");
check(calls, 5, "patched calls");
proto.next = builtinNext;
check(sum(4), 6, "restored");
check(calls, 5, "restored calls");
// An own `next` on the generator, read once at the loop's start.
const own = count(3);
own.next = function () { return { done: this.k === undefined ? (this.k = 0, false) : true, value: "own" }; };
const owned = [];
for (const x of own) owned.push(x);
check(owned.join(), "own", "own next");
// Another realm's generator: its own `next`, stepped as any.
const other = $262.createRealm().global;
const og = other.eval("(function* () { yield 1; yield 2; })");
let os = 0;
for (let i = 0; i < 200; i++) for (const x of og()) os += x;
check(os, 600, "other realm");
"ok"
