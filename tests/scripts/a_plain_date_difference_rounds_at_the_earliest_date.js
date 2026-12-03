// A PlainDate difference that rounds (a smallest unit other than days,
// or an increment) works from the earliest date, -271821-04-19, whose
// midnight is out of a PlainDateTime's range: the spec's
// DifferenceTemporalPlainDate rounds with RoundRelativeDuration, which
// doesn't check that range. It threw a RangeError, rounding as a
// PlainDateTime difference does.
// expect: P200000000D -P200000002D -P2D -P1W -P1M -P1Y PT0S PT0S

var min = new Temporal.PlainDate(-271821, 4, 19);
var max = new Temporal.PlainDate(275760, 9, 13);
[
  max.since(min, { largestUnit: "day", roundingIncrement: 2 }),
  min.since(max, { largestUnit: "day", roundingIncrement: 2, roundingMode: "expand" }),
  min.since(new Temporal.PlainDate(-271821, 4, 20), { roundingIncrement: 2, roundingMode: "expand" }),
  min.since(new Temporal.PlainDate(-271821, 4, 26), { smallestUnit: "week" }),
  min.until(new Temporal.PlainDate(-271821, 5, 19), { smallestUnit: "month" }).negated(),
  min.since(new Temporal.PlainDate(-271820, 4, 19), { smallestUnit: "year" }),
  min.since(new Temporal.PlainDate(-271821, 4, 20), { smallestUnit: "year" }),
  new Temporal.PlainDate(-271821, 5, 19).since(new Temporal.PlainDate(-271821, 5, 1), { smallestUnit: "month" }),
].map(String).join(" ");
