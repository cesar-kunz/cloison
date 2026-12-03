// PlainMonthDay.from with the ISO calendar uses a year field only to
// regulate the day (February 29th of a common year), not as a date in
// range: a year as far as 10^15 and more is taken, its leap status
// exact. It threw a RangeError past 10^15.
// expect: 01-01 02-28 02-29 02-28 02-29 RangeError

var r = [];
for (var y of [1000000000000005, 1000000000000005, 1000000000000004, -999999, 4e20])
  r.push(Temporal.PlainMonthDay.from({ year: y, monthCode: r.length ? "M02" : "M01", day: r.length ? 29 : 1 }).toString());
try {
  Temporal.PlainMonthDay.from({ year: 1000000000000005, monthCode: "M02", day: 29 }, { overflow: "reject" });
} catch (e) {
  r.push(e.constructor.name);
}
r.join(" ");
