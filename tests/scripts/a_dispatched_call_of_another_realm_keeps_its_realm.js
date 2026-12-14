// A call site bound to this realm's function and then given another
// realm's dispatches to it: through the runtime, which swaps the realms
// around its frame, and not by a direct call, whose frame would hold this
// realm's intrinsics and write this realm's global as a sloppy callee's
// `this`. The site must be bound first for the dispatch to be reached, so
// this one is driven with a function of this realm before.
// expect: theirs,theirs,mine

var other = $262.createRealm();
other.evalScript('var tag = "theirs"; 0');
var tag = "mine";
// (Big enough not to be inlined, small enough to compile and be called
// directly.)
var body = "";
for (var k = 0; k < 60; k++) body += "x += " + k + "; ";
var mine = new Function("var x = 0; " + body + " return this.tag;");
var theirs = other.evalScript("(function () { var x = 0; " + body + " return this.tag; })");
function drive(f, n) { var s = ""; for (var i = 0; i < n; i++) s = f(); return s; }
drive(mine, 5000);
[drive(theirs, 5000), drive(theirs, 5000), drive(mine, 5000)].join()
