// for-in checks each key is still there before visiting it (ForInHas,
// [[HasProperty]]); for a canonical numeric name a typed array on the
// prototype chain answers (TypedArray [[HasProperty]], ES2025 10.4.5.2),
// not an object past it. "-0", deleted from the object in the loop, is
// not an index of the Uint8Array, so it is gone even though
// Object.prototype has it: the check's quick path must stop at the typed
// array too. No proxy in this script: one turns the quick path off.
// expect: a;0; false|a;0; false

Object.prototype["-0"] = "P";
function visit() {
  var o = Object.create(new Uint8Array(1)), s = "";
  o.a = 1;
  Object.defineProperty(o, "-0", { value: 1, enumerable: true, configurable: true });
  for (var k in o) { s += k + ";"; delete o["-0"]; }
  return s + " " + ("-0" in o);
}
var first = visit();
for (var i = 0; i < 2000; i++) visit();
first + "|" + visit();
