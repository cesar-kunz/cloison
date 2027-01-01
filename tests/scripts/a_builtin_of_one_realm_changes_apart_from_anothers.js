// Two realms' function objects of one builtin run the same native code;
// what a script gives, changes or deletes on one shows on it alone, and
// each runs in its own realm, called straight, through `call` and `apply`
// of either realm, and from compiled code bound to the other's.
// expect: x,push,0,2,false,true|mine,theirs,mine,theirs,mine,theirs,theirs,mine

var g = $262.createRealm().global;
Object.defineProperty(g.Array.prototype.push, "name", { value: "x" });
delete g.Math.max.length;
g.Math.max.own = 1;
g.Object.setPrototypeOf(g.Math.min, null);
var apart = [
  g.Array.prototype.push.name, Array.prototype.push.name, g.Math.max.length, Math.max.length,
  "own" in Math.max, Object.getPrototypeOf(Math.min) === Function.prototype,
].join();

function whose(o) { return Object.getPrototypeOf(o) === Array.prototype ? "mine" : Object.getPrototypeOf(o) === g.Array.prototype ? "theirs" : "?"; }
function repeat(f) {
  var s = f();
  for (var i = 0; i < 3000; i++) if (f() !== s) return "changed at " + i;
  return s;
}
var o = { a: 1 };
function direct(keys) { return whose(keys(o)); }
function called(call, keys) { return whose(call.call(keys, null, o)); }
function applied(apply, keys) { return whose(apply.call(keys, null, [o])); }
var keys = Object.keys, theirs = g.Object.keys;
var F = Function.prototype, G = g.Function.prototype;
apart + "|" + [
  repeat(() => direct(keys)), repeat(() => direct(theirs)),
  repeat(() => called(F.call, keys)), repeat(() => called(F.call, theirs)),
  repeat(() => applied(G.apply, keys)), repeat(() => applied(G.apply, theirs)),
  repeat(() => called(G.call, theirs)), repeat(() => direct(keys)),
].join()
