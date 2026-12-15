// OrdinaryCallBindThis (10.2.1.2) binds a sloppy function's `this` in the
// callee's realm: `undefined` and `null` become that realm's global
// object (step 3), another primitive its wrapper object there (step 5,
// ToObject "using calleeRealm"). A receiver the caller does pass is
// passed on as it is -- the caller's own global object included, which is
// not the callee's and used to be replaced by it.
// expect: global B,global B,global A,object A,Number B,String B,global B

var other = $262.createRealm();
var f = other.evalScript("(function receiver() { return this })");
var gB = other.evalScript("this");
var NumberB = other.evalScript("Number");
var StringB = other.evalScript("String");
var gA = this;
var o = {};
function which(v) {
    if (v === gB) return "global B";
    if (v === gA) return "global A";
    if (v === o) return "object A";
    if (v instanceof NumberB) return "Number B";
    if (v instanceof Number) return "Number A";
    if (v instanceof StringB) return "String B";
    if (v instanceof String) return "String A";
    return typeof v;
}
[
    Reflect.apply(f, undefined, []),
    Reflect.apply(f, null, []),
    Reflect.apply(f, gA, []),
    Reflect.apply(f, o, []),
    Reflect.apply(f, 7, []),
    Reflect.apply(f, "x", []),
    f(),
].map(which).join(",");
