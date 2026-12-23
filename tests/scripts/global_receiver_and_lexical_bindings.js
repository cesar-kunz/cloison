// A realm's script and sloppy calls see its global receiver; lexical
// bindings remain separate from properties of the global object.
// expect: true
let receiver_test_lexical = 41;
var receiver_test_property = 42;
function receiver_test_sloppy() { return this; }
function receiver_test_strict() { 'use strict'; return this; }
let receiver_test_ok = this === globalThis &&
    receiver_test_sloppy() === globalThis &&
    receiver_test_sloppy.call(null) === globalThis &&
    receiver_test_strict() === undefined &&
    globalThis.receiver_test_lexical === undefined &&
    globalThis.receiver_test_property === 42;
for (let i = 0; i < 3000; i++) {
    receiver_test_ok = receiver_test_ok && receiver_test_sloppy() === globalThis;
}
receiver_test_ok && receiver_test_lexical === 41
