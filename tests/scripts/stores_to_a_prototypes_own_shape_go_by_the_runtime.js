// A class made a prototype has a shape of its own, marked as one: compiled
// code stores to it by the runtime, not straight into the slot, as loads
// through objects made from it may hold the slot's value. The store is
// compiled here when the class is a prototype already.
// expect: 0,10000

class Base {}
Base.p = { v: 2 };
var made;
function load() { var t = 0; for (var i = 0; i < 5000; i++) t += made.p | 0; return t; }
function store(v) { var o = Base; for (var i = 0; i < 1500; i++) { o.p++; o.p = v; } }
made = Object.setPrototypeOf({}, Base);
for (var z = 0; z < 15; z++) store(3e9);
Base.p = { v: 2 };
var out = [load()];
store(2);
out.push(load());
out.join()
