// `new` of a function that isn't a constructor throws a TypeError from
// compiled code too, whether the call site is bound to it or goes through
// the runtime: a concise method, a generator method, an async function, an
// arrow; an ordinary function still constructs.
// expect: method:T60 gen:T60 async:T60 arrow:T60 asyncgen:T60 plain:none60 viaid:T60

var obj = { method() {}, *g() {} };
var af = async function () {};
var ar = () => {};
var ag = async function* () {};
function F() { this.x = 1; }
function id(x) { return x; }
function count(name, mk) {
  var c = {};
  for (var i = 0; i < 60; i++) {
    var k;
    try { mk(); k = "none"; } catch (e) { k = e instanceof TypeError ? "T" : typeof e; }
    c[k] = (c[k] || 0) + 1;
  }
  return name + ":" + Object.keys(c).map(function (k) { return k + c[k]; }).join(",");
}
var r = [];
var c = {};
for (var i = 0; i < 60; i++) {
  try { new obj.method(); c.none = (c.none || 0) + 1; } catch (e) { c.T = (c.T || 0) + (e instanceof TypeError ? 1 : 0); }
}
r.push("method:" + Object.keys(c).map(function (k) { return k + c[k]; }).join(","));
r.push(count("gen", function () { return new obj.g(); }));
r.push(count("async", function () { return new af(); }));
r.push(count("arrow", function () { return new ar(); }));
r.push(count("asyncgen", function () { return new ag(); }));
r.push(count("plain", function () { return new F(); }));
r.push(count("viaid", function () { return new (id(obj.method))(); }));
r.join(" ");
