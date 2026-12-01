// The same as an_intl_constructors_prototype_outlives_its_options_getters,
// with getters that allocate enough for collections without any GC
// setting: the prototype the proxy made, held by nothing else, outlived
// them only rooted.
// intl only: Intl is the `intl` feature's
// stress slow: hundreds of thousands of allocations
// expect: c0:c0:s0:s0 c5:c5:s5:s5

function mk(tag) {
  return new Proxy(function () {}, {
    get(t, k) {
      if (k !== 'prototype') return t[k];
      var p = { tag: tag };
      p['k' + tag] = [tag, tag];
      return p;
    }
  });
}
var junk = [];
var opts = {
  get localeMatcher() {
    for (var i = 0; i < 100000; i++) junk.push({ i: i, s: 'x' + i });
    junk = [];
    return 'best fit';
  }
};
var out = [];
for (var k = 0; k < 6; k++) {
  var c = Reflect.construct(Intl.Collator, ['en', opts], mk('c' + k));
  var s = Reflect.construct(Intl.Segmenter, ['en', opts], mk('s' + k));
  var pc = Object.getPrototypeOf(c), ps = Object.getPrototypeOf(s);
  out.push(pc.tag + ':' + pc['kc' + k][1] + ':' + ps.tag + ':' + ps['ks' + k][0]);
}
out[0] + ' ' + out[5];
