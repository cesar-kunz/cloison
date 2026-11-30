// A capture group's name is a RegExpIdentifierName (ES2025 22.2.1):
// ID_Start then ID_Continue code points (and $, _, ZWNJ, ZWJ), any of
// them written \uXXXX, \u{X...} or as an escaped surrogate pair, in every
// mode; the decoded name is the group's, for \k<...>, $<...> and the
// groups object. Lone surrogates, other escapes and other characters
// are SyntaxErrors. Only a four-digit lead surrogate escape pairs
// with a following trail's; a braced one is a lone surrogate.
// expect: 1:61 2:1d49c 2:61|2:1d49c 1:61 2:1d49c 2:1d49c|2:1d49c 2:1d49c 2:61 2:24|SyntaxError SyntaxError SyntaxError SyntaxError SyntaxError SyntaxError SyntaxError|null null 1:61 SyntaxError|x z a[b]|SyntaxError|SyntaxError SyntaxError SyntaxError SyntaxError 2:1d453

function t(s, f) {
  try {
    var m = new RegExp(s, f).exec("x");
    if (m === null) return "null";
    return Object.keys(m.groups).map(k => k.length + ":" + k.codePointAt(0).toString(16)).join();
  } catch (e) { return e.name; }
}
var out = [];
out.push([t("(?<\\u0061>x)"), t("(?<\\u{1d49c}>x)"), t("(?<á>x)")].join(" "));
out.push([t("(?<\\ud835\\udc9c>x)"), t("(?<\\u0061>x)", "u"), t("(?<\\u{1d49c}>x)", "u"), t("(?<\\ud835\\udc9c>x)", "u")].join(" "));
out.push([t("(?<𝒜>x)"), t("(?<𝒜>x)", "u"), t("(?<a\\u200c>x)"), t("(?<$_>x)")].join(" "));
out.push([t("(?<\\ud835>x)"), t("(?<1a>x)"), t("(?<a-b>x)"), t("(?<>x)"), t("(?<\\u{110000}>x)"), t("(?<a\\x41>x)"), t("(?<\\u{}>x)")].join(" "));
out.push([t("(?<\\u0061>x)\\k<a>"), t("(?<a>x)\\k<\\u0061>"), t("(?<a>.)|(?<\\u0061>y)"), t("(?<a>.)(?<\\u0061>.)")].join(" "));
out.push([/(?<ab>x)/.exec("x").groups.ab, /(?<\u{62}>.)\k<b>/u.exec("zz").groups.b, "ab".replace(/(?<\u{63}>b)/, "[$<c>]")].join(" "));
out.push(t("(?<\ud835>x)"));
out.push([t("(?<\\u{D835}\\uDC53>.)"), t("(?<\\u{D835}\\uDC53>.)", "u"), t("(?<\\u{D835}\\uDC53>.)", "v"),
  t("(?<\\uD835\\u{DC53}>.)"), t("(?<\\uD835\\uDC53>.)", "v")].join(" "));
out.join("|");
