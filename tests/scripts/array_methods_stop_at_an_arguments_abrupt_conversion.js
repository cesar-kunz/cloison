// An Array method whose argument's conversion throws (ToString of
// `join`'s separator, ToIntegerOrInfinity of an index) returns at once:
// no element read or written, no species constructor looked up, and the
// error not lost to a getter that catches its own conversion's. They used
// to go on with the failed conversion's placeholder.
// expect-json: "join threw from separator\nat: RangeError\nindexOf: RangeError\nlastIndexOf: RangeError\nincludes: RangeError\nslice: RangeError\nsplice: RangeError\nsplice 2: RangeError\nfill: RangeError\nflat: RangeError\ntoSpliced: RangeError\nwith: RangeError\nslice species: RangeError\nsplice species: RangeError\nflat species: RangeError"

var lines = [];
var sep = { toString() { throw new Error("from separator"); } };
var obj = { length: 2, get 0() {
  try { "" + {}; } catch (e) { lines.push("getter caught: " + e.message); }
  return "a";
} };
try { lines.push("join returned " + JSON.stringify(Array.prototype.join.call(obj, sep))); }
catch (e) { lines.push("join threw " + e.message); }

var log = [];
var arr = {
  length: 4,
  get 0() { log.push("get 0"); return 1; }, set 0(v) { log.push("set 0"); },
  get 1() { log.push("get 1"); return 1; }, set 1(v) { log.push("set 1"); },
};
var bad = { valueOf() { throw new RangeError("bad"); } };
var cases = [["at", [bad]], ["indexOf", [1, bad]], ["lastIndexOf", [1, bad]], ["includes", [1, bad]],
  ["slice", [bad]], ["splice", [bad]], ["splice", [0, bad]], ["fill", [0, bad, 1]], ["flat", [bad]],
  ["toSpliced", [bad]], ["with", [bad, 0]]];
var seen = {};
for (var [name, args] of cases) {
  log = [];
  try { Array.prototype[name].apply(arr, args); log.push("returned"); } catch (e) { log.push(e.name); }
  var label = seen[name] ? name + " 2" : name;
  seen[name] = true;
  lines.push(label + ": " + log.join(", "));
}
// (A real array's species is not looked up either.)
for (var [name, args] of [["slice", [bad]], ["splice", [0, bad]], ["flat", [bad]]]) {
  log = [];
  var a = [1, 2, 3];
  Object.defineProperty(a, "constructor", { get() { log.push("constructor read"); return Array; } });
  try { a[name].apply(a, args); log.push("returned"); } catch (e) { log.push(e.name); }
  lines.push(name + " species: " + log.join(", "));
}
lines.join("\n");
