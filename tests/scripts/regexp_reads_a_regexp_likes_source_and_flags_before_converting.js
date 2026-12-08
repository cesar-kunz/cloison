// `new RegExp(like)`, `like` RegExp-like (its `Symbol.match` truthy),
// reads `source` and `flags` before it converts either (22.2.4.1 step 5,
// then RegExpInitialize's steps 1-4), and stops at the first conversion
// that throws. Undefined, they are the empty pattern and no flags. The
// source used to be converted before `flags` was read, a throw parked
// while the `flags` getter ran, and an undefined `flags` a SyntaxError.
// expect-json: "get source, get flags, source toString, flags toString\nsource toString throws, threw from source\n(?:)/\na/\na/i\ngiven flags"

var lines = [];
var log = [];
var like = {
  [Symbol.match]: true,
  get source() { log.push("get source"); return { toString() { log.push("source toString"); return "a"; } }; },
  get flags() { log.push("get flags"); return { toString() { log.push("flags toString"); return "g"; } }; },
};
new RegExp(like);
lines.push(log.join(", "));
log = [];
var bad = { toString() { log.push("source toString throws"); throw new Error("from source"); } };
try {
  new RegExp({ [Symbol.match]: true, source: bad, get flags() { try { String({}); } catch (e) { log.push("flags getter caught " + e.message); } return "g"; } });
  log.push("constructed");
} catch (e) { log.push("threw " + e.message); }
lines.push(log.join(", "));
var r = new RegExp({ [Symbol.match]: true });
lines.push(r.source + "/" + r.flags);
r = new RegExp({ [Symbol.match]: true, source: "a" });
lines.push(r.source + "/" + r.flags);
r = new RegExp({ [Symbol.match]: true, source: "a", flags: "g" }, "i");
lines.push(r.source + "/" + r.flags);
log = [];
new RegExp({ [Symbol.match]: true, source: "a", get flags() { log.push("flags read"); return "g"; } },
           { toString() { log.push("given flags"); return "m"; } });
lines.push(log.join());
lines.join("\n");
