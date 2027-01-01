// A builtin's first property goes through a shared transition, and the
// next give it a shape of its own, which no transition leads to. Compiled
// code that saw a script's object with the first property alone must not
// take it for the shape of the builtin too: it read the builtin's second
// property from `Object.prototype`.
// expect: 8 checked; wrong: none

var wrong = [], checked = 0;
for (var g of [globalThis, $262.createRealm().global]) {
  for (var [name, o] of [["Reflect", g.Reflect], ["JSON", g.JSON], ["Atomics", g.Atomics], ["Temporal.Now", g.Temporal.Now]]) {
    var keys = Reflect.ownKeys(o), like = new g.Object(), k = keys[1];
    Object.defineProperty(like, keys[0], Object.getOwnPropertyDescriptor(o, keys[0]));
    g.Object.prototype[k] = "proto";
    var f = g.Function("o", "var x; for (var i = 0; i < 3000; i++) x = o." + k + "; return x;");
    for (var i = 0; i < 300; i++) f(like);
    checked++;
    if (f(like) !== "proto" || f(o) !== Reflect.getOwnPropertyDescriptor(o, k).value) wrong.push(name + "." + k);
    delete g.Object.prototype[k];
  }
}
checked + " checked; wrong: " + (wrong.join(" ") || "none")
