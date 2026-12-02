// An identifier's reference is resolved (ResolveBinding) before the
// value stored in it is evaluated, and the store goes there whatever the
// value did meanwhile (ECMA-262 13.15.2, PutValue): a `var`'s
// initializer inside `with` (14.3.2.1), a destructuring's identifier
// targets inside `with`, before the property's Get or the iterator's
// step, and after a computed key's conversion (KeyedBindingInitialization,
// IteratorBindingInitialization, and the assignment forms), and strict
// code's store to a global deleted meanwhile is a ReferenceError
// (SetMutableBinding). Not one to a global that didn't exist before the
// value made it, as in V8, SpiderMonkey and JSC: that check is
// `--strict-global-check`'s (tests/cli.rs).
// expect: 2 global|2 global|3 global|3 global|{"a":4} global|6 global 5|7 1|key,x,get|no error|ReferenceError

var out = [];
var x = "global";
var o = { x: 1 };
function* g() { delete o.x; yield 2; }
with (o) { var [x] = g(); }
out.push(o.x + " " + x);
o = { x: 1 };
with (o) { [x] = g(); }
out.push(o.x + " " + x);
o = { x: 1 };
var src = { get p() { delete o.x; return 3; } };
with (o) { ({ p: x } = src); }
out.push(o.x + " " + x);
o = { x: 1 };
with (o) { var { p: x } = src; }
out.push(o.x + " " + x);
o = { x: 1 };
with (o) { var { ...x } = { get a() { delete o.x; return 4; } }; }
out.push(JSON.stringify(o.x) + " " + x);
o = { x: 1 };
with (o) { var y = 5, x = (delete o.x, 6); }
out.push(o.x + " " + x + " " + y);
// (A block-scoped binding's initialization is no lookup in `with`.)
let l = 1;
with ({ l: 2 }) { let [l] = [7]; out.push(l + " " + (typeof l === "number" ? 1 : 0)); }

var log = [];
var env = new Proxy({}, { has(t, k) { if (k === "x") log.push("x"); return false; } });
var key = { toString() { log.push("key"); return "p"; } };
with (env) { var { [key]: x } = { get p() { log.push("get"); } }; }
out.push(log.join());

try {
  (0, eval)('"use strict"; undeclared = (this.undeclared = 5);');
  out.push("no error");
} catch (e) {
  out.push(e.name + " " + typeof undeclared);
}
globalThis.other = 1;
try {
  (0, eval)('"use strict"; other = (delete globalThis.other, 2);');
} catch (e) {
  out.push(e.name);
}
out.join("|");
