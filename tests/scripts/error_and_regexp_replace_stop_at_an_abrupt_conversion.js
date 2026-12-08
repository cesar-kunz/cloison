// `new Error(message, options)` throws ToString(message)'s error before
// it reads `options.cause` (20.5.1.1 step 3.a), and RegExp's @@replace
// throws ToIntegerOrInfinity(index)'s before it reads the captures
// (22.2.6.11 step 14.i). Both used to run those getters, which could
// catch and lose the pending error.
// expect-json: "threw from message\nthrew from message\nthrew from message\nreplace threw from index"

var lines = [];
var msg = { toString() { throw new Error("from message"); } };
var log = [];
try { new TypeError(msg, { get cause() { log.push("cause read"); return 1; } }); log.push("constructed"); }
catch (e) { log.push("threw " + e.message); }
lines.push(log.join(", "));
log = [];
try {
  var e = new Error(msg, { get cause() {
    try { String({}); } catch (x) { log.push("getter caught " + x.message); }
    return 1;
  } });
  log.push("constructed, message " + JSON.stringify(e.message));
} catch (e) { log.push("threw " + e.message); }
lines.push(log.join(", "));
log = [];
try { Error(msg, new Proxy({}, { has() { log.push("has trap"); return true; } })); log.push("made"); }
catch (e) { log.push("threw " + e.message); }
lines.push(log.join(", "));

var re = /b/;
re.exec = function () {
  return { index: { valueOf() { throw new Error("from index"); } }, length: 2, 0: "b",
           get 1() { try { String({}); } catch (x) { lines.push("capture getter caught " + x.message); } return "z"; } };
};
try { lines.push("replace returned " + JSON.stringify(RegExp.prototype[Symbol.replace].call(re, "abc", "[$1]"))); }
catch (e) { lines.push("replace threw " + e.message); }
lines.join("\n");
