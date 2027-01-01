// A global's or a function's field that only ever was stored the value it
// holds is constant, and compiled loads hold its value, unchecked. After
// many such stores it is made mutable, for the stores to be cached, unless
// compiled code holds its value: loads compiled before or after see the
// next value, whoever stores it, of whatever representation
// (an int32 stored into a field of doubles, -0 over 0, NaN again). A store
// to a read-only field or an accessor is no store of what it holds.
// expect: 20000,40000,20000,40000,0,-Infinity,Infinity,NaN,1.5,2,-Infinity,-Infinity,3000,1,3001,true,40000
"use strict";
var out = [];
var G = { v: 1 };
let L = { v: 1 };
function F() {}
F.k = { v: 1 };
var wG = function (x) {
    G = x;
  },
  wL = function (x) {
    L = x;
  },
  wF = function (x) {
    F.k = x;
  };
function readAll() {
  var t = 0;
  for (var i = 0; i < 20000; i++) t += (G.v + L.v + F.k.v) / 3;
  return Math.round(t);
}
// Folded, stored unchanged past the limit, then changed by compiled code.
readAll();
readAll();
for (var i = 0; i < 3000; i++) wG(G), wL(L), wF(F.k);
readAll();
out.push(readAll());
var two = { v: 2 };
wG(two), wL(two), wF(two);
out.push(readAll());

// (Each function's field has a name of its own: two functions' of one name
// are one field, constant or not.) Each store made in a loop, its function never called again.
function H() {}
H.h = 1;
function readH() {
  var t = 0;
  for (var i = 0; i < 20000; i++) t += H.h;
  return t;
}
function loopH(x) {
  for (var i = 0; i < 20000; i++) H.h = x;
}
for (var i = 0; i < 5; i++) readH(), loopH(1);
out.push(readH());
loopH(2);
out.push(readH());

// Zeros, NaN, and an int32 into a field of doubles.
var Z = 0;
function setZ(x) {
  for (var i = 0; i < 300; i++) Z = x;
}
function getZ() {
  return Z;
}
for (var i = 0; i < 300; i++) setZ(0), getZ();
out.push(getZ());
setZ(-0);
out.push(1 / getZ());
setZ(0);
out.push(1 / getZ());
for (var i = 0; i < 20; i++) setZ(NaN);
out.push(getZ());
var D = 1.5;
function setD(x) {
  for (var i = 0; i < 300; i++) D = x;
}
for (var i = 0; i < 20; i++) setD(1.5);
out.push(D);
setD(2);
out.push(D);
// While still constant: -0 is no store of the 0 it holds.
var Y = 0;
function X() {}
X.x = 0;
Y = 0;
X.x = 0;
Y = -0;
X.x = -0;
out.push(1 / Y, 1 / X.x);

// A read-only field throws at each store, of its own value too; an
// accessor's setter is called at each.
var R = Object.defineProperty(function () {}, "k", { value: 1, writable: false, configurable: true });
var thrown = 0;
for (var i = 0; i < 3000; i++) {
  try {
    R.k = 1;
  } catch (e) {
    thrown++;
  }
}
out.push(thrown, R.k);
var calls = 0;
var S = Object.defineProperty(function () {}, "k", { set: function (x) { calls++; }, get: function () { return 1; } });
for (var i = 0; i < 3000; i++) S.k = 1;
// And on a field made mutable before it became one.
function T() {}
T.t = 1;
function wT(x) {
  T.t = x;
}
for (var i = 0; i < 3000; i++) wT(1);
Object.defineProperty(T, "t", { set: function (x) { calls++; }, get: function () { return 1; } });
wT(1);
out.push(calls);
// Stored through the object.
var V = 1;
function wV(g, x) {
  for (var i = 0; i < 300; i++) g.V = x;
}
function readV() {
  var t = 0;
  for (var i = 0; i < 300; i++) t += V;
  return t;
}
for (var i = 0; i < 50; i++) wV(globalThis, 1), readV();
wV(globalThis, 2);
out.push(readV() === 600);

// By a site that met many shapes, compiled before it met the function.
function M() {}
M.m = 1;
function wM(os, n, x) {
  for (var i = 0; i < n; i++) os[i % os.length].m = x;
}
var many = [];
for (var i = 0; i < 12; i++) {
  var o = {};
  o["p" + i] = 0;
  o.m = 0;
  many.push(o);
}
for (var i = 0; i < 40; i++) wM(many, 1200, i);
function readM() {
  var t = 0;
  for (var i = 0; i < 20000; i++) t += M.m;
  return t;
}
for (var i = 0; i < 5; i++) wM([M], 1, 1), readM();
wM([M], 1, 2);
out.push(readM());
out.join();
