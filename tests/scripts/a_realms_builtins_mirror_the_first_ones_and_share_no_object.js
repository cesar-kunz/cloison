// The realms share what their builtins are made from (the natives' code,
// the names, the sizes of the slot tables), by each one's place in the
// order they are made in. A walk of everything reachable from two
// realms' globals, side by side: the same keys in the same order, the
// same attributes, `name`s and `length`s, and not one object of both.
// expect: true,0,0

function walk(a, b) {
  var twin = new Map(), todo = [[a, b, "global"]], differ = [], shared = [];
  while (todo.length) {
    var [x, y, path] = todo.pop();
    if (Object(x) !== x || Object(y) !== y) {
      if (!Object.is(x, y)) differ.push(path);
      continue;
    }
    if (twin.has(x)) {
      if (twin.get(x) !== y) differ.push(path + " (identity)");
      continue;
    }
    twin.set(x, y);
    if (x === y) { shared.push(path); continue; }
    if (typeof x !== typeof y) differ.push(path + " (typeof)");
    todo.push([Object.getPrototypeOf(x), Object.getPrototypeOf(y), path + ".__proto__"]);
    var kx = Reflect.ownKeys(x), ky = Reflect.ownKeys(y);
    if (kx.length !== ky.length || kx.some((k, i) => k !== ky[i])) { differ.push(path + " (keys)"); continue; }
    for (var k of kx) {
      var p = path + "." + String(k);
      var dx = Object.getOwnPropertyDescriptor(x, k), dy = Object.getOwnPropertyDescriptor(y, k);
      for (var f of ["writable", "enumerable", "configurable"]) if (dx[f] !== dy[f]) differ.push(p + " " + f);
      for (var f of ["value", "get", "set"]) if (f in dx || f in dy) todo.push([dx[f], dy[f], p + "/" + f]);
    }
  }
  return [twin.size > 800, differ.length ? differ.slice(0, 9).join("; ") : 0, shared.length ? shared.slice(0, 9).join("; ") : 0];
}
// (Two new realms: this one's global has this script's own bindings. The
// first is changed before the second is made, which must not show; a
// third is made after collections.)
var spoilt = $262.createRealm().global;
spoilt.Array.prototype.push.name;
delete spoilt.Array.prototype.push.name;
Object.defineProperty(spoilt.Math.max, "length", { value: 9 });
delete spoilt.Temporal;
delete spoilt.Math.sumPrecise;
var one = $262.createRealm().global;
$262.gc();
$262.gc();
var two = $262.createRealm().global;
walk(one, two).join()
