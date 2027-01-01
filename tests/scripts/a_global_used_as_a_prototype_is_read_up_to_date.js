// Compiled code may hold the value of a property found on a prototype, the
// global object's too where an object is made from it: each store to the
// global must drop that code, so none of them may be cached.
// expect: 5,6,7,5,6,7,5,6,7
function loop(f, n) {
  let t = 0;
  for (let i = 0; i < n; i++) t = f();
  return t;
}
const results = [];

// Stored only ever what it held, then changed.
var kept = 1;
const a = Object.create(globalThis);
function storeKept(v) { for (let i = 0; i < 300; i++) kept = v; }
function readKept() { let t = 0; for (let i = 0; i < 20000; i++) t += a.kept; return t / 20000; }
storeKept(1); storeKept(1);
loop(readKept, 3);
for (const v of [5, 6, 7]) { storeKept(v); results.push(readKept()); }

// Changed before the reads were compiled.
var changed = 1;
function storeChanged(v) { for (let i = 0; i < 300; i++) changed = v; }
function readChanged() { let t = 0; for (let i = 0; i < 20000; i++) t += a.changed; return t / 20000; }
storeChanged(2); storeChanged(1);
loop(readChanged, 3);
for (const v of [5, 6, 7]) { storeChanged(v); results.push(readChanged()); }

// Through the lookup itself, and two objects up.
const b = Object.create(a);
var far = 1;
function storeFar(v) { for (let i = 0; i < 300; i++) globalThis.far = v; }
function readFar() { let t = 0; for (let i = 0; i < 20000; i++) t += b.far; return t / 20000; }
storeFar(2); storeFar(1);
loop(readFar, 3);
for (const v of [5, 6, 7]) { storeFar(v); results.push(readFar()); }

results.join();
