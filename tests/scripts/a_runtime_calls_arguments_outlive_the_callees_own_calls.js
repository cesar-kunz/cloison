// A compiled call site calling a callee other than the one it is bound
// to passes it, through the runtime, arguments the runtime copied out of
// the call site's registers. A strict callee passing its arguments on
// (`g.apply(this, arguments)`) after calls of its own, which collect
// (each runtime call replacing the arguments the collector finds), read
// that copy last: it was no root there, its cells were freed or moved.
// Expected value from V8.
// expect: ok

var fs = [];
for (var k = 0; k < 8; k++) {
  fs.push(new Function("a", "b", "c", "return a + b + " + k + ";"));
}
function args() { return arguments.length + ":" + Array.prototype.join.call(arguments, "|"); }
var junk;
function churn() { var o = []; for (var j = 0; j < 30; j++) o.push({ j: j, t: "y" + j }); junk = o; return o.length; }
var cbs = [churn, function () { return churn(); }, function () { return [1, 2].map(churn).length; }];
var H = { x: null }; function mk(i) { return { k: "7", i: i }; }
function g2(a, b) { "use strict"; return (arguments.length - 1) + ":" + a + "|" + (b === null ? "NULL" : b.k + (b.i === a ? "" : "!" + b.i)); }
function strict(a) { "use strict"; H.x = null; cbs[a % 3](); cbs[(a + 1) % 3](); cbs[(a + 2) % 3](); return g2.apply(this, arguments); }
function mapped(a) { arguments[0] = a + 1; return arguments.length + ":" + a + "|" + arguments[1]; }
function three(a, b, c) { return a + "," + b + "," + c; }
var calls = [args, strict, mapped, three];
function want(s, a, b) {
  return s === 2 ? "2:" + (a + 1) + "|" + b : s === 3 ? a + "," + b + ",undefined" : "2:" + a + "|" + b;
}
function scrub() { var v0=0,v1=0,v2=0,v3=0,v4=0,v5=0,v6=0,v7=0,v8=0,v9=0,v10=0,v11=0,v12=0,v13=0,v14=0,v15=0,v16=0,v17=0,v18=0,v19=0,v20=0,v21=0,v22=0,v23=0,v24=0,v25=0,v26=0,v27=0,v28=0,v29=0,v30=0,v31=0,v32=0,v33=0,v34=0,v35=0,v36=0,v37=0,v38=0,v39=0; return v0; }
function call(f, a, b) { return f(a, H.x, 0); }
var bad = [];
function check(how, s, i, r, w) {
  if (r !== w && bad.length < 5) bad.push(how + " " + s + " " + i + ": " + r + ", not " + w);
}
for (var i = 0; i < 20000; i++) {
  var s = (i / 10 | 0) % calls.length;
  var f = i % 10 >= 8 ? calls[s] : fs[i % 8];
  var w = f === calls[s] ? want(s, i, 7) : i + 7 + fs.indexOf(f);
  H.x = mk(i); scrub(); var rr = call(f, i, 7); if (f === calls[s] && s === 1) check("call", s, i, rr, w);
}
bad.length ? bad.join("; ") : "ok";