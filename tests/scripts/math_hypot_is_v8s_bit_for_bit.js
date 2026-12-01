// Math.hypot sums the squares of its values, scaled by the largest, with
// Kahan's compensation, as V8 does: its results bit for bit, which a
// plain sum missed by an ulp or two on some three-argument calls (these
// four). Infinity wins over NaN; no value, or zeros only, is +0;
// every argument is converted, in order, before the first that throws.
// expect: true,true,true,true|true|Infinity,Infinity,NaN,0,0,Infinity,5|ab,c|17

var cases = [
  [1264.357422335088, 0.00006158139877473774, 0.000013689069420195609, 1264.3574223350893],
  [718686257163.5625, 27439426179282, 0.0002502783028105085, 27448836386712.32],
  [0.000004309153497776639, 3.9495209884376447e-10, 2.3915574386748034e-11, 0.0000043091535159425175],
  [23344.3833082309, 0.006557924209029897, 0.6867796778724085, 23344.383318334174],
];
var out = [];
// Interpreted, then hot.
for (var r = 0; r < 2000; r++) out[0] = cases.map(([x, y, z, h]) => Math.hypot(x, y, z) === h);
out.push(Math.hypot(1, 2, 3, 4, 5, 6, 7, 8, 9, 10.5, 1e-3) === 19.880895377220813);
out.push([Math.hypot(NaN, Infinity), Math.hypot(-Infinity, 1), Math.hypot(NaN, 1), Math.hypot(), Math.hypot(-0, -0),
  1 / Math.hypot(-0), Math.hypot("3", { valueOf: () => -4 })]);
var seen = "";
try {
  Math.hypot({ valueOf() { seen += "a"; return 1; } }, { valueOf() { seen += "b"; throw "c"; } },
    { valueOf() { seen += "x"; return 1; } });
} catch (e) { out.push([seen, e]); }
out.push(Math.hypot(8, 15));
out.join("|");
