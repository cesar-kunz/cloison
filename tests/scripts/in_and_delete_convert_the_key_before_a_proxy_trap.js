// `key in o` and `delete o[key]` throw ToPropertyKey(key)'s error before
// a proxy's `has` or `deleteProperty` trap runs (13.10.1 step 6,
// 13.5.1.2 step 5.e), and `delete` before a property goes. The trap used
// to be called with the key `undefined`, and `delete` of an ordinary
// object to remove its property `undefined`.
// expect-json: "in threw from key\ndelete threw from key\nin threw from key\ndelete threw from key, kept true\ndelete of a primitive threw from key"

var key = { toString() { throw new Error("from key"); } };
var log = [];
var p = new Proxy({}, {
  has(t, k) { log.push("has trap " + String(k)); return true; },
  deleteProperty(t, k) { log.push("deleteProperty trap " + String(k)); return true; },
});
try { key in p; log.push("in returned"); } catch (e) { log.push("in threw " + e.message); }
try { delete p[key]; log.push("delete returned"); } catch (e) { log.push("delete threw " + e.message); }
var q = new Proxy({}, { has(t, k) { try { String({}); } catch (e) { log.push("trap caught " + e.message); } return true; } });
try { log.push("in gave " + (key in q)); } catch (e) { log.push("in threw " + e.message); }
var o = { undefined: 1 };
try { delete o[key]; log.push("delete returned"); } catch (e) { log.push("delete threw " + e.message + ", kept " + ("undefined" in o)); }
try { delete (1)[key]; log.push("delete of a primitive returned"); } catch (e) { log.push("delete of a primitive threw " + e.message); }
log.join("\n");
