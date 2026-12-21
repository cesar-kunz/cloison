//! Integration tests for host classes, host exotic objects, and
//! lazy-resolve hooks.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use cloison::asm::Checked;
use cloison::cx::{
    FinalizeCx, FinalizeHandle, HostClassSpec, HostTraps, PropertyDescriptor, PropertyKey, ProtoPolicy, RawCx,
    TrapOrder,
};
use cloison::handles::{ScopedPropertyDescriptor, ScopedPropertyKey};
use cloison::vm::{Error, Global, Local, Result, Vm};

fn js(src: &str) -> Checked {
    cloison::js::compile(src).expect("compile")
}

// ---- HostClass identity, unwrapping, slots, finalizers, proto policies ----

#[test]
fn host_class_identity_distinguishes_same_payload_type() {
    struct Payload {
        id: u32,
        finalized_as_a: Cell<bool>,
    }

    fn on_finalize(_: &FinalizeCx<'_>, h: &FinalizeHandle<'_>) {
        if let Some(p) = h.data::<Payload>() {
            p.finalized_as_a.set(h.host_class().is_some_and(|c| c.name() == "NodeA"));
        }
    }

    let mut vm = Vm::new();
    let p1 = Rc::new(Payload { id: 1, finalized_as_a: Cell::new(false) });
    let p2 = Rc::new(Payload { id: 2, finalized_as_a: Cell::new(false) });

    vm.with_handles(|s| {
        let mut spec_a = HostClassSpec::plain("NodeA");
        spec_a.slots = 2;
        spec_a.finalize = Some(on_finalize);
        let cls_a = s.register_class(spec_a);

        let mut spec_b = HostClassSpec::plain("NodeB");
        spec_b.slots = 1;
        let cls_b = s.register_class(spec_b);

        assert_ne!(cls_a, cls_b);
        assert_eq!(cls_a, cls_a.clone());
        assert_eq!(cls_a.name(), "NodeA");
        assert_eq!(cls_a.slots(), 2);

        s.scope(|t, _| {
            let a = t.new_host_object(&cls_a, Rc::clone(&p1)).unwrap();
            let b = t.new_host_object(&cls_b, Rc::clone(&p2)).unwrap();

            assert!(t.host_class_is(a, &cls_a));
            assert!(!t.host_class_is(a, &cls_b));
            assert!(t.host_class_is(b, &cls_b));
            assert!(!t.host_class_is(b, &cls_a));
            assert_eq!(t.host_class_of(a), Some(cls_a.clone()));
            assert_eq!(t.host_class_of(b), Some(cls_b.clone()));
            assert_eq!(t.host_slots(a), 2);
            assert_eq!(t.host_slots(b), 1);

            // Forged receiver of NodeB fails unwrap against NodeA even
            // though both carry `Rc<Payload>`.
            assert!(t.host_data_of_class::<Payload>(b, &cls_a).is_none());
            assert_eq!(t.host_data_of_class::<Payload>(a, &cls_a).unwrap().id, 1);
            assert_eq!(t.host_data_of_class::<Payload>(b, &cls_b).unwrap().id, 2);
        });

        s.collect_garbage();
        assert!(!s.proxies_active());
        assert!(!s.proxy_protos_active());
    });

    assert!(p1.finalized_as_a.get());
    assert!(!p2.finalized_as_a.get());
}

#[test]
#[should_panic(expected = "HostClass of another VM")]
fn foreign_host_class_rejected() {
    let mut vm1 = Vm::new();
    let mut vm2 = Vm::new();
    let cls = vm1.with_handles(|s| s.register_class(HostClassSpec::plain("Foreign")));
    vm2.with_handles(|s| {
        let _ = s.new_host_object(&cls, Rc::new(1u32));
    });
}

#[test]
fn proto_policies_object_null_fixed_from_realm_and_override() {
    fn realm_proto(cx: &RawCx) -> Result<Local> {
        cx.scope(|s| {
            let g = s.global_object();
            let k = s.intern("MyProto");
            let p = s.get(g, k).map_err(|e| s.rethrow(e))?;
            Ok(s.unrooted(p))
        })
    }

    let mut vm = Vm::new();
    vm.with_handles(|s| {
        // ProtoPolicy::Null
        let mut null_spec = HostClassSpec::plain("NullProto");
        null_spec.proto = ProtoPolicy::Null;
        let null_cls = s.register_class(null_spec);
        let null_obj = s.new_host_object(&null_cls, Rc::new(())).unwrap();
        let g = s.global_object();
        let kn = s.intern("nullObj");
        s.set(g, kn, null_obj).unwrap();
        let is_null = s.run(&js("Object.getPrototypeOf(nullObj) === null")).unwrap();
        assert_eq!(s.display(is_null), "true");

        // ProtoPolicy::Fixed
        let fixed_proto = s.run(&js("({ tag: 'fixed' })")).unwrap();
        let fixed_global = s.persist(fixed_proto);
        let mut fixed_spec = HostClassSpec::plain("FixedProto");
        fixed_spec.proto = ProtoPolicy::Fixed(fixed_global);
        let fixed_cls = s.register_class(fixed_spec);
        let fixed_obj = s.new_host_object(&fixed_cls, Rc::new(())).unwrap();
        let kf = s.intern("fixedObj");
        s.set(g, kf, fixed_obj).unwrap();
        let tag = s.run(&js("fixedObj.tag")).unwrap();
        assert_eq!(s.display(tag), "fixed");

        // Per-instance override
        let custom_proto = s.run(&js("({ tag: 'override' })")).unwrap();
        let over_obj = s.new_host_object_with_proto(&fixed_cls, Rc::new(()), custom_proto);
        let ko = s.intern("overObj");
        s.set(g, ko, over_obj).unwrap();
        let tag = s.run(&js("overObj.tag")).unwrap();
        assert_eq!(s.display(tag), "override");

        // ProtoPolicy::FromRealm
        s.run(&js("globalThis.MyProto = { realm: 'main' };")).unwrap();
        let r2 = s.create_realm();
        s.with_realm(r2, |s| {
            s.run(&js("globalThis.MyProto = { realm: 'second' };")).unwrap();
        });
        let mut realm_spec = HostClassSpec::plain("RealmProto");
        realm_spec.proto = ProtoPolicy::FromRealm(realm_proto);
        let realm_cls = s.register_class(realm_spec);

        let o1 = s.new_host_object(&realm_cls, Rc::new(())).unwrap();
        let o2 = s.with_realm(r2, |s| s.new_host_object(&realm_cls, Rc::new(())).unwrap());
        let k1 = s.intern("o1");
        let k2 = s.intern("o2");
        s.set(g, k1, o1).unwrap();
        s.set(g, k2, o2).unwrap();
        let res = s.run(&js("o1.realm + ':' + o2.realm")).unwrap();
        assert_eq!(s.display(res), "main:second");
    });
}

// ---- PrototypeFirst DOM proxy (prototype before traps, own expandos apart) ----

#[test]
fn prototype_first_dom_proxy_witness_and_indexed_shadowing() {
    struct DomCollection {
        items: RefCell<Vec<String>>,
        named: RefCell<HashMap<String, String>>,
        get_traps: Cell<u32>,
        has_traps: Cell<u32>,
        set_traps: Cell<u32>,
    }

    fn trap_get_own(cx: &RawCx, target: Local, key: PropertyKey) -> Result<Option<PropertyDescriptor>> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let col = s.host_data::<DomCollection>(t).unwrap();
            col.get_traps.set(col.get_traps.get() + 1);
            match k {
                ScopedPropertyKey::Index(i) => {
                    let items = col.items.borrow();
                    if let Some(val) = items.get(i as usize) {
                        let v = s.string(val).map_err(|e| s.rethrow(e))?;
                        return Ok(Some(PropertyDescriptor::data(s.unrooted(v), false, true, true)));
                    }
                    Ok(None)
                }
                ScopedPropertyKey::Name(_) => {
                    let name = s.key_string(k).unwrap();
                    let named = col.named.borrow();
                    if let Some(val) = named.get(&name) {
                        let v = s.string(val).map_err(|e| s.rethrow(e))?;
                        return Ok(Some(PropertyDescriptor::data(s.unrooted(v), false, false, true)));
                    }
                    Ok(None)
                }
                ScopedPropertyKey::Symbol(_) => Ok(None),
            }
        })
    }

    fn trap_has(cx: &RawCx, target: Local, key: PropertyKey) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let col = s.host_data::<DomCollection>(t).unwrap();
            col.has_traps.set(col.has_traps.get() + 1);
            match k {
                ScopedPropertyKey::Index(i) => Ok((i as usize) < col.items.borrow().len()),
                ScopedPropertyKey::Name(_) => Ok(col.named.borrow().contains_key(&s.key_string(k).unwrap())),
                ScopedPropertyKey::Symbol(_) => Ok(false),
            }
        })
    }

    fn trap_set(cx: &RawCx, target: Local, key: PropertyKey, value: Local, _recv: Local) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let v = s.root(value);
            let col = s.host_data::<DomCollection>(t).unwrap();
            col.set_traps.set(col.set_traps.get() + 1);
            // Store expandos as ordinary own properties on `t`.
            let desc = ScopedPropertyDescriptor::data(v, true, true, true);
            s.define_own_property_ordinary(t, k, &desc).map_err(|e| s.rethrow(e))
        })
    }

    fn trap_own_keys(cx: &RawCx, target: Local) -> Result<Vec<PropertyKey>> {
        cx.scope(|s| {
            let t = s.root(target);
            let col = s.host_data::<DomCollection>(t).unwrap();
            let mut out = Vec::new();
            for i in 0..col.items.borrow().len() as u32 {
                out.push(PropertyKey::Index(i));
            }
            for name in col.named.borrow().keys() {
                out.push(PropertyKey::Name(s.intern(name)));
            }
            for ok in s.own_property_keys_ordinary(t).map_err(|e| s.rethrow(e))? {
                out.push(s.unrooted_key(ok));
            }
            Ok(out)
        })
    }

    let mut vm = Vm::new();
    let col = Rc::new(DomCollection {
        items: RefCell::new(vec!["first".into(), "second".into()]),
        named: RefCell::new(HashMap::from([
            ("header".into(), "H1".into()),
            ("protoMethod".into(), "SHADOWED_IF_TRAPS_FIRST".into()),
        ])),
        get_traps: Cell::new(0),
        has_traps: Cell::new(0),
        set_traps: Cell::new(0),
    });

    vm.with_handles(|s| {
        let proto = s
            .run(&js(
                r#"
                let setterLog = [];
                const proto = {
                    0: "PROTO_INDEX_0",
                    protoWritable: 1,
                    protoMethod() { return "from-proto"; },
                    get protoGetter() { return "getter-ok"; },
                    set protoSetter(v) { setterLog.push(v); },
                };
                Object.defineProperty(proto, "protoReadOnly", {
                    value: 99, writable: false, configurable: false, enumerable: true
                });
                globalThis.setterLog = setterLog;
                globalThis.protoRef = proto;
                proto
                "#,
            ))
            .unwrap();

        let proto_g = s.persist(proto);
        let cls = s.register_class(HostClassSpec {
            name: "HTMLCollection",
            slots: 0,
            proto: ProtoPolicy::Fixed(proto_g),
            finalize: None,
            traps: HostTraps {
                get_own_property: Some(trap_get_own),
                has: Some(trap_has),
                set: Some(trap_set),
                own_keys: Some(trap_own_keys),
                ..HostTraps::default()
            },
            trap_order: TrapOrder::PrototypeFirst,
        });

        let obj = s.new_host_object(&cls, Rc::clone(&col)).unwrap();
        let g = s.global_object();
        let k = s.intern("col");
        s.set(g, k, obj).unwrap();

        // 1. Named property on prototype chain answers BEFORE traps run (zero traps!).
        let r = s
            .run(&js(
                r#"
                let out = "";
                for (let i = 0; i < 200; i++) {
                    out = col.protoMethod() + ":" + col.protoGetter;
                }
                out
                "#,
            ))
            .unwrap();
        assert_eq!(s.display(r), "from-proto:getter-ok");
        assert_eq!(col.get_traps.get(), 0, "prototype hits must not invoke traps");

        // 2. `in` for prototype property answers BEFORE traps run.
        let r = s.run(&js("'protoMethod' in col")).unwrap();
        assert_eq!(s.display(r), "true");
        assert_eq!(col.has_traps.get(), 0);

        // 3. Prototype setter, read-only, and writable data properties answer
        //    BEFORE set trap runs (writable inherited data creates own property).
        let r = s
            .run(&js(
                r#"
                col.protoSetter = 123;
                let threw = false;
                try { (() => { "use strict"; col.protoReadOnly = 1; })(); } catch (e) { threw = e instanceof TypeError; }
                col.protoWritable = 42;
                [setterLog.join(","), threw, col.protoWritable, protoRef.protoWritable, Object.prototype.hasOwnProperty.call(col, "protoWritable")].join(":")
                "#,
            ))
            .unwrap();
        assert_eq!(s.display(r), "123:true:42:1:true");
        assert_eq!(col.set_traps.get(), 0);
        assert_eq!(col.get_traps.get(), 0);

        // 4. Missing named property invokes trap.
        let r = s.run(&js("col.header")).unwrap();
        assert_eq!(s.display(r), "H1");
        assert_eq!(col.get_traps.get(), 1);

        // 5. Integer index shadows prototype (WebIDL rule).
        let r = s.run(&js("col[0] + ':' + col[1]")).unwrap();
        assert_eq!(s.display(r), "first:second");
        assert_eq!(col.get_traps.get(), 3);

        // 6. Own expando stored on the object answers BEFORE traps on subsequent reads/writes!
        s.run(&js("col.expando = 10;")).unwrap();
        assert_eq!(col.set_traps.get(), 1);
        let traps_before = (col.get_traps.get(), col.set_traps.get());
        let r = s
            .run(&js(
                r#"
                let sum = 0;
                for (let i = 0; i < 200; i++) {
                    col.expando = i;
                    sum += col.expando;
                }
                sum
                "#,
            ))
            .unwrap();
        assert_eq!(s.display(r), "19900");
        assert_eq!((col.get_traps.get(), col.set_traps.get()), traps_before);

        // 7. ownKeys lists indices, named, expandos.
        let r = s.run(&js("Reflect.ownKeys(col).join(',')")).unwrap();
        assert!(s.display(r).starts_with("0,1,"));
        assert!(s.display(r).contains("header"));
        assert!(s.display(r).contains("expando"));

        assert!(!s.proxies_active());
        assert!(!s.proxy_protos_active());
    });
}

// ---- Lazy global with resolve + enumerate hooks ----

#[test]
fn lazy_global_resolve_delete_before_resolve_and_enumerate() {
    struct LazyGlobal {
        lazy: RefCell<HashMap<String, (i32, bool /* configurable */)>>,
        resolved: RefCell<HashSet<String>>,
        resolve_calls: Cell<u32>,
        enumerate_calls: Cell<u32>,
    }

    fn hook_resolve(cx: &RawCx, target: Local, key: PropertyKey) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let Some(name) = s.key_string(k) else {
                return Ok(false);
            };
            let state = s.host_data::<LazyGlobal>(t).unwrap();
            state.resolve_calls.set(state.resolve_calls.get() + 1);
            if !state.resolved.borrow_mut().insert(name.clone()) {
                // Already resolved (and possibly deleted): do not re-define.
                return Ok(false);
            }
            let Some(&(val, configurable)) = state.lazy.borrow().get(&name) else {
                return Ok(false);
            };
            // Reentrant lookup of the same key while resolving must not recurse.
            let _ = s.get_own_property_descriptor(t, k).map_err(|e| s.rethrow(e))?;
            let js_val = s.run(&js(&val.to_string())).map_err(|e| s.rethrow(e))?;
            let desc = ScopedPropertyDescriptor::data(js_val, true, true, configurable);
            let ok = s.define_own_property_ordinary(t, k, &desc).map_err(|e| s.rethrow(e))?;
            Ok(ok)
        })
    }

    fn hook_enumerate(cx: &RawCx, target: Local) -> Result<()> {
        cx.scope(|s| {
            let t = s.root(target);
            let state = s.host_data::<LazyGlobal>(t).unwrap();
            state.enumerate_calls.set(state.enumerate_calls.get() + 1);
            let names: Vec<String> = state.lazy.borrow().keys().cloned().collect();
            for name in names {
                let a = s.intern(&name);
                let _ = s.get_own_property_descriptor(t, ScopedPropertyKey::Name(a)).map_err(|e| s.rethrow(e))?;
            }
            Ok(())
        })
    }

    let mut vm = Vm::new();
    let state = Rc::new(LazyGlobal {
        lazy: RefCell::new(HashMap::from([
            ("File".into(), (101, true)),
            ("Blob".into(), (202, true)),
            ("Window".into(), (303, false)),
            ("Document".into(), (404, true)),
            ("Headers".into(), (505, true)),
            ("Location".into(), (606, false)),
        ])),
        resolved: RefCell::new(HashSet::new()),
        resolve_calls: Cell::new(0),
        enumerate_calls: Cell::new(0),
    });

    vm.with_handles(|s| {
        let cls = s.register_class(HostClassSpec {
            name: "LazyGlobal",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps {
                resolve: Some(hook_resolve),
                enumerate: Some(hook_enumerate),
                ..HostTraps::default()
            },
            trap_order: TrapOrder::TrapsFirst,
        });

        let realm = s.create_realm_with_host_global(&cls, Rc::clone(&state)).unwrap();
        // Bootstrapping standard JS intrinsics must not have invoked resolve.
        assert_eq!(state.resolve_calls.get(), 0);
        assert_eq!(state.enumerate_calls.get(), 0);

        s.with_realm(realm, |s| {
            // 1. Delete `globalThis.File` BEFORE it was ever resolved.
            let r = s
                .run(&js(
                    r#"
                    const d1 = delete globalThis.File;
                    const after1 = globalThis.File;
                    const has1 = "File" in globalThis;
                    const typeof1 = typeof File;
                    [d1, String(after1), has1, typeof1].join(",")
                    "#,
                ))
                .unwrap();
            assert_eq!(s.display(r), "true,undefined,false,undefined");

            // 2. Bare `delete Blob` before Blob was ever resolved.
            let r = s
                .run(&js(
                    r#"
                    const d2 = delete Blob;
                    const has2 = "Blob" in globalThis;
                    [d2, has2].join(",")
                    "#,
                ))
                .unwrap();
            assert_eq!(s.display(r), "true,false");

            // 3. Delete of a non-configurable lazy property (`Window`) fails!
            let r = s
                .run(&js(
                    r#"
                    const d3 = delete globalThis.Window;
                    let strictThrew = false;
                    try { (() => { "use strict"; delete globalThis.Window; })(); } catch (e) { strictThrew = e instanceof TypeError; }
                    [d3, strictThrew, Window].join(",")
                    "#,
                ))
                .unwrap();
            assert_eq!(s.display(r), "false,true,303");

            // 4. First read of `Document` resolves it ONCE; 500 subsequent
            // reads hit the shape / IC and do NOT call resolve again.
            let before = state.resolve_calls.get();
            let r = s
                .run(&js(
                    r#"
                    (() => {
                        let acc = 0;
                        for (let i = 0; i < 500; i++) {
                            acc += globalThis.Document;
                        }
                        return acc;
                    })()
                    "#,
                ))
                .unwrap();
            assert_eq!(s.display(r), (404 * 500).to_string());
            assert_eq!(state.resolve_calls.get(), before + 1, "resolved global must hit IC without re-resolving");

            // 5. Global `let` / `var` / `function` declarations consult the
            // lazy-resolve hook before declaring bindings: `let Location`
            // rejects an unresolved non-configurable lazy global, while `var`
            // preserves its resolved value and fresh declarations install.
            let lex_err = s.run(&js("let Location = 1;")).unwrap_err();
            assert!(lex_err.message().contains("already been declared"), "got: {}", lex_err.message());
            let r = s
                .run(&js(
                    r#"
                    var Location;
                    var freshVar = 11;
                    function freshFn() { return 22; }
                    [Location, freshVar + freshFn()].join(",")
                    "#,
                ))
                .unwrap();
            assert_eq!(s.display(r), "606,33");

            // 6. `Object.keys(globalThis)` calls `enumerate` and exposes remaining
            // lazy properties (`Headers`) without resurrecting deleted `File`/`Blob`.
            let r = s
                .run(&js(
                    r#"
                    const ks = Object.keys(globalThis);
                    [ks.includes("Headers"), ks.includes("Document"), ks.includes("File"), ks.includes("Blob")].join(",")
                    "#,
                ))
                .unwrap();
            assert_eq!(s.display(r), "true,true,false,false");
            assert!(state.enumerate_calls.get() >= 1);
        });

        assert!(!s.proxies_active());
        assert!(!s.proxy_protos_active());
    });
}

// ---- Full TrapsFirst exotic object: all 12 internal methods + is_array + derived defaults ----

#[test]
fn traps_first_derived_defaults_and_full_ecmascript_surface() {
    #[derive(Clone)]
    struct StoredProp {
        value: Global,
        writable: bool,
        enumerable: bool,
        configurable: bool,
    }

    struct MapObject {
        props: RefCell<Vec<(String, StoredProp)>>,
        extensible: Cell<bool>,
        array_flag: Cell<bool>,
    }

    fn trap_get_own(cx: &RawCx, target: Local, key: PropertyKey) -> Result<Option<PropertyDescriptor>> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let Some(name) = s.key_string(k) else {
                return Ok(None);
            };
            let m = s.host_data::<MapObject>(t).unwrap();
            let props = m.props.borrow();
            let Some((_, p)) = props.iter().find(|(n, _)| n == &name) else {
                return Ok(None);
            };
            let v = s.local(&p.value);
            Ok(Some(PropertyDescriptor::data(s.unrooted(v), p.writable, p.enumerable, p.configurable)))
        })
    }

    fn trap_define(cx: &RawCx, target: Local, key: PropertyKey, desc: &PropertyDescriptor) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let d = s.root_descriptor(*desc);
            let Some(name) = s.key_string(k) else {
                return Ok(false);
            };
            let m = s.host_data::<MapObject>(t).unwrap();
            let mut props = m.props.borrow_mut();
            if let Some((_, existing)) = props.iter_mut().find(|(n, _)| n == &name) {
                if !existing.configurable {
                    if d.configurable == Some(true)
                        || (d.enumerable.is_some() && d.enumerable != Some(existing.enumerable))
                        || (!existing.writable && d.writable == Some(true))
                    {
                        return Ok(false);
                    }
                    if !existing.writable && d.value.is_some() {
                        return Ok(false);
                    }
                }
                if let Some(v) = d.value {
                    existing.value = s.persist(v);
                }
                if let Some(w) = d.writable {
                    existing.writable = w;
                }
                if let Some(e) = d.enumerable {
                    existing.enumerable = e;
                }
                if let Some(c) = d.configurable {
                    existing.configurable = c;
                }
                return Ok(true);
            }
            if !m.extensible.get() {
                return Ok(false);
            }
            let val = match d.value {
                Some(v) => s.persist(v),
                None => {
                    let u = s.root(Local::UNDEFINED);
                    s.persist(u)
                }
            };
            props.push((
                name,
                StoredProp {
                    value: val,
                    writable: d.writable.unwrap_or(false),
                    enumerable: d.enumerable.unwrap_or(false),
                    configurable: d.configurable.unwrap_or(false),
                },
            ));
            Ok(true)
        })
    }

    fn trap_delete(cx: &RawCx, target: Local, key: PropertyKey) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let Some(name) = s.key_string(k) else {
                return Ok(true);
            };
            let m = s.host_data::<MapObject>(t).unwrap();
            let mut props = m.props.borrow_mut();
            let Some(pos) = props.iter().position(|(n, _)| n == &name) else {
                return Ok(true);
            };
            if !props[pos].1.configurable {
                return Ok(false);
            }
            props.remove(pos);
            Ok(true)
        })
    }

    fn trap_own_keys(cx: &RawCx, target: Local) -> Result<Vec<PropertyKey>> {
        cx.scope(|s| {
            let t = s.root(target);
            let m = s.host_data::<MapObject>(t).unwrap();
            let props = m.props.borrow();
            let mut out = Vec::with_capacity(props.len());
            for (n, _) in props.iter() {
                if let Ok(i) = n.parse::<u32>()
                    && i.to_string() == *n
                {
                    out.push(PropertyKey::Index(i));
                } else {
                    out.push(PropertyKey::Name(s.intern(n)));
                }
            }
            Ok(out)
        })
    }

    fn trap_is_extensible(cx: &RawCx, target: Local) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            Ok(s.host_data::<MapObject>(t).unwrap().extensible.get())
        })
    }

    fn trap_prevent_extensions(cx: &RawCx, target: Local) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            s.host_data::<MapObject>(t).unwrap().extensible.set(false);
            Ok(true)
        })
    }

    fn trap_is_array(cx: &RawCx, target: Local) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            Ok(s.host_data::<MapObject>(t).unwrap().array_flag.get())
        })
    }

    let mut vm = Vm::new();
    let state = Rc::new(MapObject {
        props: RefCell::new(Vec::new()),
        extensible: Cell::new(true),
        array_flag: Cell::new(false),
    });

    vm.with_handles(|s| {
        // Notice: `get`, `set`, `has` are ALL `None` — derived automatically from `get_own_property` & `define_own_property`!
        let cls = s.register_class(HostClassSpec {
            name: "MapObject",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps {
                get_own_property: Some(trap_get_own),
                define_own_property: Some(trap_define),
                delete: Some(trap_delete),
                own_keys: Some(trap_own_keys),
                is_extensible: Some(trap_is_extensible),
                prevent_extensions: Some(trap_prevent_extensions),
                is_array: Some(trap_is_array),
                ..HostTraps::default()
            },
            trap_order: TrapOrder::TrapsFirst,
        });

        let o = s.new_host_object(&cls, Rc::clone(&state)).unwrap();
        let g = s.global_object();
        let km = s.intern("m");
        s.set(g, km, o).unwrap();

        let r = s
            .run(&js(
                r#"
                m.a = 1;
                m.b = 2;
                Object.defineProperty(m, "hidden", { value: 9, enumerable: false, configurable: true, writable: true });
                const spread = { ...m };
                const assigned = Object.assign({}, m);
                const forIn = [];
                for (let k in m) forIn.push(k);
                const json = JSON.stringify(m);
                const deleted = delete m.b;
                [
                    m.a,
                    "a" in m,
                    "b" in m,
                    deleted,
                    Object.keys(m).join("|"),
                    Object.getOwnPropertyNames(m).join("|"),
                    Object.entries(m).map(e => e.join("=")).join("|"),
                    Object.values(m).join("|"),
                    spread.a + spread.b,
                    assigned.a + assigned.b,
                    forIn.join("|"),
                    json,
                    Array.isArray(m),
                    Object.prototype.toString.call(m),
                ].join(" ; ")
                "#,
            ))
            .unwrap();
        assert_eq!(
            s.display(r),
            "1 ; true ; false ; true ; a ; a|hidden ; a=1 ; 1 ; 3 ; 3 ; a|b ; {\"a\":1,\"b\":2} ; false ; [object Object]"
        );

        // Freeze & seal work through traps.
        let r = s
            .run(&js(
                r#"
                Object.freeze(m);
                let threw = false;
                try { (() => { "use strict"; m.a = 99; })(); } catch (e) { threw = e instanceof TypeError; }
                let addThrew = false;
                try { (() => { "use strict"; m.c = 3; })(); } catch (e) { addThrew = e instanceof TypeError; }
                [Object.isExtensible(m), Object.isSealed(m), Object.isFrozen(m), threw, addThrew, m.a].join(",")
                "#,
            ))
            .unwrap();
        assert_eq!(s.display(r), "false,true,true,true,true,1");

        // Flip `is_array` on a fresh instance and verify Array.isArray, toString, JSON.stringify.
        let arr_state = Rc::new(MapObject {
            props: RefCell::new(Vec::new()),
            extensible: Cell::new(true),
            array_flag: Cell::new(true),
        });
        let arr_o = s.new_host_object(&cls, arr_state).unwrap();
        let ka = s.intern("ma");
        s.set(g, ka, arr_o).unwrap();
        let r = s
            .run(&js(
                r#"
                ma[0] = "x";
                ma[1] = "y";
                ma.length = 2;
                [Array.isArray(ma), Object.prototype.toString.call(ma), JSON.stringify(ma)].join("|")
                "#,
            ))
            .unwrap();
        assert_eq!(s.display(r), "true|[object Array]|[\"x\",\"y\"]");
        assert!(s.is_array(arr_o).unwrap());
    });
}

// ---- Dynamic prototype (WindowProxy pattern) + DeadWrapper + cycle guard ----

#[test]
fn dynamic_prototype_forwarding_window_proxy_and_cycle_guard() {
    struct Forwarder;

    fn fwd_get_proto(cx: &RawCx, target: Local) -> Result<Local> {
        cx.scope(|s| {
            let t = s.root(target);
            let inner = s.host_slot(t, 0);
            let p = s.get_prototype(inner).map_err(|e| s.rethrow(e))?;
            Ok(s.unrooted(p))
        })
    }

    fn fwd_set_proto(cx: &RawCx, target: Local, proto: Local) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let p = s.root(proto);
            let inner = s.host_slot(t, 0);
            s.set_prototype(inner, p).map_err(|e| s.rethrow(e))
        })
    }

    fn fwd_get(cx: &RawCx, target: Local, key: PropertyKey, _recv: Local) -> Result<Local> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let inner = s.host_slot(t, 0);
            let kv = s.key_to_value(k);
            let v = s.get_keyed(inner, kv).map_err(|e| s.rethrow(e))?;
            Ok(s.unrooted(v))
        })
    }

    fn fwd_set(cx: &RawCx, target: Local, key: PropertyKey, val: Local, _recv: Local) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let v = s.root(val);
            let inner = s.host_slot(t, 0);
            let kv = s.key_to_value(k);
            s.set_keyed(inner, kv, v).map_err(|e| s.rethrow(e))?;
            Ok(true)
        })
    }

    fn cycle_proto(_: &RawCx, target: Local) -> Result<Local> {
        Ok(target)
    }

    fn dead_get(_: &RawCx, _: Local, _: PropertyKey, _: Local) -> Result<Local> {
        Err(Error::type_error("can't access dead object"))
    }

    let mut vm = Vm::new();
    vm.with_handles(|s| {
        let wp_cls = s.register_class(HostClassSpec {
            name: "WindowProxy",
            slots: 1,
            proto: ProtoPolicy::Null,
            finalize: None,
            traps: HostTraps {
                get_prototype: Some(fwd_get_proto),
                set_prototype: Some(fwd_set_proto),
                get: Some(fwd_get),
                set: Some(fwd_set),
                ..HostTraps::default()
            },
            trap_order: TrapOrder::TrapsFirst,
        });

        let wp = s.new_host_object(&wp_cls, Rc::new(Forwarder)).unwrap();
        let g = s.global_object();
        let kwp = s.intern("wp");
        s.set(g, kwp, wp).unwrap();

        let w1 = s.run(&js("function Win1() {} const w1 = new Win1(); w1.title = 'one'; globalThis.Win1 = Win1; w1")).unwrap();
        let w2 = s.run(&js("function Win2() {} const w2 = new Win2(); w2.title = 'two'; globalThis.Win2 = Win2; w2")).unwrap();

        s.set_host_slot(wp, 0, w1);
        let r1 = s
            .run(&js("[wp.title, wp instanceof Win1, wp instanceof Win2, Object.getPrototypeOf(wp) === Win1.prototype].join(',')"))
            .unwrap();
        assert_eq!(s.display(r1), "one,true,false,true");

        // Navigate: swap target slot to `w2` without touching `wp` identity.
        s.set_host_slot(wp, 0, w2);
        let r2 = s
            .run(&js("[wp.title, wp instanceof Win1, wp instanceof Win2, Object.getPrototypeOf(wp) === Win2.prototype].join(',')"))
            .unwrap();
        assert_eq!(s.display(r2), "two,false,true,true");

        // Cycle guard on dynamic get_prototype throws RangeError.
        let cyc_cls = s.register_class(HostClassSpec {
            name: "CycleProto",
            slots: 0,
            proto: ProtoPolicy::Null,
            finalize: None,
            traps: HostTraps { get_prototype: Some(cycle_proto), ..HostTraps::default() },
            trap_order: TrapOrder::TrapsFirst,
        });
        let cyc = s.new_host_object(&cyc_cls, Rc::new(())).unwrap();
        let kc = s.intern("cyc");
        s.set(g, kc, cyc).unwrap();
        let err = s.run(&js("cyc instanceof Object")).unwrap_err();
        assert!(err.message().contains("Maximum call stack"), "got: {}", err.message());

        // DeadWrapper throws even for `Object.prototype.toString` (`TrapsFirst`).
        let dead_cls = s.register_class(HostClassSpec {
            name: "DeadWrapper",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps { get: Some(dead_get), ..HostTraps::default() },
            trap_order: TrapOrder::TrapsFirst,
        });
        let dead = s.new_host_object(&dead_cls, Rc::new(())).unwrap();
        let kd = s.intern("dead");
        s.set(g, kd, dead).unwrap();
        let err = s.run(&js("dead.toString")).unwrap_err();
        assert!(err.message().contains("dead object"), "got: {}", err.message());
    });
}

// ---- Exotic host object on a prototype chain (WindowProperties + late setPrototypeOf) ----

#[test]
fn exotic_host_as_prototype_and_late_set_prototype_of_invalidates_ic() {
    fn wp_get(cx: &RawCx, _t: Local, key: PropertyKey, recv: Local) -> Result<Local> {
        cx.scope(|s| {
            let k = s.root_key(key);
            let r = s.root(recv);
            if s.key_string(k).as_deref() == Some("namedFrame") {
                let tag_k = s.intern("tag");
                let tag = s.get(r, tag_k).map_err(|e| s.rethrow(e))?;
                let out = format!("frame:{}", s.display(tag));
                let str_v = s.string(&out).map_err(|e| s.rethrow(e))?;
                return Ok(s.unrooted(str_v));
            }
            Ok(Local::UNDEFINED)
        })
    }

    fn wp_has(cx: &RawCx, _t: Local, key: PropertyKey) -> Result<bool> {
        cx.scope(|s| {
            let k = s.root_key(key);
            Ok(s.key_string(k).as_deref() == Some("namedFrame"))
        })
    }

    let mut vm = Vm::new();
    vm.with_handles(|s| {
        let wp_cls = s.register_class(HostClassSpec {
            name: "WindowProperties",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps { get: Some(wp_get), has: Some(wp_has), ..HostTraps::default() },
            trap_order: TrapOrder::TrapsFirst,
        });

        let win_props = s.new_host_object(&wp_cls, Rc::new(())).unwrap();
        let g = s.global_object();
        let k = s.intern("winProps");
        s.set(g, k, win_props).unwrap();

        // Warm up an IC reading a missing property on `child -> proto`,
        // THEN mutate `proto`'s prototype to `winProps`!
        let r = s
            .run(&js(r#"
                const proto = {};
                const child = Object.create(proto);
                child.tag = "main";
                function read(o) { return o.namedFrame; }
                let before;
                for (let i = 0; i < 200; i++) before = read(child);
                Object.setPrototypeOf(proto, winProps);
                const after = read(child);
                const hasAfter = "namedFrame" in child;
                [String(before), after, hasAfter].join("|")
                "#))
            .unwrap();
        assert_eq!(s.display(r), "undefined|frame:main|true");
        // Critical invariant: putting a host exotic object on a prototype
        // chain must NOT trip `Vm::proxy_protos` or `Vm::proxies_exist`!
        assert!(!s.proxies_active());
        assert!(!s.proxy_protos_active());
    });
}

// ---- Private fields, symbols, lone surrogates, duplicate-key rejection, GC stress ----

#[test]
fn private_fields_symbols_utf16_and_gc_stress_inside_traps() {
    struct TrapState {
        sym: Global,
        define_calls: Cell<u32>,
    }

    fn trap_get_own(cx: &RawCx, target: Local, key: PropertyKey) -> Result<Option<PropertyDescriptor>> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            // Trigger full GC inside the trap to verify evacuation safety!
            s.run(&js("$262.gc()")).map_err(|e| s.rethrow(e))?;
            let st = s.host_data::<TrapState>(t).unwrap();
            match k {
                ScopedPropertyKey::Symbol(sym) => {
                    let expected = s.local(&st.sym);
                    let g = s.global_object();
                    let ka = s.intern("_a");
                    let kb = s.intern("_b");
                    s.set(g, ka, sym).map_err(|e| s.rethrow(e))?;
                    s.set(g, kb, expected).map_err(|e| s.rethrow(e))?;
                    let eq = s.run(&js("_a === _b")).map_err(|e| s.rethrow(e))?;
                    if s.display(eq) == "true" {
                        let v = s.string("sym-hit").map_err(|e| s.rethrow(e))?;
                        return Ok(Some(PropertyDescriptor::data(s.unrooted(v), false, true, true)));
                    }
                    Ok(None)
                }
                ScopedPropertyKey::Name(_) => {
                    if let Some(u) = s.key_utf16(k)
                        && u == [0xD800]
                    {
                        let v = s.string_utf16(&[0xD800, 0x0041]).map_err(|e| s.rethrow(e))?;
                        return Ok(Some(PropertyDescriptor::data(s.unrooted(v), false, true, true)));
                    }
                    Ok(None)
                }
                ScopedPropertyKey::Index(_) => Ok(None),
            }
        })
    }

    fn trap_define(cx: &RawCx, target: Local, _key: PropertyKey, _desc: &PropertyDescriptor) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let st = s.host_data::<TrapState>(t).unwrap();
            st.define_calls.set(st.define_calls.get() + 1);
            Ok(true)
        })
    }

    fn trap_own_keys(cx: &RawCx, target: Local) -> Result<Vec<PropertyKey>> {
        cx.scope(|s| {
            let t = s.root(target);
            s.run(&js("$262.gc()")).map_err(|e| s.rethrow(e))?;
            let st = s.host_data::<TrapState>(t).unwrap();
            let sym = s.local(&st.sym);
            let lone = s.string_utf16(&[0xD800]).map_err(|e| s.rethrow(e))?;
            let lone_k = s.to_property_key(lone).map_err(|e| s.rethrow(e))?;
            Ok(vec![s.unrooted_key(lone_k), PropertyKey::Symbol(s.unrooted(sym))])
        })
    }

    fn dup_keys(cx: &RawCx, _: Local) -> Result<Vec<PropertyKey>> {
        cx.scope(|s| {
            let a = s.intern("dup");
            Ok(vec![PropertyKey::Name(a), PropertyKey::Name(a)])
        })
    }

    let mut vm = Vm::new();
    vm.with_handles(|s| {
        let sym = s.run(&js("globalThis.SYM = Symbol('tag'); SYM")).unwrap();
        let state = Rc::new(TrapState { sym: s.persist(sym), define_calls: Cell::new(0) });

        let cls = s.register_class(HostClassSpec {
            name: "StressExotic",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps {
                get_own_property: Some(trap_get_own),
                define_own_property: Some(trap_define),
                own_keys: Some(trap_own_keys),
                ..HostTraps::default()
            },
            trap_order: TrapOrder::TrapsFirst,
        });

        let obj = s.new_host_object(&cls, Rc::clone(&state)).unwrap();
        let g = s.global_object();
        let ko = s.intern("exo");
        s.set(g, ko, obj).unwrap();

        // Symbol key + lone surrogate UTF-16 key round-trip through GC inside traps.
        let r = s
            .run(&js(r#"
                const s1 = exo[SYM];
                const lone = String.fromCharCode(0xD800);
                const s2 = exo[lone];
                const syms = Object.getOwnPropertySymbols(exo);
                const names = Object.getOwnPropertyNames(exo);
                [s1, s2.length, s2.charCodeAt(0), s2.charCodeAt(1), syms[0] === SYM, names[0].charCodeAt(0)].join(",")
                "#))
            .unwrap();
        assert_eq!(s.display(r), "sym-hit,2,55296,65,true,55296");

        // Private class fields on exotic host object bypass traps completely!
        let before_define = state.define_calls.get();
        let r = s
            .run(&js(r#"
                class Base { constructor(x) { return x; } }
                class WithPriv extends Base {
                    #secret = 42;
                    read() { return this.#secret; }
                }
                new WithPriv(exo);
                WithPriv.prototype.read.call(exo)
                "#))
            .unwrap();
        assert_eq!(s.display(r), "42");
        assert_eq!(state.define_calls.get(), before_define, "private field install must not hit define trap");

        // Duplicate keys returned by own_keys trap throw TypeError.
        let dup_cls = s.register_class(HostClassSpec {
            name: "DupKeys",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps { own_keys: Some(dup_keys), ..HostTraps::default() },
            trap_order: TrapOrder::TrapsFirst,
        });
        let dup = s.new_host_object(&dup_cls, Rc::new(())).unwrap();
        let kd = s.intern("dupObj");
        s.set(g, kd, dup).unwrap();
        let err = s.run(&js("Reflect.ownKeys(dupObj)")).unwrap_err();
        assert!(err.message().contains("duplicate key"), "got: {}", err.message());
    });
}

// ---- Cache invariant: 1,000 host objects + lazy global leave caches intact ----

#[test]
fn thousand_host_objects_and_lazy_global_keep_caches_intact() {
    fn resolve_noop(_: &RawCx, _: Local, _: PropertyKey) -> Result<bool> {
        Ok(false)
    }
    fn pf_get(_: &RawCx, _: Local, _: PropertyKey, _: Local) -> Result<Local> {
        Ok(Local::UNDEFINED)
    }

    let mut vm = Vm::new();
    vm.with_handles(|s| {
        let plain_cls = s.register_class(HostClassSpec::plain("DomNode"));
        let pf_cls = s.register_class(HostClassSpec {
            name: "DomProxy",
            slots: 1,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps { get: Some(pf_get), ..HostTraps::default() },
            trap_order: TrapOrder::PrototypeFirst,
        });
        let global_cls = s.register_class(HostClassSpec {
            name: "LazyWindow",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps { resolve: Some(resolve_noop), ..HostTraps::default() },
            trap_order: TrapOrder::TrapsFirst,
        });

        let _lazy_realm = s.create_realm_with_host_global(&global_cls, Rc::new(())).unwrap();

        // Keep 1,000 plain host objects and 200 PrototypeFirst host objects live.
        let mut live = Vec::with_capacity(1200);
        for i in 0..1000u32 {
            let o = s.new_host_object(&plain_cls, Rc::new(i)).unwrap();
            live.push(s.persist(o));
        }
        for i in 0..200u32 {
            let o = s.new_host_object(&pf_cls, Rc::new(i)).unwrap();
            live.push(s.persist(o));
        }

        // Run an unrelated benchmark loop (plain objects, arrays, prototype calls).
        let r = s
            .run(&js(r#"
                function Point(x, y) { this.x = x; this.y = y; }
                Point.prototype.norm = function() { return this.x * this.x + this.y * this.y; };
                const arr = [];
                let sum = 0;
                for (let i = 0; i < 5000; i++) {
                    const p = new Point(i & 15, (i >> 4) & 15);
                    arr.push(p.norm());
                    sum += arr[i];
                }
                sum
                "#))
            .unwrap();
        let expected: i64 = (0..5000i64).map(|i| (i & 15) * (i & 15) + ((i >> 4) & 15) * ((i >> 4) & 15)).sum();
        assert_eq!(s.display(r), expected.to_string());
        assert!(!s.proxies_active(), "host exotic objects must not set Vm::proxies_exist");
        assert!(!s.proxy_protos_active(), "host exotic objects must not set Vm::proxy_protos");
        drop(live);
    });
}

// ---- Receiver forwarding, with-statement, Symbol.toPrimitive, error identity & validation ----

#[test]
fn receiver_forwarding_with_to_primitive_error_identity_and_trap_validation() {
    fn recv_get(cx: &RawCx, _t: Local, key: PropertyKey, recv: Local) -> Result<Local> {
        cx.scope(|s| {
            let k = s.root_key(key);
            let r = s.root(recv);
            if s.key_string(k).as_deref() == Some("whoami") {
                let tag_k = s.intern("tag");
                let v = s.get(r, tag_k).map_err(|e| s.rethrow(e))?;
                return Ok(s.unrooted(v));
            }
            if s.key_string(k).as_deref() == Some("boom") {
                let g = s.global_object();
                let ks = s.intern("SENTINEL");
                let sentinel = s.get(g, ks).map_err(|e| s.rethrow(e))?;
                // Throw the identical sentinel object from inside the trap.
                let err = s.run(&js("throw SENTINEL")).unwrap_err();
                let _ = sentinel;
                return Err(s.rethrow(err));
            }
            Ok(Local::UNDEFINED)
        })
    }

    fn recv_has(cx: &RawCx, _t: Local, key: PropertyKey) -> Result<bool> {
        cx.scope(|s| {
            let k = s.root_key(key);
            Ok(s.key_string(k).as_deref() == Some("whoami"))
        })
    }

    fn recv_set(cx: &RawCx, _t: Local, key: PropertyKey, val: Local, recv: Local) -> Result<bool> {
        cx.scope(|s| {
            let k = s.root_key(key);
            let v = s.root(val);
            let r = s.root(recv);
            if s.key_string(k).as_deref() == Some("mirror") {
                let dest = s.intern("mirrored");
                s.set(r, dest, v).map_err(|e| s.rethrow(e))?;
                return Ok(true);
            }
            Ok(false)
        })
    }

    fn bad_desc(_: &RawCx, _: Local, _: PropertyKey) -> Result<Option<PropertyDescriptor>> {
        // Invalid: mixes data (`value`) and accessor (`get`).
        Ok(Some(PropertyDescriptor {
            value: Some(Local::UNDEFINED),
            get: Some(Local::UNDEFINED),
            ..PropertyDescriptor::default()
        }))
    }

    fn bad_proto(_: &RawCx, _: Local) -> Result<Local> {
        // Invalid: primitive, neither object nor null.
        Ok(Local::UNDEFINED)
    }

    let mut vm = Vm::new();
    vm.with_handles(|s| {
        let cls = s.register_class(HostClassSpec {
            name: "RecvHost",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps { get: Some(recv_get), has: Some(recv_has), set: Some(recv_set), ..HostTraps::default() },
            trap_order: TrapOrder::TrapsFirst,
        });
        let obj = s.new_host_object(&cls, Rc::new(())).unwrap();
        let g = s.global_object();
        let ko = s.intern("rh");
        s.set(g, ko, obj).unwrap();

        let r = s
            .run(&js(r#"
                globalThis.SENTINEL = { id: "sentinel" };
                const custom = { tag: "custom-receiver" };
                const got = Reflect.get(rh, "whoami", custom);
                const setOk = Reflect.set(rh, "mirror", 77, custom);
                const setFail = Reflect.set(rh, "other", 1, custom);
                let withVal;
                rh.tag = "via-with";
                with (rh) { withVal = whoami; }
                let sameSentinel = false;
                try { rh.boom; } catch (e) { sameSentinel = (e === SENTINEL); }
                [got, setOk, custom.mirrored, setFail, sameSentinel].join("|")
                "#))
            .unwrap();
        assert_eq!(s.display(r), "custom-receiver|true|77|false|true");

        // Symbol.toPrimitive on an exotic host object (without setting `to_primitive_defined` globally).
        fn to_prim_get(cx: &RawCx, _t: Local, key: PropertyKey, _r: Local) -> Result<Local> {
            cx.scope(|s| {
                let k = s.root_key(key);
                if let ScopedPropertyKey::Symbol(sym) = k {
                    let g = s.global_object();
                    let ks = s.intern("_s");
                    s.set(g, ks, sym).map_err(|e| s.rethrow(e))?;
                    let is_tp = s.run(&js("_s === Symbol.toPrimitive")).map_err(|e| s.rethrow(e))?;
                    if s.display(is_tp) == "true" {
                        let f = s.run(&js("(hint => hint === 'number' ? 42 : 'exo')")).map_err(|e| s.rethrow(e))?;
                        return Ok(s.unrooted(f));
                    }
                }
                Ok(Local::UNDEFINED)
            })
        }
        let tp_cls = s.register_class(HostClassSpec {
            name: "ToPrimHost",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps { get: Some(to_prim_get), ..HostTraps::default() },
            trap_order: TrapOrder::TrapsFirst,
        });
        let tp_obj = s.new_host_object(&tp_cls, Rc::new(())).unwrap();
        let ktp = s.intern("tp");
        s.set(g, ktp, tp_obj).unwrap();
        let r = s.run(&js("(+tp) + ':' + (`${tp}`)")).unwrap();
        assert_eq!(s.display(r), "42:exo");

        // Invalid descriptor from get_own_property throws TypeError.
        let bd_cls = s.register_class(HostClassSpec {
            name: "BadDesc",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps { get_own_property: Some(bad_desc), ..HostTraps::default() },
            trap_order: TrapOrder::TrapsFirst,
        });
        let bd = s.new_host_object(&bd_cls, Rc::new(())).unwrap();
        let kbd = s.intern("bd");
        s.set(g, kbd, bd).unwrap();
        let err = s.run(&js("Object.getOwnPropertyDescriptor(bd, 'x')")).unwrap_err();
        assert!(err.message().contains("invalid property descriptor"), "got: {}", err.message());

        // Invalid prototype from get_prototype throws TypeError.
        let bp_cls = s.register_class(HostClassSpec {
            name: "BadProto",
            slots: 0,
            proto: ProtoPolicy::Null,
            finalize: None,
            traps: HostTraps { get_prototype: Some(bad_proto), ..HostTraps::default() },
            trap_order: TrapOrder::TrapsFirst,
        });
        let bp = s.new_host_object(&bp_cls, Rc::new(())).unwrap();
        let kbp = s.intern("bp");
        s.set(g, kbp, bp).unwrap();
        let err = s.run(&js("Object.getPrototypeOf(bp)")).unwrap_err();
        assert!(err.message().contains("neither an object nor null"), "got: {}", err.message());
    });
}

// ---- Guard cleanup on early-return trap exits (NO_TOP redo & stack::low RangeError) ----

#[test]
fn resolve_and_enumerate_recover_after_early_return_exits() {
    struct GuardState {
        resolve_runs: Cell<u32>,
        enumerate_runs: Cell<u32>,
        probed: Cell<bool>,
    }

    fn lazy_resolve(cx: &RawCx, target: Local, key: PropertyKey) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let st = s.host_data::<GuardState>(t).unwrap();
            st.resolve_runs.set(st.resolve_runs.get() + 1);
            if let ScopedPropertyKey::Symbol(sym) = k {
                let g = s.global_object();
                let ks = s.intern("_sym");
                s.set(g, ks, sym).map_err(|e| s.rethrow(e))?;
                let is_tp = s.run(&js("_sym === Symbol.toPrimitive")).map_err(|e| s.rethrow(e))?;
                if s.display(is_tp) == "true" {
                    let f = s.run(&js("(() => 77)")).map_err(|e| s.rethrow(e))?;
                    let desc = ScopedPropertyDescriptor::data(f, true, false, true);
                    return s.define_own_property_ordinary(t, k, &desc).map_err(|e| s.rethrow(e));
                }
            }
            if s.key_string(k).as_deref() == Some("LazyVal") {
                let v = s.run(&js("999")).map_err(|e| s.rethrow(e))?;
                let desc = ScopedPropertyDescriptor::data(v, true, true, true);
                return s.define_own_property_ordinary(t, k, &desc).map_err(|e| s.rethrow(e));
            }
            Ok(false)
        })
    }

    fn lazy_enumerate(cx: &RawCx, target: Local) -> Result<()> {
        cx.scope(|s| {
            let t = s.root(target);
            let st = s.host_data::<GuardState>(t).unwrap();
            st.enumerate_runs.set(st.enumerate_runs.get() + 1);
            let a = s.intern("Enumerated");
            let v = s.run(&js("123")).map_err(|e| s.rethrow(e))?;
            let desc = ScopedPropertyDescriptor::data(v, true, true, true);
            let _ = s.define_own_property_ordinary(t, ScopedPropertyKey::Name(a), &desc).map_err(|e| s.rethrow(e))?;
            Ok(())
        })
    }

    // Consume Rust stack frames until hitting `stack::low()`; at the
    // deepest frame just above the limit, invoke `probe()` so it triggers
    // `stack::low()` at host-trap entry (`resolve` / `enumerate`).
    fn dive(cx: &RawCx, call: &cloison::cx::HostCall<'_>) -> Result<Local> {
        let mut pad = [0u8; 4096];
        std::hint::black_box(&mut pad);
        cx.scope(|s| {
            let callee = s.root(call.callee());
            let probe = s.root(call.arg(0));
            let target = s.root(call.arg(1));
            let st = s.host_data::<GuardState>(target).unwrap();
            let undef = s.root(Local::UNDEFINED);
            match s.call(callee, undef, &[probe, target]) {
                Ok(v) => Ok(s.unrooted(v)),
                Err(e) => {
                    if !st.probed.replace(true) {
                        match s.call(probe, undef, &[]) {
                            Ok(v) => Ok(s.unrooted(v)),
                            Err(pe) => Err(s.rethrow(pe)),
                        }
                    } else {
                        Err(s.rethrow(e))
                    }
                }
            }
        })
    }

    let mut vm = Vm::new();
    let st = Rc::new(GuardState { resolve_runs: Cell::new(0), enumerate_runs: Cell::new(0), probed: Cell::new(false) });
    vm.with_handles(|s| {
        let cls = s.register_class(HostClassSpec {
            name: "RecoverableLazy",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps { resolve: Some(lazy_resolve), enumerate: Some(lazy_enumerate), ..HostTraps::default() },
            trap_order: TrapOrder::TrapsFirst,
        });
        let obj = s.new_host_object(&cls, Rc::clone(&st)).unwrap();
        let dive_fn = s.host_function("dive", 2, dive);
        let g = s.global_object();
        let ko = s.intern("lazyObj");
        let kd = s.intern("dive");
        s.set(g, ko, obj).unwrap();
        s.set(g, kd, dive_fn).unwrap();

        // 1. `NO_TOP` early return during `+lazyObj` conversion fast path
        //    must NOT poison `vm.resolving` for `Symbol.toPrimitive` on redo.
        let num = s.run(&js("+lazyObj")).unwrap();
        assert_eq!(s.display(num), "77");

        // 2. Stack overflow (`stack::low()`) at trap entry during `resolve`
        //    and `enumerate` must NOT poison `vm.resolving` / `vm.enumerating`.
        st.probed.set(false);
        let r1 = s
            .run(&js(r#"
                let overflowedResolve = false;
                try {
                    dive(() => lazyObj.LazyVal, lazyObj);
                } catch (e) {
                    overflowedResolve = e instanceof RangeError;
                }
                overflowedResolve
                "#))
            .unwrap();
        assert_eq!(s.display(r1), "true");

        st.probed.set(false);
        let r2 = s
            .run(&js(r#"
                let overflowedEnum = false;
                try {
                    dive(() => Object.keys(lazyObj), lazyObj);
                } catch (e) {
                    overflowedEnum = e instanceof RangeError;
                }
                const afterVal = lazyObj.LazyVal;
                const afterKeys = Object.keys(lazyObj);
                [overflowedEnum, afterVal, afterKeys.includes("Enumerated")].join(",")
                "#))
            .unwrap();
        assert_eq!(s.display(r2), "true,999,true");
        assert!(st.resolve_runs.get() >= 1);
        assert!(st.enumerate_runs.get() >= 1);
    });
}

#[test]
fn array_flat_roots_host_exotic_across_gc_in_is_array_trap() {
    fn is_array_gc(cx: &RawCx, target: Local) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            // Allocate temporary objects and force GC while `Array.prototype.flat`
            // holds `target` across `IsArray`.
            for i in 0..64 {
                let _ = s.string(&format!("gc-churn-{i}"));
            }
            s.collect_garbage();
            assert!(s.host_data::<u32>(t).is_some());
            Ok(true)
        })
    }

    let mut vm = Vm::new();
    vm.with_handles(|s| {
        let cls = s.register_class(HostClassSpec {
            name: "HostArrayLike",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps { is_array: Some(is_array_gc), ..HostTraps::default() },
            trap_order: TrapOrder::TrapsFirst,
        });
        let h = s.new_host_object(&cls, Rc::new(42u32)).unwrap();
        let k0 = s.intern("0");
        let k1 = s.intern("1");
        let klen = s.intern("length");
        let v0 = s.string("alpha").unwrap();
        let v1 = s.string("beta").unwrap();
        let vlen = s.root(Local::from(2));
        let d0 = ScopedPropertyDescriptor::data(v0, true, true, true);
        let d1 = ScopedPropertyDescriptor::data(v1, true, true, true);
        let dlen = ScopedPropertyDescriptor::data(vlen, true, true, true);
        s.define_own_property_ordinary(h, ScopedPropertyKey::Name(k0), &d0).unwrap();
        s.define_own_property_ordinary(h, ScopedPropertyKey::Name(k1), &d1).unwrap();
        s.define_own_property_ordinary(h, ScopedPropertyKey::Name(klen), &dlen).unwrap();

        let g = s.global_object();
        let kh = s.intern("hostArr");
        s.set(g, kh, h).unwrap();

        let out = s.run(&js("[hostArr, ['gamma']].flat().join(',')")).unwrap();
        assert_eq!(s.display(out), "alpha,beta,gamma");
    });
}

#[test]
fn is_extensible_trap_governs_fallback_set_prototype_and_define() {
    fn trap_is_extensible(cx: &RawCx, target: Local) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            Ok(s.host_data::<Cell<bool>>(t).unwrap().get())
        })
    }

    let mut vm = Vm::new();
    let ext = Rc::new(Cell::new(true));
    vm.with_handles(|s| {
        let cls = s.register_class(HostClassSpec {
            name: "ExtOnly",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps { is_extensible: Some(trap_is_extensible), ..HostTraps::default() },
            trap_order: TrapOrder::TrapsFirst,
        });
        let o = s.new_host_object(&cls, Rc::clone(&ext)).unwrap();
        let g = s.global_object();
        let ko = s.intern("extObj");
        s.set(g, ko, o).unwrap();

        // While extensible, adding a property and changing prototype both work.
        let r = s
            .run(&js(
                r#"
                Object.defineProperty(extObj, "keep", { value: 1, writable: true, enumerable: true, configurable: true });
                const p1 = { fromP1: 10 };
                Object.setPrototypeOf(extObj, p1);
                [Object.isExtensible(extObj), extObj.keep, extObj.fromP1].join(",")
                "#,
            ))
            .unwrap();
        assert_eq!(s.display(r), "true,1,10");

        // Flip trap to non-extensible: adding new own properties or changing
        // to a different prototype must be rejected, while setting the same
        // prototype and redefining an existing configurable property still work.
        ext.set(false);
        let r = s
            .run(&js(
                r#"
                const curProto = Object.getPrototypeOf(extObj);
                const sameProtoOk = Reflect.setPrototypeOf(extObj, curProto);
                const diffProtoOk = Reflect.setPrototypeOf(extObj, {});
                const addNewOk = Reflect.defineProperty(extObj, "added", { value: 2 });
                const redefOk = Reflect.defineProperty(extObj, "keep", { value: 99 });
                [Object.isExtensible(extObj), sameProtoOk, diffProtoOk, addNewOk, redefOk, extObj.keep, "added" in extObj].join(",")
                "#,
            ))
            .unwrap();
        assert_eq!(s.display(r), "false,true,false,false,true,99,false");
    });
}

#[test]
fn traps_first_and_dyn_proto_global_assignments_invoke_set_trap() {
    struct GlobalGuard {
        set_calls: Cell<u32>,
    }

    fn trap_set(cx: &RawCx, target: Local, key: PropertyKey, value: Local, receiver: Local) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let v = s.root(value);
            let _r = s.root(receiver);
            let g = s.host_data::<GlobalGuard>(t).unwrap();
            g.set_calls.set(g.set_calls.get() + 1);
            if s.key_string(k).as_deref() == Some("Math") {
                return Ok(false);
            }
            let desc = ScopedPropertyDescriptor::data(v, true, true, true);
            s.define_own_property_ordinary(t, k, &desc).map_err(|e| s.rethrow(e))
        })
    }

    fn trap_get_proto(cx: &RawCx, _target: Local) -> Result<Local> {
        cx.scope(|s| {
            let p = s.run(&js("Object.prototype")).map_err(|e| s.rethrow(e))?;
            Ok(s.unrooted(p))
        })
    }

    for dyn_proto in [false, true] {
        let mut vm = Vm::new();
        let guard = Rc::new(GlobalGuard { set_calls: Cell::new(0) });
        vm.with_handles(|s| {
            let cls = s.register_class(HostClassSpec {
                name: if dyn_proto { "DynProtoGlobal" } else { "TrapsFirstGlobal" },
                slots: 0,
                proto: ProtoPolicy::ObjectPrototype,
                finalize: None,
                traps: HostTraps {
                    set: Some(trap_set),
                    get_prototype: if dyn_proto { Some(trap_get_proto) } else { None },
                    ..HostTraps::default()
                },
                trap_order: TrapOrder::TrapsFirst,
            });
            let realm = s.create_realm_with_host_global(&cls, Rc::clone(&guard)).unwrap();
            s.with_realm(realm, |s| {
                // Both `globalThis.Math = 42` and bare `Math = 42` in sloppy
                // and strict mode (including repeated loop iterations so no
                // store IC can bypass the trap) must invoke `set` and reject.
                let r = s
                    .run(&js(
                        r#"
                        const origMath = Math;
                        for (let i = 0; i < 10; i++) {
                            globalThis.Math = 42;
                            Math = 42;
                        }
                        let strictPropThrew = 0;
                        let strictBareThrew = 0;
                        (() => {
                            "use strict";
                            for (let i = 0; i < 5; i++) {
                                try { globalThis.Math = 99; } catch (e) { if (e instanceof TypeError) strictPropThrew++; }
                                try { Math = 99; } catch (e) { if (e instanceof TypeError) strictBareThrew++; }
                            }
                        })();
                        [Math === origMath, strictPropThrew, strictBareThrew].join(",")
                        "#,
                    ))
                    .unwrap();
                assert_eq!(s.display(r), "true,5,5", "dyn_proto={dyn_proto}");
                assert_eq!(guard.set_calls.get(), 30, "every assignment must hit set trap (dyn_proto={dyn_proto})");
            });
        });
    }
}

#[test]
fn prototype_first_define_own_property_consistent_across_set_paths() {
    struct DefineGuard {
        define_calls: Cell<u32>,
    }

    fn trap_define(cx: &RawCx, target: Local, key: PropertyKey, desc: &PropertyDescriptor) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let d = s.root_descriptor(*desc);
            let st = s.host_data::<DefineGuard>(t).unwrap();
            st.define_calls.set(st.define_calls.get() + 1);
            if s.key_string(k).as_deref() == Some("x") {
                return Ok(false);
            }
            s.define_own_property_ordinary(t, k, &d).map_err(|e| s.rethrow(e))
        })
    }

    let mut vm = Vm::new();
    let guard = Rc::new(DefineGuard { define_calls: Cell::new(0) });
    vm.with_handles(|s| {
        let cls = s.register_class(HostClassSpec {
            name: "ProtoFirstDefineGuard",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps { define_own_property: Some(trap_define), ..HostTraps::default() },
            trap_order: TrapOrder::PrototypeFirst,
        });
        let obj = s.new_host_object(&cls, Rc::clone(&guard)).unwrap();
        let kx = s.intern("x");
        let v1 = s.root(Local::from(1));
        let d1 = ScopedPropertyDescriptor::data(v1, true, true, true);
        s.define_own_property_ordinary(obj, ScopedPropertyKey::Name(kx), &d1).unwrap();

        let g = s.global_object();
        let ko = s.intern("obj");
        s.set(g, ko, obj).unwrap();

        let r = s
            .run(&js(r#"
                const reflOk = Reflect.set(obj, "x", 2);
                for (let i = 0; i < 10; i++) {
                    obj.x = 2;
                    obj["x"] = 2;
                }
                let strictDotThrew = 0;
                let strictKeyedThrew = 0;
                (() => {
                    "use strict";
                    for (let i = 0; i < 3; i++) {
                        try { obj.x = 3; } catch (e) { if (e instanceof TypeError) strictDotThrew++; }
                        try { obj["x"] = 3; } catch (e) { if (e instanceof TypeError) strictKeyedThrew++; }
                    }
                })();
                [reflOk, obj.x, strictDotThrew, strictKeyedThrew].join(",")
                "#))
            .unwrap();
        assert_eq!(s.display(r), "false,1,3,3");
        assert_eq!(
            guard.define_calls.get(),
            27,
            "all Reflect.set, dot, and keyed stores must invoke define_own_property"
        );
    });
}

#[test]
fn host_global_executes_from_realm_proto_policy_and_propagates_errors() {
    fn realm_proto_obj(cx: &RawCx) -> Result<Local> {
        cx.scope(|s| {
            let p = s.run(&js("({ fromRealmProto: 777 })")).map_err(|e| s.rethrow(e))?;
            Ok(s.unrooted(p))
        })
    }

    fn realm_proto_null(_cx: &RawCx) -> Result<Local> {
        Ok(Local::NULL)
    }

    fn realm_proto_throws(cx: &RawCx) -> Result<Local> {
        cx.scope(|s| {
            let e = s.run(&js("throw new RangeError('proto-boom')")).unwrap_err();
            Err(s.rethrow(e))
        })
    }

    fn realm_proto_bad(_cx: &RawCx) -> Result<Local> {
        Ok(Local::from(123))
    }

    fn realm_proto_cycle(cx: &RawCx) -> Result<Local> {
        cx.scope(|s| {
            let g = s.global_object();
            Ok(s.unrooted(g))
        })
    }

    let mut vm = Vm::new();
    vm.with_handles(|s| {
        let ok_cls = s.register_class(HostClassSpec {
            name: "FromRealmGlobal",
            slots: 0,
            proto: ProtoPolicy::FromRealm(realm_proto_obj),
            finalize: None,
            traps: HostTraps::default(),
            trap_order: TrapOrder::TrapsFirst,
        });
        let r1 = s.create_realm_with_host_global(&ok_cls, Rc::new(())).unwrap();
        s.with_realm(r1, |s| {
            let v = s.run(&js("[globalThis.fromRealmProto, fromRealmProto].join(',')")).unwrap();
            assert_eq!(s.display(v), "777,777");
        });

        let null_cls = s.register_class(HostClassSpec {
            name: "FromRealmNullGlobal",
            slots: 0,
            proto: ProtoPolicy::FromRealm(realm_proto_null),
            finalize: None,
            traps: HostTraps::default(),
            trap_order: TrapOrder::TrapsFirst,
        });
        let r2 = s.create_realm_with_host_global(&null_cls, Rc::new(())).unwrap();
        s.with_realm(r2, |s| {
            let v = s.run(&js("Object.getPrototypeOf(globalThis) === null")).unwrap();
            assert_eq!(s.display(v), "true");
        });

        let throw_cls = s.register_class(HostClassSpec {
            name: "FromRealmThrowGlobal",
            slots: 0,
            proto: ProtoPolicy::FromRealm(realm_proto_throws),
            finalize: None,
            traps: HostTraps::default(),
            trap_order: TrapOrder::TrapsFirst,
        });
        let err = s.create_realm_with_host_global(&throw_cls, Rc::new(())).unwrap_err();
        assert!(err.message().contains("proto-boom"), "got: {}", err.message());
        let thrown_err = err.thrown().expect("thrown JS RangeError object must be preserved");
        let k_te = s.intern("_thrownErr");
        let g = s.global_object();
        s.set(g, k_te, thrown_err).unwrap();
        let is_re = s.run(&js("_thrownErr.name === 'RangeError' && _thrownErr.message === 'proto-boom'")).unwrap();
        assert_eq!(s.display(is_re), "true");

        let bad_cls = s.register_class(HostClassSpec {
            name: "FromRealmBadGlobal",
            slots: 0,
            proto: ProtoPolicy::FromRealm(realm_proto_bad),
            finalize: None,
            traps: HostTraps::default(),
            trap_order: TrapOrder::TrapsFirst,
        });
        let err = s.create_realm_with_host_global(&bad_cls, Rc::new(())).unwrap_err();
        assert!(err.message().contains("must return an object or null"), "got: {}", err.message());

        let cyc_cls = s.register_class(HostClassSpec {
            name: "FromRealmCycleGlobal",
            slots: 0,
            proto: ProtoPolicy::FromRealm(realm_proto_cycle),
            finalize: None,
            traps: HostTraps::default(),
            trap_order: TrapOrder::TrapsFirst,
        });
        let err = s.create_realm_with_host_global(&cyc_cls, Rc::new(())).unwrap_err();
        assert!(err.message().contains("cyclic"), "got: {}", err.message());

        // Host realm remains healthy after failed realm creations.
        let ok = s.run(&js("1 + 2")).unwrap();
        assert_eq!(s.display(ok), "3");
    });
}

#[test]
fn u32_max_key_canonicalizes_to_string_and_rejects_duplicate_in_own_keys() {
    fn dup_u32_max_keys(cx: &RawCx, _target: Local) -> Result<Vec<PropertyKey>> {
        cx.scope(|s| {
            let a = s.intern("4294967295");
            Ok(vec![PropertyKey::Index(u32::MAX), PropertyKey::Name(a)])
        })
    }

    let mut vm = Vm::new();
    vm.with_handles(|s| {
        let dup_cls = s.register_class(HostClassSpec {
            name: "DupU32Max",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps { own_keys: Some(dup_u32_max_keys), ..HostTraps::default() },
            trap_order: TrapOrder::TrapsFirst,
        });
        let d = s.new_host_object(&dup_cls, Rc::new(())).unwrap();
        let g = s.global_object();
        let kd = s.intern("dupMax");
        s.set(g, kd, d).unwrap();
        let err = s.run(&js("Reflect.ownKeys(dupMax)")).unwrap_err();
        assert!(err.message().contains("duplicate"), "got: {}", err.message());

        // Defining via ScopedPropertyKey::Index(u32::MAX) must be visible
        // as ordinary string property "4294967295".
        let plain_cls = s.register_class(HostClassSpec {
            name: "PlainMaxKey",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps::default(),
            trap_order: TrapOrder::TrapsFirst,
        });
        let p = s.new_host_object(&plain_cls, Rc::new(())).unwrap();
        let v = s.root(Local::from(55));
        let desc = ScopedPropertyDescriptor::data(v, true, true, true);
        s.define_own_property_ordinary(p, ScopedPropertyKey::Index(u32::MAX), &desc).unwrap();
        let kp = s.intern("plainMax");
        s.set(g, kp, p).unwrap();
        let out = s
            .run(&js("[plainMax[4294967295], plainMax['4294967295'], Object.keys(plainMax).join(',')].join(':')"))
            .unwrap();
        assert_eq!(s.display(out), "55:55:4294967295");
    });
}

#[test]
fn prototype_first_store_ic_never_shared_across_define_trap_classes() {
    struct DefineGuard {
        define_calls: Cell<u32>,
    }

    fn trap_get(_cx: &RawCx, _target: Local, _key: PropertyKey, _recv: Local) -> Result<Local> {
        Ok(Local::UNDEFINED)
    }

    fn trap_define(cx: &RawCx, target: Local, key: PropertyKey, desc: &PropertyDescriptor) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let d = s.root_descriptor(*desc);
            let st = s.host_data::<DefineGuard>(t).unwrap();
            st.define_calls.set(st.define_calls.get() + 1);
            if s.key_string(k).as_deref() == Some("x") {
                return Ok(false);
            }
            s.define_own_property_ordinary(t, k, &d).map_err(|e| s.rethrow(e))
        })
    }

    let mut vm = Vm::new();
    let guard = Rc::new(DefineGuard { define_calls: Cell::new(0) });
    vm.with_handles(|s| {
        let cls_a = s.register_class(HostClassSpec {
            name: "ProtoFirstNoDefine",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps { get: Some(trap_get), ..HostTraps::default() },
            trap_order: TrapOrder::PrototypeFirst,
        });
        let cls_b = s.register_class(HostClassSpec {
            name: "ProtoFirstWithDefine",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps { define_own_property: Some(trap_define), ..HostTraps::default() },
            trap_order: TrapOrder::PrototypeFirst,
        });

        let a = s.new_host_object(&cls_a, Rc::new(())).unwrap();
        let b = s.new_host_object(&cls_b, Rc::clone(&guard)).unwrap();
        let kx = s.intern("x");
        let v1 = s.root(Local::from(1));
        let d1 = ScopedPropertyDescriptor::data(v1, true, true, true);
        s.define_own_property_ordinary(a, ScopedPropertyKey::Name(kx), &d1).unwrap();
        s.define_own_property_ordinary(b, ScopedPropertyKey::Name(kx), &d1).unwrap();

        let g = s.global_object();
        let ka = s.intern("a");
        let kb = s.intern("b");
        s.set(g, ka, a).unwrap();
        s.set(g, kb, b).unwrap();

        // Warm up the monomorphic store IC and JIT on `a`, then pass `b`
        // (same prototype, capacity, and ordinary property layout, but with
        // a `define_own_property` trap). The IC must NOT match `b`.
        let out = s
            .run(&js(r#"
                function write(o, v) {
                    o.x = v;
                }
                function writeStrict(o, v) {
                    "use strict";
                    o.x = v;
                }
                for (let i = 0; i < 1500; i++) {
                    write(a, i);
                    writeStrict(a, i);
                }
                write(b, 42);
                let strictThrew = false;
                try {
                    writeStrict(b, 99);
                } catch (e) {
                    strictThrew = e instanceof TypeError;
                }
                [a.x, b.x, strictThrew].join(",")
                "#))
            .unwrap();
        assert_eq!(s.display(out), "1499,1,true");
        assert_eq!(guard.define_calls.get(), 2);
    });
}

#[test]
fn failed_from_realm_global_retains_escaped_function_and_preserves_thrown_identity() {
    thread_local! {
        static ESCAPED: RefCell<Option<(Global, Global)>> = const { RefCell::new(None) };
        static SENTINEL: RefCell<Option<Global>> = const { RefCell::new(None) };
    }

    fn escape_then_throw(cx: &RawCx) -> Result<Local> {
        cx.scope(|s| {
            let f = s.run(&js("(() => globalThis)")).map_err(|e| s.rethrow(e))?;
            let g = s.global_object();
            let fg = s.persist(f);
            let gg = s.persist(g);
            ESCAPED.with(|slot| *slot.borrow_mut() = Some((fg, gg)));
            let sent = SENTINEL.with(|slot| slot.borrow().as_ref().map(|x| s.local(x))).unwrap();
            let ks = s.intern("_sent");
            s.set(g, ks, sent).map_err(|e| s.rethrow(e))?;
            let e = s.run(&js("throw _sent")).unwrap_err();
            Err(s.rethrow(e))
        })
    }

    fn throw_sentinel(cx: &RawCx) -> Result<Local> {
        cx.scope(|s| {
            let g = s.global_object();
            let sent = SENTINEL.with(|slot| slot.borrow().as_ref().map(|x| s.local(x))).unwrap();
            let ks = s.intern("_sentObj");
            s.set(g, ks, sent).map_err(|e| s.rethrow(e))?;
            let e = s.run(&js("throw _sentObj")).unwrap_err();
            Err(s.rethrow(e))
        })
    }

    let mut vm = Vm::new();
    vm.with_handles(|s| {
        let sentinel = s.run(&js("({ marker: 'exact-sentinel' })")).unwrap();
        let sentinel_g = s.persist(sentinel);
        SENTINEL.with(|slot| *slot.borrow_mut() = Some(sentinel_g));

        // 1. `new_host_object` with `ProtoPolicy::FromRealm` preserves exact thrown JS object identity.
        let obj_cls = s.register_class(HostClassSpec {
            name: "FromRealmObjThrow",
            slots: 0,
            proto: ProtoPolicy::FromRealm(throw_sentinel),
            finalize: None,
            traps: HostTraps::default(),
            trap_order: TrapOrder::TrapsFirst,
        });
        let err = s.new_host_object(&obj_cls, Rc::new(())).unwrap_err();
        let thrown = err.thrown().expect("new_host_object FromRealm error must preserve thrown JS object");
        let g = s.global_object();
        let k1 = s.intern("_s1");
        let k2 = s.intern("_t1");
        s.set(g, k1, sentinel).unwrap();
        s.set(g, k2, thrown).unwrap();
        let eq1 = s.run(&js("_s1 === _t1")).unwrap();
        assert_eq!(s.display(eq1), "true");

        // 2. `create_realm_with_host_global` preserves exact thrown JS object identity
        //    AND retains the initialized realm so functions persisted during the
        //    callback still execute in their original realm even after another
        //    realm is created.
        let global_cls = s.register_class(HostClassSpec {
            name: "FromRealmEscapeGlobal",
            slots: 0,
            proto: ProtoPolicy::FromRealm(escape_then_throw),
            finalize: None,
            traps: HostTraps::default(),
            trap_order: TrapOrder::TrapsFirst,
        });
        let err = s.create_realm_with_host_global(&global_cls, Rc::new(())).unwrap_err();
        let thrown =
            err.thrown().expect("create_realm_with_host_global FromRealm error must preserve thrown JS object");
        let k3 = s.intern("_t2");
        s.set(g, k3, thrown).unwrap();
        let eq2 = s.run(&js("_s1 === _t2")).unwrap();
        assert_eq!(s.display(eq2), "true");

        // Create another realm afterwards; it must get a fresh index rather than
        // reusing the failed realm's slot.
        let other = s.create_realm();
        let other_g = s.global_of(other);

        let (escaped_fn, escaped_global) = ESCAPED.with(|slot| slot.borrow_mut().take()).unwrap();
        let f_local = s.local(&escaped_fn);
        let g_local = s.local(&escaped_global);
        let undef = s.root(Local::UNDEFINED);
        let returned_g = s.call(f_local, undef, &[]).unwrap();

        let kr = s.intern("_retG");
        let ke = s.intern("_escG");
        let ko = s.intern("_othG");
        s.set(g, kr, returned_g).unwrap();
        s.set(g, ke, g_local).unwrap();
        s.set(g, ko, other_g).unwrap();
        let check = s.run(&js("[_retG === _escG, _retG !== _othG, _retG !== globalThis].join(',')")).unwrap();
        assert_eq!(s.display(check), "true,true,true");

        SENTINEL.with(|slot| *slot.borrow_mut() = None);
    });
}

#[test]
fn exotic_global_function_declaration_passes_closure_to_define_and_set_in_order() {
    struct FnDeclLog {
        events: RefCell<Vec<String>>,
        defined_val: RefCell<Option<Global>>,
        set_val: RefCell<Option<Global>>,
        non_config_defined: RefCell<Option<(bool, bool, bool)>>,
        non_config_val: RefCell<Option<Global>>,
        non_config_set_val: RefCell<Option<Global>>,
    }

    fn trap_define(cx: &RawCx, target: Local, key: PropertyKey, desc: &PropertyDescriptor) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let d = s.root_descriptor(*desc);
            let log = s.host_data::<FnDeclLog>(t).unwrap();
            let name = s.key_string(k).unwrap_or_default();
            if name == "foo" {
                let v = d.value.expect("foo define must include value");
                // Reject non-callable values: proves `define_own_property` saw the real closure!
                let g = s.global_object();
                let kt = s.intern("_chk");
                s.define_own_property_ordinary(
                    t,
                    ScopedPropertyKey::Name(kt),
                    &ScopedPropertyDescriptor::data(v, true, true, true),
                )
                .map_err(|e| s.rethrow(e))?;
                let _ = g;
                let ty = s.run(&js("typeof _chk")).map_err(|e| s.rethrow(e))?;
                if s.display(ty) != "function" {
                    return Ok(false);
                }
                log.events.borrow_mut().push("define:foo".into());
                *log.defined_val.borrow_mut() = Some(s.persist(v));
                return s.define_own_property_ordinary(t, k, &d).map_err(|e| s.rethrow(e));
            }
            if name == "ncFn" {
                let v = d.value.expect("ncFn define must include value");
                log.events.borrow_mut().push("define:ncFn".into());
                *log.non_config_defined.borrow_mut() =
                    Some((d.writable.is_some(), d.enumerable.is_some(), d.configurable.is_some()));
                *log.non_config_val.borrow_mut() = Some(s.persist(v));
                return s.define_own_property_ordinary(t, k, &d).map_err(|e| s.rethrow(e));
            }
            s.define_own_property_ordinary(t, k, &d).map_err(|e| s.rethrow(e))
        })
    }

    fn trap_set(cx: &RawCx, target: Local, key: PropertyKey, value: Local, _recv: Local) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let v = s.root(value);
            let log = s.host_data::<FnDeclLog>(t).unwrap();
            let name = s.key_string(k).unwrap_or_default();
            if name == "foo" {
                log.events.borrow_mut().push("set:foo".into());
                *log.set_val.borrow_mut() = Some(s.persist(v));
            } else if name == "ncFn" {
                log.events.borrow_mut().push("set:ncFn".into());
                *log.non_config_set_val.borrow_mut() = Some(s.persist(v));
            }
            let d = ScopedPropertyDescriptor { value: Some(v), ..ScopedPropertyDescriptor::default() };
            s.define_own_property_ordinary(t, k, &d).map_err(|e| s.rethrow(e))
        })
    }

    let mut vm = Vm::new();
    let log = Rc::new(FnDeclLog {
        events: RefCell::new(Vec::new()),
        defined_val: RefCell::new(None),
        set_val: RefCell::new(None),
        non_config_defined: RefCell::new(None),
        non_config_val: RefCell::new(None),
        non_config_set_val: RefCell::new(None),
    });
    vm.with_handles(|s| {
        let cls = s.register_class(HostClassSpec {
            name: "FnDeclExoticGlobal",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps { define_own_property: Some(trap_define), set: Some(trap_set), ..HostTraps::default() },
            trap_order: TrapOrder::TrapsFirst,
        });
        let realm = s.create_realm_with_host_global(&cls, Rc::clone(&log)).unwrap();
        s.with_realm(realm, |s| {
            // Pre-install a non-configurable, writable, enumerable data property `ncFn`.
            let g = s.global_object();
            let knc = s.intern("ncFn");
            let v0 = s.root(Local::from(0));
            let d0 = ScopedPropertyDescriptor::data(v0, true, true, false);
            s.define_own_property_ordinary(g, ScopedPropertyKey::Name(knc), &d0).unwrap();

            let out = s
                .run(&js(r#"
                    function foo() { return 123; }
                    function ncFn() { return 456; }
                    [foo(), ncFn()].join(",")
                    "#))
                .unwrap();
            assert_eq!(s.display(out), "123,456");

            assert_eq!(log.events.borrow().as_slice(), &["define:foo", "set:foo", "define:ncFn", "set:ncFn"]);
            // Existing non-configurable writable data property gets `{ value: V }` only.
            assert_eq!(*log.non_config_defined.borrow(), Some((false, false, false)));

            // Both `define_own_property` and `set` must have received the exact same function object.
            let df = s.local(log.defined_val.borrow().as_ref().unwrap());
            let sf = s.local(log.set_val.borrow().as_ref().unwrap());
            let dnc = s.local(log.non_config_val.borrow().as_ref().unwrap());
            let snc = s.local(log.non_config_set_val.borrow().as_ref().unwrap());
            let k1 = s.intern("_df");
            let k2 = s.intern("_sf");
            let k3 = s.intern("_dnc");
            let k4 = s.intern("_snc");
            s.define_own_property_ordinary(
                g,
                ScopedPropertyKey::Name(k1),
                &ScopedPropertyDescriptor::data(df, true, true, true),
            )
            .unwrap();
            s.define_own_property_ordinary(
                g,
                ScopedPropertyKey::Name(k2),
                &ScopedPropertyDescriptor::data(sf, true, true, true),
            )
            .unwrap();
            s.define_own_property_ordinary(
                g,
                ScopedPropertyKey::Name(k3),
                &ScopedPropertyDescriptor::data(dnc, true, true, true),
            )
            .unwrap();
            s.define_own_property_ordinary(
                g,
                ScopedPropertyKey::Name(k4),
                &ScopedPropertyDescriptor::data(snc, true, true, true),
            )
            .unwrap();
            let same = s.run(&js("[_df === _sf, _df === foo, _dnc === _snc, _dnc === ncFn].join(',')")).unwrap();
            assert_eq!(s.display(same), "true,true,true,true");
        });
    });
}

#[test]
fn bare_var_on_exotic_global_with_virtual_own_property_skips_get_and_set() {
    fn trap_get_own(cx: &RawCx, target: Local, key: PropertyKey) -> Result<Option<PropertyDescriptor>> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            if s.key_string(k).as_deref() == Some("existing") {
                return Ok(Some(PropertyDescriptor::data(Local::from(77), true, true, true)));
            }
            let ord = s.get_own_property_ordinary(t, k).map_err(|e| s.rethrow(e))?;
            Ok(ord.map(|d| s.unrooted_descriptor(d)))
        })
    }

    fn trap_get(cx: &RawCx, target: Local, key: PropertyKey, _recv: Local) -> Result<Local> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            if s.key_string(k).as_deref() == Some("existing") {
                let e = s.run(&js("throw new Error('unexpected get trap on bare var')")).unwrap_err();
                return Err(s.rethrow(e));
            }
            let ord = s.get_own_property_ordinary(t, k).map_err(|e| s.rethrow(e))?;
            Ok(ord.and_then(|d| d.value).map(|v| s.unrooted(v)).unwrap_or(Local::UNDEFINED))
        })
    }

    fn trap_set(cx: &RawCx, target: Local, key: PropertyKey, value: Local, _recv: Local) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let v = s.root(value);
            if s.key_string(k).as_deref() == Some("existing") {
                let e = s.run(&js("throw new Error('unexpected set trap on bare var')")).unwrap_err();
                return Err(s.rethrow(e));
            }
            let d = ScopedPropertyDescriptor::data(v, true, true, true);
            s.define_own_property_ordinary(t, k, &d).map_err(|e| s.rethrow(e))
        })
    }

    let mut vm = Vm::new();
    vm.with_handles(|s| {
        let cls = s.register_class(HostClassSpec {
            name: "VirtualVarGlobal",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps {
                get_own_property: Some(trap_get_own),
                get: Some(trap_get),
                set: Some(trap_set),
                ..HostTraps::default()
            },
            trap_order: TrapOrder::TrapsFirst,
        });
        let realm = s.create_realm_with_host_global(&cls, Rc::new(())).unwrap();
        s.with_realm(realm, |s| {
            let r = s.run(&js("var existing; 'ok'")).unwrap();
            assert_eq!(s.display(r), "ok");
        });
    });
}

#[test]
fn callable_host_class_surface_typeof_jit_and_builtins() {
    struct Adder {
        bias: i32,
        calls: Cell<u32>,
    }

    fn trap_call(cx: &RawCx, call: &cloison::cx::HostCall<'_>) -> Result<Local> {
        cx.scope(|s| {
            let callee = s.root(call.callee());
            let this = s.root(call.this());
            let a0 = s.root(call.arg(0));
            let a1 = s.root(call.arg(1));
            let st = s.host_data::<Adder>(callee).unwrap();
            st.calls.set(st.calls.get() + 1);
            let n0 = if s.display(a0) == "undefined" { 0.0 } else { s.to_number(a0).unwrap_or(0.0) };
            let n1 = if s.display(a1) == "undefined" { 0.0 } else { s.to_number(a1).unwrap_or(0.0) };
            let k_base = s.intern("base");
            let base = if s.display(this) == "undefined" || s.display(this) == "null" {
                0.0
            } else {
                let bv = s.get(this, k_base).map_err(|e| s.rethrow(e))?;
                if s.display(bv) == "undefined" { 0.0 } else { s.to_number(bv).unwrap_or(0.0) }
            };
            let sum = st.bias as f64 + base + n0 + n1;
            let out = s.run(&js(&format!("{sum}"))).map_err(|e| s.rethrow(e))?;
            Ok(s.unrooted(out))
        })
    }

    fn trap_replace_call(cx: &RawCx, call: &cloison::cx::HostCall<'_>) -> Result<Local> {
        cx.scope(|s| {
            let m = s.root(call.arg(0));
            let up = s.display(m).to_uppercase();
            let out = s.string(&up).map_err(|e| s.rethrow(e))?;
            Ok(s.unrooted(out))
        })
    }

    fn trap_prim_call(_cx: &RawCx, _call: &cloison::cx::HostCall<'_>) -> Result<Local> {
        Ok(Local::from(88))
    }

    fn trap_is_array(_cx: &RawCx, _target: Local) -> Result<bool> {
        Ok(true)
    }

    fn trap_exotic_get(cx: &RawCx, _t: Local, k: PropertyKey, _r: Local) -> Result<Local> {
        cx.scope(|s| {
            let k = s.root_key(k);
            if s.key_string(k).as_deref() == Some("magic") {
                return Ok(Local::from(777));
            }
            Ok(Local::UNDEFINED)
        })
    }

    let mut vm = Vm::new();
    let adder = Rc::new(Adder { bias: 10, calls: Cell::new(0) });
    vm.with_handles(|s| {
        let cls = s.register_class(HostClassSpec {
            name: "CallableAdder",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps { call: Some(trap_call), ..HostTraps::default() },
            trap_order: TrapOrder::TrapsFirst,
        });
        let f = s.new_host_object(&cls, Rc::clone(&adder)).unwrap();
        let kname = s.intern("name");
        let klen = s.intern("length");
        let vname = s.string("myAdder").unwrap();
        let vlen = s.root(Local::from(2));
        let dname = ScopedPropertyDescriptor::data(vname, false, false, true);
        let dlen = ScopedPropertyDescriptor::data(vlen, false, false, true);
        s.define_own_property_ordinary(f, ScopedPropertyKey::Name(kname), &dname).unwrap();
        s.define_own_property_ordinary(f, ScopedPropertyKey::Name(klen), &dlen).unwrap();

        let rep_cls = s.register_class(HostClassSpec {
            name: "CallableReplacer",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps { call: Some(trap_replace_call), ..HostTraps::default() },
            trap_order: TrapOrder::TrapsFirst,
        });
        let rep = s.new_host_object(&rep_cls, Rc::new(())).unwrap();

        let prim_cls = s.register_class(HostClassSpec {
            name: "CallablePrim",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps { call: Some(trap_prim_call), ..HostTraps::default() },
            trap_order: TrapOrder::TrapsFirst,
        });
        let prim_fn = s.new_host_object(&prim_cls, Rc::new(())).unwrap();

        let arr_fn_cls = s.register_class(HostClassSpec {
            name: "CallableArray",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps { call: Some(trap_prim_call), is_array: Some(trap_is_array), ..HostTraps::default() },
            trap_order: TrapOrder::TrapsFirst,
        });
        let arr_fn = s.new_host_object(&arr_fn_cls, Rc::new(())).unwrap();

        let g = s.global_object();
        let kf = s.intern("f");
        let kr = s.intern("rep");
        let kp = s.intern("primFn");
        let ka = s.intern("arrFn");
        s.set(g, kf, f).unwrap();
        s.set(g, kr, rep).unwrap();
        s.set(g, kp, prim_fn).unwrap();
        s.set(g, ka, arr_fn).unwrap();

        // 1. typeof (interpreted + JIT loop), Object.prototype.toString, Function.prototype.toString.
        let r = s
            .run(&js(r#"
                function checkType(x) { return typeof x; }
                let ok = true;
                for (let i = 0; i < 1500; i++) {
                    if (checkType(f) !== "function") ok = false;
                }
                [
                    ok,
                    typeof f,
                    Object.prototype.toString.call(f),
                    Object.prototype.toString.call(arrFn),
                    Function.prototype.toString.call(f),
                ].join("|")
                "#))
            .unwrap();
        assert_eq!(s.display(r), "true|function|[object Function]|[object Array]|function () { [native code] }");

        // 2. Direct, method, spread, call, apply, bind, Reflect.apply, non-constructor check.
        let r = s
            .run(&js(r#"
                const holder = { base: 100, m: f };
                const bound = Function.prototype.bind.call(f, { base: 200 }, 5);
                let newThrew = false;
                try { new f(1); } catch (e) { newThrew = e instanceof TypeError; }
                let reflCtorThrew = false;
                try { Reflect.construct(f, [1]); } catch (e) { reflCtorThrew = e instanceof TypeError; }
                [
                    f(1, 2),
                    holder.m(3, 4),
                    f(...[5, 6]),
                    Function.prototype.call.call(f, { base: 50 }, 2, 3),
                    Function.prototype.apply.call(f, { base: 60 }, [4, 5]),
                    bound(7),
                    bound.name,
                    bound.length,
                    Reflect.apply(f, { base: 70 }, [8, 9]),
                    newThrew,
                    reflCtorThrew,
                ].join("|")
                "#))
            .unwrap();
        assert_eq!(s.display(r), "13|117|21|65|79|222|bound myAdder|1|97|true|true");

        // 3. Built-in consumers: map, replace, JSON.stringify, getter, valueOf, Symbol.toPrimitive.
        let r = s
            .run(&js(r#"
                const mapped = [1, 2].map(f); // f(1, 0) = 11, f(2, 1) = 13
                const replaced = "ab".replace(/./g, rep);
                const json = JSON.stringify({ keep: 1, skip: f });
                const gObj = {};
                Object.defineProperty(gObj, "g", { get: primFn });
                const vObj = { valueOf: primFn };
                const tpObj = { [Symbol.toPrimitive]: primFn };
                [mapped.join(","), replaced, json, gObj.g, +vObj, +tpObj].join("|")
                "#))
            .unwrap();
        assert_eq!(s.display(r), "11,13|AB|{\"keep\":1}|88|88|88");

        // 4. HandleScope::call from Rust directly invokes the callable host object.
        let undef = s.root(Local::UNDEFINED);
        let a = s.root(Local::from(4));
        let b = s.root(Local::from(5));
        let rust_res = s.call(f, undef, &[a, b]).unwrap();
        assert_eq!(s.display(rust_res), "19");

        // 5. Cache invariant: no global proxy flags tripped before creating any JS Proxy.
        assert!(!s.proxies_active());
        assert!(!s.proxy_protos_active());

        // 6. Late setPrototypeOf on callable-only host object that already has a child
        //    must still propagate SHAPE_EXOTIC_PROTO to the child.
        let ex_cls = s.register_class(HostClassSpec {
            name: "LateExoticProto",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps { get: Some(trap_exotic_get), ..HostTraps::default() },
            trap_order: TrapOrder::TrapsFirst,
        });
        let ex_proto = s.new_host_object(&ex_cls, Rc::new(())).unwrap();
        let kep = s.intern("exProto");
        s.set(g, kep, ex_proto).unwrap();
        let r = s
            .run(&js(r#"
                const child = Object.create(f);
                const before = child.magic;
                Object.setPrototypeOf(f, exProto);
                const after = child.magic;
                [String(before), after, typeof f].join("|")
                "#))
            .unwrap();
        assert_eq!(s.display(r), "undefined|777|function");

        // 7. Wrapping in a JS Proxy preserves callability and non-constructibility.
        let r = s
            .run(&js(r#"
                const p = new Proxy(f, {});
                let pNewThrew = false;
                try { new p(1); } catch (e) { pNewThrew = e instanceof TypeError; }
                [typeof p, p(2, 3), pNewThrew].join("|")
                "#))
            .unwrap();
        assert_eq!(s.display(r), "function|15|true");
    });
}

#[test]
fn constructible_host_class_new_reflect_subclass_and_construct_only() {
    fn trap_call(cx: &RawCx, call: &cloison::cx::HostCall<'_>) -> Result<Local> {
        cx.scope(|s| {
            assert!(!call.is_construct());
            let a0 = s.root(call.arg(0));
            let n = s.to_number(a0).unwrap_or(0.0);
            let out = s.string(&format!("called:{n}")).map_err(|e| s.rethrow(e))?;
            Ok(s.unrooted(out))
        })
    }

    fn trap_construct(cx: &RawCx, call: &cloison::cx::HostCall<'_>) -> Result<Local> {
        cx.scope(|s| {
            assert!(call.is_construct());
            let this_v = s.root(call.this());
            assert_eq!(s.display(this_v), "undefined");
            let callee = s.root(call.callee());
            let nt = s.root(call.new_target());
            let a0 = s.root(call.arg(0));
            let a1 = s.root(call.arg(1));
            let kp = s.intern("prototype");
            let proto = s.get(nt, kp).map_err(|e| s.rethrow(e))?;
            let inst = if s.display(proto) == "undefined" || s.display(proto) == "null" {
                let op = s.run(&js("Object.prototype")).map_err(|e| s.rethrow(e))?;
                s.object(op)
            } else {
                s.object(proto)
            };
            let kx = s.intern("x");
            let ky = s.intern("y");
            let ksame = s.intern("sameTarget");
            let g = s.global_object();
            let k1 = s.intern("_nt");
            let k2 = s.intern("_cal");
            s.set(g, k1, nt).map_err(|e| s.rethrow(e))?;
            s.set(g, k2, callee).map_err(|e| s.rethrow(e))?;
            let same = s.run(&js("_nt === _cal")).map_err(|e| s.rethrow(e))?;
            s.set(inst, kx, a0).map_err(|e| s.rethrow(e))?;
            s.set(inst, ky, a1).map_err(|e| s.rethrow(e))?;
            s.set(inst, ksame, same).map_err(|e| s.rethrow(e))?;
            Ok(s.unrooted(inst))
        })
    }

    fn trap_bad_construct(_cx: &RawCx, _call: &cloison::cx::HostCall<'_>) -> Result<Local> {
        Ok(Local::from(42))
    }

    let mut vm = Vm::new();
    vm.with_handles(|s| {
        let both_cls = s.register_class(HostClassSpec {
            name: "HostCtorBoth",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps { call: Some(trap_call), construct: Some(trap_construct), ..HostTraps::default() },
            trap_order: TrapOrder::TrapsFirst,
        });
        let ctor = s.new_host_object(&both_cls, Rc::new(())).unwrap();
        let proto_obj = s.run(&js("({ tag: 'host-proto' })")).unwrap();
        let kp = s.intern("prototype");
        s.set(ctor, kp, proto_obj).unwrap();

        let only_cls = s.register_class(HostClassSpec {
            name: "HostCtorOnly",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps { construct: Some(trap_construct), ..HostTraps::default() },
            trap_order: TrapOrder::TrapsFirst,
        });
        let only_ctor = s.new_host_object(&only_cls, Rc::new(())).unwrap();
        let only_proto = s.run(&js("({ tag: 'only-proto' })")).unwrap();
        s.set(only_ctor, kp, only_proto).unwrap();

        let bad_cls = s.register_class(HostClassSpec {
            name: "HostCtorBad",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps { construct: Some(trap_bad_construct), ..HostTraps::default() },
            trap_order: TrapOrder::TrapsFirst,
        });
        let bad_ctor = s.new_host_object(&bad_cls, Rc::new(())).unwrap();

        let g = s.global_object();
        let kc = s.intern("HostCtor");
        let ko = s.intern("OnlyCtor");
        let kb = s.intern("BadCtor");
        s.set(g, kc, ctor).unwrap();
        s.set(g, ko, only_ctor).unwrap();
        s.set(g, kb, bad_ctor).unwrap();

        let r = s
            .run(&js(
                r#"
                const callRes = HostCtor(7);
                const inst = new HostCtor(10, 20);
                function CustomTarget() {}
                CustomTarget.prototype = { tag: "custom-proto" };
                const reflInst = Reflect.construct(HostCtor, [3, 4], CustomTarget);
                class Sub extends HostCtor {
                    constructor(a) { super(a * 2, 99); }
                }
                const subInst = new Sub(6);
                const BoundCtor = Function.prototype.bind.call(HostCtor, null, 5);
                const boundInst = new BoundCtor(8);
                const Proxied = new Proxy(HostCtor, {});
                const proxInst = new Proxied(1, 2);

                let onlyCallThrew = false;
                try { OnlyCtor(1); } catch (e) { onlyCallThrew = e instanceof TypeError; }
                const onlyInst = new OnlyCtor(11, 22);

                let badNewThrew = false;
                try { new BadCtor(); } catch (e) { badNewThrew = e instanceof TypeError; }

                [
                    callRes,
                    inst.x + ":" + inst.y + ":" + inst.sameTarget + ":" + inst.tag + ":" + (inst instanceof HostCtor),
                    reflInst.x + ":" + reflInst.sameTarget + ":" + reflInst.tag + ":" + (reflInst instanceof CustomTarget),
                    subInst.x + ":" + subInst.y + ":" + subInst.sameTarget + ":" + (subInst instanceof Sub) + ":" + (subInst instanceof HostCtor),
                    boundInst.x + ":" + boundInst.y + ":" + boundInst.tag,
                    proxInst.x + ":" + proxInst.y + ":" + proxInst.tag,
                    typeof OnlyCtor + ":" + onlyCallThrew + ":" + onlyInst.x + ":" + onlyInst.tag,
                    badNewThrew,
                ].join("|")
                "#,
            ))
            .unwrap();
        assert_eq!(
            s.display(r),
            "called:7|10:20:true:host-proto:true|3:false:custom-proto:true|12:99:false:true:true|5:8:host-proto|1:2:host-proto|function:true:11:only-proto|true"
        );

        // HandleScope::construct from Rust directly invokes construct trap.
        let a = s.root(Local::from(33));
        let b = s.root(Local::from(44));
        let rust_inst = s.construct(only_ctor, &[a, b]).unwrap();
        let kx = s.intern("x");
        let ky = s.intern("y");
        let vx = s.get(rust_inst, kx).unwrap();
        let vy = s.get(rust_inst, ky).unwrap();
        assert_eq!(format!("{}:{}", s.display(vx), s.display(vy)), "33:44");
    });
}

#[test]
fn callable_exotic_host_object_survives_gc_inside_call_and_construct() {
    fn trap_get_own(cx: &RawCx, target: Local, key: PropertyKey) -> Result<Option<PropertyDescriptor>> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            if s.key_string(k).as_deref() == Some("tag") {
                let v = s.host_slot(t, 0);
                return Ok(Some(PropertyDescriptor::data(s.unrooted(v), false, true, true)));
            }
            Ok(None)
        })
    }

    fn trap_call(cx: &RawCx, call: &cloison::cx::HostCall<'_>) -> Result<Local> {
        cx.scope(|s| {
            let callee = s.root(call.callee());
            let arg = s.root(call.arg(0));
            for i in 0..32 {
                let _ = s.string(&format!("call-churn-{i}"));
            }
            s.collect_garbage();
            let slot_val = s.host_slot(callee, 0);
            let out = s.string(&format!("{}:{}", s.display(slot_val), s.display(arg))).map_err(|e| s.rethrow(e))?;
            Ok(s.unrooted(out))
        })
    }

    fn trap_construct(cx: &RawCx, call: &cloison::cx::HostCall<'_>) -> Result<Local> {
        cx.scope(|s| {
            let callee = s.root(call.callee());
            let nt = s.root(call.new_target());
            let arg = s.root(call.arg(0));
            for i in 0..32 {
                let _ = s.string(&format!("ctor-churn-{i}"));
            }
            s.collect_garbage();
            let slot_val = s.host_slot(callee, 0);
            let kp = s.intern("prototype");
            let p = s.get(nt, kp).map_err(|e| s.rethrow(e))?;
            let obj = if s.display(p) != "undefined" && s.display(p) != "null" {
                s.object(p)
            } else {
                let op = s.run(&js("Object.prototype")).map_err(|e| s.rethrow(e))?;
                s.object(op)
            };
            let k = s.intern("val");
            let v = s.string(&format!("{}:{}", s.display(slot_val), s.display(arg))).map_err(|e| s.rethrow(e))?;
            s.set(obj, k, v).map_err(|e| s.rethrow(e))?;
            Ok(s.unrooted(obj))
        })
    }

    let mut vm = Vm::new();
    vm.with_handles(|s| {
        let cls = s.register_class(HostClassSpec {
            name: "CallableExoticGC",
            slots: 1,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps {
                get_own_property: Some(trap_get_own),
                call: Some(trap_call),
                construct: Some(trap_construct),
                ..HostTraps::default()
            },
            trap_order: TrapOrder::TrapsFirst,
        });
        let f = s.new_host_object(&cls, Rc::new(())).unwrap();
        let tag = s.string("alive").unwrap();
        s.set_host_slot(f, 0, tag);

        let g = s.global_object();
        let kf = s.intern("gcFn");
        s.set(g, kf, f).unwrap();

        let r = s
            .run(&js(r#"
                const c = gcFn("one");
                const i = new gcFn("two");
                [gcFn.tag, c, i.val].join("|")
                "#))
            .unwrap();
        assert_eq!(s.display(r), "alive|alive:one|alive:two");
    });
}

#[test]
fn exotic_global_decl_order_dedup_and_var_initialization() {
    struct DeclLog {
        events: RefCell<Vec<String>>,
        prevent_on_foo2: Cell<bool>,
        extensible: Cell<bool>,
    }

    fn trap_is_extensible(cx: &RawCx, target: Local) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            Ok(s.host_data::<DeclLog>(t).unwrap().extensible.get())
        })
    }

    fn trap_define(cx: &RawCx, target: Local, key: PropertyKey, desc: &PropertyDescriptor) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let d = s.root_descriptor(*desc);
            let log = s.host_data::<DeclLog>(t).unwrap();
            let name = s.key_string(k).unwrap_or_default();
            if matches!(name.as_str(), "foo" | "bar" | "foo2" | "bar2" | "a" | "b" | "fresh") {
                let val_tag = match d.value {
                    Some(v) if s.display(v) == "undefined" => ":undefined",
                    Some(_) => ":val",
                    None => ":none",
                };
                log.events.borrow_mut().push(format!("define:{name}{val_tag}"));
                let ok = s.define_own_property_ordinary(t, k, &d).map_err(|e| s.rethrow(e))?;
                if name == "foo2" && log.prevent_on_foo2.get() {
                    log.extensible.set(false);
                }
                return Ok(ok);
            }
            s.define_own_property_ordinary(t, k, &d).map_err(|e| s.rethrow(e))
        })
    }

    fn trap_set(cx: &RawCx, target: Local, key: PropertyKey, value: Local, _recv: Local) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let v = s.root(value);
            let log = s.host_data::<DeclLog>(t).unwrap();
            let name = s.key_string(k).unwrap_or_default();
            if matches!(name.as_str(), "foo" | "bar" | "foo2" | "bar2" | "a" | "b" | "fresh") {
                let val_tag = if s.display(v) == "undefined" { ":undefined" } else { ":val" };
                log.events.borrow_mut().push(format!("set:{name}{val_tag}"));
            }
            let d = ScopedPropertyDescriptor { value: Some(v), ..ScopedPropertyDescriptor::default() };
            s.define_own_property_ordinary(t, k, &d).map_err(|e| s.rethrow(e))
        })
    }

    let mut vm = Vm::new();
    let log = Rc::new(DeclLog {
        events: RefCell::new(Vec::new()),
        prevent_on_foo2: Cell::new(false),
        extensible: Cell::new(true),
    });
    vm.with_handles(|s| {
        let cls = s.register_class(HostClassSpec {
            name: "DeclOrderGlobal",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps {
                define_own_property: Some(trap_define),
                set: Some(trap_set),
                is_extensible: Some(trap_is_extensible),
                ..HostTraps::default()
            },
            trap_order: TrapOrder::TrapsFirst,
        });
        let realm = s.create_realm_with_host_global(&cls, Rc::clone(&log)).unwrap();
        s.with_realm(realm, |s| {
            // 1. Functions are created (define + set) BEFORE vars (define + set),
            //    even when `var bar;` appears textually before `function foo() {}`.
            let r = s.run(&js("var bar; function foo() { return 1; } foo()")).unwrap();
            assert_eq!(s.display(r), "1");
            assert_eq!(
                log.events.borrow().as_slice(),
                &["define:foo:val", "set:foo:val", "define:bar:undefined", "set:bar:undefined"]
            );

            // 2. Duplicate function declarations only invoke traps once for the
            //    last declaration, preserving relative order of surviving ones (`b`, then `a`).
            log.events.borrow_mut().clear();
            let r = s
                .run(&js(r#"
                    function a() { return 1; }
                    function b() { return 2; }
                    function a() { return 3; }
                    a() * 10 + b()
                    "#))
                .unwrap();
            assert_eq!(s.display(r), "32");
            assert_eq!(log.events.borrow().as_slice(), &["define:b:val", "set:b:val", "define:a:val", "set:a:val"]);

            // 3. `var fresh;` defines + initializes once; a second `var fresh;`
            //    invokes neither `define_own_property` nor `set`.
            log.events.borrow_mut().clear();
            s.run(&js("var fresh;")).unwrap();
            assert_eq!(log.events.borrow().as_slice(), &["define:fresh:undefined", "set:fresh:undefined"]);
            log.events.borrow_mut().clear();
            s.run(&js("var fresh;")).unwrap();
            assert!(
                log.events.borrow().is_empty(),
                "expected no traps on redeclared var, got: {:?}",
                log.events.borrow()
            );

            // 4. If a function binding trap makes the global non-extensible,
            //    subsequent `var` binding creation skips defining/initializing.
            log.events.borrow_mut().clear();
            log.prevent_on_foo2.set(true);
            let r =
                s.run(&js("function foo2() { return 9; } var bar2; [foo2(), 'bar2' in globalThis].join(',')")).unwrap();
            assert_eq!(s.display(r), "9,false");
            assert_eq!(log.events.borrow().as_slice(), &["define:foo2:val", "set:foo2:val"]);
        });
    });
}

#[test]
fn exotic_global_validation_order_direct_eval_and_var_mop_sequence() {
    struct MopLog {
        events: RefCell<Vec<String>>,
        extensible: Cell<bool>,
    }

    fn tracked(name: &str) -> bool {
        matches!(name, "x" | "a" | "b" | "fresh" | "locked")
    }

    fn trap_get_own(cx: &RawCx, target: Local, key: PropertyKey) -> Result<Option<PropertyDescriptor>> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let log = s.host_data::<MopLog>(t).unwrap();
            let name = s.key_string(k).unwrap_or_default();
            if tracked(&name) {
                log.events.borrow_mut().push(format!("get_own:{name}"));
            }
            let ord = s.get_own_property_ordinary(t, k).map_err(|e| s.rethrow(e))?;
            Ok(ord.map(|d| s.unrooted_descriptor(d)))
        })
    }

    fn trap_is_extensible(cx: &RawCx, target: Local) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let log = s.host_data::<MopLog>(t).unwrap();
            log.events.borrow_mut().push("is_ext".into());
            Ok(log.extensible.get())
        })
    }

    fn trap_define(cx: &RawCx, target: Local, key: PropertyKey, desc: &PropertyDescriptor) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let d = s.root_descriptor(*desc);
            let log = s.host_data::<MopLog>(t).unwrap();
            let name = s.key_string(k).unwrap_or_default();
            if tracked(&name) {
                log.events.borrow_mut().push(format!("define:{name}"));
            }
            s.define_own_property_ordinary(t, k, &d).map_err(|e| s.rethrow(e))
        })
    }

    fn trap_has(cx: &RawCx, target: Local, key: PropertyKey) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let log = s.host_data::<MopLog>(t).unwrap();
            let name = s.key_string(k).unwrap_or_default();
            if tracked(&name) {
                log.events.borrow_mut().push(format!("has:{name}"));
            }
            let ord = s.get_own_property_ordinary(t, k).map_err(|e| s.rethrow(e))?;
            Ok(ord.is_some())
        })
    }

    fn trap_set(cx: &RawCx, target: Local, key: PropertyKey, value: Local, _recv: Local) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let v = s.root(value);
            let log = s.host_data::<MopLog>(t).unwrap();
            let name = s.key_string(k).unwrap_or_default();
            if tracked(&name) {
                log.events.borrow_mut().push(format!("set:{name}"));
            }
            let d = ScopedPropertyDescriptor { value: Some(v), ..ScopedPropertyDescriptor::default() };
            s.define_own_property_ordinary(t, k, &d).map_err(|e| s.rethrow(e))
        })
    }

    let mut vm = Vm::new();
    let log = Rc::new(MopLog { events: RefCell::new(Vec::new()), extensible: Cell::new(true) });
    vm.with_handles(|s| {
        let cls = s.register_class(HostClassSpec {
            name: "FullMopDeclGlobal",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps {
                get_own_property: Some(trap_get_own),
                is_extensible: Some(trap_is_extensible),
                define_own_property: Some(trap_define),
                has: Some(trap_has),
                set: Some(trap_set),
                ..HostTraps::default()
            },
            trap_order: TrapOrder::TrapsFirst,
        });
        let realm = s.create_realm_with_host_global(&cls, Rc::clone(&log)).unwrap();
        s.with_realm(realm, |s| {
            // 1. Validation order: reverse functions (`b`, then `a`), then vars (`x`).
            log.events.borrow_mut().clear();
            s.run(&js("var x; function a() {} function b() {}")).unwrap();
            let evs = log.events.borrow();
            // First 6 events are the validation pass (`get_own` + `is_ext` for b, a, x).
            assert_eq!(
                &evs[..6],
                &["get_own:b", "is_ext", "get_own:a", "is_ext", "get_own:x", "is_ext"],
                "validation order mismatch: {evs:?}"
            );
            drop(evs);

            // 2. Full CreateGlobalVarBinding MOP sequence on fresh vs existing var:
            //    fresh: validate (get_own, is_ext), create (get_own, is_ext, define, has, set).
            //    existing: validate (get_own), create (get_own, is_ext) -- unconditional is_ext!
            log.events.borrow_mut().clear();
            s.run(&js("var fresh;")).unwrap();
            assert_eq!(
                log.events.borrow().as_slice(),
                &["get_own:fresh", "is_ext", "get_own:fresh", "is_ext", "define:fresh", "has:fresh", "set:fresh"]
            );

            log.events.borrow_mut().clear();
            s.run(&js("var fresh;")).unwrap();
            assert_eq!(log.events.borrow().as_slice(), &["get_own:fresh", "get_own:fresh", "is_ext"]);

            // 3. Non-extensible exotic global: script, indirect eval, AND direct eval
            //    (including genuine 3rd-execution eval_cache hits after flipping
            //    extensibility between cache insertion and reuse) must throw TypeError.
            let g = s.global_object();
            let klock = s.intern("locked");
            let v0 = s.root(Local::from(0));
            let dlock = ScopedPropertyDescriptor::data(v0, false, false, false);
            s.define_own_property_ordinary(g, ScopedPropertyKey::Name(klock), &dlock).unwrap();

            // Warm direct eval twice while extensible (1st records in eval_seen,
            // 2nd inserts into eval_cache), deleting the configurable binding each
            // time so the 3rd execution hits eval_cache after flipping non-extensible.
            s.run(&js(r#"
                for (let i = 0; i < 2; i++) {
                    eval("var cachedVar; 42");
                    delete cachedVar;
                    eval("function cachedFn() {}");
                    delete cachedFn;
                }
            "#))
                .unwrap();

            log.extensible.set(false);
            let script_err = s.run(&js("var notAllowed; 42")).unwrap_err();
            assert!(script_err.message().contains("Cannot declare global variable"), "got: {}", script_err.message());

            let out = s
                .run(&js(r#"
                    let indirectVar = false;
                    try { (0, eval)("var notAllowed; 42"); } catch (e) { indirectVar = e instanceof TypeError; }
                    let cachedVarHit = false;
                    try { eval("var cachedVar; 42"); } catch (e) { cachedVarHit = e instanceof TypeError; }
                    let cachedFnHit = false;
                    try { eval("function cachedFn() {}"); } catch (e) { cachedFnHit = e instanceof TypeError; }
                    let lockedHits = 0;
                    for (let i = 0; i < 3; i++) {
                        try { eval("function locked() {}"); } catch (e) { if (e instanceof TypeError) lockedHits++; }
                    }
                    [indirectVar, cachedVarHit, cachedFnHit, lockedHits].join(",")
                    "#))
                .unwrap();
            assert_eq!(s.display(out), "true,true,true,3");
        });
    });
}

#[test]
fn exotic_global_bare_delete_semantics() {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::rc::Rc;

    struct VirtualGlobal {
        props: RefCell<HashMap<String, (i32, bool)>>,
        events: RefCell<Vec<String>>,
    }

    fn trap_has(cx: &RawCx, target: Local, key: PropertyKey) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let st = s.host_data::<VirtualGlobal>(t).unwrap();
            let name = s.key_string(k).unwrap_or_default();
            if matches!(name.as_str(), "nonexistent" | "throwingHas" | "phantomHas" | "virtVar" | "lex") {
                st.events.borrow_mut().push(format!("has:{name}"));
            }
            if name == "throwingHas" {
                return Err(Error::range_error("has-boom"));
            }
            if name == "phantomHas" {
                return Ok(true);
            }
            if st.props.borrow().contains_key(&name) {
                return Ok(true);
            }
            let ord = s.get_own_property_ordinary(t, k).map_err(|e| s.rethrow(e))?;
            Ok(ord.is_some())
        })
    }

    fn trap_get_own(cx: &RawCx, target: Local, key: PropertyKey) -> Result<Option<PropertyDescriptor>> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let st = s.host_data::<VirtualGlobal>(t).unwrap();
            let name = s.key_string(k).unwrap_or_default();
            if matches!(name.as_str(), "nonexistent" | "throwingHas" | "phantomHas" | "virtVar" | "lex") {
                st.events.borrow_mut().push(format!("get_own:{name}"));
            }
            if let Some(&(val, configurable)) = st.props.borrow().get(&name) {
                let v = s.root(Local::from(val));
                let d = ScopedPropertyDescriptor::data(v, true, true, configurable);
                return Ok(Some(s.unrooted_descriptor(d)));
            }
            let ord = s.get_own_property_ordinary(t, k).map_err(|e| s.rethrow(e))?;
            Ok(ord.map(|d| s.unrooted_descriptor(d)))
        })
    }

    fn trap_define(cx: &RawCx, target: Local, key: PropertyKey, desc: &PropertyDescriptor) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let d = s.root_descriptor(*desc);
            let st = s.host_data::<VirtualGlobal>(t).unwrap();
            let name = s.key_string(k).unwrap_or_default();
            if name == "virtVar" {
                // Store virtually as configurable (no physical shape slot).
                let val = d.value.and_then(|v| s.unrooted(v).value().as_number()).unwrap_or(0.0) as i32;
                st.props.borrow_mut().insert(name, (val, true));
                return Ok(true);
            }
            s.define_own_property_ordinary(t, k, &d).map_err(|e| s.rethrow(e))
        })
    }

    fn trap_set(cx: &RawCx, target: Local, key: PropertyKey, value: Local, _recv: Local) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let v = s.root(value);
            let st = s.host_data::<VirtualGlobal>(t).unwrap();
            let name = s.key_string(k).unwrap_or_default();
            if let Some(entry) = st.props.borrow_mut().get_mut(&name) {
                if let Some(n) = s.unrooted(v).value().as_number() {
                    entry.0 = n as i32;
                }
                return Ok(true);
            }
            let d = ScopedPropertyDescriptor { value: Some(v), ..ScopedPropertyDescriptor::default() };
            s.define_own_property_ordinary(t, k, &d).map_err(|e| s.rethrow(e))
        })
    }

    fn trap_delete(cx: &RawCx, target: Local, key: PropertyKey) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let st = s.host_data::<VirtualGlobal>(t).unwrap();
            let name = s.key_string(k).unwrap_or_default();
            if matches!(name.as_str(), "nonexistent" | "throwingHas" | "phantomHas" | "virtVar" | "lex") {
                st.events.borrow_mut().push(format!("delete:{name}"));
            }
            let entry = st.props.borrow().get(&name).copied();
            if let Some((_, configurable)) = entry {
                if !configurable {
                    return Ok(false);
                }
                st.props.borrow_mut().remove(&name);
                return Ok(true);
            }
            // Reject deletion of unknown keys to distinguish HasOwnProperty
            // short-circuit (`delete nonexistent`) from direct [[Delete]]
            // (`delete globalThis.nonexistent`).
            Ok(false)
        })
    }

    let mut vm = Vm::new();
    let st = Rc::new(VirtualGlobal { props: RefCell::new(HashMap::new()), events: RefCell::new(Vec::new()) });
    vm.with_handles(|s| {
        let cls = s.register_class(HostClassSpec {
            name: "VirtualDeleteGlobal",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps {
                has: Some(trap_has),
                get_own_property: Some(trap_get_own),
                define_own_property: Some(trap_define),
                set: Some(trap_set),
                delete: Some(trap_delete),
                ..HostTraps::default()
            },
            trap_order: TrapOrder::TrapsFirst,
        });
        let realm = s.create_realm_with_host_global(&cls, Rc::clone(&st)).unwrap();
        s.with_realm(realm, |s| {
            // 1. Bare `delete nonexistent` resolves the identifier via HasBinding
            //    (`has` trap -> false) and returns true without calling
            //    `get_own_property` or `delete`.
            st.events.borrow_mut().clear();
            let out = s.run(&js("delete nonexistent")).unwrap();
            assert_eq!(s.display(out), "true");
            assert_eq!(st.events.borrow().as_slice(), &["has:nonexistent"]);

            // 2. Throwing `has` trap propagates from identifier resolution before
            //    `get_own_property` or `delete` runs.
            st.events.borrow_mut().clear();
            let err = s.run(&js("delete throwingHas")).unwrap_err();
            assert!(err.message().contains("has-boom"), "got: {}", err.message());
            assert_eq!(st.events.borrow().as_slice(), &["has:throwingHas"]);

            // 3. `has` returns true while `get_own_property` returns None:
            //    DeleteBinding stops after HasOwnProperty and skips `delete`.
            st.events.borrow_mut().clear();
            let out = s.run(&js("delete phantomHas")).unwrap();
            assert_eq!(s.display(out), "true");
            assert_eq!(st.events.borrow().as_slice(), &["has:phantomHas", "get_own:phantomHas"]);

            // 4. Property `delete globalThis.nonexistent` calls [[Delete]] directly
            //    and observes the trap's false return.
            st.events.borrow_mut().clear();
            let out = s.run(&js("delete globalThis.nonexistent")).unwrap();
            assert_eq!(s.display(out), "false");
            assert_eq!(st.events.borrow().as_slice(), &["delete:nonexistent"]);

            // 5. A configurable virtual property declared with `var` (in script_declared,
            //    with no physical shape slot) goes through HasBinding -> HasOwnProperty ->
            //    [[Delete]] and returns true rather than short-circuiting to false.
            s.run(&js("var virtVar = 7;")).unwrap();
            st.events.borrow_mut().clear();
            let out = s.run(&js("delete virtVar")).unwrap();
            assert_eq!(s.display(out), "true");
            assert_eq!(st.events.borrow().as_slice(), &["has:virtVar", "get_own:virtVar", "delete:virtVar"]);
            assert!(!st.props.borrow().contains_key("virtVar"));

            // 6. Global lexical binding is non-deletable without invoking traps.
            s.run(&js("let lex = 1;")).unwrap();
            st.events.borrow_mut().clear();
            let out = s.run(&js("delete lex")).unwrap();
            assert_eq!(s.display(out), "false");
            assert!(st.events.borrow().is_empty());
        });
    });
}

#[test]
fn exotic_global_annex_b_extensibility_and_duplicate_var_validation() {
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::rc::Rc;

    struct State {
        // Explicit sequence of `is_extensible` returns; falls back to `default_ext`.
        ext_queue: RefCell<VecDeque<bool>>,
        default_ext: Cell<bool>,
        throw_on_has_count: Cell<usize>,
        events: RefCell<Vec<String>>,
    }

    fn tracked(name: &str) -> bool {
        matches!(
            name,
            "hidden"
                | "hidden2"
                | "hidden3"
                | "flipped"
                | "visible"
                | "dup"
                | "dupFail"
                | "dupEvalFail"
                | "ordinary"
                | "legacy"
                | "legacyHas"
                | "legacyHasThrow"
        )
    }

    fn trap_get_own(cx: &RawCx, target: Local, key: PropertyKey) -> Result<Option<PropertyDescriptor>> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let st = s.host_data::<State>(t).unwrap();
            let name = s.key_string(k).unwrap_or_default();
            if tracked(&name) {
                st.events.borrow_mut().push(format!("get_own:{name}"));
            }
            if name == "secondBoom" {
                return Err(Error::range_error("second-boom"));
            }
            let ord = s.get_own_property_ordinary(t, k).map_err(|e| s.rethrow(e))?;
            Ok(ord.map(|d| s.unrooted_descriptor(d)))
        })
    }

    fn trap_is_ext(cx: &RawCx, target: Local) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let st = s.host_data::<State>(t).unwrap();
            st.events.borrow_mut().push("is_ext".to_owned());
            Ok(st.ext_queue.borrow_mut().pop_front().unwrap_or_else(|| st.default_ext.get()))
        })
    }

    fn trap_define(cx: &RawCx, target: Local, key: PropertyKey, desc: &PropertyDescriptor) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let d = s.root_descriptor(*desc);
            let st = s.host_data::<State>(t).unwrap();
            let name = s.key_string(k).unwrap_or_default();
            if tracked(&name) {
                st.events.borrow_mut().push(format!("define:{name}"));
            }
            if name == "ordinary" {
                // Make the global non-extensible when defining `ordinary`:
                // Annex B's `legacy` binding must already have been created first.
                st.default_ext.set(false);
            }
            s.define_own_property_ordinary(t, k, &d).map_err(|e| s.rethrow(e))
        })
    }

    fn trap_has(cx: &RawCx, target: Local, key: PropertyKey) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let st = s.host_data::<State>(t).unwrap();
            let name = s.key_string(k).unwrap_or_default();
            if tracked(&name) {
                st.events.borrow_mut().push(format!("has:{name}"));
            }
            if name == "legacyHasThrow" {
                let left = st.throw_on_has_count.get();
                if left == 1 {
                    st.throw_on_has_count.set(0);
                    return Err(Error::range_error("has-second-boom"));
                } else if left > 1 {
                    st.throw_on_has_count.set(left - 1);
                }
            }
            let ord = s.get_own_property_ordinary(t, k).map_err(|e| s.rethrow(e))?;
            Ok(ord.is_some())
        })
    }

    fn trap_set(cx: &RawCx, target: Local, key: PropertyKey, value: Local, _recv: Local) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let v = s.root(value);
            let st = s.host_data::<State>(t).unwrap();
            let name = s.key_string(k).unwrap_or_default();
            if tracked(&name) {
                st.events.borrow_mut().push(format!("set:{name}"));
            }
            let d = ScopedPropertyDescriptor { value: Some(v), ..ScopedPropertyDescriptor::default() };
            s.define_own_property_ordinary(t, k, &d).map_err(|e| s.rethrow(e))
        })
    }

    let mut vm = Vm::new();
    let st = Rc::new(State {
        ext_queue: RefCell::new(VecDeque::new()),
        default_ext: Cell::new(false),
        throw_on_has_count: Cell::new(0),
        events: RefCell::new(Vec::new()),
    });
    vm.with_handles(|s| {
        let cls = s.register_class(HostClassSpec {
            name: "AnnexBAndDupVarGlobal",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps {
                get_own_property: Some(trap_get_own),
                is_extensible: Some(trap_is_ext),
                define_own_property: Some(trap_define),
                has: Some(trap_has),
                set: Some(trap_set),
                ..HostTraps::default()
            },
            trap_order: TrapOrder::TrapsFirst,
        });
        let realm = s.create_realm_with_host_global(&cls, Rc::clone(&st)).unwrap();
        s.with_realm(realm, |s| {
            // 1. Annex B on an exotic global whose underlying object is extensible
            //    while its `is_extensible` trap returns false: block functions stay
            //    block-scoped across script, indirect eval, and direct eval.
            st.events.borrow_mut().clear();
            let out = s.run(&js("{ function hidden() {} } typeof hidden")).unwrap();
            assert_eq!(s.display(out), "undefined");
            assert!(
                !st.events.borrow().iter().any(|e| e.starts_with("define:hidden") || e.starts_with("set:hidden")),
                "unexpected define/set for skipped Annex B function: {:?}",
                st.events.borrow()
            );

            let out = s.run(&js(r#"(0, eval)("{ function hidden2() {} } typeof hidden2")"#)).unwrap();
            assert_eq!(s.display(out), "undefined");

            let out = s.run(&js(r#"eval("{ function hidden3() {} } typeof hidden3")"#)).unwrap();
            assert_eq!(s.display(out), "undefined");

            // 2. Validation-time Annex B decision is preserved even if `is_extensible`
            //    flips to true right after validation.
            st.default_ext.set(true);
            st.ext_queue.borrow_mut().push_back(false);
            let out = s.run(&js("{ function flipped() {} } typeof flipped")).unwrap();
            assert_eq!(s.display(out), "undefined");

            // 3. When `is_extensible` returns true during validation, Annex B binds.
            let out = s.run(&js("{ function visible() {} } typeof visible")).unwrap();
            assert_eq!(s.display(out), "function");

            // 4. Duplicate `var` declarations invoke CanDeclareGlobalVar for each
            //    occurrence before deduplicating CreateGlobalVarBinding.
            st.events.borrow_mut().clear();
            s.run(&js("var dup; var dup;")).unwrap();
            assert_eq!(
                st.events.borrow().as_slice(),
                &[
                    "get_own:dup",
                    "is_ext",
                    "get_own:dup",
                    "is_ext",
                    "get_own:dup",
                    "is_ext",
                    "define:dup",
                    "has:dup",
                    "set:dup",
                ]
            );

            // 5. Stateful trap returning true on the 1st occurrence and false on the
            //    2nd occurrence of `var dupFail; var dupFail;` must throw TypeError
            //    in both script and direct global eval.
            st.ext_queue.borrow_mut().extend([true, false]);
            let err = s.run(&js("var dupFail; var dupFail;")).unwrap_err();
            assert!(err.message().contains("Cannot declare global variable"), "got: {}", err.message());

            st.ext_queue.borrow_mut().extend([true, false]);
            let out = s
                .run(&js(r#"
                    let threw = false;
                    try { eval("var dupEvalFail; var dupEvalFail;"); } catch (e) { threw = e instanceof TypeError; }
                    threw
                "#))
                .unwrap();
            assert_eq!(s.display(out), "true");

            // 6. Annex B binding creation runs BEFORE ordinary global function
            //    initialization (ECMA-262 B.3.2.2): `define_own_property` for
            //    `ordinary` flips the global non-extensible, so `legacy` must
            //    already have been created before `ordinary`.
            st.default_ext.set(true);
            st.events.borrow_mut().clear();
            let out = s.run(&js("function ordinary() {} { function legacy() {} } typeof legacy")).unwrap();
            assert_eq!(s.display(out), "function");
            let evs = st.events.borrow();
            let legacy_pos = evs.iter().position(|e| e == "define:legacy").expect("define:legacy missing");
            let ordinary_pos = evs.iter().position(|e| e == "define:ordinary").expect("define:ordinary missing");
            assert!(legacy_pos < ordinary_pos, "expected define:legacy before define:ordinary, got: {evs:?}");
            drop(evs);

            // 7. Interleaved Annex B validation and binding creation:
            //    when `get_own_property("secondBoom")` throws on the 2nd Annex B
            //    declaration, `firstCreated` must already exist on the global.
            st.default_ext.set(true);
            st.ext_queue.borrow_mut().clear();
            let err = s
                .run(&js("if (false) { function firstCreated() {} } if (false) { function secondBoom() {} }"))
                .unwrap_err();
            assert!(err.message().contains("second-boom"), "got: {}", err.message());
            let out = s.run(&js("'firstCreated' in globalThis && globalThis.firstCreated === undefined")).unwrap();
            assert_eq!(s.display(out), "true");

            // 8. Duplicate Annex B declarations keep individual per-declaration
            //    eligibility: `is_extensible` returns false for the 1st declaration
            //    and true for the 2nd (and subsequent binding creation).
            st.default_ext.set(true);
            st.ext_queue.borrow_mut().clear();
            st.ext_queue.borrow_mut().extend([false, true, true]);
            let out = s
                .run(&js(r#"
                    if (true) { function dupA() { return 1; } }
                    if (false) { function dupA() { return 2; } }
                    typeof dupA
                "#))
                .unwrap();
            assert_eq!(s.display(out), "undefined");

            st.ext_queue.borrow_mut().clear();
            st.ext_queue.borrow_mut().extend([false, true, true]);
            let out = s
                .run(&js(r#"
                    if (false) { function dupB() { return 1; } }
                    if (true) { function dupB() { return 2; } }
                    dupB()
                "#))
                .unwrap();
            assert_eq!(s.display(out), "2");

            // Same per-declaration eligibility through direct global eval.
            st.ext_queue.borrow_mut().clear();
            st.ext_queue.borrow_mut().extend([false, true, true]);
            let out = s
                .run(&js(r#"
                    eval("if (true) { function evalDupA() { return 1; } } if (false) { function evalDupA() { return 2; } } typeof evalDupA")
                "#))
                .unwrap();
            assert_eq!(s.display(out), "undefined");

            // 9. Explicit `var` sharing an Annex B name: the explicit `var` is
            //    validated once; Annex B's block function validates independently
            //    and silently suppresses assignment on false without throwing
            //    TypeError (in both script and direct global eval).
            st.default_ext.set(false);
            st.ext_queue.borrow_mut().clear();
            st.ext_queue.borrow_mut().extend([true, false]);
            let out = s.run(&js("var sharedVar; { function sharedVar() {} } typeof sharedVar")).unwrap();
            assert_eq!(s.display(out), "undefined");

            st.default_ext.set(false);
            st.ext_queue.borrow_mut().clear();
            st.ext_queue.borrow_mut().extend([true, false]);
            let out = s
                .run(&js(r#"eval("var evalSharedVar; { function evalSharedVar() {} } typeof evalSharedVar")"#))
                .unwrap();
            assert_eq!(s.display(out), "undefined");

            st.default_ext.set(true);
            st.ext_queue.borrow_mut().clear();
            let out = s.run(&js("var sharedOk; { function sharedOk() {} } typeof sharedOk")).unwrap();
            assert_eq!(s.display(out), "function");

            // 10. Top-level function sharing an Annex B name still runs
            //     CanDeclareGlobalVar for the block function: when
            //     `is_extensible` returns [true, false, true], the block
            //     function's assignment is suppressed and the top-level
            //     function wins (1), whereas [true, true, true] lets the block
            //     function overwrite it (2).
            st.default_ext.set(true);
            st.ext_queue.borrow_mut().clear();
            st.ext_queue.borrow_mut().extend([true, false, true]);
            let out = s
                .run(&js("function topBlock1() { return 1; } { function topBlock1() { return 2; } } topBlock1()"))
                .unwrap();
            assert_eq!(s.display(out), "1");

            st.ext_queue.borrow_mut().clear();
            st.ext_queue.borrow_mut().extend([true, true, true]);
            let out = s
                .run(&js("function topBlock2() { return 1; } { function topBlock2() { return 2; } } topBlock2()"))
                .unwrap();
            assert_eq!(s.display(out), "2");

            // 11. Failed Annex B instantiation must not leave premature global
            //     lexical bindings registered: `let preserved = 42` is not
            //     installed when `secondBoom` throws, so a subsequent script
            //     can declare `let preserved = 123`.
            st.default_ext.set(true);
            st.ext_queue.borrow_mut().clear();
            let err = s
                .run(&js("let preserved = 42; if (false) { function secondBoom() {} }"))
                .unwrap_err();
            assert!(err.message().contains("second-boom"), "got: {}", err.message());
            let out = s.run(&js("let preserved = 123; preserved")).unwrap();
            assert_eq!(s.display(out), "123");

            // 12. Annex B block-function assignment performs SetMutableBinding
            //     (HasProperty before Set even in sloppy mode): both binding
            //     initialization and block execution emit `has` -> `set`, and
            //     a throwing second `has` prevents the function assignment.
            st.default_ext.set(true);
            st.ext_queue.borrow_mut().clear();
            st.events.borrow_mut().clear();
            s.run(&js("{ function legacyHas() {} }")).unwrap();
            assert_eq!(
                st.events.borrow().as_slice(),
                &[
                    "get_own:legacyHas",
                    "is_ext",
                    "get_own:legacyHas",
                    "is_ext",
                    "define:legacyHas",
                    "has:legacyHas",
                    "set:legacyHas",
                    "has:legacyHas",
                    "set:legacyHas",
                ]
            );
            let out = s.run(&js("typeof legacyHas")).unwrap();
            assert_eq!(s.display(out), "function");

            st.events.borrow_mut().clear();
            st.throw_on_has_count.set(2);
            let err = s.run(&js("{ function legacyHasThrow() {} }")).unwrap_err();
            assert!(err.message().contains("has-second-boom"), "got: {}", err.message());
            assert_eq!(
                st.events.borrow().as_slice(),
                &[
                    "get_own:legacyHasThrow",
                    "is_ext",
                    "get_own:legacyHasThrow",
                    "is_ext",
                    "define:legacyHasThrow",
                    "has:legacyHasThrow",
                    "set:legacyHasThrow",
                    "has:legacyHasThrow",
                ]
            );
            let out = s.run(&js("typeof globalThis.legacyHasThrow")).unwrap();
            assert_eq!(s.display(out), "undefined");
        });
    });
}

#[test]
fn exotic_global_declaration_atoms_survive_reentrant_gc() {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    struct ReentrantState {
        did_gc: Cell<bool>,
        did_del_gc: Cell<bool>,
        seen_get_own: RefCell<Vec<String>>,
        seen_del: RefCell<Vec<String>>,
    }

    fn trap_get_own(cx: &RawCx, target: Local, key: PropertyKey) -> Result<Option<PropertyDescriptor>> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let st = s.host_data::<ReentrantState>(t).unwrap();
            let name = s.key_string(k).unwrap_or_default();
            if matches!(
                name.as_str(),
                "fnFirstUnseen"
                    | "fnSecondUnseen"
                    | "varAlphaUnseen"
                    | "varBetaUnseen"
                    | "annexGammaUnseen"
                    | "delTargetUnseen"
            ) {
                st.seen_get_own.borrow_mut().push(name.clone());
            }
            if !st.did_gc.replace(true) {
                // Two full collections reclaim unreferenced atoms; interning
                // fresh names immediately reuses any freed atom slots.
                s.collect_garbage();
                s.collect_garbage();
                for i in 0..64 {
                    let _ = s.intern(&format!("reused_atom_slot_{i}"));
                }
            }
            let ord = s.get_own_property_ordinary(t, k).map_err(|e| s.rethrow(e))?;
            Ok(ord.map(|d| s.unrooted_descriptor(d)))
        })
    }

    fn trap_has(cx: &RawCx, target: Local, key: PropertyKey) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let st = s.host_data::<ReentrantState>(t).unwrap();
            let name = s.key_string(k).unwrap_or_default();
            if name == "delTargetUnseen" && !st.did_del_gc.replace(true) {
                s.collect_garbage();
                s.collect_garbage();
                for i in 0..64 {
                    let _ = s.intern(&format!("reused_del_slot_{i}"));
                }
                return Ok(true);
            }
            let ord = s.get_own_property_ordinary(t, k).map_err(|e| s.rethrow(e))?;
            Ok(ord.is_some())
        })
    }

    fn trap_delete(cx: &RawCx, target: Local, key: PropertyKey) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let st = s.host_data::<ReentrantState>(t).unwrap();
            let name = s.key_string(k).unwrap_or_default();
            st.seen_del.borrow_mut().push(name);
            Ok(true)
        })
    }

    let mut vm = Vm::new();
    let st = Rc::new(ReentrantState {
        did_gc: Cell::new(false),
        did_del_gc: Cell::new(false),
        seen_get_own: RefCell::new(Vec::new()),
        seen_del: RefCell::new(Vec::new()),
    });
    vm.with_handles(|s| {
        let cls = s.register_class(HostClassSpec {
            name: "ReentrantGcDeclGlobal",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps {
                get_own_property: Some(trap_get_own),
                has: Some(trap_has),
                delete: Some(trap_delete),
                ..HostTraps::default()
            },
            trap_order: TrapOrder::TrapsFirst,
        });
        let realm = s.create_realm_with_host_global(&cls, Rc::clone(&st)).unwrap();
        s.with_realm(realm, |s| {
            let out = s
                .run(&js(r#"
                    function fnFirstUnseen() { return 1; }
                    function fnSecondUnseen() { return 2; }
                    var varAlphaUnseen = 3;
                    var varBetaUnseen = 4;
                    { function annexGammaUnseen() { return 5; } }
                    [fnFirstUnseen(), fnSecondUnseen(), varAlphaUnseen, varBetaUnseen, annexGammaUnseen()].join(",")
                "#))
                .unwrap();
            assert_eq!(s.display(out), "1,2,3,4,5");
            // First 5 get_own_property calls are the validation pass; all 5
            // declaration atoms must survive the two full GCs + 64 fresh interns.
            let seen = st.seen_get_own.borrow();
            assert_eq!(
                &seen[..5],
                &["fnSecondUnseen", "fnFirstUnseen", "varAlphaUnseen", "varBetaUnseen", "annexGammaUnseen"],
                "validation atoms corrupted after reentrant GC: {seen:?}"
            );
            drop(seen);

            // Also verify `delete_global_exotic` holds its interned atom across
            // two full GCs triggered inside the `has` trap.
            st.seen_get_own.borrow_mut().clear();
            let out = s.run(&js("delete delTargetUnseen")).unwrap();
            assert_eq!(s.display(out), "true");
            assert_eq!(st.seen_get_own.borrow().as_slice(), &["delTargetUnseen"]);
        });
    });
}

#[test]
fn exotic_global_identifier_reads_and_assignments_has_property_order() {
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::rc::Rc;

    #[derive(Clone, Copy)]
    enum HasReply {
        Bool(bool),
        Throw,
    }

    struct State {
        has_queue: RefCell<VecDeque<HasReply>>,
        events: RefCell<Vec<String>>,
    }

    fn tracked(name: &str) -> bool {
        matches!(name, "x" | "missing" | "boom" | "boom2")
    }

    fn trap_has(cx: &RawCx, target: Local, key: PropertyKey) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let st = s.host_data::<State>(t).unwrap();
            let name = s.key_string(k).unwrap_or_default();
            if tracked(&name) {
                st.events.borrow_mut().push(format!("has:{name}"));
                if let Some(reply) = st.has_queue.borrow_mut().pop_front() {
                    return match reply {
                        HasReply::Bool(b) => Ok(b),
                        HasReply::Throw => Err(Error::range_error(format!("has-boom:{name}"))),
                    };
                }
            }
            let ord = s.get_own_property_ordinary(t, k).map_err(|e| s.rethrow(e))?;
            Ok(ord.is_some())
        })
    }

    fn trap_get(cx: &RawCx, target: Local, key: PropertyKey, _recv: Local) -> Result<Local> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let st = s.host_data::<State>(t).unwrap();
            let name = s.key_string(k).unwrap_or_default();
            if tracked(&name) {
                st.events.borrow_mut().push(format!("get:{name}"));
                if name == "x" {
                    return Ok(Local::from(42));
                }
            }
            let ord = s.get_own_property_ordinary(t, k).map_err(|e| s.rethrow(e))?;
            Ok(ord.and_then(|d| d.value).map(|v| s.unrooted(v)).unwrap_or(Local::UNDEFINED))
        })
    }

    fn host_rhs(cx: &RawCx, _call: &cloison::cx::HostCall) -> Result<Local> {
        cx.scope(|s| {
            let g = s.global_object();
            let st = s.host_data::<State>(g).unwrap();
            st.events.borrow_mut().push("rhs".to_owned());
            Ok(Local::from(99))
        })
    }

    fn trap_set(cx: &RawCx, target: Local, key: PropertyKey, value: Local, _recv: Local) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let v = s.root(value);
            let st = s.host_data::<State>(t).unwrap();
            let name = s.key_string(k).unwrap_or_default();
            if tracked(&name) {
                st.events.borrow_mut().push(format!("set:{name}"));
                return Ok(true);
            }
            let d = ScopedPropertyDescriptor { value: Some(v), ..ScopedPropertyDescriptor::default() };
            s.define_own_property_ordinary(t, k, &d).map_err(|e| s.rethrow(e))
        })
    }

    let mut vm = Vm::new();
    let st = Rc::new(State { has_queue: RefCell::new(VecDeque::new()), events: RefCell::new(Vec::new()) });
    vm.with_handles(|s| {
        let cls = s.register_class(HostClassSpec {
            name: "GlobalHasOrder",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps { has: Some(trap_has), get: Some(trap_get), set: Some(trap_set), ..HostTraps::default() },
            trap_order: TrapOrder::TrapsFirst,
        });
        let realm = s.create_realm_with_host_global(&cls, Rc::clone(&st)).unwrap();
        s.with_realm(realm, |s| {
            // Expose a host `rhs()` helper that logs "rhs" and returns 99.
            let g = s.global_object();
            let rhs_fn = s.host_function("rhs", 0, host_rhs);
            let rhs_k = s.intern("rhs");
            let d = ScopedPropertyDescriptor::data(rhs_fn, true, true, true);
            s.define_own_property_ordinary(g, ScopedPropertyKey::Name(rhs_k), &d).unwrap();

            // 1. Global read: has("x") -> true, true => has -> has -> get (42).
            st.events.borrow_mut().clear();
            st.has_queue.borrow_mut().extend([HasReply::Bool(true), HasReply::Bool(true)]);
            let out = s.run(&js("x")).unwrap();
            assert_eq!(s.display(out), "42");
            assert_eq!(st.events.borrow().as_slice(), &["has:x", "has:x", "get:x"]);

            st.events.borrow_mut().clear();
            st.has_queue.borrow_mut().extend([HasReply::Bool(true), HasReply::Bool(true)]);
            let out = s.run(&js("'use strict'; x")).unwrap();
            assert_eq!(s.display(out), "42");
            assert_eq!(st.events.borrow().as_slice(), &["has:x", "has:x", "get:x"]);

            st.events.borrow_mut().clear();
            st.has_queue.borrow_mut().extend([HasReply::Bool(true), HasReply::Bool(true)]);
            let out = s.run(&js("typeof x")).unwrap();
            assert_eq!(s.display(out), "number");
            assert_eq!(st.events.borrow().as_slice(), &["has:x", "has:x", "get:x"]);

            // 2. Global read: has("x") -> true, false => sloppy yields undefined,
            //    strict throws ReferenceError (for both bare `x` and `typeof x`),
            //    and `get` is never called.
            st.events.borrow_mut().clear();
            st.has_queue.borrow_mut().extend([HasReply::Bool(true), HasReply::Bool(false)]);
            let out = s.run(&js("x")).unwrap();
            assert_eq!(s.display(out), "undefined");
            assert_eq!(st.events.borrow().as_slice(), &["has:x", "has:x"]);

            st.events.borrow_mut().clear();
            st.has_queue.borrow_mut().extend([HasReply::Bool(true), HasReply::Bool(false)]);
            let err = s.run(&js("'use strict'; x")).unwrap_err();
            assert!(err.message().contains("ReferenceError"), "got: {}", err.message());
            assert_eq!(st.events.borrow().as_slice(), &["has:x", "has:x"]);

            st.events.borrow_mut().clear();
            st.has_queue.borrow_mut().extend([HasReply::Bool(true), HasReply::Bool(false)]);
            let out = s.run(&js("typeof x")).unwrap();
            assert_eq!(s.display(out), "undefined");
            assert_eq!(st.events.borrow().as_slice(), &["has:x", "has:x"]);

            st.events.borrow_mut().clear();
            st.has_queue.borrow_mut().extend([HasReply::Bool(true), HasReply::Bool(false)]);
            let err = s.run(&js("'use strict'; typeof x")).unwrap_err();
            assert!(err.message().contains("ReferenceError"), "got: {}", err.message());
            assert_eq!(st.events.borrow().as_slice(), &["has:x", "has:x"]);

            // 3. Ordinary sloppy assignment to existing binding:
            //    has("x") -> rhs() -> has("x") -> set("x").
            st.events.borrow_mut().clear();
            st.has_queue.borrow_mut().extend([HasReply::Bool(true), HasReply::Bool(true)]);
            let out = s.run(&js("x = rhs()")).unwrap();
            assert_eq!(s.display(out), "99");
            assert_eq!(st.events.borrow().as_slice(), &["has:x", "rhs", "has:x", "set:x"]);

            // 4. Ordinary sloppy assignment to unresolvable binding:
            //    has("missing") [false] -> rhs() -> set("missing") (no 2nd has).
            st.events.borrow_mut().clear();
            st.has_queue.borrow_mut().extend([HasReply::Bool(false)]);
            let out = s.run(&js("missing = rhs()")).unwrap();
            assert_eq!(s.display(out), "99");
            assert_eq!(st.events.borrow().as_slice(), &["has:missing", "rhs", "set:missing"]);

            // 5. First has("boom") throws during ResolveBinding -> rhs() never runs.
            st.events.borrow_mut().clear();
            st.has_queue.borrow_mut().extend([HasReply::Throw]);
            let err = s.run(&js("boom = rhs()")).unwrap_err();
            assert!(err.message().contains("has-boom:boom"), "got: {}", err.message());
            assert_eq!(st.events.borrow().as_slice(), &["has:boom"]);

            // 6. Second has("boom2") throws during SetMutableBinding -> rhs() runs,
            //    set("boom2") never runs.
            st.events.borrow_mut().clear();
            st.has_queue.borrow_mut().extend([HasReply::Bool(true), HasReply::Throw]);
            let err = s.run(&js("boom2 = rhs()")).unwrap_err();
            assert!(err.message().contains("has-boom:boom2"), "got: {}", err.message());
            assert_eq!(st.events.borrow().as_slice(), &["has:boom2", "rhs", "has:boom2"]);

            // 7. Strict assignment where binding disappears between ResolveBinding
            //    and SetMutableBinding throws ReferenceError before set.
            st.events.borrow_mut().clear();
            st.has_queue.borrow_mut().extend([HasReply::Bool(true), HasReply::Bool(false)]);
            let err = s.run(&js("'use strict'; x = rhs()")).unwrap_err();
            assert!(err.message().contains("ReferenceError"), "got: {}", err.message());
            assert_eq!(st.events.borrow().as_slice(), &["has:x", "rhs", "has:x"]);

            // 8. Compound assignment: has -> has -> get -> rhs -> has -> set.
            st.events.borrow_mut().clear();
            st.has_queue.borrow_mut().extend([HasReply::Bool(true), HasReply::Bool(true), HasReply::Bool(true)]);
            let out = s.run(&js("x += rhs()")).unwrap();
            assert_eq!(s.display(out), "141");
            assert_eq!(st.events.borrow().as_slice(), &["has:x", "has:x", "get:x", "rhs", "has:x", "set:x"]);
        });
    });

    // 9. JIT-compiled plain-global assignment must invalidate cleanly if
    //    `globalThis` later gets an exotic prototype via `Object.setPrototypeOf`.
    let mut vm2 = Vm::new();
    let proto_st = Rc::new(State { has_queue: RefCell::new(VecDeque::new()), events: RefCell::new(Vec::new()) });
    vm2.with_handles(|s| {
        let cls = s.register_class(HostClassSpec {
            name: "LateExoticGlobalProto",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps { has: Some(trap_has), ..HostTraps::default() },
            trap_order: TrapOrder::TrapsFirst,
        });
        let p = s.new_host_object(&cls, Rc::clone(&proto_st)).unwrap();
        let g = s.global_object();
        let pk = s.intern("exoticProto");
        let pd = ScopedPropertyDescriptor::data(p, true, true, true);
        s.define_own_property_ordinary(g, ScopedPropertyKey::Name(pk), &pd).unwrap();

        let out = s
            .run(&js(r#"
                var warmGlobal = 0;
                function bump(n) { warmGlobal = n + 1; return warmGlobal; }
                let sum = 0;
                for (let i = 0; i < 3000; i++) sum += bump(i);
                Object.setPrototypeOf(globalThis, exoticProto);
                let ran = false;
                function rhsSide() { ran = true; return 1; }
                function assignBoom() { boom = rhsSide(); }
                assignBoom
            "#))
            .unwrap();
        let _ = out;
        proto_st.events.borrow_mut().clear();
        proto_st.has_queue.borrow_mut().push_back(HasReply::Throw);
        let err = s.run(&js("assignBoom()")).unwrap_err();
        assert!(err.message().contains("has-boom:boom"), "got: {}", err.message());
        assert_eq!(proto_st.events.borrow().as_slice(), &["has:boom"]);
        let ran = s.run(&js("ran")).unwrap();
        assert_eq!(s.display(ran), "false");
    });
}

#[test]
fn primitive_property_access_reaches_exotic_prototype() {
    struct State {
        events: RefCell<Vec<String>>,
        set_ok: RefCell<bool>,
    }

    fn tracked_key(k: &str) -> bool {
        matches!(k, "virtual" | "0" | "2" | "5")
    }

    fn trap_get(cx: &RawCx, target: Local, key: PropertyKey, recv: Local) -> Result<Local> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let r = s.root(recv);
            let st = s.host_data::<State>(t).unwrap();
            let ks = s.key_string(k).unwrap_or_default();
            let rs = s.display(r);
            if tracked_key(&ks) {
                st.events.borrow_mut().push(format!("get:{ks}:{rs}"));
                let out = s.string(&format!("v:{ks}:{rs}")).map_err(|e| s.rethrow(e))?;
                return Ok(s.unrooted(out));
            }
            let p = s.get_prototype(t).map_err(|e| s.rethrow(e))?;
            if s.display(p) != "null" {
                let v = match k {
                    ScopedPropertyKey::Name(a) => s.get(p, a),
                    ScopedPropertyKey::Index(i) => {
                        let ik = s.root(Local::from(i as f64));
                        s.get_keyed(p, ik)
                    }
                    ScopedPropertyKey::Symbol(sym) => s.get_keyed(p, sym),
                }
                .map_err(|e| s.rethrow(e))?;
                return Ok(s.unrooted(v));
            }
            Ok(Local::UNDEFINED)
        })
    }

    fn trap_set(cx: &RawCx, target: Local, key: PropertyKey, value: Local, recv: Local) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let v = s.root(value);
            let r = s.root(recv);
            let st = s.host_data::<State>(t).unwrap();
            let ks = s.key_string(k).unwrap_or_default();
            let vs = s.display(v);
            let rs = s.display(r);
            if tracked_key(&ks) {
                st.events.borrow_mut().push(format!("set:{ks}:{vs}:{rs}"));
                return Ok(*st.set_ok.borrow());
            }
            Ok(false)
        })
    }

    let mut vm = Vm::new();
    let st = Rc::new(State { events: RefCell::new(Vec::new()), set_ok: RefCell::new(true) });
    vm.with_handles(|s| {
        let cls = s.register_class(HostClassSpec {
            name: "PrimProtoExotic",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps { get: Some(trap_get), set: Some(trap_set), ..HostTraps::default() },
            trap_order: TrapOrder::TrapsFirst,
        });
        let exotic = s.new_host_object(&cls, Rc::clone(&st)).unwrap();
        let g = s.global_object();
        let ek = s.intern("exotic");
        s.define_own_property_ordinary(g, ScopedPropertyKey::Name(ek), &ScopedPropertyDescriptor::data(exotic, true, true, true))
            .unwrap();

        // Install exotic on Number.prototype, Boolean.prototype, String.prototype.
        s.run(&js(r#"
            Object.setPrototypeOf(Number.prototype, exotic);
            Object.setPrototypeOf(Boolean.prototype, exotic);
            Object.setPrototypeOf(String.prototype, exotic);
        "#))
        .unwrap();

        // 1. Number named get/set (cold + warmed loop to cover JIT/IC/megamorphic).
        st.events.borrow_mut().clear();
        let out = s.run(&js("(42).virtual")).unwrap();
        assert_eq!(s.display(out), "v:virtual:42");
        assert_eq!(st.events.borrow().as_slice(), &["get:virtual:42"]);

        st.events.borrow_mut().clear();
        let out = s
            .run(&js(r#"
                function readNum(x) { return x.virtual; }
                let last;
                for (let i = 0; i < 2000; i++) last = readNum(42);
                last
            "#))
            .unwrap();
        assert_eq!(s.display(out), "v:virtual:42");
        assert_eq!(st.events.borrow().len(), 2000);
        assert_eq!(st.events.borrow()[0], "get:virtual:42");

        // Megamorphic read site receiving both plain objects and numbers.
        st.events.borrow_mut().clear();
        let out = s
            .run(&js(r#"
                function readMega(x) { return x.virtual; }
                const objs = [{a:1, virtual:"p0"}, {b:1, virtual:"p1"}, {c:1, virtual:"p2"}, {d:1, virtual:"p3"}, {e:1, virtual:"p4"}];
                let r;
                for (let i = 0; i < 2000; i++) {
                    r = readMega(objs[i % objs.length]);
                }
                readMega(42)
            "#))
            .unwrap();
        assert_eq!(s.display(out), "v:virtual:42");
        assert_eq!(st.events.borrow().as_slice(), &["get:virtual:42"]);

        st.events.borrow_mut().clear();
        *st.set_ok.borrow_mut() = true;
        s.run(&js("(42).virtual = 123")).unwrap();
        assert_eq!(st.events.borrow().as_slice(), &["set:virtual:123:42"]);

        st.events.borrow_mut().clear();
        *st.set_ok.borrow_mut() = false;
        let err = s.run(&js("'use strict'; (42).virtual = 123")).unwrap_err();
        assert!(err.message().contains("TypeError"), "got: {}", err.message());
        assert_eq!(st.events.borrow().as_slice(), &["set:virtual:123:42"]);
        *st.set_ok.borrow_mut() = true;

        // 2. Number indexed get/set.
        st.events.borrow_mut().clear();
        let out = s.run(&js("(42)[0]")).unwrap();
        assert_eq!(s.display(out), "v:0:42");
        s.run(&js("(42)[0] = 123")).unwrap();
        assert_eq!(st.events.borrow().as_slice(), &["get:0:42", "set:0:123:42"]);

        st.events.borrow_mut().clear();
        *st.set_ok.borrow_mut() = false;
        let err = s.run(&js("'use strict'; (42)[0] = 123")).unwrap_err();
        assert!(err.message().contains("TypeError"), "got: {}", err.message());
        assert_eq!(st.events.borrow().as_slice(), &["set:0:123:42"]);
        *st.set_ok.borrow_mut() = true;

        // 3. Boolean named and indexed get/set.
        st.events.borrow_mut().clear();
        let out = s.run(&js("[true.virtual, true[2]].join(',')")).unwrap();
        assert_eq!(s.display(out), "v:virtual:true,v:2:true");
        s.run(&js("true.virtual = 7; true[2] = 8;")).unwrap();
        assert_eq!(
            st.events.borrow().as_slice(),
            &["get:virtual:true", "get:2:true", "set:virtual:7:true", "set:2:8:true"]
        );

        // 4. String named and indexed get/set (in-bounds own char stays own; out-of-bounds hits trap).
        st.events.borrow_mut().clear();
        let out = s.run(&js("['hi'[0], 'hi'[5], 'hi'.virtual].join(',')")).unwrap();
        assert_eq!(s.display(out), "h,v:5:hi,v:virtual:hi");
        s.run(&js("'hi'.virtual = 9; 'hi'[5] = 10;")).unwrap();
        assert_eq!(
            st.events.borrow().as_slice(),
            &["get:5:hi", "get:virtual:hi", "set:virtual:9:hi", "set:5:10:hi"]
        );

        // 5. Cross-realm strings: lookup uses the current realm's String.prototype.
        let other = s.create_realm();
        let foreign_str = s.with_realm(other, |s| s.run(&js("'ab'")).unwrap());
        let fk = s.intern("foreignStr");
        s.define_own_property_ordinary(g, ScopedPropertyKey::Name(fk), &ScopedPropertyDescriptor::data(foreign_str, true, true, true))
            .unwrap();

        // In main realm (exotic String.prototype), accessing foreignStr hits the exotic trap.
        st.events.borrow_mut().clear();
        let out = s.run(&js("[foreignStr[0], foreignStr[5], foreignStr.virtual].join(',')")).unwrap();
        assert_eq!(s.display(out), "a,v:5:ab,v:virtual:ab");
        s.run(&js("foreignStr.virtual = 11; foreignStr[5] = 12;")).unwrap();
        assert_eq!(
            st.events.borrow().as_slice(),
            &["get:5:ab", "get:virtual:ab", "set:virtual:11:ab", "set:5:12:ab"]
        );

        // In other realm (ordinary String.prototype), accessing main realm's string does NOT hit main's trap.
        let main_str = s.run(&js("'cd'")).unwrap();
        s.with_realm(other, |s| {
            let og = s.global_object();
            let mk = s.intern("mainStr");
            s.define_own_property_ordinary(og, ScopedPropertyKey::Name(mk), &ScopedPropertyDescriptor::data(main_str, true, true, true))
                .unwrap();
            st.events.borrow_mut().clear();
            let out = s.run(&js("[mainStr[0], mainStr[5], mainStr.virtual].join(',')")).unwrap();
            assert_eq!(s.display(out), "c,,");
            s.run(&js("mainStr.virtual = 1; mainStr[5] = 2;")).unwrap();
            assert!(st.events.borrow().is_empty(), "unexpected traps: {:?}", st.events.borrow());
        });
    });
}

#[test]
fn proto_first_inherited_slotless_length_and_name() {
    struct State {
        trap_calls: RefCell<Vec<String>>,
    }

    fn trap_gop(cx: &RawCx, target: Local, key: PropertyKey) -> Result<Option<PropertyDescriptor>> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            if matches!(k, ScopedPropertyKey::Symbol(_)) {
                return Ok(None);
            }
            let st = s.host_data::<State>(t).unwrap();
            let ks = s.key_string(k).unwrap_or_default();
            if ks == "missing" {
                st.trap_calls.borrow_mut().push(ks.clone());
                let out = s.string(&format!("trap:{ks}")).map_err(|e| s.rethrow(e))?;
                return Ok(Some(PropertyDescriptor::data(s.unrooted(out), true, true, true)));
            }
            if ks == "length" || ks == "name" {
                st.trap_calls.borrow_mut().push(ks);
            }
            Ok(None)
        })
    }

    let mut vm = Vm::new();
    let st = Rc::new(State { trap_calls: RefCell::new(Vec::new()) });
    vm.with_handles(|s| {
        let cls = s.register_class(HostClassSpec {
            name: "ProtoFirstSlotless",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps { get_own_property: Some(trap_gop), ..HostTraps::default() },
            trap_order: TrapOrder::PrototypeFirst,
        });
        let host = s.new_host_object(&cls, Rc::clone(&st)).unwrap();
        let host2 = s.new_host_object(&cls, Rc::clone(&st)).unwrap();
        let g = s.global_object();
        let hk = s.intern("host");
        let h2k = s.intern("host2");
        s.define_own_property_ordinary(
            g,
            ScopedPropertyKey::Name(hk),
            &ScopedPropertyDescriptor::data(host, true, true, true),
        )
        .unwrap();
        s.define_own_property_ordinary(
            g,
            ScopedPropertyKey::Name(h2k),
            &ScopedPropertyDescriptor::data(host2, true, true, true),
        )
        .unwrap();

        // 1. Inherited array `length` shadowed by a farther prototype's `{ length: 0 }`.
        let out = s
            .run(&js(r#"
                const p = [42];
                Object.setPrototypeOf(p, { length: 0 });
                Object.setPrototypeOf(host, p);
                [
                    host.length,
                    Array.prototype.at.call(host, 0),
                    Array.prototype.slice.call(host).join(","),
                    Array.from(host).join(","),
                    host.missing,
                ].join("|")
            "#))
            .unwrap();
        assert_eq!(s.display(out), "1|42|42|42|trap:missing");
        assert_eq!(st.trap_calls.borrow().as_slice(), &["missing"]);

        // 2. Inherited function `name` shadowed by a farther prototype's `{ name: "wrong" }`.
        //    Error.prototype.toString reads `this.name` via Vm::get.
        st.trap_calls.borrow_mut().clear();
        let out = s
            .run(&js(r#"
                function myFn() {}
                Object.setPrototypeOf(myFn, { name: "wrong", message: "ok" });
                Object.setPrototypeOf(host2, myFn);
                [
                    host2.name,
                    Error.prototype.toString.call(host2),
                ].join("|")
            "#))
            .unwrap();
        assert_eq!(s.display(out), "myFn|myFn: ok");
        assert!(st.trap_calls.borrow().is_empty(), "unexpected traps: {:?}", st.trap_calls.borrow());
    });
}

#[test]
fn destructuring_global_var_closes_iterator_on_exotic_trap_throw() {
    use std::collections::VecDeque;

    #[derive(Clone, Copy)]
    enum Reply {
        Bool(bool),
        Throw,
    }

    struct State {
        has_queue: RefCell<VecDeque<Reply>>,
        set_throw: RefCell<bool>,
        events: RefCell<Vec<String>>,
    }

    fn trap_has(cx: &RawCx, target: Local, key: PropertyKey) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let st = s.host_data::<State>(t).unwrap();
            let name = s.key_string(k).unwrap_or_default();
            if name == "x" {
                st.events.borrow_mut().push("has:x".to_owned());
                return match st.has_queue.borrow_mut().pop_front() {
                    Some(Reply::Bool(b)) => Ok(b),
                    Some(Reply::Throw) => Err(Error::type_error("has-boom")),
                    None => Ok(true),
                };
            }
            let ord = s.get_own_property_ordinary(t, k).map_err(|e| s.rethrow(e))?;
            Ok(ord.is_some())
        })
    }

    fn trap_set(cx: &RawCx, target: Local, key: PropertyKey, value: Local, _recv: Local) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let v = s.root(value);
            let st = s.host_data::<State>(t).unwrap();
            let name = s.key_string(k).unwrap_or_default();
            if name == "x" {
                st.events.borrow_mut().push("set:x".to_owned());
                if *st.set_throw.borrow() {
                    return Err(Error::type_error("set-boom"));
                }
                return Ok(true);
            }
            let d = ScopedPropertyDescriptor { value: Some(v), ..ScopedPropertyDescriptor::default() };
            s.define_own_property_ordinary(t, k, &d).map_err(|e| s.rethrow(e))
        })
    }

    fn log_key(cx: &RawCx, _call: &cloison::cx::HostCall) -> Result<Local> {
        cx.scope(|s| {
            let g = s.global_object();
            let st = s.host_data::<State>(g).unwrap();
            st.events.borrow_mut().push("key".to_owned());
            let k = s.string("k").map_err(|e| s.rethrow(e))?;
            Ok(s.unrooted(k))
        })
    }

    let mut vm = Vm::new();
    let st = Rc::new(State {
        has_queue: RefCell::new(VecDeque::new()),
        set_throw: RefCell::new(false),
        events: RefCell::new(Vec::new()),
    });
    vm.with_handles(|s| {
        let cls = s.register_class(HostClassSpec {
            name: "DestructureCloseGlobal",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps { has: Some(trap_has), set: Some(trap_set), ..HostTraps::default() },
            trap_order: TrapOrder::TrapsFirst,
        });
        let realm = s.create_realm_with_host_global(&cls, Rc::clone(&st)).unwrap();
        s.with_realm(realm, |s| {
            let g = s.global_object();
            let lk = s.intern("logKey");
            let lf = s.host_function("logKey", 0, log_key);
            s.define_own_property_ordinary(
                g,
                ScopedPropertyKey::Name(lk),
                &ScopedPropertyDescriptor::data(lf, true, true, true),
            )
            .unwrap();

            // 1. var [x] = iterable where ResolveGlobal's `has("x")` throws:
            //    IteratorClose must run (`closed === true`).
            //    Note: CreateGlobalVarBinding runs first during script instantiation
            //    (consuming 1 `has:x` -> true), then ResolveGlobal consumes the Throw.
            st.events.borrow_mut().clear();
            st.has_queue.borrow_mut().extend([Reply::Bool(true), Reply::Throw]);
            let out = s
                .run(&js(r#"
                    let closed = false;
                    let caught = "";
                    let iterable = {
                        [Symbol.iterator]() {
                            return {
                                next() { return { value: 42, done: false }; },
                                return() { closed = true; return {}; }
                            };
                        }
                    };
                    try {
                        var [x] = iterable;
                    } catch (e) {
                        caught = e.message;
                    }
                    closed + "|" + caught
                "#))
                .unwrap();
            assert_eq!(s.display(out), "true|has-boom");

            // 2. var [...x] = iterable where ResolveGlobal's `has("x")` throws:
            //    `x` already exists so CreateGlobalVarBinding skips, first `has:x` throws.
            st.events.borrow_mut().clear();
            st.has_queue.borrow_mut().extend([Reply::Throw]);
            let out = s
                .run(&js(r#"
                    let closed2 = false;
                    let caught2 = "";
                    let iterable2 = {
                        [Symbol.iterator]() {
                            return {
                                next() { return { value: 42, done: false }; },
                                return() { closed2 = true; return {}; }
                            };
                        }
                    };
                    try {
                        var [...x] = iterable2;
                    } catch (e) {
                        caught2 = e.message;
                    }
                    closed2 + "|" + caught2
                "#))
                .unwrap();
            assert_eq!(s.display(out), "true|has-boom");

            // 3. var [x] = iterable where `set("x")` throws: IteratorClose must run.
            st.events.borrow_mut().clear();
            st.has_queue.borrow_mut().extend([Reply::Bool(true), Reply::Bool(true)]);
            *st.set_throw.borrow_mut() = true;
            let out = s
                .run(&js(r#"
                    let closed3 = false;
                    let caught3 = "";
                    let iterable3 = {
                        [Symbol.iterator]() {
                            return {
                                next() { return { value: 42, done: false }; },
                                return() { closed3 = true; return {}; }
                            };
                        }
                    };
                    try {
                        var [x] = iterable3;
                    } catch (e) {
                        caught3 = e.message;
                    }
                    closed3 + "|" + caught3
                "#))
                .unwrap();
            *st.set_throw.borrow_mut() = false;
            assert_eq!(s.display(out), "true|set-boom");

            // 4. Object destructuring with computed key into global var:
            //    ToPropertyKey(keyObj) runs BEFORE ResolveBinding("x").
            st.events.borrow_mut().clear();
            st.has_queue.borrow_mut().extend([Reply::Bool(true), Reply::Bool(true)]);
            s.run(&js("var { [{ toString: logKey }]: x } = { k: 7 };")).unwrap();
            assert_eq!(st.events.borrow().as_slice(), &["key", "has:x", "has:x", "set:x"]);
        });
    });
}

#[test]
fn for_of_and_for_in_global_targets_resolve_before_set() {
    use std::collections::VecDeque;

    #[derive(Clone, Copy)]
    enum Reply {
        Bool(bool),
        Throw,
    }

    struct State {
        has_queue: RefCell<VecDeque<Reply>>,
        events: RefCell<Vec<String>>,
    }

    fn trap_has(cx: &RawCx, target: Local, key: PropertyKey) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let st = s.host_data::<State>(t).unwrap();
            let name = s.key_string(k).unwrap_or_default();
            if name == "x" {
                st.events.borrow_mut().push("has:x".to_owned());
                return match st.has_queue.borrow_mut().pop_front() {
                    Some(Reply::Bool(b)) => Ok(b),
                    Some(Reply::Throw) => Err(Error::type_error("has-boom")),
                    None => Ok(true),
                };
            }
            let ord = s.get_own_property_ordinary(t, k).map_err(|e| s.rethrow(e))?;
            Ok(ord.is_some())
        })
    }

    fn trap_set(cx: &RawCx, target: Local, key: PropertyKey, value: Local, _recv: Local) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let v = s.root(value);
            let st = s.host_data::<State>(t).unwrap();
            let name = s.key_string(k).unwrap_or_default();
            if name == "x" {
                st.events.borrow_mut().push(format!("set:x={}", s.display(v)));
                return Ok(true);
            }
            let d = ScopedPropertyDescriptor { value: Some(v), ..ScopedPropertyDescriptor::default() };
            s.define_own_property_ordinary(t, k, &d).map_err(|e| s.rethrow(e))
        })
    }

    let mut vm = Vm::new();
    let st = Rc::new(State { has_queue: RefCell::new(VecDeque::new()), events: RefCell::new(Vec::new()) });
    vm.with_handles(|s| {
        let cls = s.register_class(HostClassSpec {
            name: "LoopGlobalOrder",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps { has: Some(trap_has), set: Some(trap_set), ..HostTraps::default() },
            trap_order: TrapOrder::TrapsFirst,
        });
        let realm = s.create_realm_with_host_global(&cls, Rc::clone(&st)).unwrap();
        s.with_realm(realm, |s| {
            // 1. Sloppy for..of with existing binding: has -> has -> set per iteration.
            st.events.borrow_mut().clear();
            st.has_queue.borrow_mut().extend([Reply::Bool(true), Reply::Bool(true)]);
            s.run(&js("for (x of [42]) {}")).unwrap();
            assert_eq!(st.events.borrow().as_slice(), &["has:x", "has:x", "set:x=42"]);

            // 2. Sloppy for..in with existing binding: has -> has -> set per iteration.
            st.events.borrow_mut().clear();
            st.has_queue.borrow_mut().extend([Reply::Bool(true), Reply::Bool(true)]);
            s.run(&js("for (x in { a: 1 }) {}")).unwrap();
            assert_eq!(st.events.borrow().as_slice(), &["has:x", "has:x", "set:x=a"]);

            // 3. Strict for..of where has returns true then false: throws ReferenceError without set,
            //    and closes the iterator.
            st.events.borrow_mut().clear();
            st.has_queue.borrow_mut().extend([Reply::Bool(true), Reply::Bool(false)]);
            let out = s
                .run(&js(r#"
                    'use strict';
                    let closed = false;
                    let errName = "";
                    const it = {
                        [Symbol.iterator]() {
                            return {
                                next() { return { value: 42, done: false }; },
                                return() { closed = true; return {}; }
                            };
                        }
                    };
                    try {
                        for (x of it) {}
                    } catch (e) {
                        errName = e.name;
                    }
                    closed + "|" + errName
                "#))
                .unwrap();
            assert_eq!(s.display(out), "true|ReferenceError");
            assert_eq!(st.events.borrow().as_slice(), &["has:x", "has:x"]);

            // 4. Strict for..in where has returns true then false: throws ReferenceError without set.
            st.events.borrow_mut().clear();
            st.has_queue.borrow_mut().extend([Reply::Bool(true), Reply::Bool(false)]);
            let err = s.run(&js("'use strict'; for (x in { a: 1 }) {}")).unwrap_err();
            assert!(err.message().contains("ReferenceError"), "got: {}", err.message());
            assert_eq!(st.events.borrow().as_slice(), &["has:x", "has:x"]);

            // 5. Sloppy for..of / for..in with unresolvable binding (has -> false):
            //    single has followed directly by set.
            st.events.borrow_mut().clear();
            st.has_queue.borrow_mut().extend([Reply::Bool(false), Reply::Bool(false)]);
            s.run(&js("for (x of [10]) {} for (x in { b: 2 }) {}")).unwrap();
            assert_eq!(st.events.borrow().as_slice(), &["has:x", "set:x=10", "has:x", "set:x=b"]);

            // 6. Strict for..of / for..in with unresolvable binding (has -> false):
            //    throws ReferenceError after single has without set.
            st.events.borrow_mut().clear();
            st.has_queue.borrow_mut().extend([Reply::Bool(false)]);
            let err = s.run(&js("'use strict'; for (x of [10]) {}")).unwrap_err();
            assert!(err.message().contains("ReferenceError"), "got: {}", err.message());
            assert_eq!(st.events.borrow().as_slice(), &["has:x"]);

            st.events.borrow_mut().clear();
            st.has_queue.borrow_mut().extend([Reply::Bool(false)]);
            let err = s.run(&js("'use strict'; for (x in { b: 2 }) {}")).unwrap_err();
            assert!(err.message().contains("ReferenceError"), "got: {}", err.message());
            assert_eq!(st.events.borrow().as_slice(), &["has:x"]);

            // 7. Throwing `has` trap during for..of closes the iterator without calling `set`.
            st.events.borrow_mut().clear();
            st.has_queue.borrow_mut().extend([Reply::Throw]);
            let out = s
                .run(&js(r#"
                    let closed2 = false;
                    let caught2 = "";
                    const it2 = {
                        [Symbol.iterator]() {
                            return {
                                next() { return { value: 42, done: false }; },
                                return() { closed2 = true; return {}; }
                            };
                        }
                    };
                    try {
                        for (x of it2) {}
                    } catch (e) {
                        caught2 = e.message;
                    }
                    closed2 + "|" + caught2
                "#))
                .unwrap();
            assert_eq!(s.display(out), "true|has-boom");
            assert_eq!(st.events.borrow().as_slice(), &["has:x"]);
        });
    });
}

#[test]
fn array_push_invokes_host_set_trap_on_prototype_chain() {
    struct State {
        sets: RefCell<Vec<String>>,
    }

    fn trap_set(cx: &RawCx, target: Local, key: PropertyKey, value: Local, _recv: Local) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let v = s.root(value);
            let st = s.host_data::<State>(t).unwrap();
            let ks = s.key_string(k).unwrap_or_default();
            st.sets.borrow_mut().push(format!("set:{ks}={}", s.display(v)));
            Ok(true)
        })
    }

    // 1. Cold & JIT-warmed push on an array whose own prototype is H, AND
    //    after late `Object.setPrototypeOf(Array.prototype, H)`.
    let mut vm = Vm::new();
    let st = Rc::new(State { sets: RefCell::new(Vec::new()) });
    vm.with_handles(|s| {
        let cls = s.register_class(HostClassSpec {
            name: "ArrayProtoSetTrap",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps { set: Some(trap_set), ..HostTraps::default() },
            trap_order: TrapOrder::TrapsFirst,
        });
        let h = s.new_host_object(&cls, Rc::clone(&st)).unwrap();
        let g = s.global_object();
        let hk = s.intern("H");
        s.define_own_property_ordinary(
            g,
            ScopedPropertyKey::Name(hk),
            &ScopedPropertyDescriptor::data(h, true, true, true),
        )
        .unwrap();

        // Warm up JIT inline `array_push` + `PushCache` on plain arrays first.
        s.run(&js(r#"
            function doPush(a, v) { return a.push(v); }
            for (let i = 0; i < 2000; i++) {
                const tmp = [];
                doPush(tmp, i);
                doPush(tmp, i + 1);
            }
        "#))
            .unwrap();
        assert!(st.sets.borrow().is_empty());

        // Single array whose own prototype is H (Array.prototype still plain):
        // JIT inline `array_push` must exit via `rt_array_push` and invoke H's `set` trap.
        s.run(&js(r#"
            const ownExotic = [];
            Object.setPrototypeOf(ownExotic, H);
            Array.prototype.push.call(ownExotic, 77);
            const sub = Object.create(H);
            Object.setPrototypeOf(ownExotic, Array.prototype);
            const arrProtoSub = Object.create(H);
            Object.defineProperty(arrProtoSub, "push", { value: Array.prototype.push });
            const a2 = [];
            Object.setPrototypeOf(a2, arrProtoSub);
            doPush(a2, 88);
        "#))
            .unwrap();
        assert_eq!(st.sets.borrow().as_slice(), &["set:0=77", "set:0=88"]);

        // Now attach H to Array.prototype after `doPush` and `PushCache` were already warmed.
        st.sets.borrow_mut().clear();
        let out = s
            .run(&js(r#"
                Object.setPrototypeOf(Array.prototype, H);
                const fresh = [];
                const len1 = fresh.push(1);
                const fresh2 = [];
                const len2 = doPush(fresh2, 2);
                [len1, fresh.hasOwnProperty(0), len2, fresh2.hasOwnProperty(0)].join("|")
            "#))
            .unwrap();
        assert_eq!(s.display(out), "1|false|1|false");
        assert_eq!(st.sets.borrow().as_slice(), &["set:0=1", "set:0=2"]);
    });
}

#[test]
fn scoped_property_key_name_atoms_survive_gc_and_atom_reuse() {
    struct TrapState {
        saw: RefCell<Option<String>>,
    }

    fn trap_get(cx: &RawCx, target: Local, key: PropertyKey, _recv: Local) -> Result<Local> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let st = s.host_data::<TrapState>(t).unwrap();
            // Force multiple collections + dynamic atom churn while holding `k` in this scope.
            s.run(&js(r#"
                for (let round = 0; round < 3; round++) {
                    const o = {};
                    for (let i = 0; i < 600; i++) o["t" + round + "_" + i] = i;
                }
            "#))
                .map_err(|e| s.rethrow(e))?;
            s.collect_garbage();
            s.run(&js(r#"
                const o = {};
                for (let i = 0; i < 600; i++) o["after_" + i] = i;
            "#))
                .map_err(|e| s.rethrow(e))?;
            s.collect_garbage();
            *st.saw.borrow_mut() = s.key_string(k);
            Ok(Local::from(123))
        })
    }

    let mut vm = Vm::new();
    let st = Rc::new(TrapState { saw: RefCell::new(None) });
    vm.with_handles(|s| {
        // 1. Key obtained via `own_property_keys` survives deletion, multiple GCs, and atom reuse.
        let obj = s.run(&js("({ ['dyn' + 'KeyProbe']: 1 })")).unwrap();
        let keys = s.own_property_keys(obj).unwrap();
        assert_eq!(keys.len(), 1);
        let k = keys[0];
        assert_eq!(s.key_string(k).as_deref(), Some("dynKeyProbe"));

        // Delete the property, churn dynamic property names, and run multiple GCs.
        s.delete_own_property_ordinary(obj, k).unwrap();
        for round in 0..4 {
            s.collect_garbage();
            s.run(&js(&format!(
                "(() => {{ const o = {{}}; for (let i = 0; i < 800; i++) o['r{round}_' + i] = i; }})()"
            )))
            .unwrap();
        }
        s.collect_garbage();
        assert_eq!(s.key_string(k).as_deref(), Some("dynKeyProbe"));

        // 2. Key obtained via `to_property_key` also stays rooted in the scope.
        let dyn_str = s.run(&js("'toProp' + 'KeyProbe'")).unwrap();
        let pk = s.to_property_key(dyn_str).unwrap();
        for round in 0..3 {
            s.collect_garbage();
            s.run(&js(&format!(
                "(() => {{ const o = {{}}; for (let i = 0; i < 600; i++) o['p{round}_' + i] = i; }})()"
            )))
            .unwrap();
        }
        s.collect_garbage();
        assert_eq!(s.key_string(pk).as_deref(), Some("toPropKeyProbe"));

        // 3. Key rooted via `root_key` inside a trap survives GC + atom churn inside the trap.
        let cls = s.register_class(HostClassSpec {
            name: "TrapKeyRoot",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps { get: Some(trap_get), ..HostTraps::default() },
            trap_order: TrapOrder::TrapsFirst,
        });
        let h = s.new_host_object(&cls, Rc::clone(&st)).unwrap();
        let g = s.global_object();
        let hk = s.intern("hostObj");
        s.define_own_property_ordinary(
            g,
            ScopedPropertyKey::Name(hk),
            &ScopedPropertyDescriptor::data(h, true, true, true),
        )
        .unwrap();
        let out = s.run(&js("hostObj['trap' + 'DynKey']")).unwrap();
        assert_eq!(s.display(out), "123");
        assert_eq!(st.saw.borrow().as_deref(), Some("trapDynKey"));
    });
}

#[test]
fn lazy_resolve_global_keeps_jit_compilation_for_global_assignments() {
    struct State {
        resolved: RefCell<Vec<String>>,
    }

    fn trap_resolve(cx: &RawCx, target: Local, key: PropertyKey) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let st = s.host_data::<State>(t).unwrap();
            let name = s.key_string(k).unwrap_or_default();
            if name == "lazyVal" {
                st.resolved.borrow_mut().push(name);
                let v = s.root(Local::from(500));
                s.define_own_property_ordinary(t, k, &ScopedPropertyDescriptor::data(v, true, true, true))
                    .map_err(|e| s.rethrow(e))?;
                return Ok(true);
            }
            Ok(false)
        })
    }

    let mut vm = Vm::new();
    let st = Rc::new(State { resolved: RefCell::new(Vec::new()) });
    vm.with_handles(|s| {
        let cls = s.register_class(HostClassSpec {
            name: "LazyJitGlobal",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps { resolve: Some(trap_resolve), ..HostTraps::default() },
            trap_order: TrapOrder::PrototypeFirst,
        });
        let realm = s.create_realm_with_host_global(&cls, Rc::clone(&st)).unwrap();
        s.with_realm(realm, |s| {
            let out = s
                .run(&js(r#"
                    var counter = 0;
                    function bump(n) {
                        counter = n + 1;
                        return counter;
                    }
                    let sum = 0;
                    for (let i = 0; i < 3000; i++) sum += bump(i);
                    // Also assign a cold unresolved name inside a warm function.
                    function assignCold(flag, v) {
                        let acc = 0;
                        for (let i = 0; i < 100; i++) acc += i;
                        if (flag) lazyVal = v;
                        return acc;
                    }
                    for (let i = 0; i < 500; i++) assignCold(false, 0);
                    assignCold(true, 999);
                    [counter, sum, lazyVal].join("|")
                "#))
                .unwrap();
            assert_eq!(s.display(out), "3000|4501500|999");
            assert_eq!(st.resolved.borrow().as_slice(), &["lazyVal"]);
        });
    });
}

#[test]
fn for_in_skips_deleted_properties_on_exotic_prototype_chains() {
    struct State {
        has_calls: RefCell<usize>,
        keys: RefCell<Vec<String>>,
    }

    fn trap_has(cx: &RawCx, target: Local, _key: PropertyKey) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let st = s.host_data::<State>(t).unwrap();
            *st.has_calls.borrow_mut() += 1;
            Err(Error::type_error("has trap must not be called by for..in"))
        })
    }

    fn trap_own_keys(cx: &RawCx, target: Local) -> Result<Vec<PropertyKey>> {
        cx.scope(|s| {
            let t = s.root(target);
            let st = s.host_data::<State>(t).unwrap();
            let ks: Vec<PropertyKey> = st.keys.borrow().iter().map(|name| PropertyKey::Name(s.intern(name))).collect();
            Ok(ks)
        })
    }

    fn trap_gop(cx: &RawCx, target: Local, key: PropertyKey) -> Result<Option<PropertyDescriptor>> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let st = s.host_data::<State>(t).unwrap();
            let name = s.key_string(k).unwrap_or_default();
            if st.keys.borrow().iter().any(|x| x == &name) {
                return Ok(Some(PropertyDescriptor::data(Local::from(1), true, true, true)));
            }
            Ok(None)
        })
    }

    fn trap_delete(cx: &RawCx, target: Local, key: PropertyKey) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let st = s.host_data::<State>(t).unwrap();
            let name = s.key_string(k).unwrap_or_default();
            st.keys.borrow_mut().retain(|x| x != &name);
            Ok(true)
        })
    }

    let mut vm = Vm::new();
    let st = Rc::new(State { has_calls: RefCell::new(0), keys: RefCell::new(Vec::new()) });
    vm.with_handles(|s| {
        let cls = s.register_class(HostClassSpec {
            name: "ForInExotic",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps {
                has: Some(trap_has),
                own_keys: Some(trap_own_keys),
                get_own_property: Some(trap_gop),
                delete: Some(trap_delete),
                ..HostTraps::default()
            },
            trap_order: TrapOrder::TrapsFirst,
        });
        let exotic = s.new_host_object(&cls, Rc::clone(&st)).unwrap();
        let g = s.global_object();
        let ek = s.intern("exotic");
        s.define_own_property_ordinary(
            g,
            ScopedPropertyKey::Name(ek),
            &ScopedPropertyDescriptor::data(exotic, true, true, true),
        )
        .unwrap();

        // 1. Ordinary object inheriting from an empty exotic host prototype:
        //    deleting `o.b` during iteration skips `b` without invoking `has`.
        let out = s
            .run(&js(r#"
                const o = Object.create(exotic);
                o.a = 1;
                o.b = 2;
                const seen = [];
                for (const k in o) {
                    seen.push(k);
                    delete o.b;
                }
                seen.join(",")
            "#))
            .unwrap();
        assert_eq!(s.display(out), "a");
        assert_eq!(*st.has_calls.borrow(), 0);

        // 2. Iterating directly over `exotic` and deleting a pending virtual key.
        st.keys.borrow_mut().extend(["p".to_owned(), "q".to_owned()]);
        let out = s
            .run(&js(r#"
                const seen2 = [];
                for (const k in exotic) {
                    seen2.push(k);
                    delete exotic.q;
                }
                seen2.join(",")
            "#))
            .unwrap();
        assert_eq!(s.display(out), "p");
        assert_eq!(*st.has_calls.borrow(), 0);
    });
}

#[test]
fn object_freeze_skips_vanished_key_without_calling_define_own_property() {
    struct State {
        defined: RefCell<Vec<String>>,
    }

    fn trap_prevent(_cx: &RawCx, _target: Local) -> Result<bool> {
        Ok(true)
    }

    fn trap_own_keys(cx: &RawCx, _target: Local) -> Result<Vec<PropertyKey>> {
        cx.scope(|s| Ok(vec![PropertyKey::Name(s.intern("present")), PropertyKey::Name(s.intern("vanished"))]))
    }

    fn trap_gop(cx: &RawCx, _target: Local, key: PropertyKey) -> Result<Option<PropertyDescriptor>> {
        cx.scope(|s| {
            let k = s.root_key(key);
            if s.key_string(k).as_deref() == Some("present") {
                return Ok(Some(PropertyDescriptor::data(Local::from(1), true, true, true)));
            }
            Ok(None)
        })
    }

    fn trap_define(cx: &RawCx, target: Local, key: PropertyKey, _desc: &PropertyDescriptor) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let st = s.host_data::<State>(t).unwrap();
            st.defined.borrow_mut().push(s.key_string(k).unwrap_or_default());
            Ok(true)
        })
    }

    let mut vm = Vm::new();
    let st = Rc::new(State { defined: RefCell::new(Vec::new()) });
    vm.with_handles(|s| {
        let cls = s.register_class(HostClassSpec {
            name: "VanishingFreezeHost",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps {
                prevent_extensions: Some(trap_prevent),
                own_keys: Some(trap_own_keys),
                get_own_property: Some(trap_gop),
                define_own_property: Some(trap_define),
                ..HostTraps::default()
            },
            trap_order: TrapOrder::TrapsFirst,
        });
        let h = s.new_host_object(&cls, Rc::clone(&st)).unwrap();
        let g = s.global_object();
        let hk = s.intern("host");
        s.define_own_property_ordinary(
            g,
            ScopedPropertyKey::Name(hk),
            &ScopedPropertyDescriptor::data(h, true, true, true),
        )
        .unwrap();

        s.run(&js("Object.freeze(host)")).unwrap();
        assert_eq!(st.defined.borrow().as_slice(), &["present"]);
    });
}

#[test]
fn callable_host_object_wrapped_in_proxy_respects_is_array_in_to_string() {
    #[derive(Clone, Copy)]
    enum Mode {
        True,
        False,
        Throw,
    }

    struct State {
        mode: RefCell<Mode>,
    }

    fn trap_call(_cx: &RawCx, _call: &cloison::cx::HostCall) -> Result<Local> {
        Ok(Local::from(7))
    }

    fn trap_is_array(cx: &RawCx, target: Local) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let st = s.host_data::<State>(t).unwrap();
            match *st.mode.borrow() {
                Mode::True => Ok(true),
                Mode::False => Ok(false),
                Mode::Throw => Err(Error::range_error("is-array-boom")),
            }
        })
    }

    let mut vm = Vm::new();
    let st = Rc::new(State { mode: RefCell::new(Mode::True) });
    vm.with_handles(|s| {
        let cls = s.register_class(HostClassSpec {
            name: "CallableArrayHost",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps { call: Some(trap_call), is_array: Some(trap_is_array), ..HostTraps::default() },
            trap_order: TrapOrder::TrapsFirst,
        });
        let h = s.new_host_object(&cls, Rc::clone(&st)).unwrap();
        let g = s.global_object();
        let hk = s.intern("host");
        s.define_own_property_ordinary(
            g,
            ScopedPropertyKey::Name(hk),
            &ScopedPropertyDescriptor::data(h, true, true, true),
        )
        .unwrap();

        let out = s
            .run(&js(r#"
                const p = new Proxy(host, {});
                const pp = new Proxy(p, {});
                [
                    typeof p,
                    p(),
                    Array.isArray(p),
                    Object.prototype.toString.call(host),
                    Object.prototype.toString.call(p),
                    Object.prototype.toString.call(pp),
                ].join("|")
            "#))
            .unwrap();
        assert_eq!(s.display(out), "function|7|true|[object Array]|[object Array]|[object Array]");

        *st.mode.borrow_mut() = Mode::False;
        let out =
            s.run(&js("[Object.prototype.toString.call(host), Object.prototype.toString.call(p)].join('|')")).unwrap();
        assert_eq!(s.display(out), "[object Function]|[object Function]");

        *st.mode.borrow_mut() = Mode::Throw;
        let err = s.run(&js("Object.prototype.toString.call(p)")).unwrap_err();
        assert!(err.message().contains("is-array-boom"), "got: {}", err.message());
    });
}

// ---- A WindowProxy as a realm's global `this` ----

/// `dynamic_prototype_forwarding_window_proxy_and_cycle_guard` above builds
/// the forwarding class; this one puts it where a browser puts it, in front
/// of the realm's global, so that `this` and `globalThis` are the proxy and
/// the Window stays the storage the bindings live on. Navigating is swapping
/// slot 0: the proxy's identity never changes, which is the whole reason a
/// WindowProxy exists.
#[test]
fn a_window_proxy_is_the_realms_global_this_and_survives_navigation() {
    struct Forwarder;

    fn fwd_get(cx: &RawCx, target: Local, key: PropertyKey, _recv: Local) -> Result<Local> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let window = s.host_slot(t, 0);
            let kv = s.key_to_value(k);
            let v = s.get_keyed(window, kv).map_err(|e| s.rethrow(e))?;
            Ok(s.unrooted(v))
        })
    }

    fn fwd_set(cx: &RawCx, target: Local, key: PropertyKey, val: Local, _recv: Local) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let v = s.root(val);
            let window = s.host_slot(t, 0);
            let kv = s.key_to_value(k);
            s.set_keyed(window, kv, v).map_err(|e| s.rethrow(e))?;
            Ok(true)
        })
    }

    fn fwd_has(cx: &RawCx, target: Local, key: PropertyKey) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let window = s.host_slot(t, 0);
            let kv = s.key_to_value(k);
            s.has_property(window, kv).map_err(|e| s.rethrow(e))
        })
    }

    fn fwd_get_proto(cx: &RawCx, target: Local) -> Result<Local> {
        cx.scope(|s| {
            let t = s.root(target);
            let window = s.host_slot(t, 0);
            let p = s.get_prototype(window).map_err(|e| s.rethrow(e))?;
            Ok(s.unrooted(p))
        })
    }

    let mut vm = Vm::new();
    vm.set_gc_evacuate_all();
    vm.set_tier_back_edges(1);
    vm.with_handles(|s| {
        let cls = s.register_class(HostClassSpec {
            name: "WindowProxy",
            slots: 1,
            proto: ProtoPolicy::Null,
            finalize: None,
            traps: HostTraps {
                get: Some(fwd_get),
                set: Some(fwd_set),
                has: Some(fwd_has),
                get_prototype: Some(fwd_get_proto),
                ..HostTraps::default()
            },
            trap_order: TrapOrder::TrapsFirst,
        });

        let realm = s.create_realm();
        s.with_realm(realm, |s| {
            // The proxy forwards to this realm's global object, which stays
            // the storage. No host root of the proxy's own outlives this
            // scope; the realm's receiver field and the `globalThis` the
            // engine defines on the Window keep it from here. The field on
            // its own is `the_receiver_field_alone_keeps_the_receiver_and_\
            // follows_its_move` in tests/handles.rs, which cuts the
            // property too.
            s.scope(|s, _| {
                let window = s.global_object();
                let proxy = s.new_host_object(&cls, Rc::new(Forwarder)).unwrap();
                s.set_host_slot(proxy, 0, window);
                s.set_global_this(realm, proxy).unwrap();
            });

            // `this`, `globalThis` and a sloppy call's receiver are all the
            // proxy, in the interpreter and once compiled; a strict
            // function's `this` is still undefined; `var`s reach the host
            // through the trap and top-level lexicals stay off it.
            let r = s
                .run(&js(r#"
                    $262.gc();
                    var visibleBinding = 23;
                    let hiddenBinding = 17;
                    function sloppy() { return this; }
                    function strict() { 'use strict'; return this; }
                    let ok = this === globalThis && sloppy() === globalThis &&
                        sloppy.call(null) === globalThis && strict() === undefined &&
                        globalThis.visibleBinding === 23 &&
                        globalThis.hiddenBinding === undefined &&
                        globalThis.globalThis === globalThis &&
                        hiddenBinding === 17 &&
                        'visibleBinding' in globalThis;
                    for (let i = 0; i < 3000; ++i) ok = ok && sloppy() === globalThis;
                    ok && (0, eval)('this === globalThis')
                "#))
                .unwrap();
            assert_eq!(s.display(r), "true");

            // A write through the receiver lands on the Window, so a bare
            // name reads it back.
            let r = s.run(&js("globalThis.written = 7; written")).unwrap();
            assert_eq!(s.display(r), "7");

            // Navigate: the proxy keeps its identity while what it forwards
            // to changes, and compiled code sees the new Window.
            let proxy = s.run(&js("globalThis")).unwrap();
            let other = s.run(&js("({ visibleBinding: 'navigated', sloppy() { return this; } })")).unwrap();
            s.set_host_slot(proxy, 0, other);
            let r = s
                .run(&js(r#"
                    $262.gc();
                    let navigated = globalThis === this && globalThis.visibleBinding === 'navigated';
                    for (let i = 0; i < 3000; ++i) navigated = navigated && globalThis.visibleBinding === 'navigated';
                    navigated
                "#))
                .unwrap();
            assert_eq!(s.display(r), "true");
        });

        // The realm that was current all along is untouched by any of it.
        let outer = s.run(&js("this === globalThis && typeof visibleBinding === 'undefined'")).unwrap();
        assert_eq!(s.display(outer), "true");
    });
}

/// A receiver goes in before any script runs, which for a realm whose global
/// is a host object means the define of `globalThis` reaches that object's
/// own trap with no JavaScript on the stack. The host-aware door is the one
/// that sets a frame up for it.
#[test]
fn a_receiver_can_be_installed_on_a_host_global_before_any_script_runs() {
    struct Globals {
        defines: Cell<u32>,
    }

    fn trap_define(cx: &RawCx, target: Local, key: PropertyKey, desc: &PropertyDescriptor) -> Result<bool> {
        cx.scope(|s| {
            let t = s.root(target);
            let k = s.root_key(key);
            let d = s.root_descriptor(*desc);
            if let Some(st) = s.host_data::<Globals>(t) {
                st.defines.set(st.defines.get() + 1);
            }
            s.define_own_property_ordinary(t, k, &d).map_err(|e| s.rethrow(e))
        })
    }

    let mut vm = Vm::new();
    let state = Rc::new(Globals { defines: Cell::new(0) });
    vm.with_handles(|s| {
        let cls = s.register_class(HostClassSpec {
            name: "HostGlobal",
            slots: 0,
            proto: ProtoPolicy::ObjectPrototype,
            finalize: None,
            traps: HostTraps { define_own_property: Some(trap_define), ..HostTraps::default() },
            trap_order: TrapOrder::TrapsFirst,
        });
        let realm = s.create_realm_with_host_global(&cls, Rc::clone(&state)).unwrap();
        let receiver = s.with_realm(realm, |s| s.run(&js("({ tag: 'receiver' })")).unwrap());
        let before = state.defines.get();
        s.set_global_this(realm, receiver).unwrap();
        assert!(state.defines.get() > before, "the global's define trap did not run");
        s.with_realm(realm, |s| {
            let r = s.run(&js("[this === globalThis, this.tag].join(',')")).unwrap();
            assert_eq!(s.display(r), "true,receiver");
        });
    });
}
