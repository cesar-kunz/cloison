// A call whose receiver turns between an array and a string, its method
// found in each one's prototype chain, the string's a sloppy function
// reading `this`, which it sees boxed. Compiled, the call was inlined
// for both methods, dispatching on the receiver's shape with the load
// of the method dropped; the string's case left to the interpreter at
// the call to box `this`, which then called what the method's register
// held before (the array's method, or another object: a TypeError).
// expect: ok

var receivers = [[1, 2], 'abc'];
Array.prototype.m = function () { return 'array'; };
Object.prototype.m = function () { return typeof this; };
function run() {
  var out = [];
  for (var i = 0; i < 4000; i++) {
    var r = receivers[i & 1];
    var v = r.m();
    if (v !== (i & 1 ? 'object' : 'array')) { out.push(i + ':' + v); if (out.length > 5) break; }
  }
  return out.join(' ') || 'ok';
}
run();
