// Error messages name a symbol-keyed property as Symbol(description), as
// V8 does, not by the internal name of the symbol's atom, which starts
// with a mark character (U+FDD0).
// expect: Cannot redefine property: Symbol(Symbol.hasInstance)|Cannot redefine property: Symbol(desc)|Cannot redefine property: Symbol()|Cannot assign to read only property 'Symbol(desc)' of object|Cannot assign to property 'Symbol(Symbol.match)' of object|true

function m(f) {
  try {
    f();
    return "none";
  } catch (e) {
    return e.message;
  }
}
var s = Symbol("desc"), anon = Symbol(), o = {};
Object.defineProperty(o, s, { value: 1 });
Object.defineProperty(o, anon, { value: 1 });
var out = [
  m(() => Object.defineProperty(Function.prototype, Symbol.hasInstance, { value: 1 })),
  m(() => Object.defineProperty(o, s, { value: 2 })),
  m(() => Object.defineProperties(o, { [anon]: { value: 2 } })),
  m(() => Object.assign(Object.freeze({ [s]: 1 }), { [s]: 2 })),
  m(() => Object.assign(new Proxy({}, { set() { return false; } }), { [Symbol.match]: 2 })),
];
out.push(out.every((t) => !t.includes("﷐")));
out.join("|");
