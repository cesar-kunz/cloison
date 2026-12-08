// `for … in` over a proxy yields the keys its `ownKeys` trap listed,
// though its `getOwnPropertyDescriptor` trap allocates enough for the
// collector to mark the heap twice: the keys' names, interned from
// strings dead by then, were held by nothing, as the `ForInKeys` opcode
// isn't a native, and reading one freed panicked ("the name of an atom
// freed").
// stress slow: allocates to collect, a collection at each safepoint
// expect: k0 k1

let keep = [];
let p = new Proxy({}, {
  ownKeys() { return ["k0:" + Math.random(), "k1:" + Math.random()]; },
  getOwnPropertyDescriptor() {
    for (let i = 0; i < 2e6; i++) keep[i % 20000] = [i, { s: "x" + i }];
    return { value: 1, enumerable: true, configurable: true };
  }
});
let out = [];
for (let k in p) out.push(k.split(":")[0]);
out.join(" ")
