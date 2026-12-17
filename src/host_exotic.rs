//! Host exotic objects and lazy-resolve hooks.
//!
//! A `Class::Host` object with a registered [`HostClass`] that installs
//! traps or lazy-resolution hooks carries its behavior bits in
//! `Shape::exotic` (`SHAPE_HOST_*`). Plain host objects (and ordinary JS
//! objects whose prototype chain contains no exotic host object) keep
//! `Shape::exotic == 0`, leaving `Vm::proxies_exist`, `Vm::proxy_protos`,
//! inline caches, megamorphic caches and the JIT untouched.
//!
//! Unlike `src/proxy.rs` (which validates untrusted JavaScript `Proxy`
//! handlers against a target's §10.5 invariants), a registered host class
//! is trusted native code with no separate target object: matching
//! SpiderMonkey's `ProxyTraps` and QuickJS's `JSClassExoticMethods`, traps
//! are validated only for structural/type soundness (consistent
//! descriptors, callable getters/setters, object-or-null prototypes,
//! duplicate-free `own_keys`).

use std::rc::Rc;

use crate::brand::{Args, Scope};
use crate::cx::{HostCall, HostClassInner, HostData, PropertyDescriptor, PropertyKey, RawCx, TrapOrder};
use crate::jit::HashSet;
use crate::object::{
    Class, Obj, SHAPE_EXOTIC_MOP, SHAPE_HOST_CALLABLE, SHAPE_HOST_CONSTRUCT, SHAPE_HOST_DYN_PROTO,
    SHAPE_HOST_PROP_EXOTIC, SHAPE_HOST_PROTO_FIRST, SHAPE_HOST_TRAPS_FIRST, object_value,
};
use crate::props::{Desc, is_callable, is_object};
use crate::raw::{Live, ObjectPtr};
use crate::value::Value;
use crate::vm::{Error, Key, Local, Result, Vm};

/// Whether `o` itself is a `Class::Host` object with exotic property/prototype
/// traps or lazy-resolution hooks (excludes callability-only bits).
#[inline(always)]
pub(crate) fn is_host_exotic(o: Obj) -> bool {
    o.shape().live().exotic.get() & SHAPE_HOST_PROP_EXOTIC != 0
}

/// Whether `o` or any prototype on its chain has exotic property/prototype
/// host traps or lazy-resolve hooks.
#[inline(always)]
pub(crate) fn chain_has_host_exotic(o: Obj) -> bool {
    o.shape().live().exotic.get() & SHAPE_EXOTIC_MOP != 0
}

/// Whether `o` is a callable `Class::Host` object (`HostTraps::call` or
/// `HostTraps::construct`).
#[inline(always)]
pub(crate) fn is_callable_host(o: Obj) -> bool {
    o.shape().live().exotic.get() & SHAPE_HOST_CALLABLE != 0
}

/// Whether `o` is a constructible `Class::Host` object (`HostTraps::construct`).
#[inline(always)]
pub(crate) fn is_construct_host(o: Obj) -> bool {
    o.shape().live().exotic.get() & SHAPE_HOST_CONSTRUCT != 0
}

/// Whether `o` is a JS `Proxy` or an exotic/lazy-resolve host object.
#[inline(always)]
pub(crate) fn is_exotic(vm: &Vm, o: Obj) -> bool {
    is_host_exotic(o) || (vm.proxies_exist && crate::proxy::is_proxy(vm, o))
}

/// Whether `o` or its prototype chain contains a JS `Proxy` or an
/// exotic/lazy-resolve host object.
#[inline(always)]
pub(crate) fn chain_has_exotic(vm: &Vm, o: Obj) -> bool {
    chain_has_host_exotic(o) || crate::proxy::chain_has_proxy(vm, o)
}

/// Whether `o` has a dynamic `get_prototype` trap.
#[inline(always)]
pub(crate) fn has_dyn_proto(o: Obj) -> bool {
    o.shape().live().exotic.get() & SHAPE_HOST_DYN_PROTO != 0
}

/// Whether `o` is a `Class::Host` with `TrapOrder::PrototypeFirst` exotic
/// traps (and static prototype).
#[inline(always)]
pub(crate) fn is_proto_first(o: Obj) -> bool {
    o.shape().live().exotic.get() & SHAPE_HOST_PROTO_FIRST != 0
}

/// Whether `o` is a `Class::Host` with `TrapOrder::TrapsFirst` (or
/// dynamic prototype).
#[inline(always)]
pub(crate) fn is_traps_first(o: Obj) -> bool {
    o.shape().live().exotic.get() & (SHAPE_HOST_TRAPS_FIRST | SHAPE_HOST_DYN_PROTO) != 0
}

/// Clone the `Rc<HostClassInner>` of a `Class::Host` object `o`, or
/// `None` for any other object or a classless host object.
pub(crate) fn class_of(o: Obj) -> Option<Rc<HostClassInner>> {
    if o.class() != Class::Host {
        return None;
    }
    // SAFETY: a `Class::Host` object's `code` word is the address of its
    // `Box<HostData>`, owned by the VM for the object's lifetime and
    // never replaced.
    let data = unsafe { &*o.code().cast::<HostData>() };
    data.class.as_ref().map(Rc::clone)
}

/// Stable address of a `Class::Host` object's `Box<HostData>`, immune to
/// GC evacuation. Used as the identity key for resolve/enumerate
/// reentrancy guards.
#[inline(always)]
fn host_data_addr(o: Obj) -> usize {
    debug_assert_eq!(o.class(), Class::Host);
    o.code() as usize
}

/// Hold `key`'s atom for the duration of `f` if `key` is a name atom.
#[inline(always)]
fn holding_key<R>(vm: &mut Vm, key: Key, f: impl FnOnce(&mut Vm) -> R) -> R {
    match key {
        Key::Name(a) => vm.holding_atom(a, f),
        Key::Index(_) => f(vm),
    }
}

/// Convert internal `Key` to host [`PropertyKey`] tagged with `stamp`,
/// plus the symbol `Value` (or `Value::UNDEFINED`) to root across traps.
fn key_to_host(vm: &Vm, key: Key, stamp: u64) -> (PropertyKey, Value) {
    match key {
        Key::Index(i) => (PropertyKey::Index(i), Value::UNDEFINED),
        Key::Name(a) => match crate::symbol::atom_symbol(vm, a) {
            Some(sym) => (PropertyKey::Symbol(Local::tagged(sym, stamp)), sym),
            None => (PropertyKey::Name(a), Value::UNDEFINED),
        },
    }
}

/// Convert a host [`PropertyKey`] back into an internal [`Key`],
/// validating atom ownership/liveness, symbol type, and index
/// normalization.
pub(crate) fn host_key_to_internal(vm: &mut Vm, k: PropertyKey, who: &str) -> Result<Key> {
    match k {
        PropertyKey::Index(i) => {
            // ECMAScript excludes 2^32 - 1 from array indices; canonicalize
            // it to its string atom so it matches `"4294967295"` everywhere
            // (including `own_keys` duplicate detection).
            if i == u32::MAX {
                let a = vm.intern_name("4294967295");
                vm.hold_atom(a);
                return Ok(Key::Name(a));
            }
            Ok(Key::Index(i))
        }
        PropertyKey::Name(a) => {
            vm.check_host_atom(a, who);
            if let Some(i) = crate::props::index_of_name(vm.atom_name(a)) {
                return Ok(Key::Index(i));
            }
            vm.hold_atom(a);
            Ok(Key::Name(a))
        }
        PropertyKey::Symbol(l) => {
            let v = vm.host_value(l, who);
            if !crate::symbol::is_symbol(v) {
                return Err(Error::type_error(format!("{who}: expected a symbol key")));
            }
            let a = crate::symbol::symbol_atom(vm, v);
            vm.hold_atom(a);
            Ok(Key::Name(a))
        }
    }
}

/// Convert internal [`Desc`] to host [`PropertyDescriptor`] tagged with
/// `stamp`.
pub(crate) fn desc_to_host(d: &Desc, stamp: u64) -> PropertyDescriptor {
    PropertyDescriptor {
        value: d.value.map(|v| Local::tagged(v, stamp)),
        writable: d.writable,
        get: d.get.map(|v| Local::tagged(v, stamp)),
        set: d.set.map(|v| Local::tagged(v, stamp)),
        enumerable: d.enumerable,
        configurable: d.configurable,
    }
}

/// Validate and convert a host [`PropertyDescriptor`] into an internal
/// [`Desc`]. When `complete` is true (ECMA-262 `CompletePropertyDescriptor`),
/// absent fields take their specification defaults.
pub(crate) fn host_desc_to_internal(vm: &Vm, d: &PropertyDescriptor, complete: bool, who: &str) -> Result<Desc> {
    if d.is_accessor() && d.is_data() {
        return Err(Error::type_error(format!(
            "{who}: invalid property descriptor (cannot specify both data and accessor fields)"
        )));
    }
    let value = d.value.map(|l| vm.host_value(l, who));
    let get = match d.get {
        Some(l) => {
            let v = vm.host_value(l, who);
            if !v.is_undefined() && !is_callable(v) {
                return Err(Error::type_error(format!("{who}: getter must be a function or undefined")));
            }
            Some(v)
        }
        None => None,
    };
    let set = match d.set {
        Some(l) => {
            let v = vm.host_value(l, who);
            if !v.is_undefined() && !is_callable(v) {
                return Err(Error::type_error(format!("{who}: setter must be a function or undefined")));
            }
            Some(v)
        }
        None => None,
    };
    let mut out =
        Desc { value, writable: d.writable, get, set, enumerable: d.enumerable, configurable: d.configurable };
    if complete {
        if out.is_accessor() {
            out.get.get_or_insert(Value::UNDEFINED);
            out.set.get_or_insert(Value::UNDEFINED);
        } else {
            out.value.get_or_insert(Value::UNDEFINED);
            out.writable.get_or_insert(false);
        }
        out.enumerable.get_or_insert(false);
        out.configurable.get_or_insert(false);
    }
    Ok(out)
}

#[derive(Clone, Copy)]
enum TrapGuard {
    None,
    Resolving((usize, Key)),
    Enumerating(usize),
}

#[derive(Clone, Copy)]
enum TrapCleanup {
    None,
    PopResolving,
    PopEnumerating,
}

/// Run a host trap callback with conversion-state, `native_top`, stack-limit,
/// finalization, termination-epoch, stamp-invalidation (`Called` guard),
/// and thrown-error adoption. `extract` runs before the stamp is
/// invalidated so it can validate any returned [`Local`]s via
/// `Vm::host_value`.
pub(crate) fn run_trap<R, T>(
    vm: &mut Vm,
    run: impl FnOnce(&RawCx) -> Result<R>,
    extract: impl FnOnce(&mut Vm, R) -> Result<T>,
) -> Result<T> {
    run_trap_with(vm, TrapGuard::None, run, extract)
}

fn run_trap_with<R, T>(
    vm: &mut Vm,
    guard: TrapGuard,
    run: impl FnOnce(&RawCx) -> Result<R>,
    extract: impl FnOnce(&mut Vm, R) -> Result<T>,
) -> Result<T> {
    if vm.conv_failed() && !vm.conv_redo {
        return Err(vm.take_conv_error());
    }
    if vm.native_top.is_null() {
        return Err(Error::unsupported(crate::interp::NO_TOP));
    }
    if crate::stack::low() {
        return Err(Error::range_error("Maximum call stack size exceeded"));
    }
    assert!(vm.heap.gc.in_finalize == 0, "cannot invoke a host trap during finalization");
    let cleanup = match guard {
        TrapGuard::None => TrapCleanup::None,
        TrapGuard::Resolving(entry) => {
            vm.resolving.push(entry);
            TrapCleanup::PopResolving
        }
        TrapGuard::Enumerating(addr) => {
            vm.enumerating.push(addr);
            TrapCleanup::PopEnumerating
        }
    };
    let epoch = vm.termination_epoch;
    let p: *mut Vm = vm;
    struct Called(*mut Vm, TrapCleanup);
    impl Drop for Called {
        fn drop(&mut self) {
            // SAFETY: `self.0` is the VM this trap was entered with,
            // alive for the call; the callback has returned.
            let vm = unsafe { &mut *self.0 };
            match self.1 {
                TrapCleanup::None => {}
                TrapCleanup::PopResolving => {
                    vm.resolving.pop();
                }
                TrapCleanup::PopEnumerating => {
                    vm.enumerating.pop();
                }
            }
            vm.host_returned();
        }
    }
    let _called = Called(p, cleanup);
    // SAFETY: `p` is the `&mut Vm` this trap was entered with and is not
    // used directly while `run` executes; `RawCx` is the VM's re-entrant
    // `UnsafeCell<Vm>` handle.
    let r = run(unsafe { RawCx::from_ptr(p) });
    // SAFETY: `run` has returned, so no other reference to `p` exists.
    let vm = unsafe { &mut *p };
    if vm.termination_epoch != epoch {
        return Err(Error::termination());
    }
    match r {
        Ok(v) => extract(vm, v),
        Err(e) => Err(vm.host_thrown_error(e)),
    }
}

/// Run `ProtoPolicy::FromRealm(f)` and validate that it returns an object
/// or `null`.
pub(crate) fn proto_from_realm(vm: &mut Vm, f: fn(&RawCx) -> Result<Local>) -> Result<Value> {
    run_trap(vm, f, |vm, l| {
        let v = vm.host_value(l, "ProtoPolicy::FromRealm");
        if !v.is_null() && !is_object(v) {
            return Err(Error::type_error("ProtoPolicy::FromRealm must return an object or null"));
        }
        Ok(v)
    })
}

/// Run a host object's `resolve` hook (if any) for `key`, guarded against
/// reentrant resolution of `(host_data_addr(o), key)`. Private fields
/// never invoke `resolve`.
pub(crate) fn resolve(vm: &mut Vm, o: Obj, key: Key) -> Result<bool> {
    if let Key::Name(a) = key
        && crate::symbol::is_private_atom(vm, a)
    {
        return Ok(false);
    }
    let Some(cls) = class_of(o) else {
        return Ok(false);
    };
    let Some(f) = cls.traps.resolve else {
        return Ok(false);
    };
    let entry = (host_data_addr(o), key);
    if vm.resolving.contains(&entry) {
        return Ok(false);
    }
    holding_key(vm, key, |vm| {
        let sc = Scope::new(vm);
        let target_v = object_value(o.ptr());
        let stamp = vm.stamp();
        let (host_key, sym_v) = key_to_host(vm, key, stamp);
        let _rooted = sc.roots([target_v, sym_v]);
        let target_l = Local::tagged(target_v, stamp);
        run_trap_with(vm, TrapGuard::Resolving(entry), |cx| f(cx, target_l, host_key), |_, resolved| Ok(resolved))
    })
}

/// Run a host object's `enumerate` hook (if any), guarded against
/// reentrant enumeration of the same host object.
pub(crate) fn enumerate(vm: &mut Vm, o: Obj) -> Result<()> {
    let Some(cls) = class_of(o) else {
        return Ok(());
    };
    let Some(f) = cls.traps.enumerate else {
        return Ok(());
    };
    let addr = host_data_addr(o);
    if vm.enumerating.contains(&addr) {
        return Ok(());
    }
    let sc = Scope::new(vm);
    let target_v = object_value(o.ptr());
    let _rooted = sc.roots([target_v]);
    let target_l = vm.local(target_v);
    run_trap_with(vm, TrapGuard::Enumerating(addr), |cx| f(cx, target_l), |_, ()| Ok(()))
}

/// `o.[[GetOwnProperty]](key)` for an exotic or lazy-resolve `Class::Host`
/// object `o`.
pub(crate) fn get_own_property(vm: &mut Vm, o: Obj, key: Key) -> Result<Option<Desc>> {
    if let Key::Name(a) = key
        && crate::symbol::is_private_atom(vm, a)
    {
        return Ok(vm.own_property(o, key));
    }
    let Some(cls) = class_of(o) else {
        return Ok(vm.own_property(o, key));
    };
    if let Some(f) = cls.traps.get_own_property {
        if cls.trap_order == TrapOrder::PrototypeFirst
            && cls.traps.get_prototype.is_none()
            && let Some(d) = vm.own_property(o, key)
        {
            return Ok(Some(d));
        }
        return holding_key(vm, key, |vm| {
            let sc = Scope::new(vm);
            let target_v = object_value(o.ptr());
            let stamp = vm.stamp();
            let (host_key, sym_v) = key_to_host(vm, key, stamp);
            let _rooted = sc.roots([target_v, sym_v]);
            let target_l = Local::tagged(target_v, stamp);
            run_trap(
                vm,
                |cx| f(cx, target_l, host_key),
                |vm, desc| match desc {
                    Some(d) => host_desc_to_internal(vm, &d, true, "HostTraps::get_own_property").map(Some),
                    None => Ok(None),
                },
            )
        });
    }
    if let Some(d) = vm.own_property(o, key) {
        return Ok(Some(d));
    }
    if cls.traps.resolve.is_some() {
        let sc = Scope::new(vm);
        let oh = sc.root(object_value(o.ptr()));
        if resolve(vm, oh.obj(), key)? {
            return Ok(vm.own_property(oh.obj(), key));
        }
    }
    Ok(None)
}

/// `o.[[DefineOwnProperty]](key, d)` for an exotic or lazy-resolve
/// `Class::Host` object `o`.
pub(crate) fn define_own_property(vm: &mut Vm, o: Obj, key: Key, d: &Desc) -> Result<bool> {
    if let Key::Name(a) = key
        && crate::symbol::is_private_atom(vm, a)
    {
        return vm.define_own_property_ordinary(o, key, d);
    }
    let Some(cls) = class_of(o) else {
        return vm.define_own_property_ordinary(o, key, d);
    };
    if let Some(f) = cls.traps.define_own_property {
        return holding_key(vm, key, |vm| {
            let [v, g, s] = d.values();
            let sc = Scope::new(vm);
            let target_v = object_value(o.ptr());
            let stamp = vm.stamp();
            let (host_key, sym_v) = key_to_host(vm, key, stamp);
            let host_desc = desc_to_host(d, stamp);
            let _rooted = sc.roots([target_v, sym_v, v, g, s]);
            let target_l = Local::tagged(target_v, stamp);
            run_trap(vm, |cx| f(cx, target_l, host_key, &host_desc), |_, ok| Ok(ok))
        });
    }
    let need_resolve = cls.traps.resolve.is_some() && vm.own_property(o, key).is_none();
    let check_ext = cls.traps.is_extensible.is_some() && (need_resolve || vm.own_property(o, key).is_none());
    if need_resolve || check_ext {
        let held = match key {
            Key::Name(a) => Some(vm.hold_atom_now(a)),
            Key::Index(_) => None,
        };
        let [v, g, s] = d.values();
        let sc = Scope::new(vm);
        let [oh, vh, gh, sh] = sc.roots([object_value(o.ptr()), v, g, s]);
        let r = if need_resolve && let Err(e) = resolve(vm, oh.obj(), key) {
            Err(e)
        } else if cls.traps.is_extensible.is_some() && vm.own_property(oh.obj(), key).is_none() {
            match is_extensible(vm, oh.obj()) {
                Ok(true) => {
                    let d2 = Desc {
                        value: d.value.map(|_| vh.peek()),
                        writable: d.writable,
                        get: d.get.map(|_| gh.peek()),
                        set: d.set.map(|_| sh.peek()),
                        enumerable: d.enumerable,
                        configurable: d.configurable,
                    };
                    vm.define_own_property_ordinary(oh.obj(), key, &d2)
                }
                Ok(false) => Ok(false),
                Err(e) => Err(e),
            }
        } else {
            let d2 = Desc {
                value: d.value.map(|_| vh.peek()),
                writable: d.writable,
                get: d.get.map(|_| gh.peek()),
                set: d.set.map(|_| sh.peek()),
                enumerable: d.enumerable,
                configurable: d.configurable,
            };
            vm.define_own_property_ordinary(oh.obj(), key, &d2)
        };
        if let Some(n) = held {
            vm.unhold_atom(n);
        }
        return r;
    }
    vm.define_own_property_ordinary(o, key, d)
}

/// `o.[[Delete]](key)` for an exotic or lazy-resolve `Class::Host` object
/// `o`.
pub(crate) fn delete(vm: &mut Vm, o: Obj, key: Key) -> Result<bool> {
    if let Key::Name(a) = key
        && crate::symbol::is_private_atom(vm, a)
    {
        return Ok(vm.delete_own(o, key));
    }
    let Some(cls) = class_of(o) else {
        return Ok(vm.delete_own(o, key));
    };
    if let Some(f) = cls.traps.delete {
        return holding_key(vm, key, |vm| {
            let sc = Scope::new(vm);
            let target_v = object_value(o.ptr());
            let stamp = vm.stamp();
            let (host_key, sym_v) = key_to_host(vm, key, stamp);
            let _rooted = sc.roots([target_v, sym_v]);
            let target_l = Local::tagged(target_v, stamp);
            run_trap(vm, |cx| f(cx, target_l, host_key), |_, ok| Ok(ok))
        });
    }
    if cls.traps.resolve.is_some() && vm.own_property(o, key).is_none() {
        let sc = Scope::new(vm);
        let oh = sc.root(object_value(o.ptr()));
        resolve(vm, oh.obj(), key)?;
        return Ok(vm.delete_own(oh.obj(), key));
    }
    Ok(vm.delete_own(o, key))
}

/// `o.[[OwnPropertyKeys]]()` for an exotic or lazy-resolve `Class::Host`
/// object `o`.
pub(crate) fn own_keys(vm: &mut Vm, o: Obj) -> Result<Vec<Key>> {
    let Some(cls) = class_of(o) else {
        return Ok(ordinary_own_keys(vm, o));
    };
    if let Some(f) = cls.traps.own_keys {
        let sc = Scope::new(vm);
        let target_v = object_value(o.ptr());
        let _rooted = sc.roots([target_v]);
        let target_l = vm.local(target_v);
        return run_trap(
            vm,
            |cx| f(cx, target_l),
            |vm, host_keys| {
                let mut seen: HashSet<Key> = HashSet::default();
                let mut out = Vec::with_capacity(host_keys.len());
                for hk in host_keys {
                    let k = host_key_to_internal(vm, hk, "HostTraps::own_keys")?;
                    if !seen.insert(k) {
                        return Err(Error::type_error("Host own_keys trap returned a duplicate key"));
                    }
                    out.push(k);
                }
                Ok(out)
            },
        );
    }
    let sc = Scope::new(vm);
    let oh = sc.root(object_value(o.ptr()));
    if cls.traps.enumerate.is_some() {
        enumerate(vm, oh.obj())?;
    }
    Ok(ordinary_own_keys(vm, oh.obj()))
}

/// Ordinary `[[OwnPropertyKeys]]` (indices, string names, then symbols).
pub(crate) fn ordinary_own_keys(vm: &mut Vm, o: Obj) -> Vec<Key> {
    let mut keys: Vec<Key> = vm.own_keys(o).into_iter().map(|(k, _)| k).collect();
    for s in crate::symbol::own_symbol_keys(vm, o) {
        keys.push(Key::Name(crate::symbol::symbol_atom(vm, s)));
    }
    keys
}

/// `o.[[GetPrototypeOf]]()` for an exotic `Class::Host` object `o`.
pub(crate) fn get_prototype_of(vm: &mut Vm, o: Obj) -> Result<Value> {
    let Some(cls) = class_of(o) else {
        return Ok(o.shape().live().proto);
    };
    let Some(f) = cls.traps.get_prototype else {
        return Ok(o.shape().live().proto);
    };
    let sc = Scope::new(vm);
    let target_v = object_value(o.ptr());
    let _rooted = sc.roots([target_v]);
    let target_l = vm.local(target_v);
    run_trap(
        vm,
        |cx| f(cx, target_l),
        |vm, l| {
            let v = vm.host_value(l, "HostTraps::get_prototype");
            if !v.is_null() && !is_object(v) {
                return Err(Error::type_error("Host get_prototype trap returned neither an object nor null"));
            }
            Ok(v)
        },
    )
}

/// `o.[[SetPrototypeOf]](proto)` for an exotic `Class::Host` object `o`.
pub(crate) fn set_prototype_of(vm: &mut Vm, o: Obj, proto: Value) -> Result<bool> {
    let Some(cls) = class_of(o) else {
        return Ok(vm.set_prototype_of(o, proto));
    };
    let Some(f) = cls.traps.set_prototype else {
        if cls.traps.get_prototype.is_some() {
            // Dynamic-prototype object without a `set_prototype` trap
            // cannot mutate a static shape prototype; reject cleanly.
            return Ok(false);
        }
        if cls.traps.is_extensible.is_some() {
            if o.shape().live().proto == proto {
                return Ok(true);
            }
            let sc = Scope::new(vm);
            let [oh, ph] = sc.roots([object_value(o.ptr()), proto]);
            if !is_extensible(vm, oh.obj())? {
                return Ok(false);
            }
            return Ok(vm.set_prototype_of(oh.obj(), ph.peek()));
        }
        return Ok(vm.set_prototype_of(o, proto));
    };
    let sc = Scope::new(vm);
    let target_v = object_value(o.ptr());
    let stamp = vm.stamp();
    let _rooted = sc.roots([target_v, proto]);
    let target_l = Local::tagged(target_v, stamp);
    let proto_l = Local::tagged(proto, stamp);
    run_trap(vm, |cx| f(cx, target_l, proto_l), |_, ok| Ok(ok))
}

/// `o.[[IsExtensible]]()` for an exotic `Class::Host` object `o`.
pub(crate) fn is_extensible(vm: &mut Vm, o: Obj) -> Result<bool> {
    let Some(cls) = class_of(o) else {
        return Ok(Vm::is_extensible(o));
    };
    let Some(f) = cls.traps.is_extensible else {
        return Ok(Vm::is_extensible(o));
    };
    let sc = Scope::new(vm);
    let target_v = object_value(o.ptr());
    let _rooted = sc.roots([target_v]);
    let target_l = vm.local(target_v);
    run_trap(vm, |cx| f(cx, target_l), |_, ok| Ok(ok))
}

/// `o.[[PreventExtensions]]()` for an exotic `Class::Host` object `o`.
pub(crate) fn prevent_extensions(vm: &mut Vm, o: Obj) -> Result<bool> {
    let Some(cls) = class_of(o) else {
        vm.prevent_extensions(o);
        return Ok(true);
    };
    let Some(f) = cls.traps.prevent_extensions else {
        vm.prevent_extensions(o);
        return Ok(true);
    };
    let sc = Scope::new(vm);
    let target_v = object_value(o.ptr());
    let _rooted = sc.roots([target_v]);
    let target_l = vm.local(target_v);
    run_trap(vm, |cx| f(cx, target_l), |_, ok| Ok(ok))
}

/// `Array.isArray(o)` for a `Class::Host` object `o`.
pub(crate) fn is_array(vm: &mut Vm, o: Obj) -> Result<bool> {
    let Some(cls) = class_of(o) else {
        return Ok(false);
    };
    let Some(f) = cls.traps.is_array else {
        return Ok(false);
    };
    let sc = Scope::new(vm);
    let target_v = object_value(o.ptr());
    let _rooted = sc.roots([target_v]);
    let target_l = vm.local(target_v);
    run_trap(vm, |cx| f(cx, target_l), |_, ok| Ok(ok))
}

/// `o.[[Call]](this, args)` for a callable `Class::Host` object `o`.
pub(crate) fn call_host(vm: &mut Vm, o: Obj, this: Value, args: Args<'_>) -> Result<Value> {
    let Some(cls) = class_of(o) else {
        return Err(Error::type_error("Host object is not a function"));
    };
    let Some(f) = cls.traps.call else {
        return Err(Error::type_error("Host constructor requires 'new'"));
    };
    let sc = Scope::new(vm);
    let callee_v = object_value(o.ptr());
    let _rooted = sc.roots([callee_v, this]);
    let call = HostCall::new(this, args.slice(), callee_v, vm.stamp(), Value::EMPTY);
    run_trap(vm, |cx| f(cx, &call), |vm, l| Ok(vm.host_value(l, "HostTraps::call")))
}

/// `o.[[Construct]](args, new_target)` for a constructible `Class::Host` object `o`.
pub(crate) fn construct_host(vm: &mut Vm, o: Obj, args: Args<'_>, new_target: Value) -> Result<Value> {
    let Some(cls) = class_of(o) else {
        return Err(Error::type_error("Host object is not a constructor"));
    };
    let Some(f) = cls.traps.construct else {
        return Err(Error::type_error("Host object is not a constructor"));
    };
    let sc = Scope::new(vm);
    let callee_v = object_value(o.ptr());
    let _rooted = sc.roots([callee_v, new_target]);
    let call = HostCall::new(Value::UNDEFINED, args.slice(), callee_v, vm.stamp(), new_target);
    run_trap(
        vm,
        |cx| f(cx, &call),
        |vm, l| {
            let v = vm.host_value(l, "HostTraps::construct");
            if !is_object(v) {
                return Err(Error::type_error("Host construct trap returned a non-object"));
            }
            Ok(v)
        },
    )
}

/// Call `HostTraps::get` directly for `o`.
pub(crate) fn call_get(
    vm: &mut Vm,
    o: Obj,
    f: fn(&RawCx, Local, PropertyKey, Local) -> Result<Local>,
    key: Key,
    receiver: Value,
) -> Result<Value> {
    holding_key(vm, key, |vm| {
        let sc = Scope::new(vm);
        let target_v = object_value(o.ptr());
        let stamp = vm.stamp();
        let (host_key, sym_v) = key_to_host(vm, key, stamp);
        let _rooted = sc.roots([target_v, receiver, sym_v]);
        let target_l = Local::tagged(target_v, stamp);
        let recv_l = Local::tagged(receiver, stamp);
        run_trap(vm, |cx| f(cx, target_l, host_key, recv_l), |vm, l| Ok(vm.host_value(l, "HostTraps::get")))
    })
}

/// Call `HostTraps::set` directly for `o`.
pub(crate) fn call_set(
    vm: &mut Vm,
    o: Obj,
    f: fn(&RawCx, Local, PropertyKey, Local, Local) -> Result<bool>,
    key: Key,
    value: Value,
    receiver: Value,
) -> Result<bool> {
    holding_key(vm, key, |vm| {
        let sc = Scope::new(vm);
        let target_v = object_value(o.ptr());
        let stamp = vm.stamp();
        let (host_key, sym_v) = key_to_host(vm, key, stamp);
        let _rooted = sc.roots([target_v, value, receiver, sym_v]);
        let target_l = Local::tagged(target_v, stamp);
        let val_l = Local::tagged(value, stamp);
        let recv_l = Local::tagged(receiver, stamp);
        run_trap(vm, |cx| f(cx, target_l, host_key, val_l, recv_l), |_, ok| Ok(ok))
    })
}

/// Call `HostTraps::has` directly for `o`.
pub(crate) fn call_has(
    vm: &mut Vm,
    o: Obj,
    f: fn(&RawCx, Local, PropertyKey) -> Result<bool>,
    key: Key,
) -> Result<bool> {
    holding_key(vm, key, |vm| {
        let sc = Scope::new(vm);
        let target_v = object_value(o.ptr());
        let stamp = vm.stamp();
        let (host_key, sym_v) = key_to_host(vm, key, stamp);
        let _rooted = sc.roots([target_v, sym_v]);
        let target_l = Local::tagged(target_v, stamp);
        run_trap(vm, |cx| f(cx, target_l, host_key), |_, ok| Ok(ok))
    })
}

/// Handle a named miss on a `TrapOrder::PrototypeFirst` host object `o`
/// after both `o`'s own properties and its static prototype chain missed.
/// Does not install any inline cache.
pub(crate) fn proto_first_get_miss(vm: &mut Vm, o: Obj, key: Key, receiver: Value) -> Result<Value> {
    let Some(cls) = class_of(o) else {
        return Ok(Value::UNDEFINED);
    };
    if let Some(f) = cls.traps.get {
        return call_get(vm, o, f, key, receiver);
    }
    let held = match key {
        Key::Name(a) => Some(vm.hold_atom_now(a)),
        Key::Index(_) => None,
    };
    let mut r = Ok(Value::UNDEFINED);
    if cls.traps.get_own_property.is_some() {
        let sc = Scope::new(vm);
        let [oh, rh] = sc.roots([object_value(o.ptr()), receiver]);
        r = match get_own_property(vm, oh.obj(), key) {
            Ok(Some(d)) => {
                if d.is_accessor() {
                    match d.get.filter(|g| !g.is_undefined()) {
                        Some(g) => vm.call_getter_at(g, oh.obj(), key, rh.peek()),
                        None => Ok(Value::UNDEFINED),
                    }
                } else {
                    Ok(d.value.unwrap_or(Value::UNDEFINED))
                }
            }
            Ok(None) => Ok(Value::UNDEFINED),
            Err(e) => Err(e),
        };
    } else if cls.traps.resolve.is_some() {
        let sc = Scope::new(vm);
        let [oh, rh] = sc.roots([object_value(o.ptr()), receiver]);
        r = match resolve(vm, oh.obj(), key) {
            Ok(true) => match vm.own_property(oh.obj(), key) {
                Some(d) => {
                    if d.is_accessor() {
                        match d.get.filter(|g| !g.is_undefined()) {
                            Some(g) => vm.call_getter_at(g, oh.obj(), key, rh.peek()),
                            None => Ok(Value::UNDEFINED),
                        }
                    } else {
                        Ok(d.value.unwrap_or(Value::UNDEFINED))
                    }
                }
                None => Ok(Value::UNDEFINED),
            },
            Ok(false) => Ok(Value::UNDEFINED),
            Err(e) => Err(e),
        };
    }
    if let Some(n) = held {
        vm.unhold_atom(n);
    }
    r
}
