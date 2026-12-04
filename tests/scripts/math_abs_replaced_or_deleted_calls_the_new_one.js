// A call compiled as `Math.abs` inline calls whatever `Math.abs` is once
// it is replaced or deleted mid-run (a `TypeError` then), and another
// realm's `Math.abs` is called there, its replacement there only.
// Expected values from V8 (SpiderMonkey's shell has no `ShadowRealm`).
// expect: 30000,30000,r-1,TypeError,30000,8,7,7,7

function h(x) { return Math.abs(x); }
function hot(x) { var r = 0; for (var i = 0; i < 30000; i++) r += h(x); return r; }
function hotd(x) { var r = 0; for (var i = 0; i < 30000; i++) r += Math.abs(x * 0.5) * 2; return r; }
var out = [hot(-1), hotd(-1)];
var abs = Math.abs;
Math.abs = function (x) { return "r" + x; };
out.push(h(-1));
delete Math.abs;
try { hot(-1); out.push("no error"); } catch (e) { out.push(e.constructor.name); }
Math.abs = abs;
out.push(hot(-1));
var r = new ShadowRealm();
var ra = r.evaluate('(x) => { var s = 0; for (var i = 0; i < 3000; i++) s = Math.abs(x); return s; }');
out.push(ra(-8));
r.evaluate('Math.abs = function (x) { return 7; }; 0');
out.push(ra(-8), Math.abs(-7), r.evaluate('Math.abs(-1)'));
out.join()
