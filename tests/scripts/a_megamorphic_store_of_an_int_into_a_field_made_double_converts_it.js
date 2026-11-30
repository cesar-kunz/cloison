// A store compiled code gave up on as megamorphic goes through the
// runtime's table (`MegaStore`), which kept an int32 field's type: once
// `-0` in another object made the field a double's, and compiled code
// took its int32s for doubles, the table still stored int32s as they
// are, which a compiled load read as a double, NaN: `o.x &&= v` stopped
// storing. The `defineProperty` changes `o`'s shape at each
// iteration, making the store megamorphic.
// expect: 3 10 17 24 31 38 45 52 59 66 73 80|3 10 17 24 31 38 45 52 59 66 73 80

function C0(p, q) { this.x = p; this.y = q; }
var o2 = new C0(4, 9);
function f2(d, p0, p1) {
  if ((p0 & 3) === 0) o2.x = new C0(-0, p0).y;
}
function f3() {
  Object.defineProperty(o2, "y", { value: 4, writable: false, configurable: true });
}
var seen = [];
for (var i = 0; i < 12; i++) {
  var x = (i * 7 + 3) | 0;
  f3();
  o2.x &&= x;
  f2(1, x, 2);
  seen.push(o2.x);
}
function C1(p, q) { this.x = p; this.y = q; }
var o3 = new C1(4, 9), seen3 = [];
for (var i = 0; i < 12; i++) {
  var x = (i * 7 + 3) | 0;
  Object.defineProperty(o3, "y", { value: 4, writable: false, configurable: true });
  if (o3.x) o3.x = x;
  if (i == 3) new C1(-0, 1);
  seen3.push(o3.x);
}
seen.join(" ") + "|" + seen3.join(" ");
