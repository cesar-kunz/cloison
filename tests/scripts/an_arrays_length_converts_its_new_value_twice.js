// ArraySetLength converts the new length twice, ToUint32 then ToNumber
// (steps 3-4), an object's `valueOf` running each time: for a store and
// for `defineProperty`, of an array of holes too; before a read-only
// length's check for `defineProperty`, not at all for a store to it
// (OrdinarySet fails first). A conversion that throws stops there. The
// length's attributes are read after the conversions (step 7): a
// `valueOf` making it read-only fails the change, for `defineProperty`,
// `Reflect.set`, `defineProperties` and a store; and a bad length is a
// RangeError before a `configurable: true` is refused.
// expect: 2,2,2,2,2,2 TypeError:2 0 RangeError:2 TypeError:1 TypeError:3,false false:3 false:3 TypeError:3 TypeError:3,[1,2,3] 3 RangeError RangeError

var r = [], t = [], n = 0, len = { valueOf() { n++; return 0; } };
function count(f) { n = 0; f(); return n; }
for (var i = 0; i < 2; i++) {
  r.push(count(() => { [].length = len; }));
  r.push(count(() => { Object.defineProperty([], "length", { value: len }); }));
  r.push(count(() => { var a = [1, , 3]; a.x = 1; a.length = len; }));
}
var frozen = Object.freeze([1, 2]);
n = 0;
try { Object.defineProperty(frozen, "length", { value: len }); } catch (e) { t.push(e.constructor.name + ":" + n); }
t.push(count(() => { frozen.length = len; }));
var bad = { valueOf() { n++; return 1.5; } };
n = 0;
try { [].length = bad; } catch (e) { t.push(e.constructor.name + ":" + n); }
var once = { valueOf() { n++; throw new TypeError(); } };
n = 0;
try { Object.defineProperty([], "length", { value: once }); } catch (e) { t.push(e.constructor.name + ":" + n); }
function readOnly(a, n) {
  return { valueOf() { Object.defineProperty(a, "length", { writable: false }); return n; } };
}
var a = [1, 2, 3];
try { Object.defineProperty(a, "length", { value: readOnly(a, 1) }); } catch (e) { t.push(e.name + ":" + a.length + "," + Object.getOwnPropertyDescriptor(a, "length").writable); }
a = [1, 2, 3];
t.push(Reflect.set(a, "length", readOnly(a, 0)) + ":" + a.length);
a = [1, 2, 3];
t.push(Reflect.defineProperty(a, "length", { value: readOnly(a, 3), writable: true }) + ":" + a.length);
a = [1, 2, 3];
try { Object.defineProperties(a, { length: { value: readOnly(a, 1) } }); } catch (e) { t.push(e.name + ":" + a.length); }
a = [1, 2, 3];
try { (function () { "use strict"; a.length = { valueOf() { Object.freeze(a); return 1; } }; })(); } catch (e) { t.push(e.name + ":" + a.length + "," + JSON.stringify(a)); }
a = [1, 2, 3];
a.length = readOnly(a, 0);
t.push(a.length);
for (var k of ["configurable", "enumerable"]) {
  try { Object.defineProperty([], "length", { value: -1, [k]: true }); } catch (e) { t.push(e.name); }
}
r + " " + t.join(" ");
