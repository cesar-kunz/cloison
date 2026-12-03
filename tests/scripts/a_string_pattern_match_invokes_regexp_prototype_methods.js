// With a string pattern (or null, undefined, or a RegExp without its
// own method, converted), String.prototype.match, matchAll and search
// create a RegExp and Invoke its @@match, @@matchAll or @@search
// (§22.1.3.13, §22.1.3.14, §22.1.3.21 steps 4-5), which reads
// `RegExp.prototype`'s method and, through it, its `exec` and flags'
// getters: a replaced one is called, a deleted one a TypeError. And
// put back, the builtins again. SpiderMonkey's answers.
// expect: b 2 | exec exec | b 2 | global | mine s | it it | TypeError | b 1

var out = [], log = [];
out.push("abc".match("b")[0], "abc".search("c"));
var exec = RegExp.prototype.exec;
RegExp.prototype.exec = function (s) { log.push("exec"); return exec.call(this, s); };
"abc".match("b");
"abc".search("c");
out.push("|", log.join(" "), "|");
RegExp.prototype.exec = exec;
log = [];
out.push("abc".match("b")[0], "abc".search("c"), "|");
var global = Object.getOwnPropertyDescriptor(RegExp.prototype, "global");
Object.defineProperty(RegExp.prototype, "global", { get() { log.push("global"); return false; }, configurable: true });
"abc".match("b");
Object.defineProperty(RegExp.prototype, "global", global);
out.push(log.join(" "), "|");
var m = RegExp.prototype[Symbol.match], s = RegExp.prototype[Symbol.search];
RegExp.prototype[Symbol.match] = function () { return "mine"; };
RegExp.prototype[Symbol.search] = function () { return "s"; };
out.push("abc".match("b"), "abc".search("b"), "|");
RegExp.prototype[Symbol.match] = m;
RegExp.prototype[Symbol.search] = s;
var all = RegExp.prototype[Symbol.matchAll];
RegExp.prototype[Symbol.matchAll] = function () { return "it"; };
var re = /./g;
re[Symbol.matchAll] = undefined;
out.push("a".matchAll(null), "abc".matchAll(re), "|");
delete RegExp.prototype[Symbol.matchAll];
try { "abc".matchAll(/b/g); out.push("no error"); } catch (e) { out.push(e.constructor.name); }
RegExp.prototype[Symbol.matchAll] = all;
out.push("|", "abc".match("b")[0], "abc".search("b"));
out.join(" ");
