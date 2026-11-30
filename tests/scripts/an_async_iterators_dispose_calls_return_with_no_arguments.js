// %AsyncIteratorPrototype%[@@asyncDispose] step 6.a: Call(return, O, « »).
// expect: 0 true
async function* g() {}
const AIP = Object.getPrototypeOf(Object.getPrototypeOf(g.prototype));
const it = Object.create(AIP);
let n = -1, called = false;
it.return = function () { n = arguments.length; called = true; return {}; };
it[Symbol.asyncDispose]();
`${n} ${called}`;
