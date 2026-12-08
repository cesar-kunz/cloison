// LengthOfArrayLike's ToLength throwing stops the operation at once
// (7.3.19's `?`, and CreateListFromArrayLike's, 7.3.18 step 3): no target
// called or constructed, no setter, getter, trap or `toJSON` run after
// it, and the error not lost to one that catches its own conversion's.
// The length's conversion used to be only parked, the operation going on
// with a length of 0.
// expect-json: "apply threw from length\nReflect.apply threw from length\nReflect.construct threw from length\npush threw RangeError\npop threw RangeError\nshift threw RangeError\nunshift threw RangeError\nsplice threw RangeError\nconcat threw RangeError\nJSON.stringify array: length threw, threw from length\nJSON.stringify array, swallowed: length threw, threw from length\nJSON.stringify ownKeys: length threw, threw from length\nObject.assign ownKeys: length threw, threw from length\nTypedArray.from: length threw, threw from length\nArray.from: length threw, threw from length\nArray.prototype.flat: length threw, threw from length\npush onto an array-like: length threw, threw from length, keys length\nJSON.parse reviver: length threw, threw from length, reviver keys 0"

var badLength = { length: { valueOf() { throw new RangeError("from length"); } } };
var log = [];
function f() { log.push("f called"); }
try { f.apply(null, badLength); } catch (e) { log.push("apply threw " + e.message); }
try { Reflect.apply(f, null, badLength); } catch (e) { log.push("Reflect.apply threw " + e.message); }
try { Reflect.construct(f, badLength); } catch (e) { log.push("Reflect.construct threw " + e.message); }
var o = { get length() { return badLength.length; }, set length(v) { log.push("length set"); } };
for (var m of ["push", "pop", "shift", "unshift", "splice"]) {
  try { Array.prototype[m].call(o); } catch (e) { log.push(m + " threw " + e.name); }
}
try {
  [].concat({ length: badLength.length, [Symbol.isConcatSpreadable]: true },
            { get [Symbol.isConcatSpreadable]() { log.push("next item read"); } });
} catch (e) { log.push("concat threw " + e.name); }
var lines = log;

var bad = { valueOf() { log.push("length threw"); throw new RangeError("from length"); } };
function badLengthArray() { return new Proxy([1, 2], { get(t, k, r) { return k === "length" ? bad : Reflect.get(t, k, r); } }); }
function badOwnKeys() { return new Proxy({}, { ownKeys() { return { length: bad }; } }); }
function run(name, f) {
  log = [];
  try { var r = f(); log.push("returned " + JSON.stringify(r)); } catch (e) { log.push("threw " + e.message); }
  lines.push(name + ": " + log.join(", "));
}
var spy = { toJSON() { log.push("toJSON called"); return 1; } };
var swallow = { toJSON() { try { String({}); } catch (e) { log.push("toJSON caught " + e.message); } return 1; } };
run("JSON.stringify array", () => JSON.stringify([badLengthArray(), spy]));
run("JSON.stringify array, swallowed", () => JSON.stringify([badLengthArray(), swallow]));
run("JSON.stringify ownKeys", () => JSON.stringify([badOwnKeys(), spy]));
run("Object.assign ownKeys", () => Object.assign({}, badOwnKeys(), { get x() { log.push("next source read"); } }));
function C(n) { log.push("constructor called with " + n); return new Uint8Array(n); }
run("TypedArray.from", () => Uint8Array.from.call(C, { length: bad }));
run("Array.from", () => Array.from.call(C, { length: bad }));
var a = [badLengthArray()];
Object.defineProperty(a, 1, { get() { log.push("element 1 read"); return 5; } });
run("Array.prototype.flat", () => a.flat());
// (A plain array-like: no element stored, its length not set.)
var p = { length: bad };
run("push onto an array-like", () => Array.prototype.push.call(p, 1));
lines[lines.length - 1] += ", keys " + Object.keys(p).join();
// (A reviver's array-like whose length throws: the reviver not called
// again, for its own key, after it.)
var keys = [];
run("JSON.parse reviver", () => JSON.parse("[0,0]", function (k, v) {
  if (keys.push(k) === 1) this[1] = badLengthArray();
  return v;
}));
lines[lines.length - 1] += ", reviver keys " + keys.join();
lines.join("\n");
