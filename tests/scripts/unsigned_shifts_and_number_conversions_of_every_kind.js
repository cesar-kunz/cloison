// `>>>` of values on both sides of 2^31 (an int32 result, or a double
// past it), the results used in more arithmetic, as keys and compared;
// and ToNumber of every kind of primitive and of objects, at sites that
// see several kinds.
// expect-json: "0 false 0 -1 number 1 false 1 2 number 4294967295 false -1 12884901884 number 2147483647 false 2147483647 6442450940 number 2147483648 true -2147483648 6442450943 number 2147483648 true -2147483648 6442450943 number 4294967295 false -1 12884901884 number 0 false 0 -1 number 0 false 0 -1 number 2115098112 false 2115098112 6345294335 number 0 false 0 -1 number 7 false 7 20 number 4294967289 false -7 12884901866 number 1 false 1 2 number 0 false 0 -1 number 0 false 0 -1 number | 386617 | 8\n0 false 0 -1 number 0 false 0 -1 number 2147483647 false 2147483647 6442450940 number 1073741823 false 1073741823 3221225468 number 1073741824 false 1073741824 3221225471 number 1073741824 false 1073741824 3221225471 number 2147483647 false 2147483647 6442450940 number 0 false 0 -1 number 0 false 0 -1 number 1057549056 false 1057549056 3172647167 number 0 false 0 -1 number 3 false 3 8 number 2147483644 false 2147483644 6442450931 number 0 false 0 -1 number 0 false 0 -1 number 0 false 0 -1 number | 193305 | 7\n0 false 0 -1 number 0 false 0 -1 number 1 false 1 2 number 0 false 0 -1 number 1 false 1 2 number 1 false 1 2 number 1 false 1 2 number 0 false 0 -1 number 0 false 0 -1 number 0 false 0 -1 number 0 false 0 -1 number 0 false 0 -1 number 1 false 1 2 number 0 false 0 -1 number 0 false 0 -1 number 0 false 0 -1 number | 5 | 2\n-209175818\n1,1,-1,0.5,0,0,0,0,2.5,2.5,-2.5,1.25,12,12,-12,6,31,31,-31,15.5,0,0,0,0,1000,1000,-1000,500,NaN,NaN,NaN,NaN,1,1,-1,0.5,0,0,0,0,0,0,0,0,NaN,NaN,NaN,NaN,4,4,-4,2,5,5,-5,2.5,0,0,0,0,0,0,0,0,6,6,-6,3,1,1,-1,0.5,0,0,0,0,2.5,2.5,-2.5,1.25,12,12,-12,6,31,31,-31,15.5,0,0,0,0,1000,1000,-1000,500,NaN,NaN,NaN,NaN,1,1,-1,0.5,0,0,0,0,0,0,0,0,NaN,NaN,NaN,NaN,4,4,-4,2,5,5,-5,2.5,0,0,0,0,0,0,0,0,6,6,-6,3,1,1,-1,0.5,0,0,0,0,2.5,2.5,-2.5,1.25,12,12,-12,6,31,31,-31,15.5,0,0,0,0,1000,1000,-1000,500,NaN,NaN,NaN,NaN,1,1,-1,0.5,0,0,0,0,0,0,0,0,NaN,NaN,NaN,NaN,4,4,-4,2,5,5,-5,2.5,0,0,0,0,0,0,0,0,6,6,-6,3\ntrue"

function shifts(xs, n) {
  var out = [], keys = {}, s = 0;
  for (var i = 0; i < xs.length; i++) {
    var r = xs[i] >>> n;
    s = (s + r) % 1000003;
    keys[r] = (keys[r] | 0) + 1;
    out.push(r, r === 2147483648, (r | 0), r * 3 - 1, typeof r);
  }
  return out.join(" ") + " | " + s + " | " + Object.keys(keys).length;
}
var xs = [0, 1, -1, 2147483647, -2147483648, 2147483648, 4294967295, 4294967296,
          -0.5, 1.5e10, NaN, "7", "-7", true, null, undefined];
var hash = 0;
for (var i = 0; i < 20000; i++) hash = ((hash * 31 + i) >>> 0) ^ (hash >>> 7);
var conv = [];
var vs = [1, -0, 2.5, "  12  ", "0x1f", "", "1e3", "abc", true, false, null, undefined,
          { valueOf() { return 4; } }, [5], [], new Date(0),
          { toString() { return "6"; } }];
for (var k = 0; k < 3; k++)
  for (var j = 0; j < vs.length; j++) conv.push(vs[j] - 0, vs[j] * 1, -vs[j], vs[j] / 2);
var sym;
try { Symbol() - 1; } catch (e) { sym = e instanceof TypeError; }
[shifts(xs, 0), shifts(xs, 1), shifts(xs, 31), hash, conv.join(","), sym].join("\n");
