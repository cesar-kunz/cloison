// A super property is a simple assignment target (AssignmentTargetType
// ~simple~), as `o.x` is: a logical assignment's (§13.15.1), a
// destructuring's (§13.15.5.1) and a `for … in`/`of`'s (§14.7.5.1)
// target, not refused by the parser. The key is evaluated once,
// before the value; the same in an arrow and a direct `eval` in a method.
// (A super property is read from the prototype, but stored to `this`.)
// The expected value is SpiderMonkey's and JavaScriptCore's.
// expect: 5|6|6|8|9|{"q":1}|10|k|11|1,2|key,value,again,not,2|1,false|8,8|a,b|3|4

var out = [];
class A { get g() { return 1; } }
class B extends A {
  nullish() { return super.v ??= 5; }
  again() { super.v ??= 6; return this.v; }
  or() { super.v ||= 6; return this.v; }
  array() { [super.v] = [8]; return this.v; }
  object() { ({ a: super.v } = { a: 9 }); return this.v; }
  rest() { ({ ...super.v } = { q: 1 }); return JSON.stringify(this.v); }
  forOf() { for (super.v of [10]); return this.v; }
  forIn() { for (super.v in { k: 1 }); return this.v; }
  plain() { super.v = 11; return this.v; }
  pair() { [super.x, super["y"]] = [1, 2]; return [this.x, this.y]; }
  order(log) {
    super[(log.push("key"), "w")] ??= (log.push("value"), 1);
    super[(log.push("again"), "w")] ??= (log.push("not"), 2);
    return log.concat(this.w);
  }
  arrow() { var f = () => { super.z &&= 7; return super.z ??= 8; }; this.z = 1; return [f(), this.z]; }
  evaled() { eval("[super.p, super.q] = ['a', 'b']"); return [this.p, this.q]; }
  kept() { var r = super.g ??= 2; return [r, Object.hasOwn(this, "g")].join(); }
  defaults() { ({ d: super.d = 3 } = {}); return this.d; }
  arrayRest() { [...super.r] = [4]; return this.r[0]; }
}
var b = () => new B();
out.push(b().nullish(), (() => { var o = b(); o.v = 5; return o.again(); })(), b().or(), b().array(), b().object(),
  b().rest(), b().forOf(), b().forIn(), b().plain(), b().pair().join(), b().order([]).join(), b().kept(),
  b().arrow().join(), b().evaled().join(), b().defaults(), b().arrayRest());
out.join("|");
