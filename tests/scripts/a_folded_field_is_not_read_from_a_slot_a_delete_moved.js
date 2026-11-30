// A load of a known object's mutable field, folded to its value, is
// checked by the word in the field's slot. Deleting an earlier property
// moves the later ones' values down a slot: where the next property held
// the same value, the check passed and the deleted property was still read.
// expect: 0 undefined 3000 3000000

var opts = {debug: 0, trace: 0};
opts.debug = 1; opts.debug = 0;
function debug() { return opts.debug; }
function loop1(n) { var s; for (var k = 0; k < n; k++) s = debug(); return s; }

var X = {v: 1}, Y = {v: 2};
var cfg = {a: X, b: X};
cfg.a = Y; cfg.a = X;
function get() { var o = cfg.a; return o === undefined ? 1000 : o.v; }
function loop2(n) { var s = 0; for (var k = 0; k < n; k++) s += get(); return s; }

var r = [loop1(3000)];
var s = loop2(3000);
delete opts.debug;
delete cfg.a;
r.push(String(loop1(3000)), s, loop2(3000));
r.join(" ");
