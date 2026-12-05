// `o instanceof F` throws a TypeError once `F.prototype` is no object
// (OrdinaryHasInstance step 5), `null` too, at a site warmed over many
// receiver shapes, whose chain walk ends at a null prototype: with and
// without a proxy on the receivers' chain. A primitive receiver is still
// false (step 3 comes first).
// expect: 4000,0|null:4000,0,40|5:4000,0,40|px:4000,0,40|true
function F() {}
function G() {}
function isF(o) { return o instanceof F; }
function isG(o) { return o instanceof G; }
function run(objs, f) {
  var t = 0, e = 0;
  for (var it = 0; it < 100; it++) {
    for (var i = 0; i < objs.length; i++) {
      try { if (f(objs[i])) t++; } catch (x) { if (x instanceof TypeError) e++; }
    }
  }
  return [t, e];
}
var objs = [];
for (var i = 0; i < 40; i++) { var o = new F(); o["k" + i] = i; objs.push(o); }
// G's instances reach a proxy on their chain.
var gp = Object.create(new Proxy({}, {}));
G.prototype = gp;
var gobjs = [];
for (var i = 0; i < 40; i++) { var o = new G(); o["k" + i] = i; gobjs.push(o); }
var r = [run(objs, isF).join()];
run(gobjs, isG);
function after(label, v) {
  var keep = F.prototype;
  var a = run(objs, isF);
  F.prototype = v;
  var b = run(objs, isF);
  var c = 0;
  for (var i = 0; i < 40; i++) if (isF(i) === false) c++;
  F.prototype = keep;
  return label + ":" + [a[0], b[0], c].join() + (b[1] == 4000 ? "" : " bad");
}
r.push(after("null", null));
r.push(after("5", 5));
var gkeep = G.prototype;
var a = run(gobjs, isG);
G.prototype = null;
var b = run(gobjs, isG);
G.prototype = gkeep;
var c = 0;
for (var i = 0; i < 40; i++) if (isG("s") === false) c++;
r.push("px:" + [a[0], b[0], c].join() + (b[1] == 4000 ? "" : " bad"));
r.push(isF(objs[1]));
r.join("|");
