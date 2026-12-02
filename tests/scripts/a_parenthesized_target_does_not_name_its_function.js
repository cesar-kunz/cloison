// `(f) = function () {}` names nothing: a parenthesized identifier is no
// IdentifierRef, which NamedEvaluation needs (ECMA-262 13.15.2, and
// the logical assignments'); `f = function () {}` names it "f".
// expect: "" fn "" h
var fn, g, h = 0;
(fn) = function () {};
var a = fn.name;
fn = function () {};
((g)) ||= () => 1;
h ||= class {};
JSON.stringify(a) + " " + fn.name + " " + JSON.stringify(g.name) + " " + h.name;
