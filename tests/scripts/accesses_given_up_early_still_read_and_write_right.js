// Named and keyed accesses of compiled code seeing receivers of a new
// shape now and then, each leaving it once or twice, then given up
// (through the runtime): they still read own fields, getters on the
// object or its prototype, a proxy's trap, and store through setters,
// into frozen objects (silently failing), adding properties, as V8,
// SpiderMonkey and JavaScriptCore do (QuickJS throws at a sloppy store
// to a frozen object's property).
// expect-json: "load 19520 996 1992 12\nstore 600 2400 600 0 600\nkeyed 3800 1400"

var out = [];
function Base(k) { this.k = k; }
Base.prototype.get = function () { return this.k; };
var kinds = [];
for (var c = 0; c < 12; c++) {
  var Sub = (function (c) {
    function Sub(k) { Base.call(this, k); this["f" + c] = c; }
    Sub.prototype = Object.create(Base.prototype);
    if (c % 3 == 0) Object.defineProperty(Sub.prototype, "x", { get: function () { return this.k * 2; } });
    else Sub.prototype.x = 1;
    return Sub;
  })(c);
  kinds.push(Sub);
}
var trapped = new Proxy({ k: 3, x: 4 }, { get: function (t, n) { return n == "k" ? 5 : t[n]; } });
function load(o) { return o.k + o.x; }
function loads() {
  var s = 0, n = 0, m = 0, p = 0;
  for (var i = 0; i < 3000; i++) {
    var o = i % 250 == 249 ? trapped : new kinds[(i / 250) | 0](i & 7);
    var v = load(o);
    s += v;
    if (o === trapped) p++;
    else if (o.x == o.k * 2) n++;
    else m++;
  }
  return "load " + s + " " + n + " " + m + " " + p;
}
out.push(loads());
function store(o, v) { o.v = v; o.k = v; }
function stores() {
  "use strict";
  var set = 0, frozen = 0, thrown = 0, kept = 0, added = 0;
  var proto = { set v(x) { this.w = x; set++; } };
  for (var i = 0; i < 3000; i++) {
    var o;
    switch (i % 5) {
      case 0: o = { k: 0 }; break;
      case 1: o = Object.create(proto); break;
      case 2: o = Object.freeze({ k: 0, v: 0 }); break;
      case 3: o = { a: 1, k: 0 }; break;
      default: o = Object.create(null); break;
    }
    try { store(o, i); } catch (e) { thrown++; }
    if (i % 5 == 2 && o.k === 0) frozen++;
    if (i % 5 == 1 && o.w === i && !Object.prototype.hasOwnProperty.call(o, "v")) kept++;
    if (o.k === i) added++;
  }
  return "store " + set + " " + added + " " + frozen + " " + thrown + " " + kept;
}
out.push(stores());
function keyed(o, k) { return o[k]; }
function keyeds() {
  var s = 0, u = 0;
  var names = ["a", "b", "c", "0", "length"];
  for (var i = 0; i < 3000; i++) {
    var o = i % 3 == 0 ? { a: 1, b: 2, c: 3, 0: 4 } : i % 3 == 1 ? [4, 5] : "abc";
    var v = keyed(o, names[i % 5]);
    if (v === undefined) u++;
    else if (typeof v == "number") s += v;
  }
  return "keyed " + s + " " + u;
}
out.push(keyeds());
out.join("\n")
