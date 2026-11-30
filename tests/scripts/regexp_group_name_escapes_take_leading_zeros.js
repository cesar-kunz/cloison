// A capture group name's \u{...} escape takes any number of leading zeros:
// CodePoint is HexDigits whose value is at most 0x10FFFF (ES2025 22.2.1,
// RegExpIdentifierName's RegExpUnicodeEscapeSequence), not eight digits at
// most; past 0x10FFFF, however written, it's a SyntaxError. In group names
// and \k<...> backreferences, in every mode, and in literals.
// SpiderMonkey, JavaScriptCore and QuickJS agree.
// expect: a a a a|a a|1:61 1:61 1:61|SyntaxError SyntaxError SyntaxError SyntaxError|b

function t(s, f) {
  try {
    var m = new RegExp(s, f).exec("aa");
    if (m === null) return "null";
    return Object.keys(m.groups).map(k => k.length + ":" + k.codePointAt(0).toString(16)).join();
  } catch (e) { return e.name; }
}
var out = [];
out.push([
  new RegExp("(?<\\u{000000000061}>a)").exec("a").groups.a,
  new RegExp("(?<\\u{000000000061}>a)", "u").exec("a").groups.a,
  new RegExp("(?<\\u{000000000061}>a)", "v").exec("a").groups.a,
  /(?<\u{0000000000000000000000061}>a)/.exec("a").groups.a,
].join(" "));
// Backreferences.
out.push([
  new RegExp("(?<a>a)\\k<\\u{00000000000061}>").exec("aa")[0][1],
  new RegExp("(?<\\u{0000000000061}>a)\\k<a>", "u").exec("aa").groups.a,
].join(" "));
out.push([t("(?<\\u{0000000061}>a)"), t("(?<\\u{00000000000000000061}>a)", "u"), t("(?<\\u{000000000000000000000000000000000000061}>a)", "v")].join(" "));
// Past 0x10FFFF, with or without leading zeros, and overflowing u32.
out.push([
  t("(?<\\u{0000000000110000}>a)"),
  t("(?<\\u{110000}>a)", "u"),
  t("(?<\\u{0000000100000061}>a)"),
  t("(?<\\u{fffffffffffffffff}>a)", "v"),
].join(" "));
out.push("ab".replace(new RegExp("(?<\\u{00000000000000062}>b)"), "$<b>").slice(1));
out.join("|");
