// A sync generator's `yield*` yields each inner result object as it is
// (GeneratorYield(innerResult), ECMA-262 15.5.5 step 7.a.vi, and the
// `throw` step's too): its other properties kept, its `value` getter
// not run; only the last, done, result's `value` is read, and a yield
// of the generator's own still makes a fresh result. Expected value from
// SpiderMonkey and V8.
// expect: next:undefined N 0 done+extra+value next:y N 0 false throw:e T 0 return:q {"value":"Rq","done":true} 0 {"value":"V","done":true} 1 1,2 {"value":7,"done":false} {"value":8,"done":false} {"done":true} 3 0,1,2
var out = [];
var n = 0;
function mk(extra) {
  return { done: false, extra, get value() { n++; return 1; } };
}
var inner = {
  [Symbol.iterator]() { return this; },
  next(v) { out.push("next:" + v); return mk("N"); },
  throw(e) { out.push("throw:" + e); return mk("T"); },
  return(v) { out.push("return:" + v); return { done: true, value: "R" + v }; },
};
function* g() { var r = yield* inner; out.push("r:" + r); return "end"; }
var it = g();
var a = it.next("x");
out.push(a.extra, n, Object.keys(a).join("+"));
var b = it.next("y");
out.push(b.extra, n, a === b);
var c = it.throw("e");
out.push(c.extra, n);
var d = it.return("q");
out.push(JSON.stringify(d), n);
var inner2 = { [Symbol.iterator]() { return this; }, next() { return { done: true, get value() { n++; return "V"; } }; } };
function* h() { var r = yield* inner2; return r; }
var e = h().next();
out.push(JSON.stringify(e), n);
function* k() { yield 1; yield 2; }
function* k2() { yield* k(); }
out.push([...k2()].join());
function* m() { yield* [7]; yield 8; }
var mi = m();
out.push(JSON.stringify(mi.next()), JSON.stringify(mi.next()), JSON.stringify(mi.next()));
var cnt = 0;
var inner3 = { [Symbol.iterator]() { var i = 0; return { next() { return i < 3 ? { done: false, value: i++, extra: 1 } : { done: true }; } }; } };
function* p() { yield* inner3; }
for (var x of p()) cnt += x;
out.push(cnt, [...p()].join());
out.join(" ");
