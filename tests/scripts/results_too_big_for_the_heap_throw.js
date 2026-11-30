// Builtins that know how long the array or string they make will be throw
// a RangeError before filling one the heap can't hold, rather than fill it
// up to the heap's limit, which ends the process. 2^32 - 1 elements,
// a word each, are more than a heap's address space; spec-wise the length
// is valid (ArrayCreate's), so the error is the implementation's limit, as
// V8's "Invalid array length" for `with` and `toSpliced`, JSC's "Out of
// memory". A result whose `length` is user code's gives `split` as many
// captures as its limit, 2^32 - 1. Thrown before any element is read where
// nothing sees the reads; else the reads come first, as the spec orders
// them (ArrayCreate allocates nothing), so a getter, a proxy's trap or
// Array.from's map function still runs and throws first, as in
// SpiderMonkey (`split`'s captures, steps 21.k-m; Array.from,
// toReversed, toSorted, with, toSpliced).
// expect: RangeError RangeError RangeError RangeError RangeError RangeError g0 g1000 m g4294967294 g0 g0 g0 g4294967294 RangeError capture 2,3 ok

var holes = [];
holes.length = 2 ** 32 - 1;
// Throwing at its index `at`: a proxy of `holes`, an array-like's getter.
var thrower = (at) => new Proxy(holes, {
  get(t, k) {
    if (k === String(at)) throw "g" + at;
    return t[k];
  },
});
function getter(at) {
  var o = { length: 2 ** 32 - 1 };
  Object.defineProperty(o, at, { get() { throw "g" + at; } });
  return o;
}
function err(f) {
  try {
    f();
    return "none";
  } catch (e) {
    return typeof e == "string" ? e : e.constructor.name;
  }
}
var out = [
  err(() => holes.toReversed()),
  err(() => holes.toSorted()),
  err(() => holes.with(0, 1)),
  err(() => holes.toSpliced(0, 0)),
  err(() => Array.from({ length: 2 ** 32 - 1 })),
  err(() => Array.from({ length: 2 ** 32 })),
  err(() => Array.from(getter(0))),
  err(() => Array.from(getter(1000))),
  err(() => Array.from({ length: 2 ** 32 - 1, 0: 1 }, () => { throw "m"; })),
  err(() => Array.prototype.toReversed.call(getter(2 ** 32 - 2))),
  err(() => Array.prototype.toSorted.call(getter(0))),
  err(() => Array.prototype.with.call(getter(0), 1, 1)),
  err(() => Array.prototype.toSpliced.call(getter(0), 1, 0)),
  err(() => Array.prototype.toReversed.call(thrower(2 ** 32 - 2))),
];
var n = 0;
var exec = RegExp.prototype.exec;
RegExp.prototype.exec = function () {
  if (n++) return null;
  this.lastIndex = 1;
  return { length: 2 ** 53, index: 0, 0: "a" };
};
out.push(err(() => "ab".split(/x/)));
var seen = [];
n = 0;
RegExp.prototype.exec = function () {
  if (n++) return null;
  this.lastIndex = 1;
  return {
    length: 2 ** 53, index: 0, 0: "a", 1: "b",
    get 2() { seen.push(2); return "c"; },
    get 3() { seen.push(3); throw "capture"; },
  };
};
try {
  "ab".split(/x/);
} catch (e) {
  out.push(e, seen.join());
}
RegExp.prototype.exec = exec;
// What fits still works.
var fits = [3, , 1].toReversed().join() === "1,,3" && "ab".repeat(3) === "ababab" && "x".repeat(0) === "" &&
  "abc".repeat(5).length === 15 && "x".padEnd(3, "y") === "xyy" && Array.from({ length: 3 }).length === 3;
out.push(fits ? "ok" : "no");
out.join(" ");
