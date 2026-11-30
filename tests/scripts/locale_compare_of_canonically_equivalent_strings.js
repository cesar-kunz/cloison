// String.prototype.localeCompare returns 0 for canonically equivalent
// strings (ES2025 22.1.3.12): a precomposed letter and its base with a
// combining mark, marks in either canonical order, a singleton and its
// equivalent. Different strings still compare in a consistent order.
// expect: 0,0,0,0,0,0|-1,1,0|true

var r = [];
r.push([
  "ä".localeCompare("ä"),
  "Å".localeCompare("Å"),
  "Å".localeCompare("Å"),
  "ạ̇".localeCompare("ạ̇"),
  "ḍ̇".localeCompare("ḍ̇"),
  "가".localeCompare("가"),
].join());
r.push(["a".localeCompare("b"), "b".localeCompare("a"), "".localeCompare("")].join());
var ok = true;
for (var i = 0; i < 2000; i++) ok = ok && "café".localeCompare("café") === 0 && "x".localeCompare("y") < 0;
r.push(ok);
r.join("|");
