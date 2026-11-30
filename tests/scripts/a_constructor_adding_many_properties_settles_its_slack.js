// A constructor that adds a property a statement makes its objects'
// shapes a chain of transitions as long as its body; settling its slack
// (`vm::shrink_root`, once some objects are made) walked the chain by
// recursing, a call a shape, and overflowed the native stack: a 2 MiB
// thread's at 50000, the main thread's at 300000. A worklist now.
// release only: compiling a constructor of 50000 statements, slow in a debug build
// stress slow: 50000 properties a collection's safepoints apart
// expect: 50000,40,49999

var N = 50000;
var body = "";
for (var i = 0; i < N; i++) body += "this.p" + i + " = " + i + ";\n";
var C = Function(body);
var xs = [];
for (var k = 0; k < 40; k++) xs.push(new C());
[Object.keys(xs[0]).length, xs.length, xs[39].p49999].join();
