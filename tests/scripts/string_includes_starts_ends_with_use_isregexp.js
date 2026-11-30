// String.prototype.includes, startsWith and endsWith throw a TypeError
// for a search argument that IsRegExp (ES2025 22.1.3.8, 22.1.3.24,
// 22.1.3.7 step 3; 7.2.8): an object's truthy `Symbol.match`, read once
// after the receiver's conversion and before the argument's, else
// whether it is a RegExp. A RegExp whose `Symbol.match` is false is a
// string, "/a/".
// expect: includes TypeError true|startsWith TypeError true|endsWith TypeError true|true Symbol.match,Symbol.toPrimitive,toString,toString|RangeError|TypeError|true true true true|this,match,TypeError

var r = [];
var o = { [Symbol.match]: true, toString() { return "a"; } };
var re = /a/; re[Symbol.match] = false;
for (var m of ["includes", "startsWith", "endsWith"]) {
  var out = [];
  for (var x of [o, re]) try { out.push("/a/"[m](x)); } catch (e) { out.push(e.name); }
  r.push(m + " " + out.join(" "));
}
var log = [];
var p = new Proxy({ toString() { log.push("toString"); return "b"; } }, { get(t, k) { log.push(typeof k === "symbol" ? k.description : k); return t[k]; } });
r.push("abc".includes(p) + " " + log.join());
var g = { get [Symbol.match]() { throw new RangeError("x"); } };
try { "a".startsWith(g); } catch (e) { r.push(e.name); }
try { "a".endsWith(/a/); } catch (e) { r.push(e.name); }
r.push(["abc".includes("b"), "abc".startsWith("ab"), "abc".endsWith("bc"), "abc".includes({ toString() { return "c"; } })].join(" "));
var order = [];
try { "".startsWith.call({ toString() { order.push("this"); return "x"; } }, { get [Symbol.match]() { order.push("match"); return true; } }); } catch (e) { order.push(e.name); }
r.push(order.join());
r.join("|");
