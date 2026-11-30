// TypedArray [[PreventExtensions]] fails for a typed array whose length
// may change (length-tracking, or on a resizable buffer that isn't
// shared: IsTypedArrayFixedLength), and SetIntegrityLevel fails on a
// typed array with elements, which can't be made non-configurable: a
// TypeError from Object.seal, Object.freeze and Object.preventExtensions.
// expect: false,TypeError|TypeError,TypeError|false,true|TypeError,false,true|ok,true,false,ok,true|true,false|false,TypeError

var r = [];
function t(f) { try { f(); return "ok"; } catch (e) { return e.name; } }
var rab = new ArrayBuffer(4, { maxByteLength: 8 });
r.push([Reflect.preventExtensions(new Uint8Array(rab)), t(() => Object.seal(new Uint8Array(1)))]);
r.push([t(() => Object.preventExtensions(new Uint8Array(rab))), t(() => Object.freeze(new Uint8Array(rab, 0, 0)))]);
r.push([Reflect.preventExtensions(new Uint8Array(rab, 0, 2)), Reflect.preventExtensions(new Uint8Array(4))]);
// Made non-extensible before the elements fail.
var u = new Uint8Array(1); u.x = 1;
r.push([t(() => Object.freeze(u)), Object.isExtensible(u), Object.getOwnPropertyDescriptor(u, "x").configurable]);
var e = new Uint8Array(0); e.x = 1;
r.push([t(() => Object.seal(e)), Object.isSealed(e), Object.isFrozen(e), t(() => Object.freeze(e)), Object.isFrozen(e)]);
// A growable shared buffer only grows: a view of a fixed length on it is
// fixed-length, a length-tracking one isn't.
var gsab = new SharedArrayBuffer(4, { maxByteLength: 8 });
r.push([Reflect.preventExtensions(new Uint8Array(gsab, 0, 2)), Reflect.preventExtensions(new Uint8Array(gsab))]);
r.push([Reflect.preventExtensions(new Proxy(new Uint8Array(rab), {})), t(() => Object.seal(new Uint8Array(rab, 0, 0)))]);
r.join("|");
