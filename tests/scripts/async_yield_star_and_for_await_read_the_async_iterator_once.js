// `yield*` in an async generator and `for await` get their iterator by
// GetIterator(obj, async) (ECMA-262 7.4.3, 15.5.5, 14.7.5.6), which reads
// `obj[Symbol.asyncIterator]` once, by GetMethod, then calls what it
// read; only without one does it read `Symbol.iterator`, once too. A
// method neither callable nor undefined throws, without that fallback.
// (All before the first await: the log is complete when the script
// ends.) SpiderMonkey's, JSC's and V8's answers.
// expect: get async,call async,next,get async,call async,next,get async,get sync,call sync,next,get async,get sync,call sync,next,get async,get async
var log = [];
function iterable(method) {
  var o = {};
  Object.defineProperty(o, Symbol.asyncIterator, { get() {
    log.push("get async");
    return method === "async" ? function () { log.push("call async"); return it; } : method;
  } });
  Object.defineProperty(o, Symbol.iterator, { get() {
    log.push("get sync");
    return function () { log.push("call sync"); return it; };
  } });
  var it = { next() { log.push("next"); return { done: true }; } };
  return o;
}
async function* g(o) { yield* o; }
async function loop(o) { for await (var x of o); }
for (var method of ["async", undefined, true]) {
  g(iterable(method)).next().catch(() => 0);
  loop(iterable(method)).catch(() => 0);
}
log.join();
