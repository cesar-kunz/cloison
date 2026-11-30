// `X.push.call(a, v)` and `o.m.call(t, v)`, their callee `X.push`,
// `o.m` proven (a prototype's slot): compiled, the callee's load may go
// when its register is dead after the call, the exits then storing it
// (the register checked was `call`'s, not the callee's). The
// receivers change kind late, so the calls exit: each stores the right
// callee and gives what the interpreter gives.
// expect: 3000,3000,1500,1500,7000 true
function P() {}
P.prototype.m = function (v) { return this.n + v; };
var o = new P();
function push(x, a, v) { return x.push.call(a, v); }
function m(t, v) { return o.m.call(t, v); }
var arr = [], like = { length: 0 }, out = [], s = 0;
for (var i = 0; i < 3000; i++) {
  var a = i < 1500 ? arr : like;
  push(arr, a, i);
  s += m(i < 2000 ? { n: 1 } : { n: 2, extra: 0 }, 1);
}
out.push(arr.length + like.length, push([], [], 0) + 2999, arr.length, like.length, s);
var f = [].push;
out.join() + " " + (f === Array.prototype.push)
