// Compiled code stores to a class's static property straight into its slot
// (its shape is its own, its `prototype` being read-only). Once the class
// is a prototype, another class extending it, compiled loads through it may
// hold the slot's value as a constant, and the stores go by the runtime,
// which drops them: in code compiled before, in code compiled after, and in
// a loop running at the time. The values read are the last ones stored.
// expect: 0,0,0,300,7,3000
class Before {
  static k = { v: 0 };
}
class After {
  static k = { v: 0 };
}
class Running {
  static k = { v: 0 };
}
function store(c, o) {
  c.k = o;
}
var wrong = [0, 0, 0];

// Compiled while the class is no prototype, which it then becomes.
for (var i = 0; i < 3000; i++) store(Before, { v: i });
class B extends Before {}
function readB() {
  return B.k.v;
}
for (var i = 0; i < 3000; i++) readB();
for (var i = 0; i < 3000; i++) {
  store(Before, { v: i });
  if (readB() !== i) wrong[0]++;
}

// Prototypes already, a class and a plain object, a slot of each folded by a
// loop that reads it: a store of another value, by a function entered
// compiled, for the prototype's exact shape, drops it.
function folded(P, read) {
  function store(p, x) {
    for (var i = 0; i < 2000; i++) p.k = x;
  }
  // (Two values: a class's field stored one only goes by the runtime.)
  for (var i = 0; i < 20; i++) store(P, i % 2 ? 5 : 6);
  read();
  read();
  if (read() !== 100000) wrong[1]++;
  store(P, 7);
  if (read() !== 140000) wrong[1]++;
  store(P, 9);
  if (read() !== 180000) wrong[1]++;
}
var A = class extends After {};
folded(After, function () {
  var t = 0;
  for (var i = 0; i < 20000; i++) t += A.k;
  return t;
});
var P = { k: 0 };
var O = Object.create(P);
folded(P, function () {
  var t = 0;
  for (var i = 0; i < 20000; i++) t += O.k;
  return t;
});

// In the middle of a loop that stores.
var R = null;
function readR() {
  return R.k.v;
}
function loop(c, n) {
  for (var i = 0; i < n; i++) {
    c.k = { v: i };
    if (i === 4000) {
      R = class extends c {};
      for (var j = 0; j < 3000; j++) readR();
      // (A new slot in the same place, were the shape not another.)
      c.extra = 1;
    }
    if (i > 4000 && readR() !== i) wrong[2]++;
  }
}
loop(Running, 9000);

// A static counter, frozen after: each store throws, class code being strict.
class Count {
  static n = 0;
  static add() {
    Count.n++;
  }
}
for (var i = 0; i < 300; i++) Count.add();
var counted = Count.n;
Count.n = 7;
Object.freeze(Count);
var thrown = 0;
for (var i = 0; i < 3000; i++) {
  try {
    Count.add();
  } catch (e) {
    if (e instanceof TypeError) thrown++;
  }
}
wrong.concat(counted, Count.n, thrown).join();
