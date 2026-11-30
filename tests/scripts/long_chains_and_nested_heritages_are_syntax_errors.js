// A class's heritage is a left-hand-side expression, which a class may
// be: `class extends class extends …` nested in the parser through no
// stack check. A chain the parser makes in a loop (`a && a && …`,
// `a + a + …`) nests as deep as it is long, which the walks before a
// function's code recursed over with no check. Both overflowed the
// native stack; now SyntaxErrors. What compiled still does.
// expect: SyntaxError,SyntaxError,SyntaxError,301,1

var out = [];
function t(f) { try { out.push(String(f())); } catch (e) { out.push(e.name); } }
var a = 1;
t(() => eval("(" + "class extends ".repeat(200000) + "Object" + " {}".repeat(200000) + ")"));
t(() => eval("(function () { return a" + " && a".repeat(300000) + "; })"));
t(() => eval("(() => a" + " + a".repeat(300000) + ")"));
t(() => eval("(function () { return a" + " + a".repeat(300) + "; })")());
t(() => typeof eval("(" + "class extends ".repeat(20) + "Object" + " {}".repeat(20) + ")") === "function" ? 1 : 0);
out.join();
