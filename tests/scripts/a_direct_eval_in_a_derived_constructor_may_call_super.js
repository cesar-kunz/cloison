// A direct `eval` in a derived class's constructor, or in an arrow in
// one, may call `super()` (PerformEval's `inDerivedConstructor`, ECMA-262
// 19.2.1.1 steps 10.b.iv and 11.g): it binds the constructor's `this`
// (a ReferenceError if already bound, BindThisValue step 2) and defines
// the class's fields. It was always a SyntaxError. Elsewhere, in a
// base class's constructor or in a function in the constructor, it
// still is one. Through the site's bindings (an `eval`'s code compiled
// for them) and through scope objects (an `eval` in its code).
// The expected value is SpiderMonkey's and V8's (JavaScriptCore throws a
// TypeError for the base class's).
// expect: 1,1,ReferenceError,SyntaxError,3,SyntaxError,5,6,1,1,ReferenceError,3,true,ReferenceError,ReferenceError,3,true,ReferenceError,ReferenceError,1

var r = [];
class A { constructor() { this.a = 1 } }
class B extends A { constructor() { eval("super()") } }
r.push(new B().a);
class C extends A { constructor() { (() => eval("super()"))() } }
r.push(new C().a);
class D extends A { constructor() { super(); eval("super()") } }
try { new D(); r.push("no error") } catch (e) { r.push(e.name) }
class E { constructor() { eval("super()") } }
try { new E(); r.push("no error") } catch (e) { r.push(e.name) }
class F extends A { constructor() { eval("super(); this.b = 2"); r.push(this.a + this.b) } }
new F();
class G extends A { constructor() { (function () { eval("super()") })(); } }
try { new G(); r.push("no error") } catch (e) { r.push(e.name) }
class H extends A { x = 5; #p = 6; constructor() { eval("super()"); r.push(this.x, this.#p) } }
new H();
class I extends A { constructor() { eval("eval('super()')"); r.push(this.a) } }
new I();
class J extends A { constructor() { eval("(() => super())()"); r.push(this.a) } }
new J();
class K extends A { constructor() { try { eval("this") } catch (e) { r.push(e.name) } eval("super()"); } }
new K();
class L extends A { constructor(v) { eval("super(); this.v = v") } }
r.push(new L(3).v);
class M extends A { constructor() { var t = eval("super()"); r.push(t === this) } }
new M();
class N extends A { constructor() { } }
try { new N(); } catch (e) { r.push(e.name) }
class O extends A { constructor() { eval("1") } }
try { new O(); } catch (e) { r.push(e.name) }
class P extends Array { constructor() { eval("super(1, 2, 3)"); } }
r.push(new P().length, new P() instanceof P);
class Q extends A { constructor() { super(); eval("eval('super()')") } }
try { new Q(); r.push("no error") } catch (e) { r.push(e.name) }
class R extends A { constructor() { eval("var f = () => super(); f(); try { f() } catch (e) { r.push(e.name) }"); r.push(this.a) } }
new R();
r.join();
