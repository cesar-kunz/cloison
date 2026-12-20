// The queue a promise's job goes into is an array of the engine's own,
// and a job's words go in as one record rather than one store at a time
// (`vm::push_words`). A record written that way is still a store into a
// cell the collector may have promoted, so the cards it falls on are
// marked for it, as a store of each word would have marked them one by
// one. Without that, a minor collection frees the young promise a queued
// job is the only holder of, and the drain reads it where it used to be:
// under `CLOISON_GC_STRESS=1` this crashed, on 2,000 of these.
//
// Nothing looks at the promises these `then`s return, so the queue holds
// the only reference to each. The queue itself outlives collections and
// is promoted, which is the case the record's barrier is for. The value
// is the count made, since the jobs run after the script; what this
// script is here to catch is the crash.
// expect: 2000
var ran = 0;
function tick() { ran += 1; }
for (var i = 0; i < 2000; i++) {
  Promise.resolve(i).then(tick);
}
// (A job that throws rejects the promise its `then` returned, and nothing
// reports that, so a count checked inside a job would not be observable
// here: what this script catches is the crash. The count is checked where
// it can be, in the embedding suite, where the host drains the queue
// itself and reads `ran` afterwards.)
i;
