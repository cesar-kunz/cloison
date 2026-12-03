// RegExp.prototype.test and String.prototype.search call RegExpExec,
// which reads `exec` from the RegExp (§22.2.7.1 step 1, through
// @@search §22.2.6.12 step 7), and @@split reads `flags` through its
// getter (§22.2.6.14 step 5): a replaced one is called whatever other
// prototypes changed before or since (a class's prototype gaining and
// losing properties each time around), and after a long quiet run too.
// SpiderMonkey's answers.
// expect: 2 0 1 | 2 0 1 | 2 | 1

var out = [];
function F() {}
var re = /b/, exec = RegExp.prototype.exec, calls = 0;
function mine(s) { calls++; return exec.call(this, s); }
function churn(i) { F.prototype["x" + (i & 7)] = i; delete F.prototype["x" + ((i + 3) & 7)]; }
function round(quiet) {
  for (var i = 0; i < 300; i++) {
    if (!quiet || i < 10) churn(i);
    re.test("abc");
    "abc".search("c");
    if (i == 150) RegExp.prototype.exec = mine;
    if (i == 151) { out.push(calls); RegExp.prototype.exec = exec; calls = 0; }
  }
  out.push(calls);
  calls = 0;
  churn(1);
  RegExp.prototype.exec = mine;
  re.test("abc");
  out.push(calls > 0 ? 1 : 0, "|");
  RegExp.prototype.exec = exec;
  calls = 0;
}
round(false);
round(true);
var g = 0, d = Object.getOwnPropertyDescriptor(RegExp.prototype, "flags");
for (var i = 0; i < 200; i++) { churn(i); re.test("abc"); "abc".split(/b/); }
Object.defineProperty(RegExp.prototype, "flags", { get() { g++; return ""; } });
"abc".split(/b/);
"abc".split(/c/);
out.push(g, "|");
Object.defineProperty(RegExp.prototype, "flags", d);
churn(2);
for (var i = 0; i < 100; i++) "abc".split(/b/);
Object.defineProperty(RegExp.prototype, "flags", { get() { g = 1; return ""; } });
"abc".split(/b/);
out.push(g);
Object.defineProperty(RegExp.prototype, "flags", d);
out.join(" ");
