# Where the main engines don't follow the spec

A difference from V8, SpiderMonkey or JavaScriptCore isn't a bug in
cloison by itself: ECMA-262 decides. In general cloison follows the spec.
The exception is when the spec costs a lot of performance or memory and no
engine does it; then cloison behaves like the engines, and an option turns
on the spec's behavior for test262. These are the cases found so far.

Engines checked (with jsvu): V8 15.8.30, SpiderMonkey 159.0b1,
JavaScriptCore 323696, QuickJS 0.17.0.

## Summary

| Case | Spec | V8 | SM | JSC | QuickJS | cloison |
|---|---|---|---|---|---|---|
| Strict store to a global that the value creates | ReferenceError | no error | no error | no error | no error | no error; ReferenceError with `--strict-global-check` |
| Proper tail calls in strict code | required | no | no | yes | no | no; yes with `--tail-calls` |
| `o[k] op= v`: `k` converted to a key | once | twice | once | once | once | once |
| `o[k] = v`: when `k` is converted to a key | after `v` (since 2024) | after | after | after | before | after |
| A few early errors in `for` heads | see below | spec | spec | 3 deviations | spec | spec |

## Strict store to a global that the value creates

```js
"use strict";
undeclared = (globalThis.undeclared = 5);
```

The spec says this throws a ReferenceError. An assignment evaluates its
reference first (§13.15.2). When `undeclared` doesn't exist yet, that
reference is unresolvable, and PutValue on an unresolvable reference throws
in strict code. Creating the global while computing the value doesn't
change that.

No engine throws. V8, SpiderMonkey, JavaScriptCore and QuickJS look the
global up again when they store into it, and by then the value has
created it.

- SpiderMonkey's [bug 605515](https://bugzilla.mozilla.org/show_bug.cgi?id=605515)
  has been open since 2010 and is now P3 (duplicates:
  [1670495](https://bugzilla.mozilla.org/show_bug.cgi?id=1670495),
  [1799290](https://bugzilla.mozilla.org/show_bug.cgi?id=1799290)).
- WebKit's [bug 247493](https://bugs.webkit.org/show_bug.cgi?id=247493)
  was closed WONTFIX on 2022-11-14, "since the spec will be upgraded".

The spec may follow the engines.
[ecma262 PR #2205](https://github.com/tc39/ecma262/pull/2205),
"Re-resolve unresolvable references on the global in PutValue", would
make their behavior the spec. A V8 engineer opened it in 2020. It is
still open and needs consensus (see also
[issue #467](https://github.com/tc39/ecma262/issues/467), "Reference
type and implementation reality").

**cloison** behaves like the engines by default, which is also where the
spec is likely heading, and pays nothing.
`cloison --strict-global-check` (or `cloison::js::set_global_store_check`
for an embedder) compiles a check before the value instead. The test262
scripts pass that option, for
`language/identifier-resolution/assign-to-global-undefined.js`.

The other order does agree everywhere. A strict store to a global that
existed when the reference was made, but that the value deletes,
throws a ReferenceError in every engine and in cloison (SetMutableBinding,
§9.1.1.2.5). An [esdiscuss thread of 2015](https://esdiscuss.org/topic/assignment-of-global-variables-deleted-by-their-rhs-in-strict-mode)
reports otherwise, but that was before the engines changed.

## Proper tail calls

```js
"use strict";
function count(n) { return n === 0 ? "done" : count(n - 1); }
count(1e7);
```

Since ES2015, a call in tail position in strict code must not grow the
stack (§15.10, PrepareForTailCall). test262 tags these tests
`tail-call-optimization`.

Only JavaScriptCore implements this.
- V8 implemented it behind a flag and then removed it.
- SpiderMonkey never implemented it.

Their objections: frames disappear from stack traces and from debuggers,
and the speed cost is unclear. They proposed explicit syntax instead
([syntactic tail calls](https://github.com/tc39/proposal-ptc-syntax)),
but that proposal is inactive.

**cloison** behaves like V8 and SpiderMonkey by default.
`cloison --tail-calls` (`cloison::js::set_tail_calls` for an embedder)
makes strict code's calls in tail position run in the caller's frame,
and the test262 scripts pass it. It costs nothing when off: the bytecode
is the same.

When on, it does cost:
- The interpreter reuses the frame, and compiled code leaves to the
  interpreter at every tail call.
- A function with a tail call is neither inlined nor called directly from
  compiled code. In a strict loop full of `return f(x)`, that's tens of
  times slower.
- A few callees still take an ordinary call:
  - bound functions;
  - constructors;
  - a function on its first call;
  - a function of another realm;
  - one passing `arguments` on with `apply`.

## Compound assignment to a computed key

```js
var o = { p: 1 };
var k = { toString() { log.push("key"); return "p"; } };
o[k] += (log.push("rhs"), 1);
```

The spec converts `k` to a property key once, when it reads `o[k]` (GetValue
of the reference, then PutValue on the same key), so the log is
`key,rhs`. V8 converts it a second time for the store and logs
`key,rhs,key`. V8 said it would fix this, at low priority
([ecma262 #3295](https://github.com/tc39/ecma262/issues/3295)).
SpiderMonkey, JavaScriptCore, QuickJS and **cloison** follow the spec.

## Simple assignment to a computed key: the spec changed

```js
o[k] = (log.push("rhs"), 1);
```

Until 2024 the spec converted `k` to a key while evaluating the left side,
before the value, so the log was `key,rhs`. V8, SpiderMonkey and
JavaScriptCore all convert it after the value. The spec changed to match
them: [ecma262 PR #3307](https://github.com/tc39/ecma262/pull/3307), for
[issue #3295](https://github.com/tc39/ecma262/issues/3295). Now the
reference keeps the value unconverted until PutValue.

QuickJS still converts the key first, as the old spec did. **cloison**
converts it after the value, as the current spec does.

## Early errors JavaScriptCore gets wrong

These came up while testing cloison's parser against the other engines.
V8, SpiderMonkey, QuickJS and **cloison** follow the spec on all three:

- `var let; for (let in {});` in sloppy code is valid: `let` is an
  identifier there. JSC rejects it.
- `for await (async of [])` inside an async function is valid. The
  lookahead restriction of §14.7.5 forbids `for (async of`, not `for await
  (async of`. JSC rejects it.
- `"use strict"; for (eval in {});` is a SyntaxError: `eval` can't be
  an assignment target in strict code (§13.15.1). JSC accepts it.

## Where test262 disagrees with the spec

`annexB/language/function-code/block-decl-func-skip-arguments.js` is older
than the current Annex B. Since ES2018, B.3.2.1 hoists a block function
named `arguments`. SpiderMonkey, JavaScriptCore and V8 fail the test, and
so does cloison, on purpose; see the header of
`tests/test262-known-fails.txt`.
