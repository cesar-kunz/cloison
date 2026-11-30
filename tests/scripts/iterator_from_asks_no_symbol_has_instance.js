// `Iterator.from` tells whether to wrap an iterator by
// OrdinaryHasInstance(%Iterator%, it) (27.1.3.2.1, step 2), not by
// `instanceof`: an `Iterator[Symbol.hasInstance]` is never called, nor
// does what it answers change the result.
// expect: 0 true false

var calls = 0;
Object.defineProperty(Iterator, Symbol.hasInstance, { value() { calls++; return false; } });
var it = [1, 2].values();
var plain = { next() { return { done: true }; } };
calls + " " + (Iterator.from(it) === it) + " " + (Iterator.from(plain) === plain) + (calls ? " " + calls : "");
