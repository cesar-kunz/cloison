// A register that holds a double in a loop and later a cell compiled code
// doesn't read (the `call` of `f1.call(…)`, its guard proven) but an exit
// leaves to the interpreter (the one after `Math.ceil`, whose result was
// an int32 until `undefined` came) doesn't get an FP slot: it would write
// the cell back as a number, and the interpreter called that.
// expect: 0 60 NaN

var calls = 0, last;
function f1(p) { calls++; last = p; }
function f2(p0) {
  var a = [1.5, , 4];
  var n = -0x80000000;
  for (let k = 0; k < 2; k++) n = n * 31 + k;
  f1.call(null, Math.ceil(p0));
}
var errors = 0;
for (var i = 0; i < 60; i++) {
  try { f2(i < 50 ? i : undefined); } catch (e) { errors++; }
}
[errors, calls, last].join(" ");
