// A function's `length` and `name` are its first properties
// (OrdinaryFunctionCreate's SetFunctionLength, then SetFunctionName,
// before MakeConstructor's `prototype`), and redefining a property keeps
// its place in OrdinaryOwnPropertyKeys (§10.1.11.1 step 3): by
// defineProperty, or a class's static `name` or `length` member. Made
// enumerable, it is listed by Object.keys in that place. Deleted and
// added again, it is a new property: listed last. V8's, JSC's and
// QuickJS's answers.
// expect: length,name,prototype length,name,prototype,m length,name,prototype length,a length,prototype,b,name length,name,prototype

function f() {}
Object.defineProperty(f, "name", { value: "g" });
class C { static name() {} static m() {} }
class D { static get length() { return 1; } }
var fn = () => {};
fn.a = 1;
Object.defineProperty(fn, "length", { enumerable: true });
function h() {}
delete h.name;
h.b = 1;
Object.defineProperty(h, "name", { value: "x" });
function k() {}
Object.defineProperty(k, "length", { value: 3 });
Object.defineProperty(k, "name", { value: "z" });
[Reflect.ownKeys(f), Object.getOwnPropertyNames(C), Reflect.ownKeys(D), Object.keys(fn), Reflect.ownKeys(h), Reflect.ownKeys(k)].join(" ");
