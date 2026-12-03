// ToIntegerOrInfinity (§7.1.5) never gives -0: `splice(0, -0)` asks its
// species for an array of +0 elements (ArraySpeciesCreate of
// actualDeleteCount). And TypedArray.prototype.with copies each other
// element by Set(A, Pk, Get(O, Pk)): when the index's or the value's
// conversion shrank a resizable buffer, an element past the new length
// reads undefined, which a BigInt array's ToBigInt rejects (TypeError);
// a Number array stores NaN. SpiderMonkey's answers.
// expect: Infinity TypeError TypeError 9,NaN,NaN

var out = [];
var a = [1, 2];
a.constructor = {};
a.constructor[Symbol.species] = function (n) { out.push(1 / n); return []; };
a.splice(0, -0);

function shrinking(TA, byIndex) {
  var buffer = new ArrayBuffer(3 * TA.BYTES_PER_ELEMENT, { maxByteLength: 3 * TA.BYTES_PER_ELEMENT });
  var sample = new TA(buffer);
  var shrink = function (v) { return { valueOf() { buffer.resize(TA.BYTES_PER_ELEMENT); return v; } }; };
  var big = TA === BigInt64Array;
  try {
    var r = byIndex ? sample.with(shrink(0), big ? 9n : 9) : sample.with(0, shrink(big ? 9n : 9));
    return String(Array.from(r));
  } catch (e) {
    return e.constructor.name;
  }
}
out.push(shrinking(BigInt64Array, true), shrinking(BigInt64Array, false), shrinking(Float64Array, false));
out.join(" ");
