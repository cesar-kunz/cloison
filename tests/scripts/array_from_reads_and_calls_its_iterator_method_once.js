// `Array.from` reads `items[@@iterator]` once (GetMethod) and opens the
// iterator with that value (GetIteratorFromMethod), a custom constructor
// or not; a string's own is the one replaced on String.prototype,
// as spread's; a string with none is an array-like, of code units.
// expect: 1 1|1 1|5 Symbol(Symbol.iterator),length,0,length|TypeError|["X"] ["X"]|["a","\ud83d","\ude00"]|["a","😀"] [[1,2]] [3] [1,2] [2,4] ["a","b"]|7 true

var r = [];
var n = 0, o = { get [Symbol.iterator]() { n++; return [].values.bind([n]); } };
r.push(Array.from(o) + " " + n);
n = 0;
function K() {}
r.push(Array.from.call(K, o)[0] + " " + n);
var log = [];
var p = new Proxy([5], { get(t, k) { log.push(String(k)); return Reflect.get(t, k); } });
r.push(Array.from(p) + " " + log.join());
try { Array.from({ [Symbol.iterator]: 1 }); } catch (e) { r.push(e.constructor.name); }
var sv = String.prototype[Symbol.iterator];
String.prototype[Symbol.iterator] = function* () { yield "X"; };
r.push(JSON.stringify(Array.from("ab")) + " " + JSON.stringify([..."ab"]));
delete String.prototype[Symbol.iterator];
r.push(JSON.stringify(Array.from("a\u{1F600}")));
String.prototype[Symbol.iterator] = sv;
r.push([Array.from("a\u{1F600}"), Array.from(new Map([[1, 2]])), Array.from(new Set([3])),
  Array.from(new Uint8Array([1, 2])), Array.from([1, 2], x => 2 * x), Array.from("ab", x => x)].map(x => JSON.stringify(x)).join(" "));
// (A getter on Array.prototype which puts the builtin back as it runs:
// what it returned is called, not the builtin.)
var values = Array.prototype[Symbol.iterator];
Object.defineProperty(Array.prototype, Symbol.iterator, { configurable: true, get() {
  Object.defineProperty(Array.prototype, Symbol.iterator, { value: values, configurable: true, writable: true });
  return function () { return [7].values(); };
} });
r.push(Array.from([1, 2]) + " " + (Array.prototype[Symbol.iterator] === values));
r.join("|");
