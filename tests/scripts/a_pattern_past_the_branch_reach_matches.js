// A pattern of 6,000 class-and-character units: its compiled code takes
// over 1 MiB on arm64, where a piece's conditional branch to the failure
// piece at the end reaches 1 MiB at most; patching it panicked. The far
// ones go through veneers, `b`s within their reach.
// expect: 50,0,true

var s = "ab".repeat(6000);
var re = new RegExp("[a-c]b".repeat(6000));
var hits = 0, misses = 0;
for (var k = 0; k < 50; k++) {
  if (re.test(s)) hits++;
  if (re.test(s.toUpperCase())) misses++;
}
[hits, misses, re.test("x" + s.slice(0, 600) + s)].join();
