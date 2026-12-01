// A typed array kind's prototype made a prototype by an object made from
// it (no typed array of the kind yet), after code took every typed
// array's `length` to be the builtin getter's; then it gets a `length` of
// its own, and a typed array of the kind is read: the code is dropped.
// expect: 50000 50000 50000 430000 77

// (At the top level: in a function, `xs` changing drops the code anyway.)
var xs = [[1, 2], new Float64Array(4), "abc", [5]];
function lengths() {
  var t = 0;
  for (var i = 0; i < 20000; i++) t += xs[i & 3].length;
  return t;
}
var r = [lengths(), lengths()];
Object.create(Uint16Array.prototype);
Object.defineProperty(Uint16Array.prototype, "length", { value: 77 });
r.push(lengths());
var u16 = new Uint16Array(3);
xs[3] = u16;
r.push(lengths(), u16.length);
r.join(" ");
