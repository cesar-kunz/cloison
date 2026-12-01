// Compiled code that relied on a prototype sees it change in the same
// call that first moved the prototype epochs some other way: a prototype
// array going far, or dense again (which drops no code by itself, so must
// not void the marks the running code left). And a typed array kind's
// prototype that becomes one after code took every typed array's `length`
// to be the builtin getter's (by its first typed array), then gets a
// `length` of its own.
// expect: 0 2|0 2|50000 50000 50000 540000 99

var out = [];

function marks(goFar) {
  function A() {}
  A.prototype.m = 1;
  function B() {}
  B.prototype = Object.create(A.prototype);
  var b = new B();
  var PA = [1, 2, 3];
  Object.create(PA);
  if (!goFar) PA[4000000] = 1;
  function change(i) {
    if (i === 15200) {
      if (goFar) PA[4000000] = 1;
      else PA.length = 4;
      B.prototype.m = 2;
    }
  }
  function run() {
    var bad = 0;
    for (var i = 0; i < 20000; i++) {
      if (i % 400 === 0) [i].forEach(change);
      if (b.m !== (i < 15200 ? 1 : 2)) bad++;
    }
    return bad;
  }
  return run() + " " + b.m;
}
out.push(marks(true), marks(false));

// (At the top level: in a function, `xs` changing drops the code anyway.)
var xs = [[1, 2], new Float64Array(4), "abc", [5]];
function lengths() {
  var t = 0;
  for (var i = 0; i < 20000; i++) t += xs[i & 3].length;
  return t;
}
var r = [lengths(), lengths()];
var i16 = new Int16Array(3);
Object.defineProperty(Int16Array.prototype, "length", { value: 99 });
r.push(lengths());
xs[3] = i16;
r.push(lengths(), i16.length);
out.push(r.join(" "));

out.join("|");
