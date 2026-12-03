// The properties of strings (`\p{RGI_Emoji}` and the others: ECMA-262
// table-binary-unicode-properties-of-strings, from UTS
// #51's emoji-sequences.txt) are of Unicode 18, as `\p{Emoji}` is: an
// emoji new in 18 (U+1FAF9) is RGI_Emoji, Basic_Emoji, and with a skin
// tone an RGI_Emoji_Modifier_Sequence; U+1F6D9, also new, is both
// Basic_Emoji and Emoji.
// expect: true true true true true true

[/^\p{Emoji}$/u.test("\u{1FAF9}"), /^\p{RGI_Emoji}$/v.test("\u{1FAF9}"),
  /^\p{Basic_Emoji}$/v.test("\u{1F6D9}"),
  /^\p{RGI_Emoji_Modifier_Sequence}$/v.test("\u{1FAF9}\u{1F3FD}"),
  /^\p{RGI_Emoji}$/v.test("\u{1FAFA}\u{1F3FB}"),
  /^[\p{Basic_Emoji}--\p{Emoji}]$/v.test("\u{1F6D9}") === false].join(" ");
