// A class's decorators run once its elements are set up
// (proposal-decorators, ClassDefinitionEvaluation: its fields, private
// methods and their initializers, decorated or not, are the class's
// before ApplyDecoratorsToClassDefinition): one constructing the class
// it gets makes a whole instance. And each evaluation of a class has
// its own private names, private methods and accessors (an
// auto-accessor's setter too), and decorated elements: instances of a
// class made in a loop, constructed after the loop, get their own
// class's, and another class's private elements are a TypeError.
// expect: 1 20 wmn 4 4 g 8 8 | ok | 6,2,6,0,1,3,true | 7,12,7,1,2,103,true | 8,22,8,2,3,203,true | TypeError TypeError false TypeError TypeError false TypeError TypeError false TypeError TypeError false TypeError TypeError false TypeError TypeError false | 0,0 1001,101 2002,202

var out = [];
var made = [];
function wrap(m, cx) { return function () { return "w" + m.call(this); }; }
function times10(v, cx) { return function (x) { return x * 10; }; }
function acc(v, cx) { return { get() { return v.get.call(this) + 1; } }; }
function make(C, cx) {
  var o = new C();
  made.push(o.x, o.y, o.pm(), o.a, o.pa, o.gp);
  o.a = 7;
  o.pa = 8;
  made.push(o.a, o.pa);
}
@make class C {
  x = 1;
  @times10 y = 2;
  @wrap #m() { return "m"; }
  #n() { return "n"; }
  pm() { return this.#m() + this.#n(); }
  @acc accessor a = 3;
  accessor #b = 4;
  get pa() { return this.#b; }
  set pa(v) { this.#b = v; }
  get #g() { return "g"; }
  get gp() { return this.#g; }
}
out.push(made.join(" "));
var C2 = @((K) => { made = [new K().v]; }) class { v = "ok"; };
out.push(made.join(" "));

function dec(v, cx) { if (cx.kind === "field") return (x) => x + 1; }
var classes = [];
for (let i = 0; i < 3; i++) {
  classes.push(class {
    accessor #x = i;
    accessor y = i * 10;
    static accessor #s = i * 100;
    #m() { return i; }
    get #g() { return this.#x; }
    set #g(v) { this.#x = v; }
    @dec f = i;
    getX() { return this.#x; }
    setX(v) { this.#x = v; }
    getG() { return this.#g; }
    setG(v) { this.#g = v; }
    m() { return this.#m(); }
    static getS() { return this.#s; }
    static setS(v) { this.#s = v; }
    static has(o) { return #x in o; }
  });
}
var objs = classes.map((K) => new K());
objs.forEach((o, j) => {
  o.setX(o.getX() + 1);
  o.y += 2;
  o.setG(o.getG() + 5);
  classes[j].setS(classes[j].getS() + 3);
  out.push([o.getX(), o.y, o.getG(), o.m(), o.f, classes[j].getS(), classes[j].has(o)].join(","));
});
var errs = [];
for (var a = 0; a < 3; a++) {
  for (var b = 0; b < 3; b++) {
    if (a === b) continue;
    try { classes[a].prototype.getX.call(objs[b]); errs.push("no"); } catch (e) { errs.push(e.constructor.name); }
    try { classes[a].prototype.setX.call(objs[b], 1); errs.push("no"); } catch (e) { errs.push(e.constructor.name); }
    errs.push(classes[a].has(objs[b]));
  }
}
out.push(errs.join(" "));

var ks = [];
for (let i = 0; i < 3; i++) {
  ks.push(class {
    @((v, cx) => (x) => x + i * 1000) f = i;
    @((v, cx) => ({ init(x) { return x + i * 100; } })) accessor #a = i;
    a() { return this.#a; }
  });
}
out.push(ks.map((K) => { var o = new K(); return o.f + "," + o.a(); }).join(" "));
out.join(" | ");
