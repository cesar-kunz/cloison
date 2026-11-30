// `map` and `filter` read their receiver's `length` once (step 2's
// LengthOfArrayLike), and visit the elements below that value only: a
// getter giving another length the second time isn't asked again.
// expect: ["a"] 1 ["a"] 1 length,constructor,0,1 length,constructor,0,1

var n = 0, o = { get length() { return ++n == 1 ? 1 : 3; }, 0: "a", 1: "b", 2: "c" };
var r = [JSON.stringify(Array.prototype.map.call(o, x => x)), n];
n = 0;
r.push(JSON.stringify(Array.prototype.filter.call(o, x => true)), n);
var log = [];
var p = new Proxy([1, 2], { get(t, k) { log.push(String(k)); return Reflect.get(t, k); } });
Array.prototype.map.call(p, x => x);
r.push(log.join());
log = [];
Array.prototype.filter.call(p, x => x);
r.push(log.join());
r.join(" ");
