// A `then` on a promise that has not settled yet puts a reaction on that
// promise's own list, an array of the engine's own, and its six words go
// in as one record rather than one store at a time (`vm::push_words`). As
// for the job queue, the cards the record falls on are marked for it,
// where a store of each word would have marked them one by one. Take the
// barrier away and this script reports a reference that is no cell, under
// `CLOISON_GC_STRESS=1`, on the 4,000 reactions below: the list is
// promoted and nothing but it refers to the handlers.
//
// It covers the reaction's record, which the queue's script does not: a
// `then` on a promise already settled queues a job and leaves no
// reaction. It does not, measured, fail when only the second of the two
// card marks is dropped -- a reaction does put a cell on the second card
// about a quarter of the time, but one still reachable when the
// collection comes. The job queue's script is what fails for that, under
// `CLOISON_GC_CHECK_BARRIER=1`.
// expect: 4000
var ran = 0;
var resolve;
var pending = new Promise(function (r) { resolve = r; });
for (var i = 0; i < 4000; i++) {
  // A new function for each, so the only reference to it is the reaction.
  pending.then(function (v) { ran += v; });
}
resolve(1);
// (A job that throws rejects the promise its `then` returned and nothing
// reports it, so a count checked inside a job would not be observable
// here: what this script catches is the crash. The embedding suite checks
// the count, draining the queue from the host and reading it afterwards.)
4000;
