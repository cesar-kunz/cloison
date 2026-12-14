// Compiled code runs in the realm its function was made in: a function of
// another realm, called until it is hot, resolves a property of
// `Array.prototype` there, and a caller compiled here keeps this realm's. What it makes is
// its realm's too. (Until this was fixed, a second realm turned
// compilation off for the whole VM and pinned every call countdown at
// zero, so none of this ran compiled; the values are the same either way,
// which is the point.) Each realm has its own intrinsics (§9.3), so a
// method found on the callee's `Array.prototype` is its realm's.
// expect: theirs,mine,theirs,mine,false,false,true

var out = [], other = $262.createRealm();
other.evalScript('Array.prototype.whose = "theirs"; 0');
Array.prototype.whose = "mine";

var theirs = other.evalScript('(function (n) { var a = []; for (var i = 0; i < n; i++) a.push(i); return a.whose; })');
function mine(n) { var a = []; for (var i = 0; i < n; i++) a.push(i); return a.whose; }

// Both hot, and callers of each compiled in this realm: a direct call or
// an inlined body would read the wrong realm's `Array.prototype`.
function callThem(n) { var s = ""; for (var i = 0; i < n; i++) s = theirs(3); return s; }
function callMine(n) { var s = ""; for (var i = 0; i < n; i++) s = mine(3); return s; }
for (var k = 0; k < 200; k++) { callThem(5); callMine(5); }
out.push(callThem(5), callMine(5), theirs(3), mine(3));

// The objects a hot function of the other realm makes are its realm's.
var made = other.evalScript('(function (n) { var a = []; for (var i = 0; i < n; i++) a.push(i); return [a, {}]; })');
for (var k = 0; k < 200; k++) made(3);
var pair = made(3);
out.push(pair[0] instanceof Array, Object.getPrototypeOf(pair[1]) === Object.prototype, Array.isArray(pair[0]));
out.join()
