// `super(a, b)` passes its arguments in registers: the parent read before
// them (a parent swapped while they run isn't called), checked to be a
// constructor after them, `this` bound by an argument's own `super()`
// (the call then throws), many arguments, in compiled code too.
// expect: 1,2,3|old|after|ReferenceError,1|0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19
class P { constructor(...a) { this.a = a.join(); this.who = "old"; } }
class Q { constructor() { this.who = "new"; } }
class D extends P { constructor(x, y, z) { super(x, y, z); } }
class Swap extends P { constructor() { super(Object.setPrototypeOf(Swap, Q)); } }
var order = [];
class NotCtor extends P { constructor() { super(order.push("after")); } }
class Nested extends P { constructor() { var o; try { super(super(1)); } catch (e) { o = e.constructor.name; } return { o: o + "," + this.a }; } }
class Many extends P { constructor(a) { super(a, a + 1, a + 2, a + 3, a + 4, a + 5, a + 6, a + 7, a + 8, a + 9, a + 10, a + 11, a + 12, a + 13, a + 14, a + 15, a + 16, a + 17, a + 18, a + 19); } }
function run() {
  var r = [new D(1, 2, 3).a];
  Object.setPrototypeOf(Swap, P);
  r.push(new Swap().who);
  Object.setPrototypeOf(NotCtor, Math.max);
  try { new NotCtor(); } catch (e) { r.push(order.pop()); }
  Object.setPrototypeOf(NotCtor, P);
  r.push(new Nested().o);
  r.push(new Many(0).a);
  return r.join("|");
}
var first = run(), out = first;
for (var i = 0; i < 2000; i++) { var s = run(); if (s !== first) { out = "differs at " + i + ": " + s; break; } }
out;
