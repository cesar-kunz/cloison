// `k in p` and `delete p[k]` on a proxy, the key one the code made (an
// object's `toString`, its string dead once interned): user code
// collects twice, then gives the target new non-configurable properties,
// before the trap's result is checked against the target's property of
// that key (ECMA-262 10.5.7 [[HasProperty]] step 9, 10.5.10 [[Delete]]
// step 10). The key's atom was held by nothing, as these opcodes aren't
// natives: freed, it was given to one of the new names, and the check
// found that non-configurable property and threw. The code collecting is
// the trap, the handler's getter of the trap, the handler's own `get`
// trap (a proxy for a handler), or the getter of a proxy's handler that
// a proxy without the trap forwards to.
// expect: trap: true true | getter: true true | proxy handler: true true | forwarded: true true

function key() { return { toString() { return "q" + Math.random(); } }; }
let made = 0;
function surprise(t) {
  $262.gc(); $262.gc();
  for (let i = 0; i < 8; i++) Object.defineProperty(t, "SURPRISE" + made++, { value: 0 });
}
let traps = { has: () => false, deleteProperty: () => true };
let ways = {
  trap: t => new Proxy(t, {
    has() { surprise(t); return false; },
    deleteProperty() { surprise(t); return true; },
  }),
  getter: t => {
    let h = {};
    for (let name in traps) Object.defineProperty(h, name, { get() { surprise(t); return traps[name]; } });
    return new Proxy(t, h);
  },
  "proxy handler": t => new Proxy(t, new Proxy({}, { get(_, name) { surprise(t); return traps[name]; } })),
  forwarded: t => new Proxy(ways.getter(t), {}),
};
let out = [];
for (let way in ways) {
  let r = [];
  for (let op of [p => !(key() in p), p => delete p[key()]]) {
    try { r.push(op(ways[way]({}))); } catch (e) { r.push(e.constructor.name); }
  }
  out.push(way + ": " + r.join(" "));
}
out.join(" | ")
