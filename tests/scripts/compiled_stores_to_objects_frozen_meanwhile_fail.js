// Compiled code storing to an object (setting, adding, deleting a
// property, an element, a push) that a call made not extensible, sealed
// or frozen meanwhile: the stores fail (silently, or throwing in strict
// code) and leave the object as it was, as in V8, SpiderMonkey and
// JavaScriptCore (QuickJS throws at a sloppy store adding a property).
// Freezing an object that is no prototype drops no compiled code: the
// code's shape checks fail.
// expect-json: "sloppy 0: 2999 2999 1 undefined 9,2,3,4 \nsloppy 1: 2999 2999 undefined undefined 9,2,3 TypeError\nsloppy 2: 2999 2999 undefined 1 9,2,3 TypeError\nsloppy 3: 2000 1999 undefined 1 1,2,3 TypeError\nstrict 0: 2999 2999 0 9,2,3,4 zdap\nstrict 1: 2999 2999 0 9,2,3 TypeErrordaTypeError\nstrict 2: 2999 2999 0 9,2,3 TypeErrorTypeErroraTypeError\nstrict 3: 2000 1999 1999 1,2,3 TypeErrorTypeErrorTypeErrorTypeError\nkept 3000 3000 true"

var out = [];
function fix(o, a, kind) {
  if (kind == 1) { Object.preventExtensions(o); Object.preventExtensions(a); }
  if (kind == 2) { Object.seal(o); Object.seal(a); }
  if (kind == 3) { Object.freeze(o); Object.freeze(a); }
}
function sloppy(kind) {
  var o = { x: 0, y: 1, d: 1 }, a = [1, 2, 3], pushed = "";
  for (var i = 0; i < 3000; i++) {
    o.x = i;
    if (i == 2000) fix(o, a, kind);
    o.y = o.x;
    if (i == 2999) {
      o.z = 1; delete o.d; a[0] = 9;
      try { a.push(4); } catch (e) { pushed = e.constructor.name; }
    }
  }
  return "sloppy " + kind + ": " + o.x + " " + o.y + " " + o.z + " " + o.d + " " + a + " " + pushed;
}
function strict(kind) {
  "use strict";
  var o = { x: 0, y: 1, d: 1 }, a = [1, 2, 3], thrown = 0;
  for (var i = 0; i < 3000; i++) {
    try { o.x = i; } catch (e) { thrown++; }
    if (i == 2000) fix(o, a, kind);
    try { o.y = o.x; } catch (e) { thrown++; }
  }
  var more = "";
  try { o.z = 1; more += "z"; } catch (e) { more += e.constructor.name; }
  try { delete o.d; more += "d"; } catch (e) { more += e.constructor.name; }
  try { a[0] = 9; more += "a"; } catch (e) { more += e.constructor.name; }
  try { a.push(4); more += "p"; } catch (e) { more += e.constructor.name; }
  return "strict " + kind + ": " + o.x + " " + o.y + " " + thrown + " " + a + " " + more;
}
for (var k = 0; k < 4; k++) out.push(sloppy(k));
for (var k = 0; k < 4; k++) out.push(strict(k));
// Objects of one shape, some frozen as they go: the others still take
// the compiled stores.
function kept() {
  var objs = [], n = 0, m = 0;
  for (var i = 0; i < 3000; i++) objs.push({ v: 0 });
  for (var r = 0; r < 2; r++) {
    for (var i = 0; i < 3000; i++) {
      var o = objs[i];
      o.v = o.v + 1;
      if (r == 0 && i % 3 == 0) Object.freeze(o);
    }
  }
  for (var i = 0; i < 3000; i++) { if (objs[i].v == 1 && i % 3 == 0) n++; if (objs[i].v == 2 && i % 3 != 0) n++; }
  for (var i = 0; i < 3000; i++) if (Object.isFrozen(objs[i]) == (i % 3 == 0)) m++;
  return "kept " + n + " " + m + " " + Object.isFrozen(objs[0]);
}
out.push(kept());
out.join("\n")
