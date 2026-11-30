// A conversion whose `toString` is a built-in converting its `this`
// again (`String.prototype.at`), or an error whose `message` is itself
// (`Error.prototype.toString`), recurses through natives the conversion
// calls directly: a RangeError, not a native stack overflow.
// expect: RangeError x9,RangeError,RangeError,RangeError

function t(f) { try { return String(f()); } catch (e) { return e.name; } }
var ms = ["replaceAll", "toUpperCase", "trimEnd", "split", "at", "concat", "slice", "padEnd", "normalize"];
var r = ms.map(m => t(() => String({ toString: String.prototype[m] })));
var out = [r.every(x => x === "RangeError") ? "RangeError x" + r.length : r.join()];
var e = new Error("x");
e.message = e;
out.push(t(() => String(e)));
out.push(t(() => "" + { valueOf: String.prototype.at, toString: null }));
var n = new Error("x");
n.name = n;
out.push(t(() => `${n}`));
out.join();
