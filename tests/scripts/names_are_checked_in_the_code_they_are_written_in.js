// An identifier's early errors depend on the code it is written in
// (ECMA-262 13.1.1, 12.7.2): no reserved word, even escaped (`enum`
// too); in strict code none of `implements`, `interface`, `let`,
// `package`, `private`, `protected`, `public`, `static`, `yield`, nor a
// binding or simple assignment target `eval` or `arguments` (catch
// parameters, patterns, arrow parameters, `++`, `for`-`in`/`of` heads
// included); `yield` not with [Yield], `await` not with [Await]. A
// class's name is strict code (11.2.2); a function expression's name is
// in its own [Yield, Await], a declaration's in the enclosing code's
// (15.2, 15.5); an arrow's parameters in the enclosing code's (15.3),
// with a class static block's `await` rule. No contextual keyword is
// escaped (`get`, `set`, `async`, `static`, `new.target`'s `target`).
// SpiderMonkey's and V8's answers (JSC's but for `for (eval in {})`).
// expect: errors: all SyntaxError | fine: all accepted

function check(src) {
  try { Function(src); return "ok"; } catch (e) { return e instanceof SyntaxError ? "E" : "?" + e; }
}

var errors = [
  "var enum;",
  "var \\u0065num;",
  "({ enum });",
  "'use strict'; var let;",
  "'use strict'; var l\\u0065t;",
  "'use strict'; ({ let });",
  "'use strict'; implements => 1;",
  "'use strict'; yield => 1;",
  "class let {}",
  "class yield {}",
  "class static {}",
  "class l\\u0065t {}",
  "(class st\\u0061tic {});",
  "class eval {}",
  "'use strict'; (eval) => 1;",
  "'use strict'; arguments => 1;",
  "'use strict'; async (eval) => 1;",
  "'use strict'; async arguments => 1;",
  "(package) => { 'use strict'; };",
  "function f(static) { 'use strict'; }",
  "function yield() { 'use strict'; }",
  "'use strict'; try {} catch (eval) {}",
  "'use strict'; try {} catch ([arguments]) {}",
  "'use strict'; let [arguments] = [];",
  "'use strict'; var { eval } = {};",
  "'use strict'; [eval] = [];",
  "'use strict'; ({ eval } = {});",
  "'use strict'; ({ a: arguments = 1 } = {});",
  "'use strict'; for ([eval] of []);",
  "'use strict'; for ({ arguments } in {});",
  "'use strict'; for (eval in {});",
  "'use strict'; ++eval;",
  "'use strict'; arguments--;",
  "'use strict'; for (let in {});",
  "function* g() { (function* yield() {}); }",
  "(async function await() {});",
  "(async function* yield() {});",
  "function* g() { (yield) => 1; }",
  "async (x = (await) => 1) => 1;",
  "class C { static { (await) => 1; } }",
  "class C { static { ((x = await) => 1); } }",
  "({ \\u0067et x() {} });",
  "({ s\\u0065t x(v) {} });",
  "({ \\u0061sync x() {} });",
  "class C { st\\u0061tic m() {} }",
  "class C { \\u0061sync *m() {} }",
  "new.t\\u0061rget;",
];
var fine = [
  "var let, yield, static, l\\u0065t; ({ let, yield, static });",
  "eval = 1; [arguments] = []; ++eval; try {} catch (eval) {}",
  "(eval) => 1; async (arguments) => 1;",
  "function* g() { (function yield() {}); }",
  "async function f() { (function await() {}); }",
  "async function f() { (function* await() {}); }",
  "class C { static { () => { var await; }; } }",
  "var o = { \\u0067et: 1, s\\u0065t() {}, \\u0061sync: 2, enum: 3, \\u0065num: 4 }; o.enum;",
  "class C { \\u0067et() {} st\\u0061tic() {} static async() {} static get() {} }",
  "({ get x() {}, set x(v) {}, async m() {}, get() {}, set() {}, async() {} });",
  "'use strict'; var o = { eval: 1 }; ({ eval: o.x } = o); ({ eval() {}, arguments() {} });",
  "(function eval() {}); function arguments() {}",
  "new.target;",
];

function wrong(list, want) {
  var bad = list.filter((s) => check(s) !== want);
  return bad.length ? bad.join(", ") : null;
}
"errors: " + (wrong(errors, "E") || "all SyntaxError") + " | fine: " + (wrong(fine, "ok") || "all accepted");
