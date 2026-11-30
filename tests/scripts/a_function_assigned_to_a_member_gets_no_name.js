// An anonymous function, class or arrow assigned to a member gets no
// name: NamedEvaluation is for an identifier target only (13.15.2, step
// 1.c), in an assignment or a destructuring default, of a computed member
// neither; an identifier's is still named.
// expect: ["","","","","","x","x2","","bound ","",true]

var o = {}; o.w = function () {}; o.c = class {}; o.a = () => 1;
var q = {}; [q.y = function () {}] = []; ({ z: q.z = () => 0 } = {});
var x, x2, k = "kk"; x = function () {}; [x2 = function () {}] = [];
o[k] = function () {};
JSON.stringify([o.w.name, o.c.name, o.a.name, q.y.name, q.z.name, x.name, x2.name, o[k].name,
  o.w.bind().name, Object.getOwnPropertyDescriptor(o.c, "name").value, String(o.a) === "() => 1"]);
