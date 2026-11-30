// A `for (let/const pattern in obj)` head's names are not initialized
// while `obj` is evaluated (ForIn/OfHeadEvaluation steps 2-3): a closure
// made there throws when it reads one, ever after; the body's closures
// see each iteration's value.
// expect: ReferenceError,ReferenceError,ReferenceError,ReferenceError,ReferenceError,ReferenceError,i:a,ReferenceError,ReferenceError

var out = [];
function t(f) { try { out.push(f()); } catch (e) { out.push(e.name); } }
var p;
for (let [x] in { i: p = () => x });
t(p);
for (let { length: x } in { i: p = () => x });
t(p);
for (const [x, _ = 0] in { i: p = function () { typeof x; } });
t(p);
function direct() { for (let [x] in x); }
t(direct);
function withEval() { for (const [x] in (eval(""), x)); }
t(withEval);
var q = [];
for (let [x] in { i: q.push(() => x), ab: 1 }) q.push(() => x);
t(q[0]);
out.push(q.slice(1).map(f => f()).join(":"));
function* g() { var p; for (let [x] in { i: p = () => x }) yield 1; yield p; }
t([...g()][1]);
function h() { var p; for (let [x] in { i: p = () => x }) eval(""); return p; }
t(h());
out.join();
