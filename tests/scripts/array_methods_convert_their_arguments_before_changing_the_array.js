// `splice`, `fill` and `copyWithin` convert their arguments before they
// change the array (23.1.3.31 steps 3-8, 23.1.3.7 steps 3-6, 23.1.3.4
// steps 3-8): an argument whose conversion throws leaves it as it was.
// Their fast paths used to move, delete or write elements first.
// expect: TypeError 0,1,2 | TypeError 0,1,2 | RangeError 0,1,2 | Error 0,1,2 | Error 1,2,3 | Error 1,2,3 | Error 1,2,3 | Error 1,2,3 | Error 1,2,3

var out = [];
function t(a, f) {
  try { f(a); out.push("returned"); } catch (e) { out.push(e.constructor.name + " " + a.join()); }
}
var bad = { valueOf() { throw new Error("bad"); } };
t([0, 1, 2], a => a.splice(1, Symbol(), 4));
t([0, 1, 2], a => a.splice(Symbol(), 1));
t([0, 1, 2], a => a.splice(1, { valueOf() { throw new RangeError(); } }, 4));
t([0, 1, 2], a => a.splice(0, bad, 7));
t([1, 2, 3], a => a.fill(9, bad));
t([1, 2, 3], a => a.fill(9, 0, bad));
t([1, 2, 3], a => a.copyWithin(bad, 0));
t([1, 2, 3], a => a.copyWithin(1, bad));
t([1, 2, 3], a => a.copyWithin(1, 0, bad));
out.join(" | ");
