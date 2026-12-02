// A derived class's implicit constructor passes its arguments list to
// its parent's as it is, unlike `constructor(...args) { super(...args); }`
// would: Array.prototype[Symbol.iterator] is not used (ECMA-262 15.7.14
// ClassDefinitionEvaluation, the default constructor's Construct(func,
// args, NewTarget)).
// expect: 1,2,3 0 0
var called = 0;
var saved = Array.prototype[Symbol.iterator];
Array.prototype[Symbol.iterator] = function () { called++; return saved.call(this); };
class A { constructor(...a) { this.a = a.join(); } }
class B extends A {}
var b = new B(1, 2, 3);
var before = called;
Array.prototype[Symbol.iterator] = saved;
b.a + " " + before + " " + B.length;
