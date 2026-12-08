// A `for (let/const pattern of iterable)` head's names are not
// initialized while `iterable` is evaluated (ForIn/OfHeadEvaluation
// steps 2-3), even when `iterable` holds a `for … of` of its own (in a
// function it calls): that inner loop's head once took the outer one's
// names for its own, so a read of the outer names found the binding's
// internal hole (printed `<cell …>`) or nothing at all, unchecked,
// instead of throwing.
// expect: ReferenceError,ReferenceError,ReferenceError,ReferenceError,ReferenceError,ReferenceError,ReferenceError,ReferenceError,ReferenceError,ReferenceError,5,5

var out = [];
function t(f) { try { out.push(f()); } catch (e) { out.push(e.name); } }
var x;
// Read from a destructuring default, in a function's own `for … of`.
t(() => { for (let { a } of [{ a: (function () { for (var { x = a } of [{}]); })() }]); });
t(() => { for (let [a] of [[(function () { for (var [x = a] of [[]]); })()]]); });
t(() => { for (let { a } of [{ a: (function () { for (const { x = a } of [{}]); })() }]); });
t(() => { for (let { a } of [{ a: (function () { for ({ x = a } of [{}]); })() }]); });
t(() => { for (const { a } of [{ a: (function () { for (let { y = a } of [{}]); })() }]); });
// From a computed key.
t(() => { for (let { a } of [{ a: (function () { for (var { [a]: y } of [{}]); })() }]); });
// In the outer function, after a function with a `for … of` in it.
t(() => { for (let [a] of ((function () { for (var [y] of []); })(), [[a]])); });
t(() => { for (let [a] of ((function () { for (var y of []); })(), [[a]])); });
// A `for … in` outer head; a `for … of` before the one reading.
t(() => { for (let [a] in { k: (function () { for (var [y = a] of [[]]); })() }); });
t(() => { for (let { a } of [{ a: (function () { for (let { b } of [{ b: 1 }]); for (var { y = a } of [{}]); })() }]); });
// Once initialized, they read as usual.
t(() => { var r; for (let { a } of [{ a: 5 }]) (function () { for (var { y = a } of [{}]) r = y; })(); return r; });
t(() => { var r; for (let { a } of [{ a: 5 }]) for (let { b = a } of [{}]) r = b; return r; });
out.join();
