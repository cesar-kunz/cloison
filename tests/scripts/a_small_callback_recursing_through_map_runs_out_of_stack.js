// A small loop-free function recursing through `map` until the native
// stack runs out, cold and once calls from the runtime enter its compiled
// code: past a quarter of the native stack those calls run it interpreted,
// the RangeError is caught, and shallow calls go on after deep ones.
// expect: true,15,true,15,true,17,2700

var z = { a: 1, b: 2, c: 3 };
var H = [];
var depth = 0;
H[0] = function (x) {
    var p = z.a + z.b + z.c + z.a + z.b + z.c;
    depth++;
    return x <= 0 ? p : [x - 1].map(H[0])[0] + 1;
};
function deep() {
    depth = 0;
    try {
        H[0](1e6);
        return "no error";
    } catch (e) {
        return e instanceof RangeError && depth > 100;
    }
}
var out = [deep(), H[0](3)];
for (var i = 0; i < 200; i++) H[0](1);
out.push(deep(), H[0](3), deep(), H[0](5));
var s = 0;
for (var i = 0; i < 200; i++) s += H[0](i % 4);
out.push(s);
out.join();
