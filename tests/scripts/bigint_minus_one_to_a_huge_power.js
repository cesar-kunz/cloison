// BigInt::exponentiate (ES2025 6.1.6.2.3) is the mathematical power:
// (-1n) ** e is 1n for an even e and -1n for an odd one, however large
// (2^64 and more included); 0n and 1n to any power are themselves; a
// larger base to such a power is a RangeError.
// expect: 1,1,1,-1,-1,1,0,RangeError,1,-1

var r = [];
function t(f) { try { r.push(String(f())); } catch (e) { r.push(e.name); } }
t(() => (-1n) ** (2n ** 64n));
t(() => (-1n) ** (2n ** 80n));
t(() => (-1n) ** (2n ** 64n + 2n));
t(() => (-1n) ** (2n ** 64n + 1n));
t(() => (-1n) ** (2n ** 100n + 3n));
t(() => 1n ** (2n ** 100n));
t(() => 0n ** (2n ** 100n));
t(() => 2n ** (2n ** 64n));
var e = 2n ** 70n, s = 0n;
for (var i = 0; i < 2000; i++) s += (-1n) ** (e + BigInt(i));
t(() => s === 0n ? 1 : 0);
t(() => (-1n) ** 63n);
r.join();
