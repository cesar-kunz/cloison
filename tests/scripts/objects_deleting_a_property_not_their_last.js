// Plain objects deleting a property not their last, which share a shape
// for that delete: their values and field types (widened after, on
// objects of the shared shape and of the one it came from), the name
// added again, a second delete (dictionary mode), different names
// deleted from one shape, enumeration order, and objects not plain or
// not extensible. What V8 gives.
// expect-json: "0|0|0|undefined|false\n37|55.5|37|undefined|false\n74|111|74|undefined|false\n111|166.5|111|undefined|false\n148|222|148|undefined|false\n185|277.5|185|undefined|false\n222|333|222|undefined|false\n259|388.5|259|undefined|false\n296|444|296|undefined|false\nstr|4.5|3|undefined|false\n4|7|4|undefined|false\n5|7.5|null|undefined|false\n2.25|9|6|undefined|false\n1e+100|1500|1000|undefined|false\na,c,d\na,c,d,b\n7|10.5|7|9|true\nc,d,b,e\nundefined|10.5|7|9|true\n1\nb,d,q\ns8\n8\n3\nb,c,d\na,b,d\na,c,d\n1.5\n2\n3\na,c,d,x,b\n{\"a\":4,\"c\":6,\"d\":{\"i\":4},\"x\":1,\"b\":2}\n{\"a\":4,\"c\":6,\"d\":{\"i\":4},\"x\":1,\"b\":2}\n1999000\n44843.25\nfalse\ntrue\ntrue\na,c,d\nfalse\n40000"

var out = [];
function mk(i) { return { a: i, b: "s" + i, c: i * 1.5, d: { i: i } }; }
var xs = [];
for (var i = 0; i < 300; i++) { var o = mk(i); delete o.b; xs.push(o); }
// Field types widen on objects sharing the successor.
xs[3].a = "str"; xs[4].c = 7; xs[5].d = null; xs[6].a = 2.25;
function rd(o) { return o.a + "|" + o.c + "|" + (o.d && o.d.i) + "|" + o.b + "|" + ("b" in o); }
for (var i = 0; i < 300; i += 37) out.push(rd(xs[i]));
out.push(rd(xs[3]), rd(xs[4]), rd(xs[5]), rd(xs[6]));
// Later objects of the same original shape, after the widening.
var y = mk(1000); y.a = 1e100; delete y.b; out.push(rd(y), Object.keys(y).join());
// Re-adding the deleted name, then deleting again (dictionary), then adding.
var z = mk(7); delete z.b; z.b = 9; out.push(Object.keys(z).join(), rd(z));
delete z.a; z.e = 1; out.push(Object.keys(z).join(), rd(z), z.e);
var w = mk(8); delete w.c; delete w.a; w.q = 3; out.push(Object.keys(w).join(), w.b, w.d.i, w.q);
// Different properties deleted from the same shape.
var p = mk(1), q = mk(2), r = mk(3); delete p.a; delete q.c; delete r.b;
out.push(Object.keys(p).join(), Object.keys(q).join(), Object.keys(r).join(), p.c, q.a, r.d.i);
// Enumeration order, JSON, spread, for-in on shared successors.
var s = mk(4); delete s.b; s.x = 1; s.b = 2;
var ks = []; for (var k in s) ks.push(k);
out.push(ks.join(), JSON.stringify(s), JSON.stringify({ ...s }));
// Polymorphic site over shared and unique shapes.
function sum(arr) { var t = 0; for (var i = 0; i < arr.length; i++) t += typeof arr[i].a === "number" ? arr[i].a : 0; return t; }
var mix = []; for (var i = 0; i < 2000; i++) { var o = mk(i); if (i % 3) delete o[i % 2 ? "b" : "c"]; mix.push(o); }
out.push(sum(mix), sum(xs));
// Non-configurable and frozen objects.
var f = mk(5); Object.defineProperty(f, "b", { configurable: false }); out.push(delete f.b, "b" in f);
var g = Object.preventExtensions(mk(6)); out.push(delete g.b, Object.keys(g).join(), Object.isExtensible(g));
// Many shapes over time (garbage collected successors).
var keep = 0; for (var i = 0; i < 20000; i++) { var o = { a: 1, b: 2 }; o["k" + (i % 500)] = i; o.z = 1; delete o.b; keep += o.a + o.z; }
out.push(keep);
out.join("\n");
