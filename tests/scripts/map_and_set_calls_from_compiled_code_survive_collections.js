// `Set.prototype.add` and `Map.prototype.set` called directly from
// compiled code, which grow their entries and may collect, with keys
// made in the loop (objects, cons strings, doubles) held only by the
// frame and the collection; then `has` and `get`, called without a
// frame, find them all. Run under CLOISON_GC_STRESS, a collection at
// each allocation's safepoint moves what it may. Expected value from V8.
// expect: 3000,3000,3000,3000,0,false

function fill(s, m, keys, n) {
    for (var i = 0; i < n; i++) {
        var k = i % 3 === 0 ? { i: i } : i % 3 === 1 ? "k" + i + "x" : i + 0.5;
        keys.push(k);
        s.add(k);
        m.set(k, i);
    }
}
function count(s, m, keys) {
    var a = 0, b = 0, c = 0;
    for (var i = 0; i < keys.length; i++) {
        if (s.has(keys[i])) a++;
        if (m.get(keys[i]) === i) b++;
        if (m.has(i % 3 === 1 ? "k" + i + "x" : keys[i])) c++;
    }
    return [a, b, c];
}
var s = new Set(), m = new Map(), keys = [];
fill(s, m, keys, 3000);
var r = count(s, m, keys);
r.push(s.size, m.has({}) ? 1 : 0, m.get(1.5) === 1);
r.join()
