// Megamorphic loads of properties the receivers lack (options and flags
// tested for): `undefined` from the table while the prototype epoch
// holds; found once a prototype, `Object.prototype` or the receiver gets
// the property, a getter or a proxy's trap answering, functions' `name`.
// expect: 0|7,7|g,g|5|0,8|fn,a1|trap
var req = new Proxy({}, { get: function (t, k) { return "trap"; } });
function P() {}
function make(i) {
  var o = new P();
  o["k" + (i % 17)] = i;
  return o;
}
function opt(o) { return o.flag; }
function name(o) { return o.name; }
var objs = [];
for (var i = 0; i < 34; i++) objs.push(make(i));
function count() {
  var n = 0;
  for (var it = 0; it < 200; it++) for (var i = 0; i < objs.length; i++) if (opt(objs[i]) !== undefined) n++;
  return n;
}
var r = [count()];
P.prototype.flag = 7;
r.push([opt(objs[0]), opt(objs[20])].join());
delete P.prototype.flag;
count();
Object.defineProperty(Object.prototype, "flag", { get: function () { return "g"; }, configurable: true });
r.push([opt(objs[3]), opt(objs[30])].join());
delete Object.prototype.flag;
count();
objs[5].flag = 5;
r.push(opt(objs[5]));
objs[5].flag = undefined;
r.push([count(), opt(objs[8]) === undefined ? 8 : 0].join());
// Functions' slotless `name` at the same kind of site.
var fs = [];
for (var i = 0; i < 20; i++) { var f = function fn() {}; f["x" + i] = i; fs.push(f); }
for (var it = 0; it < 200; it++) for (var i = 0; i < 20; i++) name(fs[i]);
var o1 = make(1);
o1.name = "a1";
r.push([name(fs[3]), name(o1)].join());
r.push(opt(req));
r.join("|");
