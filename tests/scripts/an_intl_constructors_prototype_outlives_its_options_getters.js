// `new Intl.Collator` and `new Intl.Segmenter` read the new target's
// `prototype` first (OrdinaryCreateFromConstructor), then the locales
// and the options: a proxy's `get` makes a new prototype, held by
// nothing else, that outlives the options' getters, which collect.
// intl only: Intl is the `intl` feature's
// expect: c0:c0:s0:s0 c19:c19:s19:s19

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
    for (var i = 0; i < 200; i++) junk.push({ i: i, s: 'x' + i });
    junk = [];
    return 'best fit';
  }
};
var out = [];
for (var k = 0; k < 20; k++) {
  var c = Reflect.construct(Intl.Collator, ['en', opts], mk('c' + k));
  var s = Reflect.construct(Intl.Segmenter, ['en', opts], mk('s' + k));
  var pc = Object.getPrototypeOf(c), ps = Object.getPrototypeOf(s);
  out.push(pc.tag + ':' + pc['kc' + k][1] + ':' + ps.tag + ':' + ps['ks' + k][0]);
}
out[0] + ' ' + out[19];
