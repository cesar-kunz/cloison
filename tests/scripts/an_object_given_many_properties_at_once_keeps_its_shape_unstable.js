// The engine gives some objects of its own several properties through one
// shape, which no transition of the one they had leads to. Compiled code
// that saw another object of the former must not take it for the shape of
// all that have at least its properties: it read `evalScript` below from
// `Object.prototype`, for the host object having its own.
// expect: proto function proto

Object.prototype.evalScript = "proto";
var host = $262, first = Reflect.ownKeys(host)[0], like = new Object();
Object.defineProperty(like, first, Object.getOwnPropertyDescriptor(host, first));
function f(o) { var x; for (var i = 0; i < 3000; i++) x = o.evalScript; return x; }
for (var i = 0; i < 300; i++) f(like);
[f(like), typeof f(host), f(like)].join(" ")
