// JSON.parse nests as deep as the heap allows, not the native stack: it
// recursed once per level and threw a RangeError at about 3,400 levels,
// where V8, SpiderMonkey and JSC parse 200,000. With a reviver the
// walk still recurses, so it throws (a RangeError, not a crash: the parse
// records of 300,000 levels were dropped by recursing too, and overflowed
// the stack). Stringifying as deep throws a RangeError as well.
// expect: 100000 100000:1 RangeError RangeError [[1,{"a":[2]}],{}] SyntaxError SyntaxError

function err(f) {
  try {
    f();
    return "none";
  } catch (e) {
    return e.constructor.name;
  }
}
var d = 100000;
var a = JSON.parse("[".repeat(d) + "]".repeat(d));
var n = 0;
for (var v = a; v.length; v = v[0]) n++;
var o = JSON.parse('{"a":'.repeat(d) + "1" + "}".repeat(d));
var m = 0;
for (v = o; typeof v == "object"; v = v.a) m++;
var deep = 300000;
[
  n + 1,
  m + ":" + v,
  err(() => JSON.parse("[".repeat(deep) + "]".repeat(deep), (k, x) => x)),
  err(() => JSON.stringify(a)),
  JSON.stringify(JSON.parse(' [ [1, {"a" : [2]}] , { } ] ')),
  err(() => JSON.parse("[".repeat(d) + "]".repeat(d - 1))),
  err(() => JSON.parse("[".repeat(d) + "]".repeat(d + 1))),
].join(" ");
