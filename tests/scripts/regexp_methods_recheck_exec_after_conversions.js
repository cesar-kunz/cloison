// String.prototype.match, matchAll, replace, search and split with a
// RegExp found pristine (the builtin exec and methods) before their
// conversions: the receiver's toString, the replacement's, the limit's
// valueOf may replace `exec` (or the species), which RegExpExec reads
// after them (ES2025 22.2.6.8, 22.2.6.11, 22.2.6.12, 22.2.6.14, 22.2.7.1):
// the user's exec runs. The method itself was read before, and runs
// even if a conversion replaces it.
// expect: 1|3|abcb,1|abc,1|-1,1|0,1|a,c,0|c2,1|0,1|abc,1|abc,3|a,b|aXc|x,y|2

var r = [];
var ex = RegExp.prototype.exec;
var n = 0, re = /b/;
"".match.call({ toString() { re.exec = function () { n++; return null; }; return "abc"; } }, re);
r.push(n);
var m = 0;
"abc".split(/b/, { valueOf() { RegExp.prototype.exec = function (s) { m++; return ex.call(this, s); }; return 9; } });
RegExp.prototype.exec = ex;
r.push(m);
var k = 0, re2 = /b/g;
r.push(["abcb".replace(re2, { toString() { re2.exec = function () { k++; return null; }; return "x"; } }), k]);
var k2 = 0, re3 = /b/;
r.push(["".replace.call({ toString() { re3.exec = function () { k2++; return null; }; return "abc"; } }, re3, "x"), k2]);
var k3 = 0, re4 = /b/;
r.push(["".search.call({ toString() { re4.exec = function () { k3++; return null; }; return "abc"; } }, re4), k3]);
var k4 = 0;
var it = "".matchAll.call({ toString() { RegExp.prototype.exec = function () { k4++; return null; }; return "abc"; } }, /b/g);
r.push([[...it].length, k4]);
RegExp.prototype.exec = ex;
// The method already chosen still runs.
var sp = RegExp.prototype[Symbol.split], q = 0;
r.push(["abc".split(/b/, { valueOf() { RegExp.prototype[Symbol.split] = function () { q++; return []; }; return 9; } }).join(), q]);
RegExp.prototype[Symbol.split] = sp;
// matchAll's species, read after the receiver's conversion.
var v = 0, re5 = /b/g;
var it2 = "".matchAll.call({ toString() { re5.constructor = function () { v++; return /c/g; }; re5.constructor[Symbol.species] = re5.constructor; return "abc"; } }, re5);
r.push([[...it2].map(x => x[0] + x.index), v]);
// A string pattern made a RegExp after the receiver's conversion:
// Invoke(rx, @@matchAll/@@match) finds what is there then.
var z = 0;
var it3 = "".matchAll.call({ toString() { RegExp.prototype.exec = function () { z++; return null; }; return "abc"; } }, "b");
r.push([[...it3].length, z]);
RegExp.prototype.exec = ex;
var ma = RegExp.prototype[Symbol.matchAll], w = 0;
r.push(["".matchAll.call({ toString() { RegExp.prototype[Symbol.matchAll] = function (s) { w++; return [s]; }; return "abc"; } }, "b"), w]);
RegExp.prototype[Symbol.matchAll] = ma;
// Through RegExp.prototype[Symbol.split] itself.
var u = 0;
r.push([/b/[Symbol.split]("abc", { valueOf() { RegExp.prototype.exec = function () { u++; return null; }; return 9; } }).join(), u]);
RegExp.prototype.exec = ex;
// String objects, and the fast paths still taken, hot.
r.push(new String("a-b").split(/-/).join(), new String("abc").replace(/b/, () => "X"));
var t = 0;
for (var i = 0; i < 3000; i++) t += "x-y".split(/-/).length + "abcabc".match(/b/g).length - 4;
r.push("x-y".split(/-/).join(), t / 3000 + 2);
r.join("|");
