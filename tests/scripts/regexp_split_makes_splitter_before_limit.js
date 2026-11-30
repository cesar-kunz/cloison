// RegExp.prototype[@@split] reads the species and makes its splitter
// (ES2025 22.2.6.14 steps 4-8) before it converts the limit (step 11): what
// the limit's conversion changes of the RegExp's constructor, its species,
// its own `exec` or its program (`compile`) doesn't change the splitter,
// a copy made before; what it changes of RegExp.prototype.exec, which the
// splitter reads at each match (RegExpExec), does. Through
// String.prototype.split, with an object receiver, and called directly.
// SpiderMonkey, JavaScriptCore and QuickJS agree.
// expect: limit|a,b|limit|a,b|limit|a,b|own exec unused:a,b|compiled:a,b|proto exec:2,axb|direct:limit,a,b|recv:a,b|0

var out = [];
function species(log, f) {
  return { [Symbol.species]: function () { log.push("species"); return f(); } };
}
// A constructor with a species set by the limit's conversion.
var r = /x/, log = [];
var res = "axb".split(r, { valueOf() {
  log.push("limit");
  r.constructor = species(log, () => /x/y);
  return 10;
} });
out.push(log.join(), res.join());
// A species that would throw.
r = /x/;
log = [];
res = "axb".split(r, { valueOf() {
  log.push("limit");
  r.constructor = species(log, () => { throw "species"; });
  return 10;
} });
out.push(log.join(), res.join());
// A species that would split by something else.
r = /x/;
log = [];
res = "axb".split(r, { valueOf() {
  log.push("limit");
  r.constructor = species(log, () => /b/y);
  return 10;
} });
out.push(log.join(), res.join());
// The RegExp's own exec, added by the limit: the splitter has none.
r = /x/;
res = "axb".split(r, { valueOf() {
  r.exec = function () { throw "own exec"; };
  return 10;
} });
out.push("own exec unused:" + res.join());
// Compiled by the limit: the splitter has the program from before.
r = /x/;
res = "axb".split(r, { valueOf() {
  r.compile("b");
  return 10;
} });
out.push("compiled:" + res.join());
// RegExp.prototype.exec replaced by the limit: the splitter calls it.
var exec = RegExp.prototype.exec, calls = 0;
r = /x/;
res = "axb".split(r, { valueOf() {
  RegExp.prototype.exec = function (s) { calls++; return null; };
  return 10;
} });
RegExp.prototype.exec = exec;
out.push("proto exec:" + (calls > 0 ? 2 : 0) + "," + res.join());
// Called directly.
r = /x/;
log = [];
res = RegExp.prototype[Symbol.split].call(r, "axb", { valueOf() {
  log.push("limit");
  r.constructor = species(log, () => /b/y);
  return 10;
} });
out.push("direct:" + log.join() + "," + res.join());
// An object receiver, and an object limit.
r = /x/;
res = String.prototype.split.call({ toString() { return "axb"; } }, r, { valueOf() {
  r.constructor = species(log, () => { throw "species"; });
  return 10;
} });
out.push("recv:" + res.join());
// A limit converted to 0: the splitter was still made first (steps 8, 12).
r = /x/;
var made = 0;
r.constructor = { [Symbol.species]: function (p, f) { made++; return new RegExp(p, f); } };
res = "axb".split(r, { valueOf() { return made === 1 ? 0 : 5; } });
out.push(res.length);
out.join("|");
