// A script's `var` with no initializer by the name of an existing global
// leaves it as it is (ECMA-262 16.1.7 GlobalDeclarationInstantiation,
// 9.1.1.4.17 CreateGlobalVarBinding: nothing when the global object has
// its own property by the name, no Get nor Set): no store, so no
// TypeError for a read-only one's in strict code, and an accessor's
// getter and setter are not called, a throwing getter's no error.
// expect: number number undefined | end
"use strict";
var NaN;
var Infinity;
var undefined;
var log = [];
Object.defineProperty(globalThis, "acc", {
  get() { log.push("get"); return 1; },
  set(v) { log.push("set " + v); },
  configurable: true,
});
Object.defineProperty(globalThis, "thrower", {
  get() { throw new Error("get"); },
  configurable: true,
});
$262.evalScript("var acc; var thrower;");
$262.evalScript("'use strict'; var acc;");
log.push("end");
typeof NaN + " " + typeof Infinity + " " + typeof undefined + " | " + log.join(",");
