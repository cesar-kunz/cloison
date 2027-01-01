// The global's stores are cached and compiled while it is no prototype; an
// object made from it then must still see each later one.
// expect: 5,6,7
var x = 1;
function store(v) { for (let i = 0; i < 20000; i++) x = v; }
store(2); store(3); store(1);
const o = Object.create(globalThis);
function read() { let t = 0; for (let i = 0; i < 20000; i++) t += o.x; return t / 20000; }
read(); read(); read();
const results = [];
for (const v of [5, 6, 7]) { store(v); results.push(read()); }
results.join();
