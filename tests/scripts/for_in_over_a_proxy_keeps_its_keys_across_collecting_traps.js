// `for … in` over a proxy yields the keys its `ownKeys` trap listed
// (ECMA-262 14.7.5.9 EnumerateObjectProperties, 14.7.5.10.2.1), though
// its `getOwnPropertyDescriptor` trap collects twice for each: their
// names, interned from strings dead by then, were held by nothing, as the
// `ForInKeys` opcode isn't a native. Their ids reused by names the trap
// made, the loop yielded those instead; freed, reading one panicked
// ("the name of an atom freed").
// expect: a b | k0 k1

function keys(names, trap) {
  let p = new Proxy({}, {
    ownKeys() { return names.map(n => n + ":" + Math.random()); },
    getOwnPropertyDescriptor() {
      $262.gc(); $262.gc();
      trap();
      return { value: 1, enumerable: true, configurable: true };
    }
  });
  let out = [];
  for (let k in p) out.push(k.split(":")[0]);
  return out.join(" ");
}
let made = 0;
keys(["a", "b"], () => { let o = {}; for (let i = 0; i < 8; i++) o["SURPRISE" + made++] = 1; }) + " | " +
  keys(["k0", "k1"], () => {})
