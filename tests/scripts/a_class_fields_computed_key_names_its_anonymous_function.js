// A class field's anonymous function, arrow or class initializer is named
// after the field's key, a computed one too (ECMA-262 15.7.10
// ClassFieldDefinitionEvaluation keeps the key as the initializer's
// [[ClassFieldInitializerName]], given to NamedEvaluation): the key's
// string, a symbol's description in brackets; but not a function or
// class with a name of its own, a parenthesized comma's value, or a
// class with a static `name`. Static fields as well. SpiderMonkey's and
// JSC's answers (V8 lets the key replace a static `name` method).
//
// An anonymous class is named before its static fields and blocks run
// (15.7.14 ClassDefinitionEvaluation calls SetFunctionName before it
// defines the class's elements), so they see the key's name; and a
// static `name` element of its own, a method or a field (an empty
// string too), replaces it. An object literal's computed key names its
// value the same way (13.2.5.5 PropertyDefinitionEvaluation).
// SpiderMonkey's answers (JSC's static code sees no name).
// expect: ["f","g","a","aa","C","5","[s]","named","","function","st","1.5"] ["x","x","sx","4","[t]","[t]","","","function","q","y","y","[t]","","function","2"]

var s = Symbol("s");
var k = "a";
class A {
  ["f"] = function () {};
  ["g"] = function* () {};
  [k] = () => {};
  [k + k] = async () => {};
  ["C"] = class {};
  [2 + 3] = function () {};
  [s] = () => {};
  ["n"] = function named() {};
  ["v"] = (0, function () {});
  ["w"] = class { static name() {} };
  static ["st"] = () => {};
  static [1.5] = class {};
}
var o = new A();
var first = JSON.stringify([o.f.name, o.g.name, o.a.name, o.aa.name, o.C.name, o[5].name, o[s].name, o.n.name,
  o.v.name, typeof o.w.name, A.st.name, A[1.5].name]);

var t = Symbol("t");
var u = Symbol();
var seen = [];
class B {
  ["x"] = class { static seen = this.name; };
  static ["sx"] = class { static { seen.push(this.name); } };
  [2 * 2] = class { static seen = this.name; };
  [t] = class { static seen = this.name; };
  [u] = class { static seen = this.name; };
  ["e"] = class { static name = ""; };
  ["m"] = class { static name() {} };
  ["q"] = class { static ["name"] = "q"; };
}
var b = new B();
var lit = {
  ["y"]: class { static seen = this.name; },
  [t]: class { static seen = this.name; },
  ["e"]: class { static name = ""; },
  ["m"]: class { static name() {} },
  [1 + 1]: class { static seen = this.name; },
};
var second = JSON.stringify([b.x.seen, b.x.name, seen[0], b[4].seen, b[t].seen, b[t].name, b[u].seen, b.e.name,
  typeof b.m.name, b.q.name, lit.y.seen, lit.y.name, lit[t].seen, lit.e.name, typeof lit.m.name, lit[2].seen]);
first + " " + second;
