// A Map, a Set, a Promise, a DataView, an ArrayBuffer, a WeakRef, a
// generator, an iterator... is an ordinary object (§10.1) apart from its
// internal slots: it keeps the properties an integer names as any other,
// for get, set, `in`, define, delete, its own keys (indices first,
// ascending: §10.1.11.1), Object.keys, JSON.stringify, for-in, as a
// prototype, frozen, and in a loop compiled code runs. (Their elements'
// word holds their own data: such keys are named properties.)
// SpiderMonkey's and JSC's answers.
// expect-json: "1 true true 0,3,10,b {\"0\":0,\"3\":1,\"10\":3,\"b\":2}  false 0,10,b true 0,10,b TypeError\n1 true true 0,3,10,b {\"0\":0,\"3\":1,\"10\":3,\"b\":2}  false 0,10,b true 0,10,b TypeError\n1 true true 0,3,10,b {\"0\":0,\"3\":1,\"10\":3,\"b\":2}  false 0,10,b true 0,10,b TypeError\n1 true true 0,3,10,b {\"0\":0,\"3\":1,\"10\":3,\"b\":2}  false 0,10,b true 0,10,b TypeError\n1 true true 0,3,10,b {\"0\":0,\"3\":1,\"10\":3,\"b\":2}  false 0,10,b true 0,10,b TypeError\n1 true true 0,3,10,b {\"0\":0,\"3\":1,\"10\":3,\"b\":2}  false 0,10,b true 0,10,b TypeError\n1 true true 0,3,10,b {\"0\":0,\"3\":1,\"10\":3,\"b\":2}  false 0,10,b true 0,10,b TypeError\n1 true true 0,3,10,b {\"0\":0,\"3\":1,\"10\":3,\"b\":2}  false 0,10,b true 0,10,b TypeError\n1 true true 0,3,10,b {\"0\":0,\"3\":1,\"10\":3,\"b\":2}  false 0,10,b true 0,10,b TypeError\n1 true true 0,3,10,b {\"0\":0,\"3\":1,\"10\":3,\"b\":2}  false 0,10,b true 0,10,b TypeError\n1 true true 0,3,10,b {\"0\":0,\"3\":1,\"10\":3,\"b\":2}  false 0,10,b true 0,10,b TypeError\n1 true true 0,3,10,b {\"0\":0,\"3\":1,\"10\":3,\"b\":2}  false 0,10,b true 0,10,b TypeError\ninherited true 2\n4999950000 0,1,2,3,4,5,6,7"

var out = [];
for (var mk of [() => new Map, () => new Set, () => new WeakMap, () => new WeakSet, () => Promise.resolve(),
  () => new DataView(new ArrayBuffer(1)), () => new ArrayBuffer(4), () => [][Symbol.iterator](), () => new WeakRef({}),
  () => (function* () {})(), () => new Map().entries(), () => "ab".matchAll(/a/g)]) {
  var m = mk();
  m[3] = 1; m.b = 2; m[0] = 0; m["10"] = 3;
  var r = [m[3], 3 in m, m.hasOwnProperty(0), Object.keys(m).join(), JSON.stringify(Object.assign({}, m))];
  delete m[3];
  r.push(m[3], 3 in m, Reflect.ownKeys(m).join());
  Object.defineProperty(m, 5, { get() { return this === m; }, configurable: true });
  r.push(m[5]);
  var ks = []; for (var k in m) ks.push(k); r.push(ks.join());
  Object.freeze(m);
  try { (function () { "use strict"; m[7] = 1; })(); r.push("no throw"); } catch (e) { r.push(e.constructor.name); }
  out.push(r.join(" "));
}
// On a prototype chain, with a setter.
var p = new Set; p[2] = "inherited";
var seen;
Object.defineProperty(p, 4, { set(v) { seen = v; } });
var o = Object.create(p);
o[4] = 2;
out.push([o[2], 2 in o, seen].join(" "));
// In a loop compiled code runs.
var m = new Map, s = 0;
for (var i = 0; i < 100000; i++) { m[i & 7] = i; s += m[i & 7]; }
out.push(s + " " + Object.keys(m).join());
out.join("\n");
