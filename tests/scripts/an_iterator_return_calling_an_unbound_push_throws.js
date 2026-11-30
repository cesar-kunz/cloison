// Array destructuring closes a string iterator through a `return()` that
// calls `Array.prototype.push` unbound: that call throws its TypeError in
// every tier, the destructuring with it, and the global object gets no
// `length`. (At tier 1 compiled code passed the global object as
// `this` to the push, which then succeeded.)
// expect: TypeError undefined

function h(v) { return v; }
var SIP = Object.getPrototypeOf(""[Symbol.iterator]()), out = [];
try {
  for (var c of "ab\u{1F600}cd") {
    if (c === "a") SIP.return = function () { for (var r; !(r = this.next()).done;) ; h(out.push)(1); return {}; };
    if (c === "\u{1F600}") break;
  }
} catch (e) { }
var got = "none";
try { var [x, y] = "Xpq"; } catch (e) { got = e.constructor.name; }
delete SIP.return;
[got, typeof globalThis.length].join(" ");
