// A proxy that is no prototype (as the bundlers' `require` proxy) leaves
// the megamorphic tables, the prototype walks of `instanceof` and
// `for … in` at work; one made a prototype later is found on the chains
// of shapes cached before: its `get`, `set`, `has` and `getPrototypeOf`
// traps run.
// expect: 4|30000|30000|0|true,false|30120|trap:toString,trap:y|0,3|true,true|a,b,k|true

var log = [];
var req = new Proxy(function () {}, { get: function (t, k) { return k; } });
var weird = new Proxy({ a: 1, b: 2 }, {
  getPrototypeOf: function () { return Base.prototype; },
});

function Base() {}
Base.prototype.k = 1;
function make(i) {
  var o = new Base();
  o["p" + (i % 13)] = i;
  o.x = i;
  return o;
}
function getx(o) { return o.x; }
function getk(o) { return o.k; }
function gets(o) { return o.toString; }
function gety(o) { return o.y; }
function addf(o, v) { o.fresh = v; }
function isBase(o) { return o instanceof Base; }
function keys(o) { var r = []; for (var k in o) r.push(k); return r; }

var objs = [];
for (var i = 0; i < 40; i++) objs.push(make(i));
var sx = 0, sk = 0, ss = 0, sy = 0, sb = 0;
for (var it = 0; it < 750; it++) {
  for (var i = 0; i < objs.length; i++) {
    var o = objs[i];
    sx += getx(o) >= 0 ? 1 : 0;
    sk += getk(o);
    ss += gets(o) === Object.prototype.toString ? 1 : 0;
    sy += gety(o) === undefined ? 0 : 1;
    sb += isBase(o) ? 1 : 0;
    addf(make(i), it);
  }
}
var before = [req.five.length, sx, sk, sy, [isBase(weird), isBase(req)]];
// Base.prototype's prototype becomes a proxy.
Object.setPrototypeOf(Base.prototype, new Proxy(Object.prototype, {
  get: function (t, k, r) { return typeof k == "string" ? "trap:" + k : undefined; },
  set: function (t, k, v, r) { if (k == "fresh") log.push(k); return true; },
  has: function (t, k) { return k == "a" || k == "b"; },
}));
var after = [];
for (var it = 0; it < 3; it++) {
  for (var i = 0; i < objs.length; i++) {
    var o = objs[i];
    sb += isBase(o) ? 1 : 0;
    if (i == 0 && it == 0) after.push(gets(o), gety(o));
    var n = make(i);
    addf(n, it); // the proxy's `set` takes it
    if (Object.prototype.hasOwnProperty.call(n, "fresh")) log.push("own");
  }
}
var w = Object.create(Base.prototype);
[before[0], before[1], before[2], before[3], before[4], sb, after,
  [Object.keys(w).length, log.length / 40], [isBase(weird), isBase(objs[3])],
  keys(weird), log.length > 0].join("|");
