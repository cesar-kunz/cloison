// An arrow with a concise body's source text runs to the end of its last
// token, however long (Function.prototype.toString, the [[SourceText]]
// of the ArrowFunction), not one character past its start.
// expect: () => this|() => new.target|() => 123|() => "str"|x => x.foo|() => `t${1}u`|() => /re/g|() => x|() => { return 1 }

function f() { return [() => this, () => new.target]; }
var x;
f().concat([() => 123, () => "str", x => x.foo, () => `t${1}u`, () => /re/g, () => x, () => { return 1 }]).map(String).join("|");
