// A constructor entered compiled from the interpreter (`new` in a `try`,
// which keeps the loop interpreted; its padding keeps it from being
// inlined) keeps `this` in a slot register, read last before a direct
// call. Nothing in compiled code reads it after, but an exit after the
// call writes the slots back, `this`'s too, for the interpreter's `new`
// result. The call didn't save that slot: the callee's code reused the
// register, and the exit (the callee's result no longer an int32, once
// `o.a` grows) wrote what it held as `this`, a crash or another object
// as `new`'s result (snap's `RingMorph`).
// expect: 20000

function work(o) {
    var s = 0;
    s = s + (o.a * 0 + o.b - 0);
    s = s + (o.a * 1 + o.b - 1);
    s = s + (o.a * 2 + o.b - 2);
    s = s + (o.a * 3 + o.b - 3);
    s = s + (o.a * 4 + o.b - 4);
    s = s + (o.a * 5 + o.b - 5);
    s = s + (o.a * 6 + o.b - 6);
    s = s + (o.a * 7 + o.b - 7);
    s = s + (o.a * 8 + o.b - 8);
    s = s + (o.a * 9 + o.b - 9);
    s = s + (o.a * 10 + o.b - 10);
    s = s + (o.a * 11 + o.b - 11);
    return s;
}
function C(o) {
    var z0 = typeof C === 'x' ? 0 : 0;
    var z1 = typeof C === 'x' ? 1 : 0;
    var z2 = typeof C === 'x' ? 2 : 0;
    var z3 = typeof C === 'x' ? 3 : 0;
    var z4 = typeof C === 'x' ? 4 : 0;
    var z5 = typeof C === 'x' ? 5 : 0;
    var z6 = typeof C === 'x' ? 6 : 0;
    var z7 = typeof C === 'x' ? 7 : 0;
    var z8 = typeof C === 'x' ? 8 : 0;
    var z9 = typeof C === 'x' ? 9 : 0;
    var z10 = typeof C === 'x' ? 10 : 0;
    var z11 = typeof C === 'x' ? 11 : 0;
    this.a = o.a;
    this.b = o.b;
    this.c = this.a + this.b;
    work(o);
}
var o = { a: 1, b: 2 };
var good = 0;
for (var i = 0; i < 20000; i++) {
    if (i === 15000) o.a = 200000000;
    var c;
    try {
        c = new C(o);
    } catch (e) {
        throw e;
    }
    if (c instanceof C && c.c === o.a + 2) good++;
}
good
