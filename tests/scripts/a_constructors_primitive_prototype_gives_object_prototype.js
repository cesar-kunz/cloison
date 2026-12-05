// `new f` whose `f.prototype` is a primitive (a string, a symbol, a
// BigInt: cells, as objects are) gives an object of Object.prototype
// (OrdinaryCreateFromConstructor), interpreted and compiled.
// expect: true,true,true
function S() { this.a = 1; }
function run(p) { S.prototype = p; var o = new S(); return Object.getPrototypeOf(o) === Object.prototype && o.a === 1; }
var all = true;
for (var i = 0; i < 3000; i++) all = all && run("str") && run(Symbol("s")) && run(10n);
S.prototype = { q: 2 };
[all, new S().q === 2, Object.getPrototypeOf(new S()) === S.prototype].join(",");
