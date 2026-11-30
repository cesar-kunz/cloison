// `instanceof` a chain of bound functions is InstanceofOperator of each
// one's target in turn (OrdinaryHasInstance step 2): it recursed with no
// stack check, a tail call a release build made a loop and a debug
// build overflowed on. Past the stack, a RangeError (as V8, QuickJS and
// SpiderMonkey). GetFunctionRealm down such a chain, with another realm
// about, is a loop now.
// stress slow: 26 s collecting at every safepoint (nightly runs it)
// expect: RangeError,true,false,object

var out = [];
function t(f) { try { out.push(String(f())); } catch (e) { out.push(e.name); } }

function bound(n) {
  var f = function () {};
  for (var i = 0; i < n; i++) {
    f = f.bind(null);
    // (Its name kept short: `bound bound …` a link longer is quadratic.)
    Object.defineProperty(f, "name", { value: "" });
  }
  return f;
}
var deep = bound(200000);
t(() => ({}) instanceof deep);
var shallow = bound(10);
var G = shallow.bind(null);
t(() => new G() instanceof shallow);
t(() => ({}) instanceof shallow);
var other = $262.createRealm().global;
t(() => typeof Reflect.construct(other.Array, [], deep));
out.join();
