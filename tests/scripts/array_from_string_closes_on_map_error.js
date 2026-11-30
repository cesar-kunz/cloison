// Array.from of a string with a map function that throws closes the string
// iterator (ECMA-262 23.1.2.1 step 5.e.vi, IfAbruptCloseIterator): its
// `return`, looked up then (IteratorClose's GetMethod), so one the map
// function adds counts, called on the iterator, past the code point
// mapped; what the lookup or the call throws, and a non-callable `return`,
// give way to the map function's throw (IteratorClose step 5).
// SpiderMonkey, JavaScriptCore and QuickJS agree.
// expect: close,err|before:a|getter,err|err|err|next:c|done|ok

var p = Object.getPrototypeOf(""[Symbol.iterator]());
var out = [];
function run(str, f) {
  var log = [];
  try {
    Array.from(str, (v, i) => f(log, v, i));
  } catch (e) {
    log.push(e);
  }
  delete p.return;
  return log;
}
// Added while mapping.
out.push(run("ab", (log) => {
  p.return = function () { log.push("close"); return {}; };
  throw "err";
}).join());
// Added before, called on the iterator (its `this`) once.
var seen;
out.push(run("ab", (log, v, i) => {
  if (i === 0) p.return = function () { seen = this; log.push("before:" + v); };
  throw "e" + i;
}).slice(0, 1).join() + (seen && Object.getPrototypeOf(seen) === p ? "" : "?"));
// A getter that throws: the map function's error wins.
var log3 = run("ab", (log) => {
  Object.defineProperty(p, "return", { configurable: true, get() { log.push("getter"); throw "getter"; } });
  throw "err";
});
out.push(log3.join());
// A return that throws, and one not callable.
out.push(run("ab", () => {
  p.return = function () { throw "return"; };
  throw "err";
}).join());
out.push(run("ab", () => {
  p.return = 1;
  throw "err";
}).join());
// The iterator is past the code point mapped: `next` gives the one after
// (a surrogate pair is one).
var next;
run("😀bc", (log, v, i) => {
  if (i === 1) {
    p.return = function () { next = this.next().value; };
    throw "err";
  }
});
out.push("next:" + next);
// No map function error, no close.
var closed = false;
p.return = function () { closed = true; };
Array.from("abc", (v) => v);
delete p.return;
out.push(closed ? "closed" : "done");
// Compiled.
var ok = true;
for (var k = 0; k < 2000; k++) ok = ok && Array.from("xyz", (v) => v + v).join() === "xx,yy,zz";
out.push(ok ? "ok" : "no");
out.join("|");
