// An object that becomes a prototype leaves its shape for a copy of its
// own, which then gains properties in no transition from the shape it
// left: that shape must not count as stable, as if every object of at
// least it had exactly it. Compiled code read a prototype's own getter,
// data property or setter as the shape it left had it (absent), next to
// an object still of that shape: as a join of the two receivers' types,
// or a field's type of an object stored before it became a prototype.
// expect: 1500 1500 3000 1500 1500 0 3000 1500 1499 true
var out = [];
function count(f) {
    var c = 0;
    for (var i = 0; i < 3000; i++) if (f(i) === 7) c++;
    return c;
}

// A getter defined on an object that is already a prototype, read on
// it and on an object of the shape it left.
var P0 = { a: 1 };
var P1 = { a: 1 };
Object.create(P1);
Object.defineProperty(P1, 'g', { get: function () { return 7; }, configurable: true });
out.push(count(function (i) { var r = i & 1 ? P1 : P0; return r.g; }));

// A data property added to a prototype.
var Q0 = { b: 1 };
var Q1 = { b: 1 };
Object.create(Q1);
Q1.d = 7;
out.push(count(function (i) { var r = i & 1 ? Q1 : Q0; return r.d; }));

// A data property inherited from the prototype's own prototype.
var GP = { e: 7 };
var S0 = { c: 1, e: 0 };
var S1 = { c: 1 };
Object.create(S1);
Object.setPrototypeOf(S1, GP);
var S2 = { c: 1 };
out.push(count(function (i) { var r = i & 1 ? S1 : S2; return r.e === undefined ? 7 : r.e; }));

// A field typed by an object stored before it became a prototype.
var F0 = { f: 1 };
var F1 = { f: 1 };
var h0 = { o: F0 };
var h1 = { o: F1 };
Object.create(F1);
Object.defineProperty(F1, 'g', { get: function () { return 7; }, configurable: true });
out.push(count(function (i) { return (i & 1 ? h1 : h0).o.g; }));

// `in` of the prototype's own property.
var I0 = { k: 1 };
var I1 = { k: 1 };
Object.create(I1);
I1.m = 1;
out.push(count(function (i) { var r = i & 1 ? I1 : I0; return 'm' in r ? 7 : 0; }));

// A setter on the prototype, stored to on it and on an object of the
// shape it left: the store adds the property to the second only.
var calls = 0;
var T0s = [];
var T1 = { t: 1 };
Object.create(T1);
Object.defineProperty(T1, 'v', { set: function (x) { calls++; }, configurable: true });
for (var j = 0; j < 1500; j++) T0s.push({ t: 1 });
function set(i) { var r = i & 1 ? T1 : T0s[i >> 1]; r.v = i; }
for (var i = 0; i < 3000; i++) set(i);
out.push(Object.getOwnPropertyDescriptor(T1, 'v').value === undefined ? 0 : 1);
out.push(calls * 2);
out.push(T0s.filter(function (o) { return o.v % 2 === 0; }).length);

// An array whose elements are typed by such a shape, given the
// prototype: it holds it as it is.
var E0 = { p: 1 };
var E1 = { p: 1 };
Object.create(E1);
E1.n = 7;
var arr = [E0];
function push(i) { arr.push(i & 1 ? E1 : E0); }
for (var i = 0; i < 2999; i++) push(i);
out.push(arr.filter(function (o) { return o.n === 7; }).length);
out.push(arr[2].n === 7);
out.join(' ');
