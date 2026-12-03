// `Function.prototype`'s legacy `caller` getter (the proposal "Legacy
// reflection features for functions", get Function.prototype.caller,
// step 4: IsAllowedReceiverFunctionForCallerAndArguments, whose step 3
// wants the receiver of the current realm, the getter's) throws a
// TypeError for another realm's sloppy function, through `Reflect.get`
// with it as the receiver or through a `super` access, where its own
// realm's sloppy function gets null or its caller.
// expect: TypeError TypeError null true

var other = $262.createRealm();
var foreign = other.evalScript("(function foreign() {})");
function throws(f) {
  try { return String(f()); } catch (err) { return err.constructor.name; }
}
function viaSuper(receiver) {
  var o = { __proto__: Function.prototype, m() { return super.caller; } };
  return o.m.call(receiver);
}
function local() { return Reflect.get(Function.prototype, "caller", local); }
function outer() { return local(); }
[
  throws(() => Reflect.get(Function.prototype, "caller", foreign)),
  throws(() => viaSuper(foreign)),
  String(Reflect.get(Function.prototype, "caller", local)),
  outer() === outer,
].join(" ");
