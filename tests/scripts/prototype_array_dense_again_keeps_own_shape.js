// An array that is a prototype, made far by a store past its end and
// dense again once filled, keeps a shape of its own. Given the array
// shape that ordinary arrays share, an inline cache's transition cached
// for them added a property to it without the prototype epoch moving,
// and a lookup through it cached before kept finding nothing.
// expect: 30000 30000 5 60001

var P = [];
var o = Object.create(P);
// (Room out of line, which the cached transition checks.)
P.x = 1;
delete P.x;
P[60000] = 1;
for (var i = 0; i < 60000; i++) P[i] = 1;
function get(x) { return x.foo; }
function setFoo(a, v) { a.foo = v; }
var r = [];
var t = 0;
for (var i = 0; i < 30000; i++) if (get(o) === undefined) t++;
r.push(t);
for (var i = 0; i < 30000; i++) setFoo([1, 2], i);
setFoo(P, 5);
t = 0;
for (var i = 0; i < 30000; i++) if (get(o) === 5) t++;
r.push(t, o.foo, P.length);
r.join(" ");
