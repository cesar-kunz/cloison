// In an object destructuring assignment, a property's computed key is
// evaluated and made a property key, then its target's reference (its
// object and key, made a property key at the store), then the
// property's value is read, then its default (ECMA-262 13.2.5.4,
// 13.15.5.3, 13.15.5.6 KeyedDestructuringAssignmentEvaluation steps
// 1-2); a rest target's reference before the copy (13.15.5.4). cloison
// read the value first, and made the key a property key at the
// get (and again for the rest); array patterns had the right order.
// The expected value is V8's, SpiderMonkey's and JavaScriptCore's.
// expect: tgt|get,key a|obj a|tk a|get a|obj b|get b,1,2,rest tgt|get z,3,get x|set 4,get a|inner tgt,5,key|tgt|get|def,6,src key|key str|tgt|tgt key|get|tgt key str|set,src key|key str|get z

var r = [];
var log = [], t = {};
var o = { get x() { log.push("get"); return 1 } };
({ x: (log.push("tgt"), t).y } = o);
r.push(log.join("|"));
log = [];
var src = { get a() { log.push("get a"); return 1 }, get b() { log.push("get b"); return 2 } };
({ [(log.push("key a"), "a")]: (log.push("obj a"), t)[(log.push("tk a"), "p")] = (log.push("def"), 0),
   b: (log.push("obj b"), t).q } = src);
r.push(log.join("|"), t.p, t.q);
log = [];
({ ...(log.push("rest tgt"), t).rest } = { get z() { log.push("get z"); return 3 } });
r.push(log.join("|"), t.rest.z);
log = [];
class B { set s(v) { log.push("set " + v) } }
class D extends B { m() { ({ x: super.s } = { get x() { log.push("get x"); return 4 } }) } }
new D().m();
r.push(log.join("|"));
// (A nested pattern's value read first, then its own targets.)
log = [];
({ a: { b: (log.push("inner tgt"), t).w } } = { get a() { log.push("get a"); return { b: 5 } } });
r.push(log.join("|"), t.w);
log = [];
({ [(log.push("key"), "u")]: (log.push("tgt"), t).u = (log.push("def"), 6) } = { get u() { log.push("get") } });
r.push(log.join("|"), t.u);
log = [];
var key = (name, k) => ({ toString() { log.push(name); return k } });
({ [(log.push("src key"), key("key str", "p"))]: (log.push("tgt"), { set q(v) { log.push("set") } })[(log.push("tgt key"), key("tgt key str", "q"))] } =
  { get p() { log.push("get") } });
r.push(log.join("|"));
log = [];
var { [(log.push("src key"), key("key str", "p"))]: _p, ...others } = { p: 1, get z() { log.push("get z") } };
r.push(log.join("|"));
r.join();
