// An async generator that is done settles each queued request at once;
// it ran the next from the last's frame, so a queue of thousands
// recursed, past the native stack: its promise jobs threw a RangeError
// (the run failed) where AsyncGeneratorDrainQueue loops. The jobs
// run after the script's value; a failure shows as the run's error.
// expect: queued

async function* g() { await 0; }
var it = g();
for (var i = 0; i < 5000; i++) it.next();
"queued";
