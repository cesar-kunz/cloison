// `RegExp.prototype[Symbol.replace]` reads the captures of an `exec`
// result one by one up to its `length`, which user code sets: no room
// made for `length` of them up front (2 ** 53 aborted the process
// allocating), and the first abrupt one throws. A template keeps
// the first 99, `$1` to `$99`, but reads and converts the others; a
// replacer gets them all.
// expect: capture,capture,capture,b-c:100,x10,100

var out = [];
function t(f) { try { out.push(String(f())); } catch (e) { out.push(e.message); } }
var bad = { toString() { throw new Error("capture"); } };
var r = /./;
r.exec = function () { return { length: 2 ** 53, 0: "a", index: 0, 1: bad }; };
t(() => r[Symbol.replace]("a", "b"));
t(() => r[Symbol.replace]("a", () => "b"));
var g = /./g, n = 0;
g.exec = function () { return n++ ? null : { length: 2 ** 53, 0: "", 1: bad }; };
t(() => g[Symbol.replace]("a", "b"));
// A capture past 99, converted though no `$nn` can name it.
var seen = [];
var r2 = /./;
r2.exec = function () {
  var o = { length: 101, 0: "a", index: 0, 1: "b", 99: "c" };
  o[100] = { toString() { seen.push(100); return "d"; } };
  return o;
};
t(() => r2[Symbol.replace]("a", "$1-$99") + ":" + seen);
// `$10` is the tenth capture of 100; a replacer is given the 100.
var r3 = /./;
r3.exec = function () { var o = { length: 101, 0: "a", index: 0 }; for (var i = 1; i <= 100; i++) o[i] = "x" + i; return o; };
t(() => r3[Symbol.replace]("a", "$10"));
t(() => r3[Symbol.replace]("a", function () { return arguments.length - 3; }));
out.join();
