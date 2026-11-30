// (A catch parameter's pattern bound its names with no dead zone,
// so a default read the uninitialized binding: `typeof` gave "object",
// `++` panicked. A catch parameter's bindings are made in the catch's
// environment and initialized by BindingInitialization, so a default
// reading one throws, as a `let`'s would. V8, JSC and SpiderMonkey agree.)
// expect: ReferenceError,ReferenceError,ReferenceError,ReferenceError,ReferenceError,ReferenceError,ReferenceError,1,3,2,ReferenceError,undefined,6000

var r = [];
function t(f) { try { r.push(String(f())); } catch (e) { r.push(e.name); } }
t(() => { try { throw {}; } catch ({ p: x = x }) { return x; } });
t(() => { try { throw {}; } catch ({ p: x = ++x }) { return x; } });
t(() => { try { throw []; } catch ([x = x]) { return x; } });
t(() => { try { throw {}; } catch ({ a = b, b }) { return b; } });
t(() => { try { throw {}; } catch ({ x = typeof x }) { return x; } });
t(() => { try { throw {}; } catch ({ x = eval("x") }) { return x; } });
t(() => { try { throw {}; } catch ({ a = () => x, x = a() }) { return x; } });
t(() => { try { throw {}; } catch ({ a = () => x, x = 1 }) { return a(); } });
t(() => { try { throw { x: 3 }; } catch ({ x = ++x }) { return x; } });
t(() => { try { throw []; } catch ([x = 1, y = x + 1]) { return y; } });
t(() => { try { throw []; } catch ([x = y, y]) { return y; } });
t(() => { try { throw {}; } catch ({ a = () => b, b }) { return a(); } });
var n = 0;
for (var i = 0; i < 3000; i++) {
    try { throw []; } catch ([x = 1, y = x + 1]) { n += y; }
}
r.push(n);
r.join();
