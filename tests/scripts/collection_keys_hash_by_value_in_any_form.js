// Map and Set keys are found by SameValueZero whatever form the key
// takes: a string flat or concatenated, of every length around the four
// code units hashed at a time (and units of 0 at its end), an int32 or
// the same integral double, -0 as +0, NaN as NaN, a BigInt by value;
// the strings found as their same units, the rest only by identity.
// (A string of 17 units and one unit 0 is the 18-unit slice: set twice.)
// Expected values from V8, SpiderMonkey, JavaScriptCore and QuickJS.
// expect: 36,36,38,0|true,true,true,true,true,false|3,4

var m = new Map(), found = 0, cons = 0, missing = 0;
var base = "abcdefghijklmnopq\u0000\u0000\u00e9\ud83d";
for (var n = 0; n < 20; n++) {
    m.set(base.slice(0, n), n);
    m.set(base.slice(0, n) + "\u0000", 100 + n);
}
for (var n = 0; n < 20; n++) {
    var flat = base.slice(0, n), joined = "";
    for (var i = 0; i < n; i++) joined += base[i];
    if (m.get(flat) === n && m.get(flat + "\u0000") === 100 + n) found += 2;
    if (m.get(joined) === n && m.get(joined + "\u0000") === 100 + n) cons += 2;
    if (m.has(flat + "\u0001")) missing++;
}

var s = new Set([1, -0, NaN, 2.5, 10n, "1"]);
var half = 0.5;
var r = [s.has(half + half), s.has(0), s.has(0 / 0), s.has(5 / 2), s.has(BigInt(10)), s.has({})];
var objs = new Set();
var a = {}, b = {};
objs.add(a).add(b).add(a);
objs.add("x" + "y").add("xy").add([].join());
[[found, cons, m.size, missing].join(), r.join(), [objs.size - 1, objs.size].join()].join("|")
