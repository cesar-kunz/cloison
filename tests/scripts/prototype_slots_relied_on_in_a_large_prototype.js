// A prototype with more slots than compiled code relied on (so the check
// before each change to it walks the relied slots, not its own): code
// folds the value of one in-object slot and one out-of-line slot of it,
// read on the prototype itself, then each is made a getter, from a call
// in the hot loop: the code reads the getters' values from then on.
// expect: 0 0 2 7

var out = [];

var P = {};
for (var j = 0; j < 40; j++) P["p" + j] = j;
var kid = Object.create(P);
function change(i) {
  if (i === 12000) Object.defineProperty(P, "p0", { get: function () { return 2; } });
  if (i === 16000) Object.defineProperty(P, "p30", { get: function () { return 7; } });
}
function run() {
  var bad0 = 0, bad30 = 0;
  for (var i = 0; i < 20000; i++) {
    change(i);
    if (P.p0 !== (i < 12000 ? 0 : 2)) bad0++;
    if (P.p30 !== (i < 16000 ? 30 : 7)) bad30++;
  }
  return bad0 + " " + bad30;
}
out.push(run() + " " + kid.p0 + " " + kid.p30);

out.join("|");
