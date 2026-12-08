// Natives of a receiver and at most one argument that may allocate
// (`Set.prototype.add`, `trim`, `toLowerCase`, `charAt`, `indexOf`, …,
// `String.fromCodePoint`), which compiled code calls directly, behave as
// called through the generic call: a key normalized and added once, the
// set returned; a receiver or argument whose conversion runs code
// converted once, by the interpreter, in order; errors thrown as such (a
// receiver not a Set, a RegExp searched for, a code point out of range);
// a subclass's or a patched method; an argument missing taken as
// missing; the int32 keys an array of ints holds, then keys of other
// kinds (the entries widen). Run under CLOISON_GC_STRESS, the safepoint
// before each call collects. Expected values from V8, SpiderMonkey,
// JavaScriptCore and QuickJS.
// expect: 1200,901,true,true|olleh,HELLO,e,,2,-1,true,false,true,1,ab|4,1,2,10990,TypeError,TypeError,3,2|1500,1501,1500|x;y;x;z|a-b,A-B,[3,1]|1000:\ud83d\ude00B<RangeError><RangeError><RangeError>DE,1,[]

var out = [];

// Sets: growth, compaction after deletes, duplicates, -0, chaining.
function fill(s, n) {
    var r;
    for (var i = 0; i < n; i++) {
        var k = i % 4 === 0 ? { i: i } : i % 4 === 1 ? "k" + (i >> 1) + "x" : i % 4 === 2 ? i + 0.5 : i;
        r = s.add(k);
        s.add(k);
    }
    return r;
}
var s = new Set();
var same = fill(s, 1200) === s;
for (var i = 0; i < 1200; i += 2) s.delete(i % 4 === 2 ? i + 0.5 : i);
s.add(-0);
out.push([fill(new Set(), 1200).size, s.size, same, Object.is([...s][s.size - 1], 0)].join());

// Strings, flat and concatenated, with arguments of every admitted kind.
function strs(a, b) {
    var r = [];
    for (var i = 0; i < 2000; i++) {
        var t = (i & 1 ? "  " + a + " " : " " + a + "  ").trim();
        if (i === 1999) {
            r.push(t.split("").reverse().join(""), t.toUpperCase(), t.charAt(1), t.charAt(9),
                t.indexOf("l"), t.indexOf(7), t.startsWith("he"), t.endsWith(b),
                t.includes("ll"), b.lastIndexOf(), "xabc".slice(1, 3) && "xab".slice(1));
        }
    }
    return r;
}
out.push(strs("hello", "x" + "undefined").join());

// Conversions that run code, errors, subclasses, patched methods.
function calls(xs, arg) {
    var r = [];
    for (var i = 0; i < xs.length; i++) {
        try {
            r.push(xs[i].indexOf(arg));
        } catch (e) {
            r.push(e.constructor.name);
        }
    }
    return r;
}
var conv = 0;
var argObj = { toString() { conv++; return "o"; } };
var hot = [];
for (var i = 0; i < 2000; i++) hot.push("hello");
calls(hot, "l");
var rest = calls(["hello", "foo"], "o").concat(calls([{ indexOf: String.prototype.indexOf, toString() { conv++; return "xyz"; } }], "z"));
var notSet = { add: Set.prototype.add };
function addAll(ts) { var n = 0; for (var i = 0; i < ts.length; i++) { ts[i].add(i); n++; } return n; }
function adds(ts) { try { return addAll(ts); } catch (e) { return e.constructor.name; } }
function tries(ts) {
    var n = 0;
    for (var i = 0; i < ts.length; i++) {
        try { ts[i].add(i); n++; } catch (e) { n += e instanceof TypeError ? 1000 : 1e6; }
    }
    return n;
}
var sets = [];
for (var i = 0; i < 1000; i++) sets.push(i % 100 === 99 ? Object.create(Set.prototype) : new Set());
var errs = [tries(sets), adds([new Set(), notSet])];
try { "abc".startsWith(/a/); } catch (e) { errs.push(e.constructor.name); }
calls(["solo"], argObj);
class S extends Set {}
var sub = new S();
addAll([sub, sub, sub]); addAll([sub, sub]);
var subSize = sub.size;
out.push(rest.concat(errs, [subSize, conv]).join());

// A patched method, then the original again, at a site compiled for it.
var real = Set.prototype.add, patched = 0;
function many(t, n) { for (var i = 0; i < n; i++) t.add(i); return t.size; }
var p = new Set();
many(p, 1000);
Set.prototype.add = function (k) { patched++; return real.call(this, k); };
var q = many(new Set(), 1500);
Set.prototype.add = real;
out.push([q, many(p, 1501), patched].join());

// Keys an array of ints holds, then strings and objects in the same
// loop that reads the array: the entries' elements widen.
function mixed(a, s) {
    var t = 0;
    for (var i = 0; i < a.length; i++) {
        t += a[i];
        s.add(i < 1000 ? a[i] : i < 1500 ? "s" + i : { i: i });
    }
    return t;
}
var ints = [];
for (var i = 0; i < 2000; i++) ints.push(i);
var ms = new Set();
mixed(ints, ms);
var it = [...ms];
out.push([typeof it[0] === "number" ? "x" : "?", typeof it[1200] === "string" ? "y" : "?", it[999] === 999 ? "x" : "?", typeof it[1999] === "object" ? "z" : "?"].join(";"));

// No argument, and a receiver that is not a string.
function noArg(xs) { var r = []; for (var i = 0; i < xs.length; i++) r.push(xs[i].toLowerCase()); return r; }
var lows = [];
for (var i = 0; i < 2000; i++) lows.push("A-B");
noArg(lows);
var wrapped = noArg(["A-B", { toLowerCase: String.prototype.toUpperCase, toString() { return "a-b"; } }]);
function charAts(t) { var r = []; for (var i = 0; i < 3; i++) r.push(t.charAt()); return r; }
for (var i = 0; i < 2000; i++) charAts("xy");
out.push([wrapped[0].toLowerCase() === "a-b" ? "a-b" : "?", wrapped[1], "[" + [charAts("21").length, charAts("1")[0]].join() + "]"].join());

// `String.fromCodePoint` of one argument: numbers, strings, an object
// converted once, code points out of range (a RangeError); and of none.
function codes(xs) {
    var r = "";
    for (var i = 0; i < xs.length; i++) {
        try { r += String.fromCodePoint(xs[i]); } catch (e) { r += "<" + e.constructor.name + ">"; }
    }
    return r;
}
var cps = [];
for (var i = 0; i < 1000; i++) cps.push(0x41 + i % 26);
var cpConv = 0;
var tail = codes(cps).length + ":" + codes([0x1F600, "66", 67.5, -1, 0x110000, { valueOf() { cpConv++; return 68; } }, 69]);
function none() { var r = ""; for (var i = 0; i < 2000; i++) r = String.fromCodePoint(); return r; }
tail = tail.replace(/[^ -~]/g, function (c) { return "\\u" + c.charCodeAt(0).toString(16); });
out.push([tail, cpConv, "[" + none() + "]"].join());

out.join("|")
