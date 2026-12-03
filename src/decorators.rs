//! Decorators (proposal-decorators, stage 3; with decorator metadata):
//! what the code of a class with decorators calls.
//!
//! Such a class's code (see `codegen::Gen::class_decorated`) evaluates
//! its decorators and its elements in order, each into a record, then
//! calls [`decorate_elements`], which applies them as
//! ClassDefinitionEvaluation does: the static methods' and accessors'
//! decorators, the instance ones', the static fields', the instance
//! fields'; then, once what its instances get is set up,
//! [`decorate_class`] the class's. Its decorated fields' initializers call
//! [`decorated_init`] and [`decorated_extra`]. A class without decorators
//! takes none of these paths.
//!
//! The records, in one array (`elems`): first the instance methods'
//! extra initializers, the static methods', the class's, and the
//! metadata object; then a record per `ast::ClassMember`, in order, an
//! array of [`KIND`], [`FLAGS`], [`KEY`], [`VALUE`], [`SET`] and
//! [`DECORATORS`] (`[decorator, this, …]` in source order, or
//! `undefined`); a decorated field or auto-accessor's gets its
//! [`INITS`] and [`EXTRA`] here.

use crate::brand::{Args, Fresh, Scope};
use crate::object::{Obj, object_value};
use crate::props::{Desc, is_callable, is_object};
use crate::raw::ObjectPtr;
use crate::value::Value;
use crate::vm::{Error, Key, Result, Vm};

/// `elems`' head: the instance methods' extra initializers, the static
/// ones', the class's, the metadata object.
const INSTANCE_EXTRA: usize = 0;
const STATIC_EXTRA: usize = 1;
const CLASS_EXTRA: usize = 2;
const METADATA: usize = 3;
const HEAD: usize = 4;

/// A record's fields.
pub(crate) const KIND: usize = 0;
pub(crate) const FLAGS: usize = 1;
pub(crate) const KEY: usize = 2;
pub(crate) const VALUE: usize = 3;
pub(crate) const SET: usize = 4;
pub(crate) const DECORATORS: usize = 5;
const INITS: usize = 6;
const EXTRA: usize = 7;

/// Kinds (`ast::ClassMember::kind`'s).
const METHOD: i32 = 0;
const GETTER: i32 = 1;
const SETTER: i32 = 2;
const FIELD: i32 = 3;
const ACCESSOR: i32 = 4;

/// Flags.
pub(crate) const STATIC: i32 = 1;
pub(crate) const COMPUTED: i32 = 2;
pub(crate) const PRIVATE: i32 = 4;

/// Element `i` of array `a`, `undefined` past its length.
fn at(a: Value, i: usize) -> Value {
    if !a.is_cell() {
        return Value::UNDEFINED;
    }
    let o = Obj::of(a);
    if i < o.elems_len() as usize { o.elem(i) } else { Value::UNDEFINED }
}

fn len(a: Value) -> usize {
    if a.is_cell() { Obj::of(a).elems_len() as usize } else { 0 }
}

fn int(v: Value) -> i32 {
    v.to_number() as i32
}

/// Element `i` of internal array `a` set to `v`: an own data property
/// defined, never a [[Set]], which would ask `Array.prototype` (whose
/// setters must not see the records: they hold private names).
fn put(vm: &mut Vm, a: Value, i: usize, v: Value) -> Result<()> {
    vm.create_data_property(a, Key::Index(i as u32), v)
}

/// `v` appended to internal array `a` (as [`put`]).
fn push(vm: &mut Vm, a: Value, v: Value) -> Result<()> {
    put(vm, a, len(a), v)
}

fn string(vm: &mut Vm, s: &str) -> Value {
    let u: Vec<u16> = s.encode_utf16().collect();
    vm.string_constant(&u)
}

/// `decorator_metadata(heritage)`: a class's metadata object, inheriting
/// from its parent class's `[Symbol.metadata]` if an object (proposal
/// decorator-metadata).
pub(crate) fn decorator_metadata(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let h = a[0];
    let parent = if h == Value::HOLE || h.is_null() {
        Value::NULL
    } else {
        let k = metadata_key(vm);
        // take: given at once to the allocation below, which doesn't collect.
        let p = vm.get_key_b(h, k)?.take();
        if is_object(p) { p } else { Value::NULL }
    };
    Ok(object_value(vm.mu().new_plain(parent).obj().ptr()))
}

fn metadata_key(vm: &mut Vm) -> Key {
    Key::Name(vm.intern_name(&format!("{}Symbol.metadata", crate::symbol::SYMBOL_MARK)))
}

/// `decorate_elements(F, proto, elems)`: the decorators of a class's
/// elements applied, its methods and accessors defined, its static
/// private methods added (proposal-decorators,
/// ClassDefinitionEvaluation's steps from "Let
/// instanceMethodExtraInitializers be a new empty List" to the static
/// private methods). The class's code then sets up what its instances
/// get (its private methods' variables, its fields' function), before
/// [`decorate_class`] calls its own decorators, which may construct it.
pub(crate) fn decorate_elements(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let (f, proto, elems) = (a[0], a[1], a[2]);
    let sc = Scope::new(vm);
    for i in [INSTANCE_EXTRA, STATIC_EXTRA, CLASS_EXTRA] {
        let l = vm.mu().new_array().root(&sc);
        put(vm, elems, i, l.v())?;
    }
    let n = len(elems);
    // (Functions of computed keys named first: MethodDefinitionEvaluation
    // names them, before any decorator runs.)
    for i in HEAD..n {
        let r = at(elems, i);
        let kind = int(at(r, KIND));
        if int(at(r, FLAGS)) & COMPUTED == 0 || kind == FIELD {
            continue;
        }
        let key = crate::intrinsics::to_property_key(vm, at(r, KEY))?;
        let prefix = match kind {
            GETTER | ACCESSOR => "get",
            SETTER => "set",
            _ => "",
        };
        crate::intrinsics::set_function_name(vm, at(r, VALUE), key, prefix)?;
        if kind == ACCESSOR {
            crate::intrinsics::set_function_name(vm, at(r, SET), key, "set")?;
        }
    }
    // Methods, getters, setters and auto-accessors, static then not.
    for st in [true, false] {
        let home = if st { f } else { proto };
        for i in HEAD..n {
            // (Held: its slots are stored into, the decorators called.)
            let held = Scope::new(vm);
            let r = held.root(at(elems, i)).v();
            let (kind, flags) = (int(at(r, KIND)), int(at(r, FLAGS)));
            if kind == FIELD || (flags & STATIC != 0) != st {
                continue;
            }
            if !at(r, DECORATORS).is_undefined() {
                let extra = if kind == ACCESSOR {
                    let e = vm.mu().new_array().root(&sc);
                    let inits = vm.mu().new_array().root(&sc);
                    put(vm, r, INITS, inits.v())?;
                    put(vm, r, EXTRA, e.v())?;
                    e.v()
                } else {
                    at(elems, if st { STATIC_EXTRA } else { INSTANCE_EXTRA })
                };
                apply(vm, elems, r, extra, st)?;
            }
            if flags & PRIVATE == 0 {
                define(vm, home, r)?;
            }
        }
    }
    // Fields, static then not.
    for st in [true, false] {
        for i in HEAD..n {
            let held = Scope::new(vm);
            let r = held.root(at(elems, i)).v();
            let (kind, flags) = (int(at(r, KIND)), int(at(r, FLAGS)));
            if kind != FIELD || (flags & STATIC != 0) != st || at(r, DECORATORS).is_undefined() {
                continue;
            }
            let inits = vm.mu().new_array().root(&sc);
            put(vm, r, INITS, inits.v())?;
            let e = vm.mu().new_array().root(&sc);
            put(vm, r, EXTRA, e.v())?;
            apply(vm, elems, r, e.v(), st)?;
        }
    }
    // The static private methods and accessors, on the class
    // (InitializePrivateMethods).
    for i in HEAD..n {
        let r = at(elems, i);
        let (kind, flags) = (int(at(r, KIND)), int(at(r, FLAGS)));
        if kind == FIELD || flags & (STATIC | PRIVATE) != STATIC | PRIVATE {
            continue;
        }
        if kind == ACCESSOR {
            crate::intrinsics::private_method(vm, &[f, at(r, KEY), at(r, VALUE), Value::from_i32(1)])?;
            let r = at(elems, i);
            crate::intrinsics::private_method(vm, &[f, at(r, KEY), at(r, SET), Value::from_i32(2)])?;
        } else {
            crate::intrinsics::private_method(vm, &[f, at(r, KEY), at(r, VALUE), Value::from_i32(kind)])?;
        }
    }
    Ok(Value::UNDEFINED)
}

/// `decorate_class(F, elems, decorators, name)`: the decorators of class
/// `F`, its elements' applied by [`decorate_elements`], applied innermost
/// (last) first, and its metadata defined: the class
/// (ApplyDecoratorsToClassDefinition). `name`: the className their
/// context gets: its binding's name, or for an anonymous class under a
/// computed key, that key (NamedEvaluation), which `Gen::class` named
/// `F` after when it made it, before any decorator runs (a class they
/// return isn't named).
pub(crate) fn decorate_class(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let (f, elems, decorators) = (a[0], a[1], a[2]);
    let sc = Scope::new(vm);
    let key = crate::intrinsics::to_property_key(vm, a[3])?;
    let name = match key {
        Key::Index(_) => vm.key_string(key),
        Key::Name(_) => vm.key_value(key),
    };
    let name = sc.root(name).v();
    let class = sc.root(f);
    let extra = at(elems, CLASS_EXTRA);
    let kind_str = string(vm, "class");
    let mut j = len(decorators) / 2;
    while j > 0 {
        j -= 1;
        let (dec, this) = (at(decorators, 2 * j), at(decorators, 2 * j + 1));
        let adder = add_initializer(vm, extra)?.root(&sc);
        let cx = {
            let op = object_value(vm.object_prototype);
            vm.mu().new_plain(op)
        }
        .root(&sc);
        let names = ["kind", "name", "addInitializer", "metadata"];
        let values = [kind_str, name, adder.v(), at(elems, METADATA)];
        fill(vm, cx.v(), &names, &values)?;
        let r = vm.call_b(dec, this, &[class.v(), cx.v()])?.root(&sc);
        crate::promise::set_slot(adder.obj(), 1, Value::TRUE);
        if is_callable(r.v()) {
            class.set(r.v());
        } else if !r.v().is_undefined() {
            return Err(Error::type_error("A class decorator returned neither a function nor undefined"));
        }
    }
    // `F[Symbol.metadata]`.
    let k = metadata_key(vm);
    let d = Desc::data(at(elems, METADATA), true, true, true);
    if !vm.define_own_property(class.obj(), k, &d)? {
        return Err(Error::type_error("Cannot redefine Symbol.metadata"));
    }
    Ok(class.v())
}

/// Data properties `names` of new object `o`, with `values`.
fn fill(vm: &mut Vm, o: Value, names: &[&str], values: &[Value]) -> Result<()> {
    for (n, &v) in names.iter().zip(values) {
        let a = vm.intern_name(n);
        vm.create_data_property(o, Key::Name(a), v)?;
    }
    Ok(())
}

/// Record `r`'s decorators applied, innermost (last) first, its value
/// replaced by what they return, the initializers they return added
/// (ApplyDecoratorsToElementDefinition); `extra`: where their
/// `addInitializer` adds.
fn apply(vm: &mut Vm, elems: Value, r: Value, extra: Value, is_static: bool) -> Result<()> {
    let sc = Scope::new(vm);
    let (kind, flags, key) = (int(at(r, KIND)), int(at(r, FLAGS)), at(r, KEY));
    let private = flags & PRIVATE != 0;
    let decorators = at(r, DECORATORS);
    let kind_str = string(vm, ["method", "getter", "setter", "field", "accessor"][kind as usize]);
    let name = if private { crate::symbol::description(key) } else { key };
    let mut j = len(decorators) / 2;
    while j > 0 {
        j -= 1;
        let (dec, this) = (at(decorators, 2 * j), at(decorators, 2 * j + 1));
        let adder = add_initializer(vm, extra)?.root(&sc);
        let access = access_object(vm, kind, key, private)?.root(&sc);
        let cx = {
            let op = object_value(vm.object_prototype);
            vm.mu().new_plain(op)
        }
        .root(&sc);
        let names = ["kind", "access", "static", "private", "name", "addInitializer", "metadata"];
        let values = [
            kind_str,
            access.v(),
            Value::from_bool(is_static),
            Value::from_bool(private),
            name,
            adder.v(),
            at(elems, METADATA),
        ];
        fill(vm, cx.v(), &names, &values)?;
        let value = match kind {
            FIELD => Value::UNDEFINED,
            ACCESSOR => {
                let o = {
                    let op = object_value(vm.object_prototype);
                    vm.mu().new_plain(op)
                }
                .root(&sc);
                fill(vm, o.v(), &["get", "set"], &[at(r, VALUE), at(r, SET)])?;
                o.v()
            }
            _ => at(r, VALUE),
        };
        let v = vm.call_b(dec, this, &[value, cx.v()])?.root(&sc);
        crate::promise::set_slot(adder.obj(), 1, Value::TRUE);
        let v = v.v();
        match kind {
            FIELD => {
                if is_callable(v) {
                    push(vm, at(r, INITS), v)?;
                } else if !v.is_undefined() {
                    return Err(Error::type_error("A field decorator returned neither a function nor undefined"));
                }
            }
            ACCESSOR => {
                if is_object(v) {
                    let held = sc.root(v);
                    for (prop, slot) in [("get", Some(VALUE)), ("set", Some(SET)), ("init", None)] {
                        let f = vm.get_b(held.v(), prop)?.root(&sc);
                        if is_callable(f.v()) {
                            match slot {
                                Some(s) => put(vm, r, s, f.v())?,
                                None => push(vm, at(r, INITS), f.v())?,
                            }
                        } else if !f.v().is_undefined() {
                            return Err(Error::type_error(format!(
                                "An accessor decorator's result's `{prop}` is not a function"
                            )));
                        }
                    }
                } else if !v.is_undefined() {
                    return Err(Error::type_error("An accessor decorator returned neither an object nor undefined"));
                }
            }
            _ => {
                if is_callable(v) {
                    put(vm, r, VALUE, v)?;
                } else if !v.is_undefined() {
                    return Err(Error::type_error("A method decorator returned neither a function nor undefined"));
                }
            }
        }
    }
    Ok(())
}

/// Record `r`'s method, getter, setter or auto-accessor defined on `home`
/// (DefineMethodProperty: not enumerable).
fn define(vm: &mut Vm, home: Value, r: Value) -> Result<()> {
    let key = crate::intrinsics::to_property_key(vm, at(r, KEY))?;
    let (get, set) = (at(r, VALUE), at(r, SET));
    let d = match int(at(r, KIND)) {
        METHOD => Desc::data(get, true, false, true),
        GETTER => Desc { get: Some(get), enumerable: Some(false), configurable: Some(true), ..Default::default() },
        SETTER => Desc { set: Some(get), enumerable: Some(false), configurable: Some(true), ..Default::default() },
        _ => Desc::accessor(get, set, false, true),
    };
    if !vm.define_own_property(Obj::of(home), key, &d)? {
        return Err(Error::type_error("Cannot redefine a non-configurable property"));
    }
    Ok(())
}

/// `decorated_init(o, elems, i, value)`: field or auto-accessor `i`'s
/// initial value `value` (its initializer's, an anonymous function under
/// a computed key named after it already: see `Gen::named_value`) given to the
/// initializers its decorators returned, outermost first: the value it
/// is defined with (InitializeFieldOrAccessor). The list has them in
/// application order, innermost first, where
/// ApplyDecoratorsToElementDefinition prepends each: so read backwards.
/// (The field's own initializer runs first, as in TypeScript and the
/// proposal's README, which give it the "initial value".)
pub(crate) fn decorated_init(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let (o, elems, i) = (a[0], a[1], int(a[2]) as usize);
    let inits = at(at(elems, HEAD + i), INITS);
    let mut value = a[3];
    for k in (0..len(inits)).rev() {
        // take: given at once to the next call, or returned.
        value = vm.call_b(at(inits, k), o, &[value])?.take();
    }
    Ok(value)
}

/// `decorated_extra(o, elems, i)`: the extra initializers (added by
/// `addInitializer`) of field or auto-accessor `i`, or with `i` -1, -2 or
/// -3 of the instance methods, the static ones or the class, called with
/// `o`.
pub(crate) fn decorated_extra(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let (o, elems, i) = (a[0], a[1], int(a[2]));
    let list = match i {
        -1 => at(elems, INSTANCE_EXTRA),
        -2 => at(elems, STATIC_EXTRA),
        -3 => at(elems, CLASS_EXTRA),
        i => at(at(elems, HEAD + i as usize), EXTRA),
    };
    for k in 0..len(list) {
        let _ = vm.call_b(at(list, k), o, &[])?;
    }
    Ok(Value::UNDEFINED)
}

/// `decorated_get(elems, i, field)`: field `field` of element `i`'s
/// record (a private method once decorated, for its variable).
pub(crate) fn decorated_get(_: &mut Vm, a: &[Value]) -> Result<Value> {
    Ok(at(at(a[0], HEAD + int(a[1]) as usize), int(a[2]) as usize))
}

// ---- The context object's functions ----

/// A context object's `addInitializer`, adding to array `list` until
/// its decorator returns (slot 1 then true: CreateAddInitializerFunction's
/// decorationState).
fn add_initializer(vm: &mut Vm, list: Value) -> Result<Fresh<'_>> {
    let t = crate::promise::decorator_template(vm, 3);
    Ok(Fresh::new(vm.mu().make(|vm| crate::promise::native_closure(vm, t, &[list, Value::FALSE])).v()))
}

pub(crate) fn add_initializer_fn(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let me = vm.callee_obj();
    if crate::promise::slot(me, 1) == Value::TRUE {
        return Err(Error::type_error("addInitializer called after its decorator returned"));
    }
    let f = a.slice().first().copied().unwrap_or(Value::UNDEFINED);
    if !is_callable(f) {
        return Err(Error::type_error("addInitializer's argument is not a function"));
    }
    push(vm, crate::promise::slot(me, 0), f)?;
    Ok(Value::UNDEFINED)
}

/// A context object's `access` (CreateDecoratorAccessObject): `get` for
/// all but a setter, `set` for a field, an auto-accessor or a setter,
/// `has`.
fn access_object(vm: &mut Vm, kind: i32, key: Value, private: bool) -> Result<Fresh<'_>> {
    let sc = Scope::new(vm);
    let o = {
        let op = object_value(vm.object_prototype);
        vm.mu().new_plain(op)
    }
    .root(&sc);
    let p = Value::from_bool(private);
    if kind != SETTER {
        let t = crate::promise::decorator_template(vm, 0);
        let g = vm.mu().make(|vm| crate::promise::native_closure(vm, t, &[key, p])).root(&sc);
        fill(vm, o.v(), &["get"], &[g.v()])?;
    }
    if matches!(kind, FIELD | ACCESSOR | SETTER) {
        let t = crate::promise::decorator_template(vm, 1);
        let s = vm.mu().make(|vm| crate::promise::native_closure(vm, t, &[key, p])).root(&sc);
        fill(vm, o.v(), &["set"], &[s.v()])?;
    }
    let t = crate::promise::decorator_template(vm, 2);
    let h = vm.mu().make(|vm| crate::promise::native_closure(vm, t, &[key, p])).root(&sc);
    fill(vm, o.v(), &["has"], &[h.v()])?;
    Ok(Fresh::new(o.v()))
}

fn arg(a: &Args<'_>, i: usize) -> Value {
    a.slice().get(i).copied().unwrap_or(Value::UNDEFINED)
}

/// The object an access function is given, which must be one.
fn target(a: &Args<'_>) -> Result<Value> {
    let o = arg(a, 0);
    if !is_object(o) {
        return Err(Error::type_error("A decorator's access function called on a non-object"));
    }
    Ok(o)
}

/// `access.get(o)`.
pub(crate) fn access_get(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let me = vm.callee_obj();
    let (key, private) = (crate::promise::slot(me, 0), crate::promise::slot(me, 1) == Value::TRUE);
    let o = target(&a)?;
    if private {
        return crate::intrinsics::private_get(vm, &[o, key]);
    }
    vm.get_keyed_b(o, key).map(Fresh::take)
}

/// `access.set(o, v)`.
pub(crate) fn access_set(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let me = vm.callee_obj();
    let (key, private) = (crate::promise::slot(me, 0), crate::promise::slot(me, 1) == Value::TRUE);
    let o = target(&a)?;
    let v = arg(&a, 1);
    if private {
        crate::intrinsics::private_set(vm, &[o, key, v])?;
        return Ok(Value::UNDEFINED);
    }
    vm.store_failed = false;
    vm.set_keyed(o, key, v)?;
    if std::mem::take(&mut vm.store_failed) {
        return Err(Error::type_error("A decorator's access.set failed"));
    }
    Ok(Value::UNDEFINED)
}

/// `access.has(o)`.
pub(crate) fn access_has(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let me = vm.callee_obj();
    let (key, private) = (crate::promise::slot(me, 0), crate::promise::slot(me, 1) == Value::TRUE);
    let o = target(&a)?;
    if private {
        return crate::intrinsics::private_has(vm, &[o, key]);
    }
    vm.has_property(o, key).map(Value::from_bool)
}
