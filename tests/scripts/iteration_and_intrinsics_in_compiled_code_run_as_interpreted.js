// `for … of`, array destructuring, spread and template literals in
// functions run hot enough to compile, inlined and entered at their calls
// (compiled code makes these through the runtime, without leaving): each
// result as the interpreter gives it, with `Array.prototype[Symbol.iterator]`
// and `%ArrayIteratorPrototype%.next` replaced midway, holes, arrays
// changed while iterated, `return()` on `break` and on a throw,
// destructuring defaults, strings, sets and maps spread, and a tagged
// template's strings object the same at each call; arrays of a
// subclass, with an iterator of their own, of another prototype.
// expect: 3600|6000|1800|2400|a-1-true;b-2-false|900|2700|360|6000|1200|ret:1200,thrown:600|2,4,7,4|true,true,false|end|7,14,10,100|100

var out = [];
function sum(a) { var s = 0; for (var x of a) s += x; return s; }
function pair(p) { var [x, y = 2] = p; return x * y; }
function pairs(ps) { var s = 0; for (var i = 0; i < ps.length; i++) s += pair(ps[i]); return s; }
function max(a) { return Math.max(...a); }
function label(k, b) { return `${k}-${b}`; }
function skip(a) { var [, b, , d] = a; return b + d; }
function rest(a) { var [h, ...t] = a; return h + t.length; }
function warm(f, arg, n) { var r; for (var i = 0; i < n; i++) r = f(arg); return r; }
function total(f, arg, n) { var s = 0; for (var i = 0; i < n; i++) s += f(arg); return s; }

out.push(total(sum, [1, 2, 3], 600));
out.push(total(pairs, [[1, 2], [3], [4, 0.5]], 600));
// Holes read as `undefined` (here through Array.prototype).
Array.prototype[1] = 2;
out.push(total(sum, [1, , 0], 600));
delete Array.prototype[1];
out.push(total(max, [1, 4, 2], 600));
var labels = [];
for (var i = 0; i < 300; i++) labels[i % 2] = label(i % 2 ? "b" : "a", (i % 2) + 1) + "-" + (i % 2 === 0);
out.push(labels.join(";"));
out.push(total(skip, [0, 1, 2, 2], 300));
out.push(total(rest, [1, 2, 3, 4, 5, 6, 7, 8, 9], 300));
// Strings, sets and maps.
out.push(total(function (s) { return [...s].length; }, "a😀b", 120));
out.push(total(function (m) { var s = 0; for (var [k, v] of m) s += k * v; return s; }, new Map([[1, 2], [3, 6]]), 300));
out.push(total(function (s) { return Math.max(...s); }, new Set([1, 4]), 300));
// `return()` called on a `break` and on a throw out of the loop.
var closed = [0, 0];
function Counter(n) { this.i = 0; this.n = n; }
Counter.prototype[Symbol.iterator] = function () { return this; };
Counter.prototype.next = function () { return this.i < this.n ? { value: this.i++, done: false } : { value: undefined, done: true }; };
Counter.prototype.return = function () { closed[0]++; return {}; };
function first(c) { for (var x of c) if (x === 1) break; return x; }
function throws(c) { try { for (var x of c) if (x === 2) throw x; } catch (e) { closed[1]++; } }
for (var i = 0; i < 600; i++) { first(new Counter(5)); throws(new Counter(5)); }
out.push("ret:" + closed[0] + ",thrown:" + closed[1]);
// Array.prototype[Symbol.iterator] and %ArrayIteratorPrototype%.next
// replaced, then put back, while compiled code iterates.
var AIP = Object.getPrototypeOf([][Symbol.iterator]()), next = AIP.next, values = Array.prototype[Symbol.iterator];
var seen = [];
seen.push(warm(sum, [1, 1], 300));
AIP.next = function () { var r = next.call(this); if (!r.done) r.value *= 2; return r; };
seen.push(sum([1, 1]));
AIP.next = next;
Array.prototype[Symbol.iterator] = function* () { yield 3; yield 4; };
seen.push(sum([1, 1]));
Array.prototype[Symbol.iterator] = values;
// An array grown and shrunk while iterated.
var grown = [1];
for (var x of grown) if (grown.length < 4) grown.push(x + 1);
seen.push(grown.length);
out.push(seen.join());
// A tagged template's strings object is one per site.
function tag(s) { return s; }
function site() { return tag`a${1}b`; }
var s0 = site(), same = true;
for (var i = 0; i < 300; i++) same = same && site() === s0;
out.push([same, Object.isFrozen(s0), s0 === tag`a${1}b`].join());
// An error from an iterator op unwinds to the right handler.
function bad(v) { try { for (var x of v) {} return "no"; } catch (e) { return e instanceof TypeError ? "end" : "?"; } }
var r;
for (var i = 0; i < 300; i++) r = bad(i % 2 ? 5 : [1]);
out.push(r);
// Arrays compiled code doesn't step itself: of a subclass, with an
// `@@iterator` of their own, with another prototype; and a `return`
// added to %ArrayIteratorPrototype% while a destructuring runs compiled.
class Twice extends Array { *[Symbol.iterator]() { for (var i = 0; i < this.length; i++) yield 2 * this[i]; } }
var own = [1, 2]; own[Symbol.iterator] = function* () { yield 10; };
var other = [1, 2]; Object.setPrototypeOf(other, { __proto__: Array.prototype, *[Symbol.iterator]() { yield 100; } });
var kinds = [];
for (var i = 0; i < 300; i++) kinds[i % 4] = sum([[3, 4], Twice.from([3, 4]), own, other][i % 4]);
out.push(kinds.join());
var returns = 0;
for (var i = 0; i < 300; i++) {
  if (i === 200) AIP.return = function () { returns++; return {}; };
  pair([5, 6, 7]);
}
delete AIP.return;
out.push(returns);
out.join("|")
