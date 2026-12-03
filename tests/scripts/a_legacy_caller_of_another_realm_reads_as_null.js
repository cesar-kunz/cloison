// A sloppy function's legacy `caller` is null when the function that
// called it is another realm's (the proposal "Legacy reflection features
// for functions", get Function.prototype.caller, step 12: the caller's
// [[Realm]] must be the current realm, the getter's), sloppy as it is;
// the same function's caller of its own realm reads as itself.
// expect: null true

var other = $262.createRealm();
var call = other.evalScript("(function call(f) { return f(); })");
function callee() { return callee.caller; }
function own(f) { return f(); }
[String(call(callee)), own(callee) === own].join(" ");
