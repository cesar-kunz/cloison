// A compiled call site bound to a strict method that doesn't read `this`
// (so not guarded for a primitive receiver) went on to call other
// functions through its dispatch table: a sloppy method of a primitive
// reached from it got the primitive itself as `this`, where it sees it
// boxed (OrdinaryCallBindThis, step 6.b: ToObject). A strict one keeps
// it unboxed (step 5). The same through `f.call` and `f.apply`.
// expect: s:object n:object b:object y:object g:object | s:string n:number b:object y:object g:object | object

class C { m() { return 10; } }
var kinds = [new C(), "abc", 5, 1.5, true, Symbol("s"), 7n];
function run(rs, n) {
  var seen = {};
  for (var i = 0; i < n; i++) {
    var x = rs[i % rs.length].m();
    if (x !== 10) seen[x] = true;
  }
  return Object.keys(seen).join(" ");
}
run([new C(), new C()], 5000);
String.prototype.m = function () { return "s:" + typeof this; };
Number.prototype.m = function () { return "n:" + typeof this; };
Boolean.prototype.m = function () { return "b:" + typeof this; };
Symbol.prototype.m = function () { return "y:" + typeof this; };
BigInt.prototype.m = function () { return "g:" + typeof this; };
var sloppy = run(kinds, 20000);
String.prototype.m = function () { "use strict"; return "s:" + typeof this; };
Number.prototype.m = function () { "use strict"; return "n:" + typeof this; };
var strict = run(kinds, 20000);

function noThis() { "use strict"; return 10; }
function calls(fs, n) {
  var seen = {};
  for (var i = 0; i < n; i++) {
    var f = fs[i % fs.length], r = kinds[1 + i % 6];
    var x = f.call(r), y = f.apply(r, []);
    if (x !== 10) seen[x] = true;
    if (y !== 10) seen[y] = true;
  }
  return Object.keys(seen).join(" ");
}
calls([noThis], 5000);
sloppy + " | " + strict + " | " + calls([noThis, function () { return typeof this; }], 20000);
