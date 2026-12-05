// `Generator.prototype.next`, `return` and `throw` validate their
// receiver as a sync generator (GeneratorValidate, ECMA-262 27.5.3.2):
// an async generator, of the same class inside the engine, is a
// TypeError, not one they drive synchronously; so is one a loop steps
// with the sync `next` it was given, warmed past the compiler's
// thresholds; it never runs.
// expect: TypeError TypeError TypeError TypeError 0 true

var GP = Object.getPrototypeOf(function* () {}).prototype;
var ran = 0;
async function* ag() { ran++; yield 1; }
var out = [];
for (var m of ["next", "return", "throw"]) {
  try {
    GP[m].call(ag(), 1);
    out.push("ran");
  } catch (e) {
    out.push(e.constructor.name);
  }
}
var last = "none";
for (var i = 0; i < 300; i++) {
  var g = ag();
  g.next = GP.next;
  try {
    for (var x of { [Symbol.iterator]: () => g }) last = "iterated";
  } catch (e) {
    last = e.constructor.name;
  }
}
out.push(last, ran, GP.next.call(function* () { yield 7; }()).value === 7);
out.join(" ")
