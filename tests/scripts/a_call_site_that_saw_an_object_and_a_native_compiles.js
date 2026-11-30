// A call site whose cache saw an arrow function, then a plain object (the
// call threw), then another arrow: tier 2, choosing what to inline, read
// the code of each callee the cache recorded, and a plain object has none
// (a panic, "no code word in a Plain").
// expect: done

function run(g, resume) {
  const it = g();
  try {
    for (let i = 0; i < 3; i++) {
      const r = i === 0 ? it.next() : i === 1 ? resume(it) : it.next();
    }
  } catch (e) { }
}
try {
  [
    run(function* () { try { yield 1; } catch (e) { yield* undefined; } }, (it) => it.throw(1)),
    run(function* () { try { yield 1; } finally { yield* undefined; } return 9; }, {}),
    run(function* () { try { yield 1; } finally { yield* undefined; } return 9; }, (it) => Math.max),
  ];
} catch (e) { }
"done";
