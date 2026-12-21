//! Handle scopes (#369): values the host holds rooted until the scope
//! ends, across runs, operations and moving collections.

use cloison::handles::ScopedPropertyKey;
use cloison::vm::{Global, Local, Vm};
use std::panic::{AssertUnwindSafe, catch_unwind};

fn js(src: &str) -> cloison::asm::Checked {
    cloison::js::compile(src).unwrap()
}

/// JavaScript that allocates, and collects in full twice.
const CHURN: &str = "for (var i = 0; i < 2e5; i++) var x = {i: [i]}; $262.gc(); $262.gc();";

/// A cell's address as a number no conservative scan can mistake for a
/// reference to that cell: every bit flipped, which lands far outside
/// the heap, where `Heap::contains` turns the word away before any
/// metadata is read. A word anywhere *inside* a cell's extent is a
/// conservative root and pins it -- `Heap::cell_containing` resolves
/// interior pointers, and the default `CLOISON_GC_NO_NATIVE_ROOTS=pin`
/// pins what they point into -- so a test that kept a bare address
/// across a collection would hold the very object it watches in place.
/// Setting the low bit is no help: alignment is exactly what keeps such
/// a word inside the same cell. `black_box` keeps the comparison from
/// being rewritten back into one over the raw addresses. Whether the
/// compiler leaves a scanned frame holding such a word is its own
/// business: on arm64 it did and on x86-64 it did not, which is how
/// nightly caught this.
fn watched(bits: u64) -> u64 {
    std::hint::black_box(!bits)
}

/// Whether cells move at all: `CLOISON_GC_NO_NATIVE_ROOTS=drop`, which
/// CI runs this suite under as well, turns evacuation off (nothing is
/// pinned there, so nothing may move), and the tests that watch an
/// object travel have nothing to watch. What they check of it after the
/// move they still check.
fn moves() -> bool {
    std::env::var("CLOISON_GC_NO_NATIVE_ROOTS").as_deref() != Ok("drop")
}

/// An object only a scoped local holds is moved by an evacuating
/// collection (its address before and after, the instrumentation), and
/// read where it went: its fields, and its identity (a function marks
/// it, the local reads the mark). The slots' vector reallocates
/// meanwhile, many times. Under each way of evacuating: a full
/// collection's, and a concurrent cycle's.
#[test]
fn a_scoped_local_follows_its_object_as_it_moves() {
    for cycles in [false, true] {
        let mut vm = Vm::new();
        if cycles {
            vm.set_gc_evacuate_cycles();
        } else {
            vm.set_gc_evacuate_all();
        }
        vm.with_handles(|s| {
            let o = s.run(&js("({tag: 'held', n: [1, 2, 3]})")).unwrap();
            let at = watched(s.unrooted(o).to_bits());
            // (Slots enough to reallocate the vector, from its few: each
            // `root` a slot.)
            let start = s.handle_depth();
            for i in 0..100_000 {
                s.root(Local::from(i));
            }
            assert!(s.handle_depth() >= start + 100_000);
            for _ in 0..3 {
                s.run(&js(CHURN)).unwrap();
            }
            if moves() {
                assert_ne!(watched(s.unrooted(o).to_bits()), at, "cycles {cycles}: not moved");
            }
            let (tag, n, mark) = (s.intern("tag"), s.intern("n"), s.intern("mark"));
            let t = s.get(o, tag).unwrap();
            assert_eq!(s.display(t), "held");
            let list = s.get(o, n).unwrap();
            let two = s.root(Local::from(2));
            let third = s.get_keyed(list, two).unwrap();
            assert_eq!(s.to_number(third).unwrap(), 3.0);
            let f = s.run(&js("(function (o) { o.mark = 'marked'; })")).unwrap();
            let undefined = s.root(Local::UNDEFINED);
            s.call(f, undefined, &[o]).unwrap();
            let m = s.get(o, mark).unwrap();
            assert_eq!(s.display(m), "marked");
        });
        vm.verify_heap();
        assert_eq!(vm.handle_depth(), 0);
    }
}

/// Values of a scope stay valid through runs and operations that run
/// JavaScript, which ends every `Local` (#365): many live at once.
#[test]
fn scoped_locals_outlive_operations() {
    let mut vm = Vm::new();
    vm.with_handles(|s| {
        let a = s.run(&js("({get x() { for (var i = 0; i < 1e5; i++) var t = {i: [i]}; return 'X'; }})")).unwrap();
        let b = s.string("b").unwrap();
        let x = s.intern("x");
        let got = s.get(a, x).unwrap();
        s.run(&js(CHURN)).unwrap();
        let again = s.get(a, x).unwrap();
        assert_eq!((s.display(got), s.display(again), s.display(b)), ("X".into(), "X".into(), "b".into()));
        // A `Local` of the API before, rooted, and given back.
        let l = s.unrooted(b);
        let r = s.root(l);
        s.run(&js("1")).unwrap();
        assert_eq!(s.string_of(r).as_deref(), Some("b"));
    });
}

/// Nested scopes drop their values as they end, on return and on
/// unwinding; `escape_scope` keeps one in the outer scope, in a slot
/// below the inner one's; the outer scope's values are the inner's
/// through `Lift`.
#[test]
fn nested_scopes_release_their_roots() {
    let mut vm = Vm::new();
    vm.with_handles(|s| {
        let make = js("({n: 1})");
        let o = s.run(&make).unwrap();
        let depth = s.handle_depth();
        let n = s.intern("n");
        for round in 0..1000 {
            s.scope(|inner, up| {
                let o = up.lift(o);
                let v = inner.get(o, n).unwrap();
                let w = inner.run(&make).unwrap();
                assert_eq!(inner.to_number(v).unwrap(), 1.0, "{round}");
                let _ = w;
            });
            assert_eq!(s.handle_depth(), depth);
        }
        let kept = s
            .escape_scope(|inner, up| {
                for _ in 0..100 {
                    inner.run(&make).unwrap();
                }
                inner.get(up.lift(o), n)
            })
            .unwrap();
        assert_eq!(s.handle_depth(), depth + 1);
        s.run(&js(CHURN)).unwrap();
        assert_eq!(s.display(kept), "1");
        // What an inner scope threw, its value with it. (The run's
        // value above took a slot too.)
        let before = s.handle_depth();
        let e = s.escape_scope(|inner, _| inner.run(&js("throw {why: 'inner'}"))).unwrap_err();
        assert_eq!(s.handle_depth(), before + 1);
        let why = s.intern("why");
        let w = s.get(e.thrown().unwrap(), why).unwrap();
        assert_eq!(s.display(w), "inner");
        // Unwinding out of an inner scope, caught in the outer.
        let before = s.handle_depth();
        let r = catch_unwind(AssertUnwindSafe(|| {
            s.scope(|inner, _| {
                for _ in 0..10 {
                    inner.run(&make).unwrap();
                }
                panic!("unwinding");
            })
        }));
        assert!(r.is_err());
        assert_eq!(s.handle_depth(), before);
        let again = s.get(o, n).unwrap();
        assert_eq!(s.display(again), "1");
    });
    assert_eq!(vm.handle_depth(), 0);
    // And out of the outer one: the VM goes on, no root left.
    let r = catch_unwind(AssertUnwindSafe(|| {
        vm.with_handles(|s| {
            s.run(&js("[1, 2, 3]")).unwrap();
            panic!("unwinding");
        })
    }));
    assert!(r.is_err());
    assert_eq!(vm.handle_depth(), 0);
    assert_eq!(cloison::vm::display(vm.run(&js("1 + 1")).unwrap(), &vm), "2");
}

/// The values a scope held are let go as it ends: a collection then frees
/// them (`WeakRef`s tell), where it kept them while it was open.
#[test]
fn a_scope_ends_its_roots() {
    let mut vm = Vm::new();
    vm.run(&js("var refs = [];")).unwrap();
    let make = js("(function () { var o = {big: new Array(1000).fill(1)}; refs.push(new WeakRef(o)); return o; })()");
    let alive = js("$262.gc(); $262.gc(); refs.filter(function (r) { return r.deref() !== undefined; }).length");
    let count = |vm: &mut Vm| cloison::vm::display(vm.run(&alive).unwrap(), vm).parse::<u32>().unwrap();
    vm.with_handles(|s| {
        for _ in 0..50 {
            s.run(&make).unwrap();
        }
        let n = s.run(&alive).unwrap();
        assert_eq!(s.display(n), "50");
    });
    let left = count(&mut vm);
    // (0 here, under each `CLOISON_GC_*` and with the JIT off: the native
    // stack is scanned conservatively, so one or two may stay.)
    assert!(left <= 2, "{left} of 50 alive");
}

/// A `Global` is the way out of a scope and back into another; another
/// VM's is refused, even where its slot number is one of this VM's.
#[test]
fn globals_cross_scopes_of_their_vm_only() {
    let mut vm = Vm::new();
    let mut other = Vm::new();
    let kept: Global = vm.with_handles(|s| {
        let o = s.run(&js("({k: 'v'})")).unwrap();
        s.persist(o)
    });
    let theirs = other.with_handles(|s| {
        let o = s.run(&js("({k: 'theirs'})")).unwrap();
        s.persist(o)
    });
    vm.run(&js(CHURN)).unwrap();
    vm.with_handles(|s| {
        let o = s.local(&kept);
        let k = s.intern("k");
        let v = s.get(o, k).unwrap();
        assert_eq!(s.display(v), "v");
        assert!(catch_unwind(AssertUnwindSafe(|| s.local(&theirs))).is_err());
    });
    drop(other);
    vm.with_handles(|s| assert!(catch_unwind(AssertUnwindSafe(|| s.local(&theirs))).is_err()));
    // A stale `Local` is refused as it would be anywhere (#365).
    let stale = vm.global_object();
    vm.run(&js("1")).unwrap();
    vm.with_handles(|s| assert!(catch_unwind(AssertUnwindSafe(|| s.root(stale))).is_err()));
}

/// What a scope's operation throws is a value of the scope's, rooted:
/// read after more JavaScript and a moving collection, its full message
/// made from it at any time in the scope, and an owned `Error` out of it.
#[test]
fn thrown_values_are_scoped_locals() {
    let mut vm = Vm::new();
    vm.set_gc_evacuate_all();
    let error = vm.with_handles(|s| {
        let e = s.run(&js("var e = new RangeError('no'); e.code = 7; e.toString = function () { return 'own ' + this.code; }; throw e")).unwrap_err();
        assert_eq!(e.message(), "RangeError: no");
        let thrown = e.thrown().unwrap();
        let at = watched(s.unrooted(thrown).to_bits());
        s.run(&js(CHURN)).unwrap();
        if moves() {
            assert_ne!(watched(s.unrooted(thrown).to_bits()), at, "not moved");
        }
        let code = s.intern("code");
        let c = s.get(thrown, code).unwrap();
        assert_eq!(s.to_number(c).unwrap(), 7.0);
        let class = s.run(&js("RangeError")).unwrap();
        assert!(s.instance_of(thrown, class).unwrap());
        // (Its `toString` runs: the error is no VM's last any more.)
        assert_eq!(s.error_message(&e), "own 7");
        // An operation's error, a primitive thrown, the VM's own.
        let o = s.run(&js("({get x() { throw 'from a getter'; }})")).unwrap();
        let x = s.intern("x");
        let e2 = s.get(o, x).unwrap_err();
        assert_eq!(s.display(e2.thrown().unwrap()), "from a getter");
        let own = s.run(&js("null.x")).unwrap_err();
        assert!(own.thrown().is_none() && own.message().starts_with("TypeError"));
        s.owned_error(e)
    });
    assert_eq!(error.0, "own 7");
    assert!(error.1.is_none());
}

/// Each operation of the scope, once.
#[test]
fn scope_operations() {
    let mut vm = Vm::new();
    vm.with_handles(|s| {
        let o = s.run(&js("({a: 1, b: 2})")).unwrap();
        let (a, c) = (s.intern("a"), s.intern("c"));
        let three = s.root(Local::from(3));
        s.set(o, c, three).unwrap();
        let key = s.string("b").unwrap();
        assert!(s.has_property(o, key).unwrap());
        assert!(s.delete_property(o, key).unwrap());
        assert!(!s.has_property(o, key).unwrap());
        let keys = s.for_in_keys(o).unwrap();
        let join = s.intern("join");
        let f = s.get(keys, join).unwrap();
        let text = s.call(f, keys, &[]).unwrap();
        assert_eq!(s.display(text), "a,c");
        let t = s.type_of(o);
        assert_eq!(s.display(t), "object");
        let v = s.get(o, a).unwrap();
        assert_eq!(s.to_number(v).unwrap(), 1.0);
        let null = s.root(Local::NULL);
        let bare = s.object(null);
        assert!(s.get(bare, a).is_ok());
        let array = s.run(&js("Array")).unwrap();
        let ten = s.root(Local::from(10));
        let made = s.construct(array, &[ten]).unwrap();
        let length = s.intern("length");
        let n = s.get(made, length).unwrap();
        assert_eq!(s.to_number(n).unwrap(), 10.0);
        let max = s.run(&js("Math.max")).unwrap();
        let undefined = s.root(Local::UNDEFINED);
        let args: Vec<_> = (0..20).map(|i| s.root(Local::from(i))).collect();
        let m = s.call(max, undefined, &args).unwrap();
        assert_eq!(s.display(m), "19");
        let g = s.global_object();
        let mathname = s.intern("Math");
        assert!(s.get(g, mathname).is_ok());
        let units: Vec<u16> = "é\u{1F600}".encode_utf16().collect();
        let u = s.string_utf16(&units).unwrap();
        assert_eq!(s.string_units(u).as_deref(), Some(&units[..]));
        assert_eq!(s.string_of(u).as_deref(), Some("é\u{1F600}"));
        assert!(s.string_of(o).is_none());
        let owned = s.run_owned(js("'owned'")).unwrap();
        assert_eq!(s.display(owned), "owned");
    });
}

/// A name that spells a canonical array index is the element of that
/// index, as JavaScript reads `o["0"]`: the named operations and the
/// keyed ones answer the same thing, over an array, a plain object with
/// an integer-named own property, a typed array, a string object and a
/// proxy. The named ones answered `undefined` for every index-like name
/// until this was fixed, so a host interning a property name -- which is
/// what a generated binding layer does -- got no element, no error and no
/// way to tell. A name that only looks like an index stays a name.
#[test]
fn a_named_operation_reaches_an_index_like_key() {
    let mut vm = Vm::new();
    vm.with_handles(|s| {
        let (zero, one) = (s.intern("0"), s.intern("1"));
        for (src, want) in [
            ("[10, 20, 30]", "10"),
            ("({0: 'own', 1: 'next'})", "own"),
            ("new Uint8Array([10, 20])", "10"),
            ("new String('ab')", "a"),
        ] {
            let o = s.run(&js(src)).unwrap();
            let named = s.get(o, zero).unwrap();
            let key = s.string("0").unwrap();
            let keyed = s.get_keyed(o, key).unwrap();
            assert_eq!(s.display(named), want, "{src}: no element for the name \"0\"");
            assert_eq!(s.display(named), s.display(keyed), "{src}: the two doors disagree");
        }

        // A named set reaches the element, and JavaScript sees it: the
        // array's own, and a typed array's through its conversion.
        let a = s.run(&js("[10, 20, 30]")).unwrap();
        let ninetynine = s.root(Local::from(99));
        s.set(a, one, ninetynine).unwrap();
        let back = s.get(a, one).unwrap();
        assert_eq!(s.to_number(back).unwrap(), 99.0);
        let read = s.run(&js("(function (a) { return a[1] + ',' + a.length; })")).unwrap();
        let undefined = s.root(Local::UNDEFINED);
        let seen = s.call(read, undefined, &[a]).unwrap();
        assert_eq!(s.display(seen), "99,3");
        let five = s.intern("5");
        s.set(a, five, ninetynine).unwrap();
        let seen = s.call(read, undefined, &[a]).unwrap();
        assert_eq!(s.display(seen), "99,6", "a named set past the end grows the array");
        let t = s.run(&js("new Uint8Array([10, 20])")).unwrap();
        s.set(t, one, ninetynine).unwrap();
        let back = s.get(t, one).unwrap();
        assert_eq!(s.to_number(back).unwrap(), 99.0);

        // A proxy's trap is reached with the key JavaScript would hand it:
        // a string, not a name the engine kept to itself.
        let p = s.run(&js("new Proxy({}, {get: (t, k) => typeof k + ':' + String(k)})")).unwrap();
        let trapped = s.get(p, zero).unwrap();
        assert_eq!(s.display(trapped), "string:0");

        // Only a canonical index is one: a leading zero, a sign, a space,
        // an exponent and 2^32 - 1 are all names, and the named door is
        // where they answer.
        let o = s.run(&js("({'01': 'a', '-1': 'b', '4294967295': 'c', ' 1': 'd', '1e1': 'e', x: 'f'})")).unwrap();
        for (name, want) in [("01", "a"), ("-1", "b"), ("4294967295", "c"), (" 1", "d"), ("1e1", "e"), ("x", "f")] {
            let k = s.intern(name);
            let got = s.get(o, k).unwrap();
            let keyed = s.string(name).unwrap();
            let keyed = s.get_keyed(o, keyed).unwrap();
            assert_eq!(s.display(got), want, "{name} is a name, not an index");
            assert_eq!(s.display(got), s.display(keyed), "{name}: the two doors disagree");
        }
    });
    vm.verify_heap();
    assert_eq!(vm.handle_depth(), 0);
}

/// Scopes nested three and more deep, each lifting the values of the
/// ones around it, and `escape_scope` giving back a value of an outer
/// scope's (lifted in): the copy is the outer value, rooted again.
#[test]
fn deeply_nested_scopes() {
    let mut vm = Vm::new();
    vm.with_handles(|s| {
        let o = s.run(&js("({n: 1, next: {n: 2, next: {n: 3, next: {n: 4}}}})")).unwrap();
        let (n, next) = (s.intern("n"), s.intern("next"));
        let depth = s.handle_depth();
        let total = s.scope(|s2, up| {
            let o = up.lift(o);
            let o2 = s2.get(o, next).unwrap();
            s2.scope(|s3, up| {
                let (o, o2) = (up.lift(o), up.lift(o2));
                let o3 = s3.get(o2, next).unwrap();
                s3.scope(|s4, up| {
                    let o4 = s4.get(up.lift(o3), next).unwrap();
                    s4.run(&js(CHURN)).unwrap();
                    let mut t = 0.0;
                    for v in [up.lift(o), up.lift(o2), up.lift(o3), o4] {
                        let x = s4.get(v, n).unwrap();
                        t += s4.to_number(x).unwrap();
                    }
                    t
                })
            })
        });
        assert_eq!(total, 10.0);
        assert_eq!(s.handle_depth(), depth);
        // The outer value itself, back through an escape.
        let same = s.escape_scope(|inner, up| {
            inner.run(&js(CHURN)).unwrap();
            Ok(up.lift(o))
        });
        let same = same.unwrap();
        assert_eq!(s.handle_depth(), depth + 1);
        let mark = s.intern("mark");
        let yes = s.string("yes").unwrap();
        s.set(same, mark, yes).unwrap();
        let m = s.get(o, mark).unwrap();
        assert_eq!(s.display(m), "yes");
        // Escapes through two scopes.
        let deep = s
            .escape_scope(|s2, up| {
                let o = up.lift(o);
                s2.escape_scope(|s3, up| s3.get(up.lift(o), next))
            })
            .unwrap();
        let x = s.get(deep, n).unwrap();
        assert_eq!(s.display(x), "2");
    });
    assert_eq!(vm.handle_depth(), 0);
}

/// #371's review: `join`'s cycle check scanned every root, a host scope's
/// slots with them, so 20,000 joins under a scope of 1,000,000 slots took
/// seconds (11 ms without). It skips them now. And what a scope roots is
/// no cycle: an array a scope holds joins as itself.
#[test]
fn joins_cost_nothing_more_under_a_deep_scope() {
    let joins = js(
        "var a = [1, 2, 3]; var t = 0; for (var i = 0; i < 20000; i++) t += a.join().length + a.toLocaleString().length; t",
    );
    let time = |slots: i32| {
        let mut vm = Vm::new();
        vm.run(&joins).unwrap();
        vm.with_handles(|s| {
            for i in 0..slots {
                s.root(Local::from(i));
            }
            let t = std::time::Instant::now();
            let r = s.run(&joins).unwrap();
            assert_eq!(s.display(r), "200000");
            t.elapsed()
        })
    };
    // (Not where every allocation or so collects, `CLOISON_GC_STRESS` and
    // `CLOISON_GC_VERIFY`: each collection visits every root, the scope's
    // million too, as it does a million `Global`s. That is the
    // collector's cost of the roots, not the join's.)
    let collecting = ["CLOISON_GC_STRESS", "CLOISON_GC_VERIFY"].iter().any(|v| std::env::var_os(v).is_some());
    if !collecting {
        let (none, deep) = (time(0), time(1_000_000));
        // (Equal here; 1,000 times longer before. Room for a loaded machine.)
        assert!(deep < none * 20 + std::time::Duration::from_millis(100), "{deep:?} against {none:?}");
    }
    let mut vm = Vm::new();
    vm.with_handles(|s| {
        let a = s.run(&js("var a = [1, [2, 3]]; a.push(a); a[1].push(a); a")).unwrap();
        let undefined = s.root(Local::UNDEFINED);
        let (join, tls) = (s.intern("join"), s.intern("toLocaleString"));
        for name in [join, tls] {
            let f = s.get(a, name).unwrap();
            let r = s.call(f, a, &[]).unwrap();
            assert_eq!(s.display(r), "1,2,3,,", "the cycles join as empty");
            let _ = undefined;
        }
        // A join that throws leaves no array marked as being joined.
        let e = s.run(&js("var b = [1, {toString() { throw new Error('in join'); }}]; b.join()")).unwrap_err();
        assert_eq!(e.message(), "Error: in join");
        let r = s.run(&js("b[1] = 2; [b.join(), b.toLocaleString(), a.join()].join(' ')")).unwrap();
        assert_eq!(s.display(r), "1,2 1,2 1,2,3,,");
    });
}

/// The receiver a host hands a sloppy function of another realm is the
/// one the function sees: OrdinaryCallBindThis (10.2.1.2) substitutes a
/// realm's global object for `undefined` and `null` only, and the realm
/// is the callee's. Passing this VM's global object is not passing
/// `undefined`, which the engine used to make of it.
#[test]
fn a_hosts_receiver_reaches_a_callee_of_another_realm() {
    let mut vm = Vm::new();
    let out = vm.with_handles(|s| {
        s.run(&js("var other = $262.createRealm();
                   var f = other.evalScript('(function receiver() { return this })');
                   var gB = other.evalScript('this');
                   var gA = this;
                   function which(v) { return v === gB ? 'global B' : v === gA ? 'global A' : typeof v }"))
            .expect("runs");
        let f = s.run(&js("f")).expect("the function");
        let which = s.run(&js("which")).expect("the test");
        let undefined = s.root(Local::UNDEFINED);
        let global = s.global_object();
        let told: Vec<String> = [undefined, global]
            .into_iter()
            .map(|this| {
                let got = s.call(f, this, &[]).expect("calls");
                let w = s.call(which, undefined, &[got]).expect("tells");
                s.string_of(w).expect("a string")
            })
            .collect();
        told.join(",")
    });
    assert_eq!(out, "global B,global A", "its own realm's global for undefined, else the receiver passed");
}

/// What the engine's own rooting module once let the host do with raw
/// values (it is the crate's now: its doctests check that code outside
/// can't reach it), done through the host's API, which does it soundly
/// or refuses.
mod host_instead_of_brand {
    use super::*;

    /// ToString of an array from the host, between runs: the conversion
    /// enters the VM to run its `toString` (`join`), where the engine's
    /// own entry once read a current VM that was null.
    #[test]
    fn to_string_of_an_object_between_runs() {
        let mut vm = Vm::new();
        let string = vm.run(&js("String")).unwrap();
        let a = Local::array(&mut vm);
        let s = string.call_other(&mut vm, Local::UNDEFINED, &[a]).unwrap();
        assert_eq!(s.string_units(&vm).as_deref(), Some(&[][..]));
        vm.with_handles(|s| {
            let a = s.array();
            let string = s.run(&js("String")).unwrap();
            let r = s.call(string, a, &[a]).unwrap();
            assert_eq!(s.string_of(r).as_deref(), Some(""));
        });
    }

    /// A value kept past a run that freed its cell, given back: refused,
    /// not read from the freed cell.
    #[test]
    #[should_panic(expected = "a Local of another VM, or kept past its VM's next run")]
    fn a_stale_value_given_back_panics() {
        let mut vm = Vm::new();
        let o = vm.run(&js("({k: 'v'.repeat(3)})")).unwrap();
        vm.run(&js("var a = []; for (var i = 0; i < 3e5; i++) a[i & 1023] = {i: [i]};")).unwrap();
        let k = vm.intern("k");
        let _ = o.get(&mut vm, k);
    }

    /// Another VM's cell rooted in a scope: refused, not marked by this
    /// VM's collector in the other's metadata.
    #[test]
    #[should_panic(expected = "a Local of another VM")]
    fn another_vms_value_rooted_panics() {
        let mut a = Vm::new();
        let mut b = Vm::new();
        let x = a.run(&js("[1, 2, 3]")).unwrap();
        b.with_handles(|s| {
            let _ = s.root(x);
        });
    }

    /// A value of an inner scope's kept by the outer one: the inner one
    /// can't root in the outer (it is lifted in, not open), nor can the
    /// VM be replaced under a scope (it gives no `&mut Vm`), both refused
    /// by types (see `cloison::handles`' doctests). The value escapes
    /// instead, and keeps its slot as the inner scope ends and the outer
    /// one roots more.
    #[test]
    fn an_inner_scopes_value_escapes_to_the_outer_one() {
        let mut vm = Vm::new();
        vm.with_handles(|outer| {
            let h = outer.escape_scope(|inner, _| Ok(inner.array())).unwrap();
            let s = outer.string("AB").unwrap();
            outer.run(&js(CHURN)).unwrap();
            let length = outer.intern("length");
            let n = outer.get(h, length).unwrap();
            assert_eq!(outer.to_number(n).unwrap(), 0.0);
            assert_eq!(outer.string_of(s).as_deref(), Some("AB"));
        });
    }
}

/// The raw context (`cloison::cx`): the VM reached by pointer, which a
/// host whose callbacks the VM calls back into holds instead of a
/// `&mut Vm`, with the handle scopes built on it.
mod raw_context {
    use super::*;

    /// A scope opened on a raw context is a scope: it roots across runs
    /// and moving collections, as `with_handles`' does.
    #[test]
    fn a_scope_on_a_raw_context_roots() {
        let mut vm = Vm::new();
        vm.set_gc_evacuate_all();
        let text = vm.enter_raw(|cx| {
            cx.scope(|s| {
                let o = s.run(&js("({tag: 'held'})")).unwrap();
                s.run(&js(CHURN)).unwrap();
                let tag = s.intern("tag");
                let t = s.get(o, tag).unwrap();
                s.string_of(t)
            })
        });
        assert_eq!(text.as_deref(), Some("held"));
    }

    /// Scopes nest on one context, each giving its slots back as it ends,
    /// whether the context is reached again or passed down.
    #[test]
    fn scopes_nest_on_one_context() {
        let mut vm = Vm::new();
        vm.enter_raw(|cx| {
            let depth = cx.scope(|s| s.handle_depth());
            let n = cx.scope(|s| {
                let a = s.array();
                let inner = cx.scope(|t| {
                    t.array();
                    t.handle_depth()
                });
                assert!(inner > s.handle_depth());
                let length = s.intern("length");
                let len = s.get(a, length).unwrap();
                s.to_number(len).unwrap()
            });
            assert_eq!(n, 0.0);
            assert_eq!(cx.scope(|s| s.handle_depth()), depth);
        });
    }

    /// A scope that roots while a scope opened in it on the same context
    /// is open: refused. The inner scope's end would truncate the slots
    /// below the one taken, so the outer handle would read the next
    /// value rooted. The borrow checker can't refuse it, as the context
    /// borrows nothing (`cloison::handles`' doctests cover the case it
    /// does refuse, a scope opened through `HandleScope::scope`).
    /// A scope opened on one that isn't the innermost: its `Drop` would
    /// put `Vm::host_scopes` back below the scope that really is
    /// innermost, and the assert that catches an outer scope rooting
    /// under an inner one would stop firing. (Found by review on
    /// 2026-12-14: `scope` numbered from its own depth, `on` from the
    /// VM's count.)
    #[test]
    #[should_panic(expected = "opening a scope while a scope opened in it is open")]
    fn an_outer_scope_opening_a_scope_under_an_inner_one_panics() {
        let mut vm = Vm::new();
        vm.enter_raw(|cx| {
            cx.scope(|a| {
                cx.scope(|_b| {
                    a.scope(|c, _| {
                        let _ = c.array();
                    });
                });
            });
        });
    }

    #[test]
    #[should_panic(expected = "rooting while a scope opened in it is open")]
    fn an_outer_scope_rooting_under_an_inner_one_panics() {
        let mut vm = Vm::new();
        vm.enter_raw(|cx| {
            cx.scope(|outer| {
                cx.scope(|_inner| {
                    outer.array();
                });
            });
        });
    }

    /// A string's units are a copy: they stay readable across operations
    /// that move the string, and say what the string said.
    #[test]
    fn string_units_are_copied_out() {
        let mut vm = Vm::new();
        vm.set_gc_evacuate_all();
        vm.enter_raw(|cx| {
            cx.scope(|s| {
                let x = s.run(&js("'ab'.repeat(32)")).unwrap();
                let units = s.string_units(x).unwrap();
                s.run(&js(CHURN)).unwrap();
                assert_eq!(units.len(), 64);
                assert_eq!(units, s.string_units(x).unwrap());
            });
        });
    }
}

/// Host functions (`cloison::cx::HostFn`): JavaScript calling Rust, with
/// a context of the VM and the call, and Rust calling JavaScript back
/// from inside it.
mod host_functions {
    use super::*;
    use cloison::cx::{HostCall, RawCx};
    use cloison::vm::{Error, Result};

    /// `this.n + the first argument`, read through a scope of its own.
    fn add_n(cx: &RawCx, call: &HostCall<'_>) -> Result<Local> {
        cx.scope(|s| {
            let this = s.root(call.this());
            let arg = s.root(call.arg(0));
            let n = s.intern("n");
            let got = s.get(this, n).map_err(|e| s.owned_error(e))?;
            let (a, b) = (s.to_number(got), s.to_number(arg));
            let a = a.map_err(|e| s.owned_error(e))?;
            let b = b.map_err(|e| s.owned_error(e))?;
            Ok(Local::from(a + b))
        })
    }

    /// Calls `f(depth)` back, which may call this again: the VM reenters
    /// the host, which reenters the VM, as deep as it is asked.
    fn down(cx: &RawCx, call: &HostCall<'_>) -> Result<Local> {
        cx.scope(|s| {
            let f = s.root(call.arg(0));
            let depth = s.root(call.arg(1));
            let d = s.to_number(depth).map_err(|e| s.owned_error(e))?;
            if d <= 0.0 {
                return Ok(Local::from(0.0));
            }
            // (Rooted across the call: it collects, moving the array.)
            let undefined = s.root(Local::UNDEFINED);
            let next = s.root(Local::from(d - 1.0));
            let r = s.call(f, undefined, &[next]).map_err(|e| s.owned_error(e))?;
            let n = s.to_number(r).map_err(|e| s.owned_error(e))?;
            Ok(Local::from(n + 1.0))
        })
    }

    /// Throws what the host gives it.
    fn complain(_: &RawCx, _: &HostCall<'_>) -> Result<Local> {
        Err(Error::type_error("the host says no"))
    }

    /// A host function called from JavaScript, with a receiver and an
    /// argument, reading a property through its own scope.
    #[test]
    fn javascript_calls_a_host_function() {
        let mut vm = Vm::new();
        let n = vm.with_handles(|s| {
            let f = s.host_function("addN", 1, add_n);
            let g = s.global_object();
            let name = s.intern("addN");
            s.set(g, name, f).unwrap();
            let r = s.run(&js("({n: 20, addN: globalThis.addN}).addN(22)")).unwrap();
            s.to_number(r).unwrap()
        });
        assert_eq!(n, 42.0);
    }

    /// The VM calls the host, which calls the VM, which calls the host
    /// again, four levels deep, collecting all the way: the scopes nest
    /// on contexts the callbacks were given, each giving its slots back,
    /// and every value read is read through its slot.
    #[test]
    fn a_host_function_reentered_from_the_javascript_it_runs() {
        let mut vm = Vm::new();
        vm.set_gc_evacuate_all();
        let (depth, kept) = vm.with_handles(|s| {
            let f = s.host_function("down", 2, down);
            let g = s.global_object();
            let name = s.intern("down");
            s.set(g, name, f).unwrap();
            let held = s.run(&js("({tag: 'held'})")).unwrap();
            let before = s.handle_depth();
            // (The JavaScript between the levels allocates and collects.)
            let r = s
                .run(&js(
                    "(function step(d) { for (var i = 0; i < 2e4; i++) var x = {i: [i]}; return down(step, d); })(4)",
                ))
                .unwrap();
            assert_eq!(s.handle_depth(), before + 1, "the callbacks' slots are given back");
            let tag = s.intern("tag");
            let t = s.get(held, tag).unwrap();
            (s.to_number(r).unwrap(), s.string_of(t))
        });
        assert_eq!((depth, kept.as_deref()), (4.0, Some("held")));
    }

    /// What a host function throws is what JavaScript catches.
    #[test]
    fn a_host_function_throws() {
        let mut vm = Vm::new();
        let message = vm.with_handles(|s| {
            let f = s.host_function("complain", 0, complain);
            let g = s.global_object();
            let name = s.intern("complain");
            s.set(g, name, f).unwrap();
            s.run(&js("var caught; try { complain() } catch (e) { caught = e.name + ': ' + e.message }")).unwrap();
            let name = s.intern("caught");
            let r = s.get(g, name).unwrap();
            s.string_of(r)
        });
        assert_eq!(message.as_deref(), Some("TypeError: the host says no"));
    }

    /// A host function is a function: its name, its length, and what
    /// `typeof` says of it.
    /// A host's own name for its getter must not make the engine treat
    /// its callback as a reader a conversion may run again (found by
    /// review on 2026-12-14: the `get p` name is this crate's
    /// convention for its own accessors, and a host naming a getter
    /// that way had its callback called twice per conversion).
    #[test]
    fn a_host_getters_name_does_not_replay_it() {
        use std::sync::atomic::{AtomicU32, Ordering};
        static CALLS: AtomicU32 = AtomicU32::new(0);
        // (An object, so `ToPrimitive` goes on to `toString`: that is the
        // conversion a replayable native is run again for.)
        fn vo(cx: &RawCx, _: &HostCall<'_>) -> Result<Local> {
            CALLS.fetch_add(1, Ordering::Relaxed);
            cx.scope(|s| {
                let null = s.root(Local::NULL);
                let o = s.object(null);
                Ok(s.unrooted(o))
            })
        }
        for name in ["get p", "plain"] {
            CALLS.store(0, Ordering::Relaxed);
            let mut vm = Vm::new();
            let t = vm.with_handles(|s| {
                let f = s.host_function(name, 0, vo);
                let g = s.global_object();
                let k = s.intern("vo");
                s.set(g, k, f).expect("set");
                let r = s
                    .run(&js("var o = {valueOf: vo, toString: function () { return 7; }};
                              var t = 0; t += o * 1; t += o * 1; t += o * 1; t"))
                    .expect("runs");
                s.to_number(r).expect("a number")
            });
            assert_eq!(t, 21.0, "{name}");
            assert_eq!(CALLS.load(Ordering::Relaxed), 3, "{name}: one call per conversion");
        }
    }

    /// A declared arity from outside the crate, which `1 + nparams` once
    /// overflowed on in a debug build and wrapped on in a release one.
    #[test]
    fn a_host_functions_arity_is_bounded() {
        let mut vm = Vm::new();
        let mut wide = || {
            vm.with_handles(|s| {
                let f = s.host_function("wide", u32::MAX, |_, _| Ok(Local::from(1)));
                let g = s.global_object();
                let k = s.intern("wide");
                s.set(g, k, f).expect("set");
                let r = s.run(&js("wide.length")).expect("runs");
                s.to_number(r).expect("a number")
            })
        };
        if cfg!(debug_assertions) {
            // A debug build says so: an arity that large is a mistake of
            // the host's, not something to round down in silence.
            let e = catch_unwind(AssertUnwindSafe(wide)).expect_err("the assert fires");
            let m = e.downcast_ref::<String>().map(String::as_str).unwrap_or_default();
            assert!(m.contains("at most 255"), "{m}");
        } else {
            // A release build carries on with what the frames allow.
            assert_eq!(wide(), 255.0);
        }
    }

    /// The same cost, for a scope a host callback opened: the watermark that
    /// kept the cycle check off a host's roots could not name a range above
    /// the runtime's own handles, so a callback reached as a JavaScript
    /// callback, getter, trap or comparator -- which is most of what a
    /// binding is -- put its roots back inside the scan. 20,000 joins under
    /// 200,000 slots took seconds (13 ms without). Found by review on
    /// 2026-12-14; the check names the joins in progress now, so no root of
    /// the host's is in it at all.
    #[test]
    fn joins_cost_nothing_more_under_a_callbacks_scope() {
        use std::sync::atomic::{AtomicI32, Ordering};
        static SLOTS: AtomicI32 = AtomicI32::new(0);
        static NANOS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        // (Reached through `map`, whose dispatch roots before the native: the
        // path a binding's callbacks take.)
        fn probe(cx: &RawCx, _: &HostCall<'_>) -> Result<Local> {
            cx.scope(|s| {
                for i in 0..SLOTS.load(Ordering::Relaxed) {
                    s.root(Local::from(i));
                }
                let joins = js("var a = [1, 2, 3]; var t = 0;
                                for (var i = 0; i < 20000; i++) t += a.join().length + a.toLocaleString().length; t");
                let t = std::time::Instant::now();
                let r = s.run(&joins).map_err(|e| s.owned_error(e))?;
                NANOS.store(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                Ok(Local::from(s.to_number(r).map_err(|e| s.owned_error(e))?))
            })
        }
        let time = |slots: i32| {
            SLOTS.store(slots, Ordering::Relaxed);
            let mut vm = Vm::new();
            let t = vm.with_handles(|s| {
                let f = s.host_function("probe", 0, probe);
                let g = s.global_object();
                let k = s.intern("probe");
                s.set(g, k, f).expect("set");
                let r = s.run(&js("[0].map(probe)[0]")).expect("runs");
                s.to_number(r).expect("a number")
            });
            assert_eq!(t, 200000.0);
            std::time::Duration::from_nanos(NANOS.load(Ordering::Relaxed))
        };
        let collecting = ["CLOISON_GC_STRESS", "CLOISON_GC_VERIFY"].iter().any(|v| std::env::var_os(v).is_some());
        if !collecting {
            let (none, deep) = (time(0), time(200_000));
            assert!(deep < none * 20 + std::time::Duration::from_millis(100), "{deep:?} against {none:?}");
        }
    }

    /// A callback's error carries a value only if it is the one this VM
    /// handed it: a host can get an `Error` holding a raw cell from any
    /// VM it runs (its field is public), so the trampoline would forward
    /// a dangling one into this VM's `catch` (a P1 of the pull request's
    /// review, 2026-12-14). A second VM, dropped, is the sharpest case.
    #[test]
    fn a_callbacks_error_cannot_carry_another_vms_value() {
        fn alien(_: &RawCx, _: &HostCall<'_>) -> Result<Local> {
            let mut other = Vm::new();
            let e = other.run(&js("throw ({tag: 'from the other VM'})")).expect_err("throws");
            // (Its heap goes with it; the error still names a cell in it.)
            drop(other);
            Err(e)
        }
        let mut vm = Vm::new();
        let out = vm.with_handles(|s| {
            let f = s.host_function("alien", 0, alien);
            let g = s.global_object();
            let k = s.intern("alien");
            s.set(g, k, f).expect("set");
            let r = s
                .run(&js("var out = 'no throw';
                          try { alien() } catch (e) { out = typeof e + ': ' + (e && e.tag) + ': ' + e }
                          out"))
                .expect("runs");
            s.display(r)
        });
        // The value is gone -- a string, the message the host owned, is
        // thrown in its place -- and reading it segfaults without the
        // check, the other VM's heap being unmapped with it.
        assert!(!out.contains("from the other VM"), "{out}");
        assert!(out.starts_with("string: "), "{out}");
    }

    /// Nor one of this VM's that an operation has run since: the value
    /// is no root, so a collection between may have moved or freed it.
    /// The review named this with the other VM; it is the half a binding
    /// could reach by accident, keeping an error to rethrow later.
    #[test]
    fn a_callbacks_error_cannot_carry_a_value_from_before() {
        thread_local! {
            static KEPT: std::cell::RefCell<Option<Error>> = const { std::cell::RefCell::new(None) };
        }
        fn stale(_: &RawCx, _: &HostCall<'_>) -> Result<Local> {
            Err(KEPT.with(|k| k.borrow_mut().take().expect("kept")))
        }
        let mut vm = Vm::new();
        // Between runs: the error of one, kept, and a run that collects.
        let e = vm.run(&js("throw ({tag: 'from before'})")).expect_err("throws");
        assert!(e.1.is_some(), "the run's error names its value");
        // (What the throw must carry instead of that value. Without the
        // check, what is thrown is whatever cell the address holds by
        // then -- a string the churn made, say, which is why this
        // compares it and not its type: a read of a dead cell that does
        // not crash is the worse half of the bug.)
        let message = e.0.clone();
        KEPT.with(|k| *k.borrow_mut() = Some(e));
        let out = vm.with_handles(|s| {
            s.run(&js(CHURN)).expect("churn");
            let f = s.host_function("stale", 0, stale);
            let g = s.global_object();
            let k = s.intern("stale");
            s.set(g, k, f).expect("set");
            let r = s
                .run(&js("var out = 'no throw';
                          try { stale() } catch (e) { out = typeof e + ': ' + e }
                          out"))
                .expect("runs");
            s.display(r)
        });
        assert_eq!(out, format!("string: {message}"), "the message, not a cell read by its address");
    }

    /// And an exception a callback lets through keeps its message: a
    /// scope's error owns no value (`HandleScope::owned_error` takes the
    /// text and leaves the cell), which is how a binding rethrows today.
    #[test]
    fn a_callbacks_error_keeps_this_vms_value() {
        fn passes(cx: &RawCx, call: &HostCall<'_>) -> Result<Local> {
            cx.scope(|s| {
                let f = s.root(call.arg(0));
                let undefined = s.root(Local::UNDEFINED);
                // (Thrown by the JavaScript this calls, passed on.)
                let e = s.call(f, undefined, &[]).expect_err("throws");
                Err(s.owned_error(e))
            })
        }
        let mut vm = Vm::new();
        let out = vm.with_handles(|s| {
            let f = s.host_function("passes", 1, passes);
            let g = s.global_object();
            let k = s.intern("passes");
            s.set(g, k, f).expect("set");
            let r = s
                .run(&js("var out = 'no throw';
                          try { passes(function () { throw new Error('thrown here') }) } catch (e) { out = '' + e }
                          out"))
                .expect("runs");
            s.display(r)
        });
        assert!(out.contains("thrown here"), "{out}");
    }

    /// The host constructs a function of JavaScript's and a class, as
    /// `new` does: `this` from `new.target`'s prototype, an object the
    /// body returns kept over it, a derived class's base running first,
    /// and a TypeError for what is not a constructor.
    #[test]
    fn the_host_constructs_a_function_of_javascripts() {
        let mut vm = Vm::new();
        vm.with_handles(|s| {
            let src = js("globalThis.log = [];
                 function Point(x, y) { this.x = x; this.y = y; log.push('Point'); }
                 Point.prototype.sum = function () { return this.x + this.y; };
                 class Base { constructor(n) { this.n = n; log.push('Base'); } }
                 class Derived extends Base { constructor(n) { super(n * 2); this.d = true; } }
                 function Returns() { this.a = 1; return {b: 2}; }
                 ({Point: Point, Derived: Derived, Returns: Returns,
                   arrow: () => 1, gen: function* () {}, async: async function () {}})");
            let all = s.run(&src).expect("runs");
            let two = [s.root(Local::from(2)), s.root(Local::from(3))];

            // A plain function: `this` is its `prototype`'s, and the
            // methods on that prototype are there.
            let k = s.intern("Point");
            let point = s.get(all, k).expect("Point");
            let p = s.construct(point, &two).expect("constructs");
            let (x, y) = (s.intern("x"), s.intern("y"));
            let gx = s.get(p, x).expect("x");
            let gy = s.get(p, y).expect("y");
            assert_eq!((s.to_number(gx).unwrap(), s.to_number(gy).unwrap()), (2.0, 3.0));
            let sum = s.intern("sum");
            let m = s.get(p, sum).expect("sum");
            let r = s.call(m, p, &[]).expect("calls");
            assert_eq!(s.to_number(r).unwrap(), 5.0);

            // A derived class: its base runs, and its own body after.
            let k = s.intern("Derived");
            let d = s.get(all, k).expect("Derived");
            let o = s.construct(d, &two[..1]).expect("constructs");
            let n = s.intern("n");
            let gn = s.get(o, n).expect("n");
            assert_eq!(s.to_number(gn).unwrap(), 4.0);
            let dk = s.intern("d");
            let gd = s.get(o, dk).expect("d");
            assert_eq!(s.display(gd), "true");

            // An object the body returns is the result, not `this`.
            let k = s.intern("Returns");
            let f = s.get(all, k).expect("Returns");
            let o = s.construct(f, &[]).expect("constructs");
            let bk = s.intern("b");
            let gb = s.get(o, bk).expect("b");
            assert_eq!(s.to_number(gb).unwrap(), 2.0);
            let ak = s.intern("a");
            let ga = s.get(o, ak).expect("a");
            assert_eq!(s.display(ga), "undefined");

            // The bodies ran, in order, once each.
            let log = s.run(&js("log.join()")).expect("runs");
            assert_eq!(s.display(log), "Point,Base");

            // And what is not a constructor is a TypeError, as in
            // JavaScript, not a construction.
            for name in ["arrow", "gen", "async"] {
                let k = s.intern(name);
                let f = s.get(all, k).expect("got");
                let e = s.construct(f, &[]).expect_err(name);
                let m = e.message();
                assert!(m.contains("not a constructor"), "{name}: {m}");
            }
        });
    }

    /// And a host function the JavaScript still holds keeps its code
    /// across a collection that frees codes: the only thing keeping one
    /// is the marking of the function objects that call it, so a full
    /// marking between its registration and its call is what a wrong
    /// one would show.
    #[test]
    fn a_host_functions_code_survives_a_collection() {
        let mut vm = Vm::new();
        vm.with_handles(|s| {
            let f = s.host_function("kept", 1, |cx, call| {
                cx.scope(|s| {
                    let a = s.root(call.arg(0));
                    let n = s.to_number(a).map_err(|e| s.owned_error(e))?;
                    Ok(Local::from(n + 1.0))
                })
            });
            let g = s.global_object();
            let k = s.intern("kept");
            s.set(g, k, f).expect("set");
            // (Held by the global alone from here: the scope's slot is
            // this one's, which `run` does not truncate, so churn that
            // collects in full twice runs with the object reachable only
            // the way an embedding's would be.)
            s.run(&js(CHURN)).expect("churn");
            let r = s.run(&js("kept(41)")).expect("runs");
            assert_eq!(s.display(r), "42");
            // (And again, now that a cycle has swept.)
            s.run(&js(CHURN)).expect("churn");
            let r = s.run(&js("[1, 2, 3].map(kept).join()")).expect("runs");
            assert_eq!(s.display(r), "2,3,4");
        });
    }

    /// A host function's code is freed with the function: one is made per
    /// registration, and an embedding that registers them as pages come
    /// and go used to grow without bound (found by review on 2026-12-14:
    /// every native's code was pinned, which suits the crate's own fixed
    /// set, made once at startup).
    #[test]
    fn host_functions_codes_are_freed() {
        fn make(vm: &mut Vm, n: usize) {
            vm.with_handles(|s| {
                for i in 0..n {
                    // (The function object dies with the scope, so nothing
                    // calls the code any more.)
                    s.scope(|t, _| {
                        let f = t.host_function(&format!("f{i}"), 0, |_, _| Ok(Local::from(1)));
                        let k = t.type_of(f);
                        assert_eq!(t.display(k), "function");
                    });
                }
            });
            vm.with_handles(|s| {
                s.run(&js(CHURN)).expect("churn");
            });
        }
        let mut vm = Vm::new();
        make(&mut vm, 1_000);
        // ([2] codes, [4] of them pinned: `Vm::memory_stats`.)
        let (codes, pinned) = (vm.memory_stats()[2], vm.memory_stats()[4]);
        make(&mut vm, 20_000);
        let (after, after_pinned) = (vm.memory_stats()[2], vm.memory_stats()[4]);
        // (20,000 codes of about 490 bytes each, kept for the VM's
        // lifetime before: 10 MB a round, and the round before this one
        // gave none of its 1,000 back either.)
        assert!(after < codes + 2_000, "{after} codes against {codes}");
        assert_eq!(after_pinned, pinned, "none of them pinned");
    }

    #[test]
    fn a_host_function_looks_like_one() {
        let mut vm = Vm::new();
        let shown = vm.with_handles(|s| {
            let f = s.host_function("addN", 1, add_n);
            let g = s.global_object();
            let name = s.intern("addN");
            s.set(g, name, f).unwrap();
            let r = s.run(&js("typeof addN + ' ' + addN.name + ' ' + addN.length")).unwrap();
            s.string_of(r)
        });
        assert_eq!(shown.as_deref(), Some("function addN 1"));
    }

    /// A host callback running a script of its own, while the JavaScript
    /// that called it waits: its frame goes above the frames waiting,
    /// which it used to overwrite from the stack's base, registers,
    /// headers and all (found by review on 2026-12-15; a crash here
    /// without the fix, and before it a caller reading values the nested
    /// run had written over).
    #[test]
    fn a_nested_run_keeps_the_callers_frames() {
        /// Runs a script that calls, so its frames pile on the caller's.
        fn nested(cx: &RawCx, _: &HostCall<'_>) -> Result<Local> {
            cx.scope(|s| {
                let deep = js("(function deep(d) { var a = {value: d}; var b = {value: d + 1}; \
                               var c = {value: d + 2}; if (d > 0) deep(d - 1); \
                               return a.value + b.value + c.value; })(6)");
                s.run(&deep).map_err(|e| s.owned_error(e))?;
                Ok(Local::UNDEFINED)
            })
        }
        let mut vm = Vm::new();
        let n = vm.with_handles(|s| {
            let f = s.host_function("nested", 0, nested);
            let g = s.global_object();
            let name = s.intern("nested");
            s.set(g, name, f).unwrap();
            let r = s
                .run(&js("function outer(a, b, c) { var x = {value: a}; var y = {value: b}; \
                          var z = {value: c}; nested(); return x.value + y.value + z.value; } \
                          outer(10, 20, 12)"))
                .unwrap();
            s.to_number(r).unwrap()
        });
        assert_eq!(n, 42.0);
    }

    /// A [`Local`] a callback puts away is not this VM's in the next
    /// callback: the JavaScript between them collects and moves cells
    /// and moves no stamp, so the check that tells a host its value is
    /// stale had nothing to go on and the read went to where the cell
    /// used to be (found by review on 2026-12-15: a crash, from safe
    /// code with no `unsafe` in the host).
    #[test]
    fn a_locals_life_ends_with_its_callback() {
        use std::panic::{AssertUnwindSafe, catch_unwind};
        thread_local! {
            static SAVED: std::cell::Cell<Option<Local>> = const { std::cell::Cell::new(None) };
        }
        fn save(_: &RawCx, call: &HostCall<'_>) -> Result<Local> {
            SAVED.with(|c| c.set(Some(call.arg(0))));
            Ok(Local::UNDEFINED)
        }
        fn restore(_: &RawCx, _: &HostCall<'_>) -> Result<Local> {
            Ok(SAVED.with(|c| c.get()).expect("the value the first callback saved"))
        }
        let mut vm = Vm::new();
        vm.set_gc_evacuate_all();
        let mut both = || {
            vm.with_handles(|s| {
                let g = s.global_object();
                let f = s.host_function("save", 1, save);
                let a = s.intern("save");
                s.set(g, a, f).unwrap();
                let f = s.host_function("restore", 0, restore);
                let b = s.intern("restore");
                s.set(g, b, f).unwrap();
                s.run(&js(
                    "save({value: 42}); for (var i = 0; i < 1e5; i++) var junk = {i: [i, i, i]}; restore().value",
                ))
                .unwrap();
            });
        };
        let e = catch_unwind(AssertUnwindSafe(&mut both)).expect_err("the stale Local is refused");
        let message = e.downcast_ref::<String>().map(String::as_str).unwrap_or_default();
        assert!(message.contains("kept past its VM's next run or operation"), "{message}");
    }

    /// The promise jobs a nested run queues, and those waiting from
    /// before it, run when the outermost run ends, not under the
    /// callback: a job is a checkpoint of JavaScript having finished,
    /// and jobs run from the VM stack's base, which a suspended run's
    /// frames are in (found by review on 2026-12-15: a crash, and
    /// before that the wrong order).
    #[test]
    fn a_nested_runs_jobs_wait_for_the_outer_run() {
        fn nested(cx: &RawCx, _: &HostCall<'_>) -> Result<Local> {
            cx.scope(|s| {
                s.run(&js("1 + 1")).map_err(|e| s.owned_error(e))?;
                Ok(Local::UNDEFINED)
            })
        }
        let mut vm = Vm::new();
        let out = vm.with_handles(|s| {
            let f = s.host_function("nested", 0, nested);
            let g = s.global_object();
            let name = s.intern("nested");
            s.set(g, name, f).unwrap();
            s.run(&js("var log = []; Promise.resolve().then(function () { log.push('microtask') }); \
                 log.push('before'); nested(); log.push('after');"))
                .unwrap();
            let r = s.run(&js("log.join(',')")).unwrap();
            s.string_of(r)
        });
        assert_eq!(out.as_deref(), Some("before,after,microtask"));
    }

    /// What a callback passes on with `rethrow` is the object JavaScript
    /// threw, not a copy of its message: a `catch` sees the very value
    /// (asked for by review on 2026-12-15, for the DOM exceptions an
    /// embedding's bindings pass through). `owned_error` keeps the text
    /// instead, which is what it is for.
    #[test]
    fn a_callback_rethrows_the_value_javascript_threw() {
        fn relay(cx: &RawCx, call: &HostCall<'_>) -> Result<Local> {
            cx.scope(|s| {
                let f = s.root(call.arg(0));
                let undefined = s.root(Local::UNDEFINED);
                match s.call(f, undefined, &[]) {
                    Ok(v) => Ok(s.unrooted(v)),
                    Err(e) => Err(s.rethrow(e)),
                }
            })
        }
        fn relay_owned(cx: &RawCx, call: &HostCall<'_>) -> Result<Local> {
            cx.scope(|s| {
                let f = s.root(call.arg(0));
                let undefined = s.root(Local::UNDEFINED);
                match s.call(f, undefined, &[]) {
                    Ok(v) => Ok(s.unrooted(v)),
                    Err(e) => Err(s.owned_error(e)),
                }
            })
        }
        let mut vm = Vm::new();
        vm.set_gc_evacuate_all();
        let out = vm.with_handles(|s| {
            let g = s.global_object();
            let f = s.host_function("relay", 1, relay);
            let a = s.intern("relay");
            s.set(g, a, f).unwrap();
            let f = s.host_function("relayOwned", 1, relay_owned);
            let b = s.intern("relayOwned");
            s.set(g, b, f).unwrap();
            // (The callback collects and moves the value it then throws.)
            let r = s
                .run(&js("var sentinel = {reason: 42}; var out = []; \
                     try { relay(function () { for (var i = 0; i < 2e4; i++) var junk = {i: [i]}; throw sentinel }) } \
                     catch (e) { out.push(e === sentinel ? 'same' : 'lost: ' + e) } \
                     try { relayOwned(function () { throw sentinel }) } catch (e) { out.push(typeof e) } \
                     out.join(' | ')"))
                .unwrap();
            s.string_of(r)
        });
        assert_eq!(out.as_deref(), Some("same | string"));
    }

    /// An `Error` a callback keeps is no more this VM's than a [`Local`]
    /// it keeps: a callback that takes the error `rethrow` gave it,
    /// returns, lets JavaScript collect and has a later callback throw it
    /// used to throw the value at its old address -- the stale read of
    /// the callback-return fix, through the error channel the rethrow
    /// opened (found by review on 2026-12-15, a crash). The message
    /// survives, which is what a host that wants more keeps a `Global`
    /// for.
    #[test]
    fn an_errors_life_ends_with_its_callback_too() {
        use std::cell::RefCell;
        thread_local! {
            static SAVED: RefCell<Option<Error>> = const { RefCell::new(None) };
        }
        /// Calls what it is given, keeps what that threw, returns well.
        fn keep(cx: &RawCx, call: &HostCall<'_>) -> Result<Local> {
            cx.scope(|s| {
                let f = s.root(call.arg(0));
                let undefined = s.root(Local::UNDEFINED);
                match s.call(f, undefined, &[]) {
                    Ok(_) => Ok(Local::UNDEFINED),
                    Err(e) => {
                        let err = s.rethrow(e);
                        SAVED.with(|c| *c.borrow_mut() = Some(err));
                        Ok(Local::UNDEFINED)
                    }
                }
            })
        }
        /// Throws it, a collection later.
        fn replay(_: &RawCx, _: &HostCall<'_>) -> Result<Local> {
            Err(SAVED.with(|c| c.borrow_mut().take()).expect("the error the first callback kept"))
        }
        let mut vm = Vm::new();
        vm.set_gc_evacuate_all();
        let out = vm.with_handles(|s| {
            let g = s.global_object();
            let f = s.host_function("keep", 1, keep);
            let a = s.intern("keep");
            s.set(g, a, f).unwrap();
            let f = s.host_function("replay", 0, replay);
            let b = s.intern("replay");
            s.set(g, b, f).unwrap();
            let r = s
                .run(&js("var out; keep(function () { throw {reason: 42} }); \
                     for (var i = 0; i < 1e5; i++) var junk = {i: [i, i]}; $262.gc(); $262.gc(); \
                     try { replay() } catch (e) { out = typeof e } out"))
                .unwrap();
            s.string_of(r)
        });
        assert_eq!(out.as_deref(), Some("string"), "the kept error's value is not thrown");
    }

    /// A run inside a run is no job boundary: the `WeakRef` targets the
    /// job is keeping (ClearKeptObjects) stay kept across a callback's
    /// nested run, which used to clear them in the middle of its caller's
    /// job (found by review on 2026-12-15).
    ///
    /// The target is made inside a function, so no register of a frame
    /// still running holds it, and the check is the one `drop` mode makes
    /// (`CLOISON_GC_NO_NATIVE_ROOTS=drop`, which CI runs this suite
    /// under): where a native stack word pins what it held, as it does by
    /// default, both answers are "kept" whatever the fix.
    #[test]
    fn a_nested_run_keeps_the_jobs_weakref_targets() {
        fn nested(cx: &RawCx, _: &HostCall<'_>) -> Result<Local> {
            cx.scope(|s| {
                s.run(&js("1 + 1")).map_err(|e| s.owned_error(e))?;
                Ok(Local::UNDEFINED)
            })
        }
        /// `kept` or `collected`, `nest` rounds of a nested run between
        /// the target's `WeakRef` and the collections.
        fn after(nest: bool) -> Option<String> {
            let mut vm = Vm::new();
            vm.with_handles(|s| {
                let f = s.host_function("nested", 0, nested);
                let g = s.global_object();
                let name = s.intern("nested");
                s.set(g, name, f).unwrap();
                let call = if nest { "nested();" } else { "" };
                let src = format!(
                    "function make() {{ return new WeakRef({{value: 42}}) }} var a = make(); {call} \
                     for (var i = 0; i < 1e5; i++) var junk = {{i: [i]}}; $262.gc(); $262.gc(); \
                     a.deref() === undefined ? 'collected' : 'kept'"
                );
                let r = s.run(&js(&src)).unwrap();
                s.string_of(r)
            })
        }
        assert_eq!(after(false).as_deref(), Some("kept"), "the job keeps its own target");
        assert_eq!(after(true).as_deref(), Some("kept"), "a nested run leaves the job's targets alone");
    }

    /// A conversion that throws inside a native the callback calls is the
    /// callback's error, not an exception left pending behind a value.
    ///
    /// A native tells its caller of one by leaving the error aside and
    /// returning a value anyway (`Math.tan(Symbol())` gives `NaN`,
    /// `String.fromCharCode(Symbol())` a string), for the caller to take
    /// right after the call; the engine's own callers do, and so now does
    /// every operation of the host's. Before, a call made from a callback
    /// gave `Ok` with the TypeError pending: out of reach of the host's
    /// error handling, and thrown by whatever the engine did next -- so
    /// the callback's own result was dropped and JavaScript saw the
    /// TypeError in its place.
    #[test]
    fn a_conversions_exception_is_the_callbacks_error() {
        /// Calls `arg(0)` with `arg(1)`: what it threw, as a string.
        fn caught(cx: &RawCx, call: &HostCall<'_>) -> Result<Local> {
            cx.scope(|s| {
                let f = s.root(call.arg(0));
                let a = s.root(call.arg(1));
                let undefined = s.root(Local::UNDEFINED);
                let told = match s.call(f, undefined, &[a]) {
                    Ok(v) => format!("returned {}", s.display(v)),
                    Err(e) => format!("caught {}", s.error_message(&e)),
                };
                let l = s.string(&told).map_err(|e| s.owned_error(e))?;
                Ok(s.unrooted(l))
            })
        }
        /// The same call, its error handled: 42 either way.
        fn answers(cx: &RawCx, call: &HostCall<'_>) -> Result<Local> {
            cx.scope(|s| {
                let f = s.root(call.arg(0));
                let a = s.root(call.arg(1));
                let undefined = s.root(Local::UNDEFINED);
                let _ = s.call(f, undefined, &[a]);
                Ok(Local::from(42.0))
            })
        }
        let mut vm = Vm::new();
        let out = vm.with_handles(|s| {
            let g = s.global_object();
            for (name, f) in [("caught", caught as cloison::cx::HostFn), ("answers", answers)] {
                let h = s.host_function(name, 2, f);
                let k = s.intern(name);
                s.set(g, k, h).expect("set");
            }
            let r = s
                .run(&js("var out = [];
                          out.push(caught(Math.tan, Symbol()));
                          out.push(caught(String.fromCharCode, Symbol()));
                          out.push(caught(String.fromCharCode, {valueOf: function () { throw 'sentinel' }}));
                          out.push(answers(String.fromCharCode, Symbol()));
                          // Nothing of theirs is left to throw here.
                          out.push(1 + 1);
                          out.join(' | ')"))
                .expect("runs");
            s.display(r)
        });
        let number = "caught TypeError: Cannot convert a Symbol value to a number";
        assert_eq!(out, format!("{number} | {number} | caught sentinel | 42 | 2"));
    }

    /// The jobs a callback's nested run queues wait for the same moment
    /// whether or not the host called the callback with an argument.
    ///
    /// They wait for the JavaScript that queued them to have finished,
    /// which is the run itself where the host called the callback, and
    /// the outer run where JavaScript did. Reading the VM stack's free
    /// top instead made that answer the host operation's arguments: with
    /// one, the stack was not at its base, the run's jobs waited for an
    /// outer run that doesn't exist, and nothing ran them.
    #[test]
    fn a_nested_runs_jobs_dont_wait_on_an_argument() {
        fn nested(cx: &RawCx, _: &HostCall<'_>) -> Result<Local> {
            cx.scope(|s| {
                s.run(&js("log.push('before');
                           Promise.resolve().then(function () { log.push('microtask') });
                           log.push('after')"))
                    .map_err(|e| s.owned_error(e))?;
                // (In a second run: the first's value is computed before
                // its jobs run.)
                let l = s.run(&js("log.join(',')")).map_err(|e| s.owned_error(e))?;
                Ok(s.unrooted(l))
            })
        }
        /// The log the callback read, called with `argc` arguments.
        fn log(argc: usize) -> String {
            let mut vm = Vm::new();
            vm.with_handles(|s| {
                let f = s.host_function("nested", 1, nested);
                let g = s.global_object();
                let name = s.intern("nested");
                s.set(g, name, f).expect("set");
                s.run(&js("var log = []")).expect("runs");
                let undefined = s.root(Local::UNDEFINED);
                let args = vec![undefined; argc];
                let r = s.call(f, undefined, &args).expect("calls");
                s.string_of(r).expect("a string")
            })
        }
        assert_eq!(log(0), "before,after,microtask", "no argument");
        assert_eq!(log(1), "before,after,microtask", "one argument, on the VM stack below the run");
    }

    /// A promise job runs a native of the host's directly, with nothing
    /// of JavaScript's suspended below it, and a run that native makes
    /// doesn't drain the job queue a second time under the drain running
    /// it: the jobs queued behind it run after its own job has returned,
    /// and the one its result queues isn't dropped with the queue. A
    /// handler, and a thenable's `then` (found by review on 2026-12-15).
    #[test]
    fn a_jobs_nested_run_doesnt_drain_the_queue() {
        /// Two runs of its own, and nothing else: a handler's.
        fn handler(cx: &RawCx, _: &HostCall<'_>) -> Result<Local> {
            cx.scope(|s| {
                s.run(&js("log.push('host-start')")).map_err(|e| s.owned_error(e))?;
                s.run(&js("log.push('host-end')")).map_err(|e| s.owned_error(e))?;
                Ok(Local::UNDEFINED)
            })
        }
        /// The same, resolving the promise as a thenable's `then` does
        /// (its first argument, rooted before the runs).
        fn thener(cx: &RawCx, call: &HostCall<'_>) -> Result<Local> {
            cx.scope(|s| {
                let resolve = s.root(call.arg(0));
                s.run(&js("log.push('host-start')")).map_err(|e| s.owned_error(e))?;
                s.run(&js("log.push('host-end')")).map_err(|e| s.owned_error(e))?;
                let undefined = s.root(Local::UNDEFINED);
                s.call(resolve, undefined, &[]).map_err(|e| s.owned_error(e))?;
                Ok(Local::UNDEFINED)
            })
        }
        /// The log `queue` leaves, `host` its host function.
        fn log(queue: &str, host: cloison::cx::HostFn) -> String {
            let mut vm = Vm::new();
            vm.with_handles(|s| {
                let f = s.host_function("host", 1, host);
                let g = s.global_object();
                let name = s.intern("host");
                s.set(g, name, f).expect("set");
                s.run(&js(queue)).expect("runs");
                let r = s.run(&js("log.join(',')")).expect("runs");
                s.string_of(r).expect("a string")
            })
        }
        const EXPECTED: &str = "host-start,host-end,second,continuation";
        let handled = log(
            "var log = [];
             Promise.resolve().then(host).then(function () { log.push('continuation') });
             Promise.resolve().then(function () { log.push('second') });",
            handler,
        );
        assert_eq!(handled, EXPECTED, "a handler of the host's");
        let thened = log(
            "var log = [];
             Promise.resolve({then: host}).then(function () { log.push('continuation') });
             Promise.resolve().then(function () { log.push('second') });",
            thener,
        );
        assert_eq!(thened, EXPECTED, "a thenable's then of the host's");
    }

    /// An event loop's poll settles the async waiters' promises from the
    /// VM stack's free top, as the jobs run: a host operation suspended
    /// below has its arguments at the base, which the promises' resolving
    /// functions would be called over (found by review on 2026-12-15).
    #[test]
    fn an_async_waiters_poll_keeps_a_callbacks_arguments() {
        fn echo(cx: &RawCx, call: &HostCall<'_>) -> Result<Local> {
            cx.scope(|s| {
                // (A waiter that times out, so the run's event loop polls
                // it; its promise's job runs under the callback.)
                s.run(&js("Atomics.waitAsync(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 1)"))
                    .map_err(|e| s.owned_error(e))?;
                let arg = s.root(call.arg(0));
                Ok(s.unrooted(arg))
            })
        }
        let mut vm = Vm::new();
        let got = vm.with_handles(|s| {
            let f = s.host_function("echo", 1, echo);
            let undefined = s.root(Local::UNDEFINED);
            let arg = s.root(Local::from(42.0));
            let r = s.call(f, undefined, &[arg]).expect("calls");
            s.display(r)
        });
        assert_eq!(got, "42", "the argument the callback read back after the poll");
    }
}

/// The host's own data on an object and on a function: what a binding
/// layer wraps its own things in, and the state of a callback that has
/// no environment of its own (`HandleScope::host_object`,
/// `host_function_with`, `host_data`).
mod host_data {
    use super::*;
    use cloison::cx::{HostCall, RawCx};
    use cloison::vm::Result;
    use std::cell::Cell;
    use std::rc::Rc;

    /// A payload that says when it is dropped, and what it holds.
    struct Probe {
        name: &'static str,
        calls: Cell<u32>,
        dropped: Rc<Cell<u32>>,
    }

    impl Probe {
        fn new(name: &'static str, dropped: &Rc<Cell<u32>>) -> Rc<Probe> {
            Rc::new(Probe { name, calls: Cell::new(0), dropped: Rc::clone(dropped) })
        }
    }

    impl Drop for Probe {
        fn drop(&mut self) {
            self.dropped.set(self.dropped.get() + 1);
        }
    }

    /// A host object is an ordinary object to JavaScript: its class is
    /// the host's, and nothing about it shows.
    #[test]
    fn a_host_object_looks_like_a_plain_object() {
        let mut vm = Vm::new();
        let dropped = Rc::new(Cell::new(0));
        let shown = vm.with_handles(|s| {
            let o = s.host_object(Probe::new("node", &dropped));
            let g = s.global_object();
            let name = s.intern("node");
            s.set(g, name, o).unwrap();
            // (Elements too, and far ones: a store past the density a
            // dense run needs puts them in a table of their own, which a
            // host object reaches as any other object does.)
            let src = "[typeof node, Object.prototype.toString.call(node), \
                       Object.getPrototypeOf(node) === Object.prototype, \
                       (node.tag = 'set', node.tag), JSON.stringify(node), \
                       Object.keys(node).join(), \
                       (node[0] = 'near', node[1e6] = 'far', node[0] + node[1e6]), \
                       Object.keys(node).length].join(' ')";
            let r = s.run(&js(src)).unwrap();
            s.string_of(r)
        });
        assert_eq!(shown.as_deref(), Some("object [object Object] true set {\"tag\":\"set\"} tag nearfar 3"));
    }

    /// The payload goes in and comes back, as the type it was made with
    /// and no other; anything else carries none.
    #[test]
    fn the_host_reads_its_data_back() {
        let mut vm = Vm::new();
        let dropped = Rc::new(Cell::new(0));
        vm.with_handles(|s| {
            let o = s.host_object(Probe::new("node", &dropped));
            let got = s.host_data::<Probe>(o).expect("its data");
            assert_eq!(got.name, "node");
            // (The same payload, not a copy of it.)
            got.calls.set(7);
            assert_eq!(s.host_data::<Probe>(o).unwrap().calls.get(), 7);
            // (Another type, and another object: nothing.)
            assert!(s.host_data::<String>(o).is_none(), "a payload of the wrong type");
            let plain = s.run(&js("({})")).unwrap();
            assert!(s.host_data::<Probe>(plain).is_none(), "a plain object has no data");
            let n = s.root(Local::from(1.0));
            assert!(s.host_data::<Probe>(n).is_none(), "a number has no data");
            let f = s.host_function("bare", 0, |_, _| Ok(Local::from(1)));
            assert!(s.host_data::<Probe>(f).is_none(), "a host function made without data");
        });
        assert_eq!(dropped.get(), 0, "still held by the VM");
    }

    /// A host object the host keeps reachable keeps its data, and finds
    /// it again where an evacuating collection put the object.
    #[test]
    fn a_live_host_objects_data_stays() {
        let mut vm = Vm::new();
        vm.set_gc_evacuate_all();
        let dropped = Rc::new(Cell::new(0));
        let (at, after) = vm.with_handles(|s| {
            let o = s.host_object(Probe::new("live", &dropped));
            let at = watched(s.unrooted(o).to_bits());
            let kept = s.persist(o);
            s.run(&js(CHURN)).expect("churn");
            let o = s.local(&kept);
            assert_eq!(s.host_data::<Probe>(o).expect("its data").name, "live");
            (at, watched(s.unrooted(o).to_bits()))
        });
        assert_eq!(dropped.get(), 0, "its object is alive");
        if moves() {
            assert_ne!(at, after, "the object moved");
        }
    }

    /// Properties a binding layer's object gets from JavaScript are
    /// keys made at run time, and past `DICTIONARY_AT` of them an object
    /// goes to dictionary mode -- which until this class existed only a
    /// plain object could do, every other class keeping its shapes. A
    /// host object does it too: made of 30,000 keys and emptied again,
    /// one took 20 seconds and 923 times a plain object's work before
    /// that, since each key made a shape, a transition and a field cell,
    /// and each delete past the first rebuilt the list of the rest.
    /// Dictionary mode leaves the `code` word alone, so the payload
    /// rides through the change of shape, the deletes' compaction and
    /// the evacuation after them.
    #[test]
    fn a_host_objects_data_survives_dictionary_mode() {
        let mut vm = Vm::new();
        vm.set_gc_evacuate_all();
        let dropped = Rc::new(Cell::new(0));
        let shown = vm.with_handles(|s| {
            let o = s.host_object(Probe::new("expando", &dropped));
            let kept = s.persist(o);
            let g = s.global_object();
            let name = s.intern("node");
            s.set(g, name, o).unwrap();
            // (Past the threshold, then half of them away and one
            // more: `dict_remove` compacts where twice the holes pass
            // the slots, which half of them alone is one short of, so
            // exactly 200 deletes buried the slots and left them there.)
            let src = "for (let i = 0; i < 400; ++i) node['k' + i] = i;
                       for (let i = 0; i < 400; i += 2) delete node['k' + i];
                       delete node.k3;
                       node.tag = 'late';
                       [Object.keys(node).length, node.k1, node.k399,
                        node.k0 === undefined, node.tag, typeof node].join(' ')";
            let r = s.run(&js(src)).expect("the churn of keys");
            let shown = s.string_of(r);
            // (The payload, through all of that and the collection the
            // churn below runs, where an evacuation moves the object.)
            assert_eq!(s.host_data::<Probe>(o).expect("its data").name, "expando");
            s.run(&js(CHURN)).expect("churn");
            let o = s.local(&kept);
            assert_eq!(s.host_data::<Probe>(o).expect("its data after a collection").name, "expando");
            let r = s.run(&js("[Object.keys(node).length, node.k399].join(' ')")).expect("read back");
            assert_eq!(s.string_of(r).as_deref(), Some("200 399"), "its properties after the collection");
            shown
        });
        assert_eq!(shown.as_deref(), Some("200 1 399 true late object"));
        assert_eq!(dropped.get(), 0, "its object is alive");
    }

    /// A host object nothing holds any more: a full collection finds it
    /// dead and drops the engine's reference to its payload, which ends
    /// the payload's life. The one finalizer this API has.
    #[test]
    fn a_dead_host_objects_data_is_dropped() {
        let mut vm = Vm::new();
        let dropped = Rc::new(Cell::new(0));
        vm.with_handles(|s| {
            // (Rooted in a scope of its own, so that nothing holds the
            // object once it ends -- as nothing holds a binding layer's
            // wrapper once JavaScript has let it go.)
            s.scope(|t, _| {
                let o = t.host_object(Probe::new("gone", &dropped));
                assert_eq!(t.host_data::<Probe>(o).unwrap().name, "gone");
            });
            assert_eq!(dropped.get(), 0, "nothing has collected yet");
            s.run(&js(CHURN)).expect("churn");
        });
        assert_eq!(dropped.get(), 1, "dropped by the collection that found it dead");
    }

    /// A payload the host still holds a clone of outlives the engine's
    /// drop: what the host keeps is the host's, which is why the data is
    /// handed over as an `Rc` and never as a borrow.
    #[test]
    fn a_payload_the_host_holds_outlives_the_engines_drop() {
        let mut vm = Vm::new();
        let dropped = Rc::new(Cell::new(0));
        let mine = Probe::new("mine", &dropped);
        vm.with_handles(|s| {
            s.scope(|t, _| {
                t.host_object(Rc::clone(&mine));
            });
            s.run(&js(CHURN)).expect("churn");
        });
        assert_eq!(dropped.get(), 0, "the host holds it");
        assert_eq!(Rc::strong_count(&mine), 1, "the engine let its own reference go");
        mine.calls.set(1);
        drop(mine);
        assert_eq!(dropped.get(), 1, "dropped where the host dropped it");
    }

    /// Many host objects, each with its own payload: those whose objects
    /// die are dropped and those whose objects live are not, under a
    /// collection at every safepoint.
    #[test]
    fn many_host_objects_keep_their_own_data() {
        let mut vm = Vm::new();
        let dropped = Rc::new(Cell::new(0));
        let kept = vm.with_handles(|s| {
            let mut kept = Vec::new();
            for i in 0..200 {
                s.scope(|t, _| {
                    let o = t.host_object(Probe::new("one of many", &dropped));
                    if i % 10 == 0 {
                        kept.push(t.persist(o));
                    }
                });
            }
            s.run(&js(CHURN)).expect("churn");
            for g in &kept {
                let o = s.local(g);
                assert_eq!(s.host_data::<Probe>(o).expect("its data").name, "one of many");
            }
            kept
        });
        assert_eq!(dropped.get(), 180, "the 180 whose objects died");
        drop(kept);
    }

    /// `the first argument + the count of this function's own calls`:
    /// one callback, its state in the function it was called as.
    fn counts(cx: &RawCx, call: &HostCall<'_>) -> Result<Local> {
        cx.scope(|s| {
            let f = s.root(call.callee());
            let arg = s.root(call.arg(0));
            let d = s.host_data::<Probe>(f).expect("a callback's own data");
            d.calls.set(d.calls.get() + 1);
            let n = s.to_number(arg).map_err(|e| s.owned_error(e))?;
            Ok(Local::from(n + f64::from(d.calls.get())))
        })
    }

    /// Two functions of one callback, each with its own state, told
    /// apart by the function they were called as -- through a hot loop,
    /// where compiled code makes the calls.
    #[test]
    fn a_host_function_finds_its_own_state() {
        let mut vm = Vm::new();
        let dropped = Rc::new(Cell::new(0));
        let (a, b) = (Probe::new("a", &dropped), Probe::new("b", &dropped));
        vm.with_handles(|s| {
            let g = s.global_object();
            for (name, data) in [("a", &a), ("b", &b)] {
                let f = s.host_function_with(name, 1, counts, Rc::clone(data));
                let k = s.intern(name);
                s.set(g, k, f).expect("set");
            }
            // (Its own data, read as it was given, before anything runs.)
            let f = s.run(&js("a")).unwrap();
            assert_eq!(s.host_data::<Probe>(f).expect("its data").name, "a");
            let r = s.run(&js("for (var i = 0, t = 0; i < 100000; i++) t += a(0) + b(0) * 2; t")).expect("runs");
            // (a: 1..100000, b: twice 1..100000.)
            assert_eq!(s.display(r), "15000150000");
            // (And reached every other way a function is: the callee the
            // trampoline reads is the host's function, not what dispatched
            // to it.)
            let r = s
                .run(&js("[a.call(null, 0), a.apply(null, [0]), a.bind(null)(0), Reflect.apply(a, null, [0]),
                          [0].map(a)[0], ({get x() { return a(0) }}).x].join()"))
                .expect("runs");
            assert_eq!(s.display(r), "100001,100002,100003,100004,100005,100006");
            // (A getter of the host's own, dispatched as an accessor:
            // the callee is the property's getter, which no call site
            // named. The case above reaches `a` by an ordinary call
            // from inside a getter of JavaScript's, which is a different
            // path.)
            let c = Probe::new("c", &dropped);
            let getter = s.host_function_with("own_name", 0, own_name, Rc::clone(&c));
            let g = s.global_object();
            let k = s.intern("getter");
            s.set(g, k, getter).expect("set");
            let r = s
                .run(&js("const o = {}; Object.defineProperty(o, 'x', {get: getter});
                          [o.x, Object.getOwnPropertyDescriptor(o, 'x').get === getter].join()"))
                .expect("runs");
            assert_eq!(s.display(r), "c,true", "the accessor's callee is the host's getter");
            assert_eq!(c.calls.get(), 1, "called once, through the accessor");
        });
        assert_eq!(a.calls.get(), 100_006);
        assert_eq!(b.calls.get(), 100_000);
        assert_eq!(dropped.get(), 0, "the host holds both");
    }

    /// A host function's data dies with the function, which needs no
    /// collection of the data's own: its code is the function's and is
    /// freed with it.
    #[test]
    fn a_host_functions_data_dies_with_it() {
        let mut vm = Vm::new();
        let dropped = Rc::new(Cell::new(0));
        vm.with_handles(|s| {
            s.scope(|t, _| {
                let f = t.host_function_with("gone", 0, counts, Probe::new("gone", &dropped));
                assert_eq!(t.host_data::<Probe>(f).unwrap().name, "gone");
            });
            s.run(&js(CHURN)).expect("churn");
        });
        assert_eq!(dropped.get(), 1, "freed with the function's code");
    }

    /// The payload a binding layer actually writes holds a `Global` of
    /// the callback it was made with, and releases it when it is
    /// dropped. `Global::drop` writes that slot, so the drop must happen
    /// where the collection has stopped reading the heap: done where it
    /// is taken out, the root-slot check (which a concurrent evacuating
    /// cycle turns on) found the cells of 200 such slots marked with no
    /// slot reaching them (found by review on 2026-12-15).
    ///
    /// It is also the host-data tests' run of the concurrent cycle, the
    /// path where the marking epoch the boxes are kept by is subtle.
    #[test]
    fn a_payload_releasing_a_global_is_dropped_after_the_collection() {
        struct Holder {
            /// Released as this is dropped, which writes its slot.
            _callback: cloison::vm::Global,
            dropped: Rc<Cell<u32>>,
        }
        impl Drop for Holder {
            fn drop(&mut self) {
                self.dropped.set(self.dropped.get() + 1);
            }
        }
        // (Both ways round: the root-slot check alone, where the
        // collection that prunes is the stop-the-world full one that also
        // checks -- which is what tripped -- and a concurrent evacuating
        // cycle, the host-data tests' run of the Start/Final path.)
        for cycles in [false, true] {
            let mut vm = Vm::new();
            if cycles {
                vm.set_gc_evacuate_cycles();
            } else {
                vm.set_gc_slots_check();
            }
            let dropped = Rc::new(Cell::new(0));
            let make = js("(function callback() { return 1 })");
            vm.with_handles(|s| {
                for _ in 0..200 {
                    s.scope(|t, _| {
                        let f = t.run(&make).expect("the callback");
                        let held = Holder { _callback: t.persist(f), dropped: Rc::clone(&dropped) };
                        t.host_object(Rc::new(held));
                    });
                }
                s.run(&js(CHURN)).expect("churn");
            });
            assert_eq!(dropped.get(), 200, "cycles {cycles}: every payload dropped, and its global released");
        }
    }

    /// What this API cannot collect, and a binding layer's commonest
    /// shape: a payload holding a `Global` of a callback that captures
    /// the wrapper the payload belongs to -- a DOM node's listener
    /// closing over the node. The slot a `Global` holds is a root
    /// whatever else is reachable, so the marking reaches the callback,
    /// the callback's upvalue reaches the wrapper, the wrapper keeps its
    /// box, and the box keeps the `Global`: a cycle through two
    /// languages, which neither collector can see the whole of. Nothing
    /// here is wrong; it is the limit of untraced host references, and
    /// collecting such a cycle needs a reference the marking follows only
    /// when the wrapper is reachable. Found by review on 2026-12-15.
    #[test]
    fn a_payloads_global_that_names_its_own_object_is_kept() {
        /// The callback, over the wrapper the global names, which it
        /// takes out of the global as it goes.
        const CAPTURING: &str = "(function () { const w = globalThis.wrapper; delete globalThis.wrapper;
                                                return function listener() { return w } })()";
        struct Holder {
            callback: std::cell::RefCell<Option<cloison::vm::Global>>,
            dropped: Rc<Cell<u32>>,
        }
        impl Drop for Holder {
            fn drop(&mut self) {
                self.dropped.set(self.dropped.get() + 1);
            }
        }
        // (Both: a callback that captures its wrapper, and one that
        // captures nothing. Only the capture makes the cycle, so only
        // the first is kept -- which is what tells the two apart.)
        for captures in [true, false] {
            let mut vm = Vm::new();
            let dropped = Rc::new(Cell::new(0));
            vm.with_handles(|s| {
                s.scope(|t, _| {
                    let held =
                        Rc::new(Holder { callback: std::cell::RefCell::new(None), dropped: Rc::clone(&dropped) });
                    let o = t.host_object(Rc::clone(&held));
                    let g = t.global_object();
                    let k = t.intern("wrapper");
                    t.set(g, k, o).expect("set");
                    // (The wrapper goes into the closure and out of the
                    // global, so the callback's upvalue is the only way
                    // to it -- and the payload's `Global`, the only way
                    // to the callback.)
                    let src = if captures {
                        CAPTURING
                    } else {
                        "delete globalThis.wrapper; (function listener() { return 1 })"
                    };
                    let f = t.run(&js(src)).expect("the callback");
                    *held.callback.borrow_mut() = Some(t.persist(f));
                });
                // The capturing source again, over the registers the
                // first run left: a frame's registers outlive its return
                // and are scanned as roots, so the `w` one of them still
                // held would keep the wrapper alive whatever the
                // `Global` did. Cleared, what is left is the cycle (see
                // `host_slots::a_listener_in_a_slot_dies_with_its_wrapper`,
                // which collects the same shape through a slot).
                s.run(&js(CAPTURING)).expect("the registers again");
                s.run(&js(CHURN)).expect("churn");
                s.run(&js(CHURN)).expect("churn again");
            });
            if captures {
                assert_eq!(dropped.get(), 0, "the cycle through the callback's upvalue keeps it");
            } else {
                assert_eq!(dropped.get(), 1, "no cycle: the wrapper died and its payload with it");
            }
        }
    }

    /// A host object carries its methods on a prototype of the host's,
    /// which is what a binding layer gives its wrappers
    /// (`HandleScope::set_prototype`).
    #[test]
    fn a_host_object_takes_a_prototype_of_the_hosts() {
        let mut vm = Vm::new();
        let dropped = Rc::new(Cell::new(0));
        let shown = vm.with_handles(|s| {
            let g = s.global_object();
            // (A prototype of the host's, with one method of the host's
            // on it, reading the receiver's data and not its own.)
            let proto = s.run(&js("globalThis.proto = {}")).unwrap();
            let m = s.host_function("name", 0, name_of);
            let k = s.intern("name");
            s.set(proto, k, m).expect("set");
            let o = s.host_object(Probe::new("node", &dropped));
            assert!(s.set_prototype(o, proto).expect("set_prototype"), "it took it");
            let name = s.intern("node");
            s.set(g, name, o).unwrap();
            let src = "[node.name(), Object.getPrototypeOf(node) === proto, \
                       node instanceof Object, typeof node.name].join(' ')";
            let r = s.run(&js(src)).unwrap();
            s.string_of(r)
        });
        assert_eq!(shown.as_deref(), Some("node true true function"));
        assert_eq!(dropped.get(), 0, "the object is the global's");
    }

    /// The name in this function's own data, taking no arguments: what
    /// a binding layer installs as an accessor, where the callee comes
    /// from the property and not from a call site.
    fn own_name(cx: &RawCx, call: &HostCall<'_>) -> Result<Local> {
        cx.scope(|s| {
            let f = s.root(call.callee());
            let d = s.host_data::<Probe>(f).expect("a callback's own data");
            d.calls.set(d.calls.get() + 1);
            let l = s.string(d.name).map_err(|e| s.owned_error(e))?;
            Ok(s.unrooted(l))
        })
    }

    /// The name in the receiver's data: what a binding layer's method
    /// does, reaching the host's thing through the object it was called
    /// on.
    fn name_of(cx: &RawCx, call: &HostCall<'_>) -> Result<Local> {
        cx.scope(|s| {
            let this = s.root(call.this());
            let d = s.host_data::<Probe>(this).expect("the receiver's data");
            let l = s.string(d.name).map_err(|e| s.owned_error(e))?;
            Ok(s.unrooted(l))
        })
    }
}

/// An operation that refuses its arguments is still an operation: it
/// ends the life of the `Local`s and of the error before it, as one that
/// accepts them does. `set_prototype` checked its two outside the
/// operation at first, so a refusal left both alive and that one
/// operation answered `Vm::thrown` with the run's error.
#[test]
fn a_refused_set_prototype_is_still_an_operation() {
    let mut vm = Vm::new();
    let e = vm.run(&js("throw new RangeError('no')")).unwrap_err();
    assert!(vm.thrown(&e).is_some(), "the error of the last run");
    let not_an_object = Local::from(1.0);
    let null = Local::NULL;
    let refused = not_an_object.set_prototype(&mut vm, null).unwrap_err();
    assert!(format!("{refused:?}").contains("not an object"), "refused: {refused:?}");
    assert!(vm.thrown(&e).is_none(), "the refused operation was an operation of this VM's");
}

/// `HandleScope::set_prototype` on a proxy: its `setPrototypeOf` trap
/// runs, as every other operation's traps do.
#[test]
fn set_prototype_runs_a_proxys_trap() {
    let mut vm = Vm::new();
    let (refused, taken, got) = vm.with_handles(|s| {
        let no = s.run(&js("new Proxy({}, {setPrototypeOf() { return false }})")).unwrap();
        let yes = s
            .run(&js("globalThis.taken = null; new Proxy({}, {setPrototypeOf(t, p) { taken = p; return true }})"))
            .unwrap();
        let proto = s.run(&js("({marker: 1})")).unwrap();
        let refused = s.set_prototype(no, proto).expect("a refusing trap is not an error");
        let taken = s.set_prototype(yes, proto).expect("an accepting trap");
        let got = s.run(&js("taken && taken.marker")).unwrap();
        (refused, taken, s.display(got))
    });
    assert!(!refused, "the trap refused, so SetPrototypeOf is false");
    assert!(taken, "the trap accepted");
    assert_eq!(got, "1", "the trap was called with the prototype");
}

/// The slots of a host object's that hold JavaScript values: the host's
/// traced reference, beside the root a `Global` is
/// (`HandleScope::host_object_with_slots`, `host_slot`, `set_host_slot`).
mod host_slots {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    /// A payload that says when it is dropped.
    struct Probe {
        name: &'static str,
        dropped: Rc<Cell<u32>>,
    }

    impl Probe {
        fn new(name: &'static str, dropped: &Rc<Cell<u32>>) -> Rc<Probe> {
            Rc::new(Probe { name, dropped: Rc::clone(dropped) })
        }
    }

    impl Drop for Probe {
        fn drop(&mut self) {
            self.dropped.set(self.dropped.get() + 1);
        }
    }

    /// What a slot names is kept while the object holding it is, and no
    /// longer: an inner wrapper nothing else names at all -- its scope
    /// ended, no property holds it, no `Global` -- survives two full
    /// collections and comes back out of the slot as itself; the slot
    /// cleared, the next collection takes it, while the wrapper that held
    /// it lives on. Nothing of JavaScript's ever named the inner wrapper,
    /// so the slot is all there was.
    #[test]
    fn a_slot_keeps_what_nothing_else_names() {
        let mut vm = Vm::new();
        let dropped = Rc::new(Cell::new(0));
        let name = vm.with_handles(|s| {
            let o = s.host_object_with_slots(Probe::new("outer", &dropped), 2);
            let g = s.global_object();
            let k = s.intern("wrapper");
            s.set(g, k, o).expect("set");
            // (Made and put in the slot in a scope of its own, which ends
            // here: after it the slot is the only reference to it.)
            s.scope(|t, lift| {
                let inner = t.host_object(Probe::new("inner", &dropped));
                t.set_host_slot(lift.lift(o), 0, inner);
            });
            s.run(&js(CHURN)).expect("churn");
            s.run(&js(CHURN)).expect("churn again");
            assert_eq!(dropped.get(), 0, "the slot keeps the inner wrapper, which nothing else names");
            // (Read back in a scope of its own, which ends: a root of
            // this one's would be another way to it.)
            let name = s.scope(|t, lift| {
                let back = t.host_slot(lift.lift(o), 0);
                t.host_data::<Probe>(back).expect("the inner wrapper's payload").name
            });
            // (Cleared: the slot was the only way to it.)
            let nothing = s.root(Local::UNDEFINED);
            s.set_host_slot(o, 0, nothing);
            s.run(&js(CHURN)).expect("churn once cleared");
            s.run(&js(CHURN)).expect("churn once cleared again");
            assert_eq!(dropped.get(), 1, "the inner wrapper died with the slot that named it");
            name
        });
        assert_eq!(name, "inner", "the slot gave back the object it was set to");
        drop(vm);
        assert_eq!(dropped.get(), 2, "and the outer wrapper with its VM");
    }

    /// Two wrappers naming each other through their slots, and nothing
    /// else naming either: the cycle dies whole. A slot is traced from
    /// the object that holds it and is no root of its own, which is the
    /// whole difference from a `Global` -- two `Global`s in this shape
    /// keep each other for good, since each slot is a root whatever
    /// reaches it. Nothing of JavaScript's is in this at all: the cycle
    /// is of the host's references only.
    #[test]
    fn a_cycle_of_slots_dies_whole() {
        let mut vm = Vm::new();
        let dropped = Rc::new(Cell::new(0));
        vm.with_handles(|s| {
            s.scope(|t, _| {
                let a = t.host_object_with_slots(Probe::new("a", &dropped), 1);
                let b = t.host_object_with_slots(Probe::new("b", &dropped), 1);
                t.set_host_slot(a, 0, b);
                t.set_host_slot(b, 0, a);
            });
            s.run(&js(CHURN)).expect("churn");
            s.run(&js(CHURN)).expect("churn again");
        });
        assert_eq!(dropped.get(), 2, "both payloads dropped: nothing outside the cycle named either");
    }

    /// The shape untraced host references cannot collect, collected: a
    /// listener closing over the wrapper it is a slot of -- a DOM node's
    /// event listener, a binding layer's commonest shape. The marking
    /// reaches the listener only through the wrapper, and the wrapper
    /// only through the listener's upvalue, so the pair is dead as a
    /// whole and dies as a whole. With a `Global` for the listener
    /// instead of a slot the same pair is kept for good
    /// (`host_data::a_payloads_global_that_names_its_own_object_is_kept`).
    #[test]
    fn a_listener_in_a_slot_dies_with_its_wrapper() {
        /// The listener, over the wrapper the global names, which it
        /// takes out of the global as it goes.
        const LISTENER: &str = "(function () { const w = globalThis.wrapper; delete globalThis.wrapper;
                                               return function listener() { return w } })()";
        // (Both: a listener that captures its wrapper, and one that
        // captures nothing. The capture is what made the cycle, and
        // neither is kept now.)
        for captures in [true, false] {
            let mut vm = Vm::new();
            let dropped = Rc::new(Cell::new(0));
            vm.with_handles(|s| {
                s.scope(|t, _| {
                    let o = t.host_object_with_slots(Probe::new("node", &dropped), 1);
                    let g = t.global_object();
                    let k = t.intern("wrapper");
                    t.set(g, k, o).expect("set");
                    // (The wrapper goes into the closure and out of the
                    // global, so the listener's upvalue is the only way
                    // to it -- and the wrapper's slot, the only way to
                    // the listener.)
                    let src = if captures {
                        LISTENER
                    } else {
                        "delete globalThis.wrapper; (function listener() { return 1 })"
                    };
                    let f = t.run(&js(src)).expect("the listener");
                    t.set_host_slot(o, 0, f);
                });
                // The same source again, over the registers the first run
                // left: a frame's registers outlive its return (the next
                // run's frames reuse them) and are scanned as roots, so
                // the `w` the capturing run left in one would keep the
                // wrapper alive whatever the slots did -- which is what
                // this run clears, and what makes the two cases
                // comparable.
                s.run(&js(LISTENER)).expect("the registers again");
                s.run(&js(CHURN)).expect("churn");
                s.run(&js(CHURN)).expect("churn again");
            });
            assert_eq!(dropped.get(), 1, "captures {captures}: the wrapper died, and its listener with it");
        }
    }

    /// A slot is a slot of a cell, so an evacuation moves what it names
    /// and rewrites the slot: the object's address read through the slot
    /// before and after, under each way of evacuating (as
    /// `a_scoped_local_follows_its_object_as_it_moves`). Read in a scope
    /// of its own each time, and not kept in this one: a scope's handles
    /// are rewritable root slots, which a collection updates as it moves
    /// what they name (`Vm::each_root_slot`), so one would not stop the
    /// move -- it would be a second way to the object, and the slot would
    /// no longer be the only thing holding it.
    #[test]
    fn a_slot_is_rewritten_by_an_evacuation() {
        for cycles in [false, true] {
            let mut vm = Vm::new();
            if cycles {
                vm.set_gc_evacuate_cycles();
            } else {
                vm.set_gc_evacuate_all();
            }
            let dropped = Rc::new(Cell::new(0));
            let got = vm.with_handles(|s| {
                let o = s.host_object_with_slots(Probe::new("outer", &dropped), 1);
                let g = s.global_object();
                let k = s.intern("wrapper");
                s.set(g, k, o).expect("set");
                // (An object of JavaScript's, which the slot alone holds
                // once its scope has ended.)
                s.scope(|t, lift| {
                    let v = t.run(&js("({mark: 'kept'})")).expect("the object");
                    t.set_host_slot(lift.lift(o), 0, v);
                });
                let at = address_in_slot(s, o);
                for _ in 0..3 {
                    s.run(&js(CHURN)).expect("churn");
                }
                if moves() {
                    assert_ne!(address_in_slot(s, o), at, "cycles {cycles}: the slot's object never moved");
                }
                // (And it is that object still, read where it went.)
                let back = s.host_slot(o, 0);
                let mark = s.intern("mark");
                let r = s.get(back, mark).expect("its property, where it went");
                s.string_of(r)
            });
            assert_eq!(got.as_deref(), Some("kept"), "cycles {cycles}: read through the slot after the collections");
            vm.verify_heap();
        }
    }

    /// A young object stored in the slot of a wrapper that is already old
    /// survives the next minor collection. The store takes the card
    /// barrier every slot store takes (`heap::store`), so a collection
    /// that traces an old cell only where a card names it still finds
    /// what the slot names; without it the buffer is never scanned, the
    /// object is unreachable and the slot is left naming freed space.
    /// `a_slot_keeps_what_nothing_else_names` cannot reach that case: the
    /// wrapper and what it holds are both young there, and a minor
    /// collection traces young cells whatever the cards say.
    ///
    /// (Under `CLOISON_GC_FULL` every collection is a full one, which
    /// traces from the roots and needs no card, so there the test passes
    /// without exercising the barrier.)
    #[test]
    fn a_young_object_in_an_old_slot_survives_a_minor_collection() {
        /// The object the slot is to hold, run twice: once for the slot,
        /// once over the registers the first run left.
        const YOUNG: &str = "({mark: 'young'})";
        let mut vm = Vm::new();
        // (Collecting often, checking references and poisoning what it
        // frees: a slot left naming a freed cell then reads as poison
        // rather than as the bytes that happen to be left there, which is
        // what makes this test see the barrier's absence at all.)
        vm.set_gc_verify(1 << 20);
        let dropped = Rc::new(Cell::new(0));
        let got = vm.with_handles(|s| {
            let o = s.host_object_with_slots(Probe::new("outer", &dropped), 1);
            let g = s.global_object();
            let k = s.intern("wrapper");
            s.set(g, k, o).expect("set");
            // (Both the wrapper and its slots old: a full collection
            // makes every survivor old, and the global names it.)
            s.run(&js(CHURN)).expect("churn");
            // (Young, stored into the old wrapper's slot: this scope
            // ends, and the same source runs again over the registers
            // that run left naming it, so the slot is the only way to
            // it -- a frame's registers outlive its return and are
            // scanned as roots, which would keep it alive whatever the
            // barrier did.)
            s.scope(|t, lift| {
                let v = t.run(&js(YOUNG)).expect("the object");
                t.set_host_slot(lift.lift(o), 0, v);
            });
            s.run(&js(YOUNG)).expect("the registers again");
            // (Allocation and no collection of the whole heap: the minor
            // ones a budget's worth of cells brings on. Then as much
            // again, to put cells where a minor collection would have
            // freed this one -- so that a slot naming freed space does
            // not read as though nothing had happened.)
            for _ in 0..4 {
                s.run(&js("for (var i = 0; i < 2e5; i++) var x = {i: [i]};")).expect("minor collections");
            }
            let back = s.host_slot(o, 0);
            let mark = s.intern("mark");
            let r = s.get(back, mark).expect("its property");
            s.string_of(r)
        });
        assert_eq!(got.as_deref(), Some("young"), "the young object in an old slot survived");
        vm.verify_heap();
    }

    /// How many slots an object has, and nothing of them showing to
    /// JavaScript: no property, no key, no own symbol.
    #[test]
    fn slots_count_and_show_nothing_to_javascript() {
        let mut vm = Vm::new();
        let dropped = Rc::new(Cell::new(0));
        let shown = vm.with_handles(|s| {
            let o = s.host_object_with_slots(Probe::new("node", &dropped), 3);
            assert_eq!(s.host_slots(o), 3, "the slots it was made with");
            // (Anything else has none, so a host asks before it reads.)
            let plain = s.host_object(Probe::new("plain", &dropped));
            assert_eq!(s.host_slots(plain), 0, "a host object made without slots");
            let js_object = s.run(&js("({})")).expect("an object");
            assert_eq!(s.host_slots(js_object), 0, "an object of JavaScript's");
            let n = s.root(Local::from(1.0));
            assert_eq!(s.host_slots(n), 0, "a number");
            // (A value in every slot, which JavaScript must not see.)
            let f = s.run(&js("(function l() { return 1 })")).expect("a function");
            for i in 0..3 {
                s.set_host_slot(o, i, f);
            }
            let g = s.global_object();
            let k = s.intern("node");
            s.set(g, k, o).expect("set");
            let src = "[Object.keys(node).length, Object.getOwnPropertyNames(node).length, \
                       Object.getOwnPropertySymbols(node).length, JSON.stringify(node), \
                       (node.tag = 'set', Object.keys(node).join())].join(' ')";
            let r = s.run(&js(src)).expect("the script");
            s.string_of(r)
        });
        assert_eq!(shown.as_deref(), Some("0 0 0 {} tag"));
    }

    /// The slots are distinct places: each starts `undefined`, each keeps
    /// what it was given across collections while the others keep theirs,
    /// and clearing one leaves the rest. An implementation that read or
    /// wrote slot 0 whatever the index would pass every other test here,
    /// since they use one slot or give every slot the same value.
    #[test]
    fn the_slots_are_independent_places() {
        /// What slot `i` of `o`'s names, as a string, read in a scope of
        /// its own so the reading roots nothing afterwards.
        fn mark_in<'s>(
            s: &mut cloison::handles::HandleScope<'_, 's>,
            o: cloison::handles::ScopedLocal<'s>,
            i: usize,
        ) -> String {
            s.scope(|t, lift| {
                let at = t.host_slot(lift.lift(o), i);
                let shown = t.display(at);
                if shown == "undefined" {
                    return shown;
                }
                let mark = t.intern("mark");
                let v = t.get(at, mark).expect("the object's mark");
                t.display(v)
            })
        }
        let mut vm = Vm::new();
        let dropped = Rc::new(Cell::new(0));
        vm.with_handles(|s| {
            let o = s.host_object_with_slots(Probe::new("node", &dropped), 3);
            let g = s.global_object();
            let k = s.intern("wrapper");
            s.set(g, k, o).expect("set");
            // (Every slot starts `undefined`: the buffer is made so.)
            for i in 0..3 {
                assert_eq!(mark_in(s, o, i), "undefined", "slot {i} before anything was put in it");
            }
            // (A distinct object for each, held by its slot alone once
            // the scope that made it has ended.)
            for i in 0..3 {
                s.scope(|t, lift| {
                    let src = format!("({{mark: 'v{i}'}})");
                    let v = t.run(&js(&src)).expect("the object");
                    t.set_host_slot(lift.lift(o), i, v);
                });
            }
            s.run(&js(CHURN)).expect("churn");
            s.run(&js(CHURN)).expect("churn again");
            for i in 0..3 {
                assert_eq!(mark_in(s, o, i), format!("v{i}"), "slot {i} after the collections");
            }
            // (One cleared, the others untouched.)
            let nothing = s.root(Local::UNDEFINED);
            s.set_host_slot(o, 1, nothing);
            s.run(&js(CHURN)).expect("churn once cleared");
            assert_eq!(mark_in(s, o, 0), "v0", "slot 0 after slot 1 was cleared");
            assert_eq!(mark_in(s, o, 1), "undefined", "the slot that was cleared");
            assert_eq!(mark_in(s, o, 2), "v2", "slot 2 after slot 1 was cleared");
        });
        vm.verify_heap();
    }

    /// A slot past the ones an object has is a programming error of the
    /// host's, and says so, as indexing does -- reading it and writing
    /// it, and on an object that has none at all.
    #[test]
    fn a_slot_past_the_end_panics() {
        let mut vm = Vm::new();
        let dropped = Rc::new(Cell::new(0));
        vm.with_handles(|s| {
            let o = s.host_object_with_slots(Probe::new("node", &dropped), 1);
            let plain = s.host_object(Probe::new("plain", &dropped));
            let one = s.root(Local::from(1.0));
            assert!(catch_unwind(AssertUnwindSafe(|| read(s, o, 1))).is_err(), "read past the end");
            assert!(catch_unwind(AssertUnwindSafe(|| read(s, plain, 0))).is_err(), "read of one with none");
            assert!(catch_unwind(AssertUnwindSafe(|| write(s, o, 1, one))).is_err(), "write past the end");
            // (The slot it does have still works.)
            s.set_host_slot(o, 0, one);
            let at = s.host_slot(o, 0);
            assert_eq!(s.display(at), "1");
        });
    }

    /// Where the object in slot 0 of `o`'s is, read in a scope of its
    /// own so that nothing of the caller's roots it afterwards, and in
    /// `watched` form so that holding it pins nothing.
    fn address_in_slot<'s>(s: &mut cloison::handles::HandleScope<'_, 's>, o: cloison::handles::ScopedLocal<'s>) -> u64 {
        s.scope(|t, lift| {
            let at = t.host_slot(lift.lift(o), 0);
            watched(t.unrooted(at).to_bits())
        })
    }

    /// `s.host_slot(o, i)`, for a closure that catches its panic (the
    /// scope is borrowed mutably, so each takes it in turn).
    fn read<'s>(
        s: &mut cloison::handles::HandleScope<'_, 's>,
        o: cloison::handles::ScopedLocal<'s>,
        i: usize,
    ) -> cloison::handles::ScopedLocal<'s> {
        s.host_slot(o, i)
    }

    /// `s.set_host_slot(o, i, v)`, as [`read`].
    fn write<'s>(
        s: &mut cloison::handles::HandleScope<'_, 's>,
        o: cloison::handles::ScopedLocal<'s>,
        i: usize,
        v: cloison::handles::ScopedLocal<'s>,
    ) {
        s.set_host_slot(o, i, v);
    }
}

/// Owner-thread finalization of dead host objects
/// (`HandleScope::host_object_with_finalizer`, `FinalizeCx`, `FinalizeHandle`).
mod host_finalizer {
    use super::*;
    use cloison::cx::{FinalizeCx, FinalizeHandle};
    use cloison::vm::Global;
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;
    use std::rc::Rc;
    use std::thread::ThreadId;

    /// A finalizer runs once, on the VM's owner thread, when the wrapper
    /// dies -- even if the host still holds an `Rc` clone of the payload
    /// (so `Drop` has not run yet) -- and does not run again on later
    /// collections or when the VM drops.
    #[test]
    fn finalizer_runs_once_on_owner_thread_even_when_payload_is_cloned() {
        struct Track {
            owner: ThreadId,
            finalized: Cell<u32>,
            saw_finalizing: Cell<bool>,
            dropped: Rc<Cell<u32>>,
        }
        impl Drop for Track {
            fn drop(&mut self) {
                self.dropped.set(self.dropped.get() + 1);
            }
        }
        fn hook(cx: &FinalizeCx<'_>, h: &FinalizeHandle<'_>) {
            let t = h.data::<Track>().expect("Track payload");
            assert!(h.data::<String>().is_none(), "wrong type returns None");
            assert!(Rc::ptr_eq(&h.data_rc::<Track>().unwrap(), &h.data_rc::<Track>().unwrap()));
            assert_eq!(std::thread::current().id(), t.owner, "runs on the VM's owner thread");
            t.saw_finalizing.set(cx.is_finalizing());
            t.finalized.set(t.finalized.get() + 1);
        }

        let owner = std::thread::current().id();
        let dropped = Rc::new(Cell::new(0));
        let track = Rc::new(Track {
            owner,
            finalized: Cell::new(0),
            saw_finalizing: Cell::new(false),
            dropped: Rc::clone(&dropped),
        });
        {
            let mut vm = Vm::new();
            assert!(!vm.is_finalizing());
            vm.with_handles(|s| {
                s.scope(|t, _| {
                    let _ = t.host_object_with_finalizer(Rc::clone(&track), 0, hook);
                });
                s.run(&js(CHURN)).expect("first churn");
                assert_eq!(track.finalized.get(), 1, "finalized when wrapper died");
                assert!(track.saw_finalizing.get(), "cx.is_finalizing() was true");
                assert_eq!(dropped.get(), 0, "host still holds an Rc clone");
                s.run(&js(CHURN)).expect("second churn");
                assert_eq!(track.finalized.get(), 1, "never finalized twice");
            });
            assert!(!vm.is_finalizing());
            // Dropping `vm` must not finalize the already-finalized wrapper again.
        }
        assert_eq!(track.finalized.get(), 1, "still once after Vm::drop");
        assert_eq!(dropped.get(), 0, "host still holds the Rc");
        drop(track);
        assert_eq!(dropped.get(), 1, "Drop runs when the last Rc goes away");
    }

    /// E10 browser witness: a dead owner's finalizer unregisters its id
    /// from an identity map, reads a live sibling proxy's payload, clears
    /// the owner slot on that live proxy (after evacuation may have moved
    /// it), and drops its `Global` reference to the proxy cleanly under
    /// `CLOISON_GC_SLOTS`.
    #[test]
    fn finalizer_unregisters_identity_and_clears_live_sibling_slot() {
        struct ProxyPayload {
            cleared: Cell<bool>,
        }
        struct OwnerPayload {
            id: u32,
            map: Rc<RefCell<HashMap<u32, &'static str>>>,
            proxy: RefCell<Option<Global>>,
            finalized: Rc<Cell<u32>>,
        }
        fn finalize_owner(cx: &FinalizeCx<'_>, h: &FinalizeHandle<'_>) {
            let owner = h.data::<OwnerPayload>().expect("OwnerPayload");
            assert!(cx.is_finalizing());
            assert!(owner.map.borrow_mut().remove(&owner.id).is_some(), "unregistered once");
            if let Some(proxy_global) = owner.proxy.borrow_mut().take() {
                assert_eq!(cx.host_slots(&proxy_global), 1);
                let p = cx.host_data::<ProxyPayload>(&proxy_global).expect("live proxy payload");
                cx.clear_host_slot(&proxy_global, 0);
                p.cleared.set(true);
                drop(proxy_global);
            }
            owner.finalized.set(owner.finalized.get() + 1);
        }

        let mut vm = Vm::new();
        vm.set_gc_evacuate_all();
        vm.set_gc_slots_check();
        let map = Rc::new(RefCell::new(HashMap::new()));
        let finalized = Rc::new(Cell::new(0));
        let proxy_data = Rc::new(ProxyPayload { cleared: Cell::new(false) });

        vm.with_handles(|s| {
            let proxy = s.host_object_with_slots(Rc::clone(&proxy_data), 1);
            let proxy_global = s.persist(proxy);

            s.scope(|t, lift| {
                let owner_payload = Rc::new(OwnerPayload {
                    id: 42,
                    map: Rc::clone(&map),
                    proxy: RefCell::new(Some(proxy_global.clone())),
                    finalized: Rc::clone(&finalized),
                });
                map.borrow_mut().insert(42, "node-42");
                let owner = t.host_object_with_finalizer(owner_payload, 0, finalize_owner);
                // Put an object in slot 0 of the proxy (standing for the owner).
                let sentinel = t.run(&js("({kind: 'owner'})")).expect("sentinel");
                t.set_host_slot(lift.lift(proxy), 0, sentinel);
                let _ = owner;
            });

            // Collect and evacuate: `proxy` survives (rooted by `proxy` in `s`
            // and `proxy_global`), while `owner` dies and clears `proxy`'s slot 0.
            s.run(&js(CHURN)).expect("churn");
            assert_eq!(finalized.get(), 1, "owner finalized once");
            assert!(map.borrow().is_empty(), "owner unregistered from identity map");
            assert!(proxy_data.cleared.get(), "proxy payload updated in finalizer");

            let slot0 = s.host_slot(proxy, 0);
            assert_eq!(s.display(slot0), "undefined", "proxy's owner slot was cleared");
            drop(proxy_global);
        });
        vm.verify_heap();
    }

    /// Weak references (`WeakRef` and `WeakMap`) to a dying host object
    /// are cleared before its finalizer runs.
    #[test]
    fn finalizer_runs_after_weak_references_are_cleared() {
        struct Flag(Rc<Cell<u32>>);
        fn hook(_: &FinalizeCx<'_>, h: &FinalizeHandle<'_>) {
            let f = h.data::<Flag>().unwrap();
            f.0.set(f.0.get() + 1);
        }

        let mut vm = Vm::new();
        let finalized = Rc::new(Cell::new(0));
        let deref_after = vm.with_handles(|s| {
            s.scope(|t, _| {
                let o = t.host_object_with_finalizer(Rc::new(Flag(Rc::clone(&finalized))), 0, hook);
                let g = t.global_object();
                let k = t.intern("target");
                t.set(g, k, o).unwrap();
                t.run(&js("globalThis.wr = new WeakRef(target); globalThis.wm = new WeakMap(); wm.set(target, 1); delete globalThis.target;"))
                    .unwrap();
            });
            // A separate run clears `WeakRef`'s job-scoped `kept_alive` first.
            s.run(&js(CHURN)).unwrap();
            let r = s.run(&js("wr.deref() === undefined")).unwrap();
            s.display(r)
        });
        assert_eq!(finalized.get(), 1, "finalizer ran once");
        assert_eq!(deref_after, "true", "WeakRef was cleared");
        assert_eq!(vm.weak_entry_count(), 0, "WeakMap entry was cleared");
    }

    /// A finalizer that drops the last `Global` keeping another host
    /// object alive must not run that second object's finalizer inside
    /// the same pass: the second object was marked live in this cycle
    /// and is finalized by a subsequent full collection.
    #[test]
    fn finalizer_dropping_last_global_defers_targets_finalizer() {
        struct Parent {
            child: RefCell<Option<Global>>,
            in_parent: Rc<Cell<bool>>,
            child_finalized: Rc<Cell<u32>>,
            log: Rc<RefCell<Vec<&'static str>>>,
        }
        struct Child {
            in_parent: Rc<Cell<bool>>,
            finalized: Rc<Cell<u32>>,
            log: Rc<RefCell<Vec<&'static str>>>,
        }
        fn finalize_parent(_: &FinalizeCx<'_>, h: &FinalizeHandle<'_>) {
            let p = h.data::<Parent>().unwrap();
            p.in_parent.set(true);
            drop(p.child.borrow_mut().take());
            assert_eq!(p.child_finalized.get(), 0, "child must not finalize during parent's hook");
            p.log.borrow_mut().push("parent");
            p.in_parent.set(false);
        }
        fn finalize_child(_: &FinalizeCx<'_>, h: &FinalizeHandle<'_>) {
            let c = h.data::<Child>().unwrap();
            assert!(!c.in_parent.get(), "child must not run nested inside parent's hook");
            c.finalized.set(c.finalized.get() + 1);
            c.log.borrow_mut().push("child");
        }

        #[inline(never)]
        fn make_pair(
            s: &mut cloison::handles::HandleScope<'_, '_>,
            in_parent: &Rc<Cell<bool>>,
            child_finalized: &Rc<Cell<u32>>,
            log: &Rc<RefCell<Vec<&'static str>>>,
        ) {
            s.scope(|t, _| {
                let child = t.host_object_with_finalizer(
                    Rc::new(Child {
                        in_parent: Rc::clone(in_parent),
                        finalized: Rc::clone(child_finalized),
                        log: Rc::clone(log),
                    }),
                    0,
                    finalize_child,
                );
                let child_global = t.persist(child);
                let _parent = t.host_object_with_finalizer(
                    Rc::new(Parent {
                        child: RefCell::new(Some(child_global)),
                        in_parent: Rc::clone(in_parent),
                        child_finalized: Rc::clone(child_finalized),
                        log: Rc::clone(log),
                    }),
                    0,
                    finalize_parent,
                );
            });
        }

        let mut vm = Vm::new();
        let in_parent = Rc::new(Cell::new(false));
        let child_finalized = Rc::new(Cell::new(0));
        let log = Rc::new(RefCell::new(Vec::new()));
        let stress = std::env::var_os("CLOISON_GC_STRESS").is_some();

        vm.with_handles(|s| {
            make_pair(s, &in_parent, &child_finalized, &log);
            // One full collection: finalizes `parent`, which drops `child`'s
            // last Global; `child` stays alive until the next full collection.
            s.run(&js("$262.gc()")).unwrap();
            if !stress {
                assert_eq!(*log.borrow(), vec!["parent"], "only parent finalized in the first pass");
                assert_eq!(child_finalized.get(), 0);
            }
            s.run(&js("$262.gc()")).unwrap();
        });
        assert_eq!(*log.borrow(), vec!["parent", "child"]);
        assert_eq!(child_finalized.get(), 1);
    }

    /// Wrappers still live when the VM drops run their finalizers once
    /// during `Vm::drop` (with all live boxes intact across the pass so
    /// cross-references via `Global` remain sound), while wrappers
    /// already finalized by an earlier GC do not run again.
    #[test]
    fn finalizer_runs_once_on_vm_drop_for_live_wrappers() {
        struct Item {
            name: &'static str,
            peer: RefCell<Option<Global>>,
            counts: Rc<RefCell<HashMap<&'static str, u32>>>,
        }
        fn hook(cx: &FinalizeCx<'_>, h: &FinalizeHandle<'_>) {
            let item = h.data::<Item>().unwrap();
            if let Some(peer) = item.peer.borrow().as_ref() {
                // Reading a peer through a Global stays sound during Vm::drop
                // because all boxes stay owned until every hook finishes.
                let peer_data = cx.host_data::<Item>(peer).expect("peer box still valid during pass");
                assert_eq!(peer_data.name, "live");
            }
            *item.counts.borrow_mut().entry(item.name).or_insert(0) += 1;
        }

        let counts = Rc::new(RefCell::new(HashMap::new()));
        let kept_live;
        {
            let mut vm = Vm::new();
            kept_live = vm.with_handles(|s| {
                s.scope(|t, _| {
                    t.host_object_with_finalizer(
                        Rc::new(Item { name: "dead", peer: RefCell::new(None), counts: Rc::clone(&counts) }),
                        0,
                        hook,
                    );
                });
                let live = s.host_object_with_finalizer(
                    Rc::new(Item { name: "live", peer: RefCell::new(None), counts: Rc::clone(&counts) }),
                    0,
                    hook,
                );
                let live_g = s.persist(live);
                let watcher = s.host_object_with_finalizer(
                    Rc::new(Item {
                        name: "watcher",
                        peer: RefCell::new(Some(live_g.clone())),
                        counts: Rc::clone(&counts),
                    }),
                    0,
                    hook,
                );
                let watcher_g = s.persist(watcher);
                s.run(&js(CHURN)).unwrap();
                assert_eq!(counts.borrow().get("dead").copied(), Some(1));
                assert_eq!(counts.borrow().get("live").copied(), None);
                assert_eq!(counts.borrow().get("watcher").copied(), None);
                (live_g, watcher_g)
            });
        }
        drop(kept_live);
        assert_eq!(counts.borrow().get("dead").copied(), Some(1), "dead wrapper finalized once");
        assert_eq!(counts.borrow().get("live").copied(), Some(1), "live wrapper finalized on Vm::drop");
        assert_eq!(counts.borrow().get("watcher").copied(), Some(1), "watcher finalized on Vm::drop");
    }

    /// `FinalizeCx` rejects a `Global` belonging to a different VM.
    #[test]
    fn finalizer_rejects_foreign_global() {
        struct Foreign {
            other: Global,
            rejected: Rc<Cell<u32>>,
        }
        fn hook(cx: &FinalizeCx<'_>, h: &FinalizeHandle<'_>) {
            let f = h.data::<Foreign>().unwrap();
            let mut n = 0;
            if catch_unwind(AssertUnwindSafe(|| cx.host_data::<u32>(&f.other))).is_err() {
                n += 1;
            }
            if catch_unwind(AssertUnwindSafe(|| cx.host_slots(&f.other))).is_err() {
                n += 1;
            }
            if catch_unwind(AssertUnwindSafe(|| cx.clear_host_slot(&f.other, 0))).is_err() {
                n += 1;
            }
            f.rejected.set(n);
        }

        let mut vm_a = Vm::new();
        let mut vm_b = Vm::new();
        let other = vm_b.with_handles(|s| {
            let o = s.host_object_with_slots(Rc::new(7u32), 1);
            s.persist(o)
        });
        let rejected = Rc::new(Cell::new(0));
        vm_a.with_handles(|s| {
            s.scope(|t, _| {
                t.host_object_with_finalizer(Rc::new(Foreign { other, rejected: Rc::clone(&rejected) }), 0, hook);
            });
            s.run(&js(CHURN)).unwrap();
        });
        assert_eq!(rejected.get(), 3, "all three FinalizeCx operations rejected a foreign Global");
    }

    /// A thousand host wrappers with slots and finalizers dying together
    /// under full evacuation and root-slot checking leave the heap intact.
    #[test]
    fn thousand_wrappers_dying_together_verify_cleanly() {
        struct Wrapper {
            id: usize,
            count: Rc<Cell<usize>>,
            live_sibling: Option<Global>,
        }
        fn hook(cx: &FinalizeCx<'_>, h: &FinalizeHandle<'_>) {
            let w = h.data::<Wrapper>().unwrap();
            if let Some(g) = &w.live_sibling {
                let s = cx.host_data::<Wrapper>(g).expect("live sibling");
                assert_eq!(s.id, usize::MAX);
            }
            w.count.set(w.count.get() + 1);
        }

        let mut vm = Vm::new();
        vm.set_gc_evacuate_all();
        vm.set_gc_slots_check();
        let finalized = Rc::new(Cell::new(0));
        let survivor_finalized = Rc::new(Cell::new(0));

        vm.with_handles(|s| {
            let survivor = s.host_object_with_finalizer(
                Rc::new(Wrapper { id: usize::MAX, count: Rc::clone(&survivor_finalized), live_sibling: None }),
                1,
                hook,
            );
            let survivor_g = s.persist(survivor);
            let tag = s.run(&js("({ok: 'yes'})")).unwrap();
            s.set_host_slot(survivor, 0, tag);

            for id in 0..1_000 {
                s.scope(|t, _| {
                    let w = t.host_object_with_finalizer(
                        Rc::new(Wrapper {
                            id,
                            count: Rc::clone(&finalized),
                            live_sibling: (id % 25 == 0).then(|| survivor_g.clone()),
                        }),
                        2,
                        hook,
                    );
                    let v = t.root(Local::from(id as i32));
                    t.set_host_slot(w, 0, v);
                });
            }

            s.run(&js(CHURN)).unwrap();
            assert_eq!(finalized.get(), 1_000, "all 1,000 dead wrappers finalized once");
            assert_eq!(survivor_finalized.get(), 0, "live survivor not finalized");

            let back = s.host_slot(survivor, 0);
            let ok = s.intern("ok");
            let v = s.get(back, ok).unwrap();
            assert_eq!(s.string_of(v).as_deref(), Some("yes"));
            drop(survivor_g);
        });
        vm.verify_heap();
    }

    /// Two wrappers referencing each other solely through traced host
    /// slots die together in one cycle and run one finalizer and one
    /// payload drop each.
    #[test]
    fn cycle_of_slotted_wrappers_finalizes_both_once() {
        struct Node {
            finalized: Rc<Cell<u32>>,
            dropped: Rc<Cell<u32>>,
        }
        impl Drop for Node {
            fn drop(&mut self) {
                self.dropped.set(self.dropped.get() + 1);
            }
        }
        fn hook(_: &FinalizeCx<'_>, h: &FinalizeHandle<'_>) {
            let n = h.data::<Node>().unwrap();
            n.finalized.set(n.finalized.get() + 1);
        }

        let mut vm = Vm::new();
        let finalized = Rc::new(Cell::new(0));
        let dropped = Rc::new(Cell::new(0));
        vm.with_handles(|s| {
            s.scope(|t, _| {
                let a = t.host_object_with_finalizer(
                    Rc::new(Node { finalized: Rc::clone(&finalized), dropped: Rc::clone(&dropped) }),
                    1,
                    hook,
                );
                let b = t.host_object_with_finalizer(
                    Rc::new(Node { finalized: Rc::clone(&finalized), dropped: Rc::clone(&dropped) }),
                    1,
                    hook,
                );
                t.set_host_slot(a, 0, b);
                t.set_host_slot(b, 0, a);
            });
            s.run(&js(CHURN)).unwrap();
        });
        assert_eq!(finalized.get(), 2, "both wrappers in the dead cycle finalized once");
        assert_eq!(dropped.get(), 2, "both payloads dropped once");
    }
}

/// Reported external memory accounting and explicit host GC
/// (`HandleScope::add_host_external_bytes`, `remove_host_external_bytes`,
/// `set_host_external_bytes`, `adjust_external_bytes`, `collect_garbage`).
mod host_external_bytes {
    use super::*;
    use cloison::cx::{FinalizeCx, FinalizeHandle, HostCall, RawCx};
    use cloison::vm::Result;
    use std::cell::Cell;
    use std::rc::Rc;

    struct Payload {
        finalized: Rc<Cell<u32>>,
        dropped: Rc<Cell<u32>>,
        saw_bytes: Rc<Cell<usize>>,
        saw_remaining_below: Rc<Cell<bool>>,
    }

    impl Drop for Payload {
        fn drop(&mut self) {
            self.dropped.set(self.dropped.get() + 1);
        }
    }

    fn on_finalize(cx: &FinalizeCx<'_>, h: &FinalizeHandle<'_>) {
        let p = h.data::<Payload>().unwrap();
        p.finalized.set(p.finalized.get() + 1);
        p.saw_bytes.set(h.external_bytes());
        if cx.external_bytes() < (64 << 20) {
            p.saw_remaining_below.set(true);
        }
    }

    /// Core E10 / external-memory witness: a host creating and dropping
    /// many wrappers declaring large off-heap payloads reclaims them
    /// automatically without compiling, allocating or running any JavaScript.
    #[test]
    fn reported_external_bytes_alone_reclaim_dead_payloads_without_javascript() {
        let mut vm = Vm::new();
        let finalized = Rc::new(Cell::new(0));
        let dropped = Rc::new(Cell::new(0));
        let saw_bytes = Rc::new(Cell::new(0));
        let saw_remaining_below = Rc::new(Cell::new(false));
        let mut peak = 0usize;

        vm.with_handles(|s| {
            for _ in 0..200 {
                s.scope(|t, _| {
                    let o = t.host_object_with_finalizer(
                        Rc::new(Payload {
                            finalized: Rc::clone(&finalized),
                            dropped: Rc::clone(&dropped),
                            saw_bytes: Rc::clone(&saw_bytes),
                            saw_remaining_below: Rc::clone(&saw_remaining_below),
                        }),
                        0,
                        on_finalize,
                    );
                    t.add_host_external_bytes(o, 1 << 20);
                    assert_eq!(t.host_external_bytes(o), 1 << 20);
                    peak = peak.max(t.external_bytes());
                });
            }
            // At least two 64 MiB crossings happened during the 200 MiB loop
            // with zero JavaScript ever executed.
            assert!(
                dropped.get() >= 120,
                "expected dead payloads reclaimed automatically without JS, got {}",
                dropped.get()
            );
            assert!(
                s.external_bytes() < (64 << 20),
                "accounted external bytes stayed bounded below threshold, got {}",
                s.external_bytes()
            );
            assert_eq!(saw_bytes.get(), 1 << 20, "finalizer saw dead object's attributed bytes");
            assert!(saw_remaining_below.get(), "dead bytes were credited back before finalizer ran");

            s.collect_garbage();
            assert_eq!(finalized.get(), 200, "all 200 wrappers finalized");
            assert_eq!(dropped.get(), 200, "all 200 payloads dropped");
            assert_eq!(s.external_bytes(), 0, "all attached external bytes credited back");
        });
        assert!(peak <= (64 << 20), "peak external bytes stayed bounded around threshold: {peak}");
        vm.verify_heap();
    }

    /// External bytes reported from inside a host callback called by
    /// JavaScript trigger collection while the JS loop runs (the nested
    /// `stack_base != 0` path).
    #[test]
    fn reported_external_bytes_inside_js_callback_reclaim_dead_wrappers() {
        struct Factory {
            dropped: Rc<Cell<u32>>,
        }
        struct Item {
            dropped: Rc<Cell<u32>>,
        }
        impl Drop for Item {
            fn drop(&mut self) {
                self.dropped.set(self.dropped.get() + 1);
            }
        }
        fn make(cx: &RawCx, call: &HostCall<'_>) -> Result<Local> {
            cx.scope(|s| {
                let f = s.root(call.callee());
                let fac = s.host_data::<Factory>(f).unwrap();
                let o = s.host_object(Rc::new(Item { dropped: Rc::clone(&fac.dropped) }));
                s.add_host_external_bytes(o, 2 << 20);
                Ok(s.unrooted(o))
            })
        }

        let mut vm = Vm::new();
        let dropped = Rc::new(Cell::new(0));
        vm.with_handles(|s| {
            let f = s.host_function_with("make", 0, make, Rc::new(Factory { dropped: Rc::clone(&dropped) }));
            let g = s.global_object();
            let k = s.intern("make");
            s.set(g, k, f).unwrap();
            // 100 calls * 2 MiB = 200 MiB with no JS object allocation.
            s.run(&js("for (let i = 0; i < 100; i++) make();")).unwrap();
            assert!(
                dropped.get() >= 60,
                "dead wrappers reclaimed during JS loop via external bytes, got {}",
                dropped.get()
            );
            assert!(s.external_bytes() < (64 << 20));
            s.collect_garbage();
        });
        assert_eq!(dropped.get(), 100);
        assert_eq!(vm.external_bytes(), 0);
        vm.verify_heap();
    }

    /// `remove_host_external_bytes` clamps to the object's own count
    /// without stealing another wrapper's bytes; `set_host_external_bytes`
    /// grows and shrinks cleanly; shrinking lowers the threshold back down;
    /// and non-host values return 0 / panic on mutation.
    #[test]
    fn remove_and_set_external_bytes_clamp_and_lower_threshold() {
        let mut vm = Vm::new();
        let dropped = Rc::new(Cell::new(0));
        struct Track(Rc<Cell<u32>>);
        impl Drop for Track {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }

        vm.with_handles(|s| {
            let a = s.host_object(Rc::new(1u32));
            let b = s.host_object(Rc::new(2u32));
            let plain = s.run(&js("({})")).unwrap();
            let num = s.root(Local::from(5));

            assert_eq!(s.host_external_bytes(plain), 0);
            assert_eq!(s.host_external_bytes(num), 0);
            assert!(catch_unwind(AssertUnwindSafe(|| s.add_host_external_bytes(plain, 16))).is_err());
            assert!(catch_unwind(AssertUnwindSafe(|| s.remove_host_external_bytes(plain, 16))).is_err());
            assert!(catch_unwind(AssertUnwindSafe(|| s.set_host_external_bytes(num, 16))).is_err());

            s.add_host_external_bytes(a, 100);
            s.add_host_external_bytes(b, 250);
            assert_eq!(s.host_external_bytes(a), 100);
            assert_eq!(s.host_external_bytes(b), 250);
            assert_eq!(s.external_bytes(), 350);

            // Over-removing from `a` clamps `a` to 0 and leaves `b` intact.
            s.remove_host_external_bytes(a, 9_999);
            assert_eq!(s.host_external_bytes(a), 0);
            assert_eq!(s.host_external_bytes(b), 250);
            assert_eq!(s.external_bytes(), 250);

            // Spike `a` past 64 MiB (raising the threshold), then shrink it back to 0.
            s.set_host_external_bytes(a, 100 << 20);
            assert_eq!(s.host_external_bytes(a), 100 << 20);
            s.set_host_external_bytes(a, 0);
            s.set_host_external_bytes(b, 0);
            assert_eq!(s.external_bytes(), 0);

            // Because shrinking lowered the threshold back to 64 MiB,
            // 70 MiB of dead wrappers must now trigger collection again.
            for _ in 0..70 {
                s.scope(|t, _| {
                    let o = t.host_object(Rc::new(Track(Rc::clone(&dropped))));
                    t.add_host_external_bytes(o, 1 << 20);
                });
            }
            assert!(dropped.get() >= 60, "lowered threshold triggered collection, got {}", dropped.get());

            // Extreme per-object counts (`usize::MAX`) must not saturate
            // the aggregate and drop another wrapper's bytes when cleared.
            s.set_host_external_bytes(a, usize::MAX);
            s.set_host_external_bytes(b, 1024);
            s.set_host_external_bytes(a, 0);
            assert_eq!(s.host_external_bytes(b), 1024);
            assert_eq!(s.external_bytes(), 1024, "clearing usize::MAX wrapper preserved b's 1024 bytes");
        });
    }

    /// Unattached `adjust_external_bytes` drives collection on its own,
    /// clamps negative deltas (including `isize::MIN`) at zero, and never
    /// interferes with attached wrapper accounting.
    #[test]
    fn unattached_adjust_external_bytes_drives_collection_and_clamps() {
        struct Track(Rc<Cell<u32>>);
        impl Drop for Track {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }
        let mut vm = Vm::new();
        let dropped = Rc::new(Cell::new(0));
        vm.with_handles(|s| {
            let live = s.host_object(Rc::new(1u32));
            s.add_host_external_bytes(live, 128);
            s.scope(|t, _| {
                // Dead wrapper with 0 attached bytes of its own.
                t.host_object(Rc::new(Track(Rc::clone(&dropped))));
            });
            assert_eq!(dropped.get(), 0);
            // Positive unattached adjustment crosses the 64 MiB threshold and collects it.
            let total = s.adjust_external_bytes(80 << 20);
            assert_eq!(total, (80 << 20) + 128);
            assert_eq!(dropped.get(), 1, "unattached external bytes triggered collection of dead wrapper");

            // Large negative adjustments clamp unattached bytes at 0 and preserve attached bytes.
            assert_eq!(s.adjust_external_bytes(-(100 << 20)), 128);
            assert_eq!(s.adjust_external_bytes(isize::MIN), 128);
            assert_eq!(s.host_external_bytes(live), 128);

            // Extreme unattached adjustments use a wider aggregate and do not
            // lose bytes on saturation past `usize::MAX`.
            s.adjust_external_bytes(isize::MAX);
            s.adjust_external_bytes(isize::MAX);
            s.adjust_external_bytes(1024);
            s.adjust_external_bytes(-isize::MAX);
            assert_eq!(s.adjust_external_bytes(-isize::MAX), 1024 + 128);
            assert_eq!(s.adjust_external_bytes(-1024), 128);
        });
    }

    /// Operations that may collect (`add_host_external_bytes`,
    /// `set_host_external_bytes`, `adjust_external_bytes`,
    /// `collect_garbage`) always move the host stamp so an unrooted
    /// `Local` taken before them is refused afterwards, even below threshold.
    #[test]
    fn external_bytes_and_gc_invalidate_unrooted_locals() {
        let mut vm = Vm::new();
        vm.with_handles(|s| {
            let o = s.host_object(Rc::new(1u32));

            let stale = s.unrooted(o);
            s.add_host_external_bytes(o, 1);
            assert!(catch_unwind(AssertUnwindSafe(|| s.root(stale))).is_err(), "add invalidated Local");

            let stale = s.unrooted(o);
            s.set_host_external_bytes(o, 2);
            assert!(catch_unwind(AssertUnwindSafe(|| s.root(stale))).is_err(), "set invalidated Local");

            let stale = s.unrooted(o);
            s.adjust_external_bytes(1);
            assert!(catch_unwind(AssertUnwindSafe(|| s.root(stale))).is_err(), "adjust invalidated Local");

            let stale = s.unrooted(o);
            s.collect_garbage();
            assert!(catch_unwind(AssertUnwindSafe(|| s.root(stale))).is_err(), "collect_garbage invalidated Local");
        });
    }

    /// `Vm::collect_garbage` works directly between runs under full
    /// evacuation and root-slot checking, moving live wrappers and
    /// reclaiming dead ones.
    #[test]
    fn collect_garbage_evacuates_live_and_reclaims_dead_between_runs() {
        struct Track(Rc<Cell<u32>>);
        impl Drop for Track {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }
        let mut vm = Vm::new();
        vm.set_gc_evacuate_all();
        vm.set_gc_slots_check();
        let dropped = Rc::new(Cell::new(0));
        let live_g = vm.with_handles(|s| {
            let live = s.host_object_with_slots(Rc::new(42u32), 1);
            let inner = s.host_object(Rc::new(99u32));
            s.set_host_slot(live, 0, inner);
            s.add_host_external_bytes(live, 512);
            s.scope(|t, _| {
                let dead = t.host_object(Rc::new(Track(Rc::clone(&dropped))));
                t.add_host_external_bytes(dead, 1024);
            });
            s.persist(live)
        });
        let before_addr = watched(live_g.local().value().to_bits());
        // First full collection reclaims the dead wrapper and promotes `live`;
        // `Evacuate::All` alternates even and odd block parities, so two more
        // full collections guarantee `live`'s block is chosen and evacuated.
        vm.collect_garbage();
        assert_eq!(dropped.get(), 1, "dead wrapper reclaimed between runs");
        assert_eq!(vm.external_bytes(), 512, "only live wrapper's bytes remain");
        vm.collect_garbage();
        vm.collect_garbage();
        let after_addr = watched(live_g.local().value().to_bits());
        if moves() {
            assert_ne!(before_addr, after_addr, "live wrapper moved during between-runs evacuation");
        }
        vm.with_handles(|s| {
            let live = s.local(&live_g);
            assert_eq!(*s.host_data::<u32>(live).unwrap(), 42);
            let slot = s.host_slot(live, 0);
            assert_eq!(*s.host_data::<u32>(slot).unwrap(), 99);
        });
        drop(live_g);
        vm.verify_heap();
    }

    /// A `Local` captured via `Global::local()` inside a finalizer during
    /// an ordinary JS-triggered collection (`$262.gc()`, outside
    /// `collect_full_for_host`) must be rejected as stale once the
    /// finalizer pass ends (independently exercising `Finish::drop`'s
    /// stamp advance).
    #[test]
    fn finalizer_captured_local_during_js_gc_is_rejected_as_stale() {
        struct Spy {
            target: cloison::vm::Global,
            captured: Rc<Cell<Option<Local>>>,
        }
        fn spy_finalize(_: &FinalizeCx<'_>, h: &FinalizeHandle<'_>) {
            let spy = h.data::<Spy>().unwrap();
            spy.captured.set(Some(spy.target.local()));
        }

        let mut vm = Vm::new();
        let captured = Rc::new(Cell::new(None));
        vm.with_handles(|s| {
            let target = s.host_object(Rc::new(123u32));
            let target_g = s.persist(target);
            s.scope(|t, _| {
                t.host_object_with_finalizer(
                    Rc::new(Spy { target: target_g.clone(), captured: Rc::clone(&captured) }),
                    0,
                    spy_finalize,
                );
            });
            // Trigger collection strictly through JS (`$262.gc()`), never
            // entering `collect_full_for_host`.
            s.run(&js("$262.gc()")).unwrap();
            let stolen = captured.take().expect("finalizer ran during JS GC and captured Local");
            assert!(
                catch_unwind(AssertUnwindSafe(|| s.root(stolen))).is_err(),
                "Local captured inside finalizer during JS GC must be rejected as stale"
            );
            drop(target_g);
        });
    }
}

/// A host function `new` may call (`HandleScope::host_constructor`):
/// what a binding layer makes for an interface's constructor.
mod host_constructors {
    use super::*;
    use cloison::cx::{HostCall, RawCx};
    use cloison::vm::{Error, Result};

    /// Returns the instance the engine made, which is what a binding
    /// layer does once it has filled it in.
    fn keeps_the_instance(_: &RawCx, call: &HostCall<'_>) -> Result<Local> {
        Ok(call.this())
    }

    /// Makes an object of its own, overriding the instance: what an
    /// explicit object return does in a JavaScript constructor too.
    fn make_object(cx: &RawCx, _: &HostCall<'_>) -> Result<Local> {
        cx.scope(|s| {
            let null = s.root(Local::NULL);
            let o = s.object(null);
            Ok(s.unrooted(o))
        })
    }

    /// Refuses a call that is not a `new`, as the built-ins do.
    fn needs_new(cx: &RawCx, call: &HostCall<'_>) -> Result<Local> {
        if !call.is_construct() {
            return Err(Error::type_error("Constructor Thing requires 'new'"));
        }
        make_object(cx, call)
    }

    /// An object carrying the name of whatever `new.target` was.
    fn names_its_target(cx: &RawCx, call: &HostCall<'_>) -> Result<Local> {
        cx.scope(|s| {
            let nt = s.root(call.new_target());
            let null = s.root(Local::NULL);
            let o = s.object(null);
            let name = s.intern("name");
            let from = s.intern("from");
            let n = s.get(nt, name).map_err(|e| s.owned_error(e))?;
            s.set(o, from, n).map_err(|e| s.owned_error(e))?;
            Ok(s.unrooted(o))
        })
    }

    /// A plain host function is not a constructor and a host
    /// constructor is: `new` of the first is a TypeError the engine
    /// raises before the callback runs, and of the second reaches it.
    #[test]
    fn new_reaches_a_constructor_and_not_a_function() {
        let mut vm = Vm::new();
        vm.with_handles(|s| {
            let f = s.host_function("Plain", 0, make_object);
            let c = s.host_constructor("Ctor", 0, make_object);
            let g = s.global_object();
            for (name, v) in [("Plain", f), ("Ctor", c)] {
                let k = s.intern(name);
                s.set(g, k, v).expect("set");
            }
            let src = "var out = []; \
                       try { new Plain() } catch (e) { out.push('plain: ' + (e instanceof TypeError)) } \
                       out.push('ctor: ' + (typeof new Ctor())); out.join(', ')";
            let r = s.run(&js(src)).expect("the script");
            assert_eq!(s.display(r), "plain: true, ctor: object");
        });
    }

    /// Without `new` it is still callable, as `Array(3)` is: the engine
    /// does not refuse the call, and the callback is told which it was.
    #[test]
    fn a_constructor_called_without_new_is_told() {
        let mut vm = Vm::new();
        vm.with_handles(|s| {
            let c = s.host_constructor("Thing", 0, needs_new);
            let g = s.global_object();
            let k = s.intern("Thing");
            s.set(g, k, c).expect("set");
            // (Read through a variable: a script ending in a block
            // completes with `undefined` in this engine, which is a
            // separate bug of the front end's.)
            let src = "var out; try { Thing() } catch (e) { out = e.message } out";
            let r = s.run(&js(src)).expect("caught in JavaScript");
            assert_eq!(s.display(r), "Constructor Thing requires 'new'");
            // (And `new` of the same function is accepted.)
            let r = s.run(&js("typeof new Thing()")).expect("new");
            assert_eq!(s.display(r), "object");
        });
    }

    /// `new.target` is the constructor `new` named: the function itself
    /// for a plain `new`, and the subclass whose `super()` reached it.
    #[test]
    fn new_target_is_the_constructor_new_named() {
        let mut vm = Vm::new();
        vm.with_handles(|s| {
            let c = s.host_constructor("Base", 0, names_its_target);
            let g = s.global_object();
            let k = s.intern("Base");
            s.set(g, k, c).expect("set");
            // (A host constructor has no `prototype` of its own: the
            // host gives it one, as a binding layer gives an interface
            // its prototype object.)
            let src = "Base.prototype = {}; class Sub extends Base {}; \
                       (new Base()).from + ',' + (new Sub()).from + ',' + \
                       Reflect.construct(Base, [], Sub).from";
            let r = s.run(&js(src)).expect("the script");
            assert_eq!(s.display(r), "Base,Sub,Sub");
        });
    }

    /// A plain call has no `new.target`.
    #[test]
    fn a_plain_call_has_no_new_target() {
        let mut vm = Vm::new();
        vm.with_handles(|s| {
            let c = s.host_constructor("Base", 0, |_, call| {
                assert!(!call.is_construct(), "called without new");
                Ok(call.new_target())
            });
            let g = s.global_object();
            let k = s.intern("Base");
            s.set(g, k, c).expect("set");
            let r = s.run(&js("typeof Base()")).expect("the call");
            assert_eq!(s.display(r), "undefined");
        });
    }

    /// A subclass's instance gets the subclass's prototype, which the
    /// engine applies to what the callback returned: a callback that
    /// returns a plain object need not read `new.target` at all.
    #[test]
    fn a_subclasss_instance_gets_its_prototype() {
        let mut vm = Vm::new();
        vm.with_handles(|s| {
            let c = s.host_constructor("Base", 0, keeps_the_instance);
            let g = s.global_object();
            let k = s.intern("Base");
            s.set(g, k, c).expect("set");
            let src = "Base.prototype = {}; class Sub extends Base { greet() { return 'sub' } }; \
                       var o = new Sub(); (o instanceof Sub) + ',' + o.greet()";
            let r = s.run(&js(src)).expect("the script");
            assert_eq!(s.display(r), "true,sub");
        });
    }

    /// `new` evaluates to what the callback returned, so a primitive
    /// would make `typeof new C()` a primitive: the engine refuses it.
    #[test]
    fn a_return_that_is_not_an_object_gives_the_instance() {
        let mut vm = Vm::new();
        vm.with_handles(|s| {
            // (As `function F() { return 42 }` gives an F, not 42:
            // section 10.2.2 keeps the instance unless an object is
            // returned.)
            let c = s.host_constructor("Quiet", 0, |_, _| Ok(Local::UNDEFINED));
            let g = s.global_object();
            let k = s.intern("Quiet");
            s.set(g, k, c).expect("set");
            s.run(&js("Quiet.prototype = { kind() { return 'quiet' } };")).expect("a prototype");
            let r = s.run(&js("var o = new Quiet(); (o instanceof Quiet) + ',' + o.kind()")).expect("the script");
            assert_eq!(s.display(r), "true,quiet");
        });
    }

    /// `new C()` with no subclass in sight: the instance carries the
    /// constructor's `prototype`, so an interface's methods are there.
    /// Nothing but a subclass used to get one.
    #[test]
    fn a_direct_construction_gets_the_constructors_prototype() {
        let mut vm = Vm::new();
        vm.with_handles(|s| {
            let c = s.host_constructor("Base", 0, keeps_the_instance);
            let g = s.global_object();
            let k = s.intern("Base");
            s.set(g, k, c).expect("set");
            s.run(&js("Base.prototype = { greet() { return 42 } };")).expect("a prototype");
            for (src, want) in [
                ("new Base() instanceof Base", "true"),
                ("Object.getPrototypeOf(new Base()) === Base.prototype", "true"),
                ("new Base().greet()", "42"),
                ("Object.getPrototypeOf(Reflect.construct(Base, [], Base)) === Base.prototype", "true"),
                // A `prototype` that is not an object falls back to
                // `%Object.prototype%`, as section 10.1.13 says.
                ("Base.prototype = 7; Object.getPrototypeOf(new Base()) === Object.prototype", "true"),
            ] {
                let r = s.run(&js(src)).expect("the script");
                assert_eq!(s.display(r), want, "{src}");
            }
        });
    }

    /// An object the callback makes itself replaces the instance and
    /// keeps its own prototype, as an explicit object return does in
    /// JavaScript.
    #[test]
    fn an_object_the_callback_returns_overrides_the_instance() {
        let mut vm = Vm::new();
        vm.with_handles(|s| {
            let c = s.host_constructor("Base", 0, make_object);
            let g = s.global_object();
            let k = s.intern("Base");
            s.set(g, k, c).expect("set");
            s.run(&js("Base.prototype = { greet() { return 42 } };")).expect("a prototype");
            let r = s.run(&js("Object.getPrototypeOf(new Base())")).expect("the script");
            assert_eq!(s.display(r), "null", "the callback's own object, prototype and all");
        });
    }

    /// A callback that constructs its own constructor again is told the
    /// callee is the inner `new.target`, not the outer construct's.
    /// `native_new_target` is keyed by the callee, which cannot tell two
    /// constructions of one function apart.
    #[test]
    fn a_nested_construction_has_its_own_new_target() {
        use std::cell::Cell;
        thread_local! {
            static DEPTH: Cell<u32> = const { Cell::new(0) };
        }

        /// Names its `new.target` on the instance, and on the outer call
        /// constructs itself again, hanging that instance off this one.
        fn nest(cx: &RawCx, call: &HostCall<'_>) -> Result<Local> {
            let outermost = DEPTH.with(|d| {
                d.set(d.get() + 1);
                d.get() == 1
            });
            cx.scope(|s| {
                let this = s.root(call.this());
                let nt = s.root(call.new_target());
                let name = s.intern("name");
                let from = s.intern("from");
                let n = s.get(nt, name).map_err(|e| s.owned_error(e))?;
                s.set(this, from, n).map_err(|e| s.owned_error(e))?;
                if outermost {
                    let g = s.global_object();
                    let k = s.intern("Base");
                    let base = s.get(g, k).map_err(|e| s.owned_error(e))?;
                    let inner = s.construct(base, &[]).map_err(|e| s.owned_error(e))?;
                    let k = s.intern("inner");
                    s.set(this, k, inner).map_err(|e| s.owned_error(e))?;
                }
                Ok(s.unrooted(this))
            })
        }

        let mut vm = Vm::new();
        vm.with_handles(|s| {
            let c = s.host_constructor("Base", 0, nest);
            let g = s.global_object();
            let k = s.intern("Base");
            s.set(g, k, c).expect("set");
            let src = "Base.prototype = {}; class Sub extends Base {}; \
                       var o = Reflect.construct(Base, [], Sub); o.from + ',' + o.inner.from";
            let r = s.run(&js(src)).expect("the script");
            assert_eq!(s.display(r), "Sub,Base", "the outer call's target, then the nested call's own");
        });
    }

    /// The host constructs through `HandleScope::construct`, which is a
    /// construct of its own: the instance gets the constructor's
    /// prototype and the callback is told the callee is `new.target`.
    #[test]
    fn the_host_may_construct_one_itself() {
        let mut vm = Vm::new();
        vm.with_handles(|s| {
            let c = s.host_constructor("Base", 0, names_its_target);
            let g = s.global_object();
            let k = s.intern("Base");
            s.set(g, k, c).expect("set");
            s.run(&js("Base.prototype = {};")).expect("a prototype");
            let base = s.get(g, k).expect("Base");
            let o = s.construct(base, &[]).expect("constructed");
            let from = s.intern("from");
            let n = s.get(o, from).expect("from");
            assert_eq!(s.display(n), "Base", "its own new.target, not an outer one");
        });
    }
}

/// Realms the host makes and enters (`HandleScope::create_realm`,
/// `with_realm`, `global_of`): a global and intrinsics of their own, in
/// the one heap, as a browser's second Document has.
mod host_realms {
    use super::*;

    /// Puts `tag` on the current realm's global, to tell which it is.
    fn tag_global(s: &mut cloison::handles::HandleScope<'_, '_>, as_: &str) {
        let g = s.global_object();
        let k = s.intern("tag");
        let v = s.string(as_).expect("a string");
        s.set(g, k, v).expect("set");
    }

    /// What `tag` says the current realm is.
    fn tag_of(s: &mut cloison::handles::HandleScope<'_, '_>) -> String {
        let g = s.global_object();
        let k = s.intern("tag");
        let v = s.get(g, k).expect("get");
        s.display(v)
    }

    /// The witness: enter one realm from another, throw, and find the
    /// outer one current again.
    #[test]
    fn a_throw_leaves_the_realm_that_was_current_current() {
        let mut vm = Vm::new();
        vm.with_handles(|s| {
            tag_global(s, "A");
            let b = s.create_realm();
            s.with_realm(b, |s| tag_global(s, "B"));
            assert_eq!(tag_of(s), "A", "before");
            let threw = s.with_realm(b, |s| {
                assert_eq!(tag_of(s), "B", "inside");
                s.run(&js("null.x")).is_err()
            });
            assert!(threw, "the script threw");
            assert_eq!(tag_of(s), "A", "after a throw inside");
        });
    }

    /// Each realm's intrinsics are its own, and a value made in one
    /// outlives the entry: it is of the one heap, rooted by the scope.
    #[test]
    fn a_realms_intrinsics_are_its_own() {
        let mut vm = Vm::new();
        vm.with_handles(|s| {
            let b = s.create_realm();
            let theirs = s.with_realm(b, |s| s.run(&js("Object")).expect("the other Object"));
            let g = s.global_object();
            let k = s.intern("theirs");
            s.set(g, k, theirs).expect("set");
            let same = s.run(&js("Object === theirs")).expect("compare");
            assert_eq!(s.display(same), "false", "two realms, two Objects");
            let callable = s.run(&js("typeof theirs")).expect("typeof");
            assert_eq!(s.display(callable), "function", "and it is usable from here");
        });
    }

    /// A realm handle is one VM's. Another VM's index would name an
    /// unrelated realm of this one, or none at all -- and `realm::enter`
    /// swaps the current realm out before it indexes, so an index past
    /// the end would leave the VM with no realm installed.
    #[test]
    #[should_panic(expected = "a Realm of another VM")]
    fn a_realm_of_another_vm_is_refused() {
        let mut one = Vm::new();
        let mut two = Vm::new();
        // Both VMs have a realm 1, so the index alone tells them apart
        // from nothing.
        let theirs = one.with_handles(|s| s.create_realm());
        let _mine = two.with_handles(|s| s.create_realm());
        two.with_handles(|s| {
            s.with_realm(theirs, |s| {
                let g = s.global_object();
                s.display(g)
            })
        });
    }

    /// An error the runtime makes inside a realm is that realm's, even
    /// when the host carries it out: the object is made while the realm
    /// that threw is current, not when something later asks for it.
    /// Carried out unmade, it became the outer realm's `TypeError`.
    #[test]
    fn an_error_made_in_a_realm_belongs_to_it() {
        use cloison::cx::{HostCall, RawCx};
        use cloison::handles::Realm;
        use std::cell::Cell;

        thread_local! {
            static INNER: Cell<Option<Realm>> = const { Cell::new(None) };
        }

        /// Enters the inner realm, lets the runtime throw there, and
        /// hands the error to its caller in the outer one.
        fn boom(cx: &RawCx, _: &HostCall<'_>) -> cloison::vm::Result<Local> {
            cx.scope(|s| {
                let r = INNER.with(|c| c.get()).expect("the inner realm");
                let e = s.with_realm(r, |s| s.run(&js("null.x")).expect_err("threw inside"));
                Err(s.rethrow(e))
            })
        }

        let mut vm = Vm::new();
        vm.with_handles(|s| {
            let b = s.create_realm();
            INNER.with(|c| c.set(Some(b)));
            let theirs = s.with_realm(b, |s| s.run(&js("TypeError")).expect("its TypeError"));
            let g = s.global_object();
            let k = s.intern("Inner");
            s.set(g, k, theirs).expect("set");
            let f = s.host_function("boom", 0, boom);
            let k = s.intern("boom");
            s.set(g, k, f).expect("set");
            let src = "var out; try { boom() } catch (e) { \
                       out = (e instanceof Inner) + ',' + (e instanceof TypeError) + \
                             ',' + (e.constructor === Inner) } out";
            let r = s.run(&js(src)).expect("the script");
            assert_eq!(s.display(r), "true,false,true", "the inner realm's TypeError, not this realm's");
        });
    }

    /// A collection moves what a realm's global names, and the handle
    /// the host read it through follows it.
    #[test]
    fn a_realms_global_survives_a_collection() {
        let mut vm = Vm::new();
        vm.with_handles(|s| {
            let b = s.create_realm();
            s.with_realm(b, |s| tag_global(s, "B"));
            let g = s.global_of(b);
            s.run(&js(CHURN)).expect("churn");
            s.run(&js(CHURN)).expect("churn again");
            let k = s.intern("tag");
            let v = s.get(g, k).expect("get");
            assert_eq!(s.display(v), "B");
        });
        vm.verify_heap();
    }
}

mod host_jobs {
    use super::*;
    use cloison::vm::{JobPolicy, JobToken, RunJobError};
    use std::cell::RefCell;
    use std::time::{Duration, Instant};

    fn eval(vm: &mut Vm, source: &str) -> String {
        vm.with_handles(|s| {
            let v = s.run(&js(source)).unwrap();
            s.display(v)
        })
    }

    #[test]
    fn shared_fifo_waits_for_the_host_and_preserves_automatic_default() {
        let mut vm = Vm::new();
        assert_eq!(eval(&mut vm, "var log = ''; Promise.resolve().then(() => log += 'A'); log"), "");
        assert_eq!(eval(&mut vm, "log"), "A");
        vm.set_job_policy(JobPolicy::HostControlled);
        vm.with_handles(|s| {
            s.run(&js("log = ''; Promise.resolve().then(() => log += 'A')")).unwrap();
            let b = s.run(&js("(() => { log += 'B'; Promise.resolve().then(() => log += 'D'); })")).unwrap();
            s.enqueue_host_job(b).unwrap();
            s.run(&js("Promise.resolve().then(() => log += 'C')")).unwrap();
            assert!(s.jobs_pending());
            let value = s.run(&js("log")).unwrap();
            assert_eq!(s.display(value), "");
            s.checkpoint().unwrap();
            assert!(!s.jobs_pending());
            assert!(!s.run_next_job().unwrap());
        });
        assert_eq!(eval(&mut vm, "log"), "ABCD");
    }

    /// The words of a job, and of a reaction, go into an array of the
    /// engine's own as one record (`vm::push_words`), with one write
    /// barrier for the cards the record falls on instead of one store's
    /// each. Lose a card and a collection frees the young promise or
    /// handler the record is the only holder of.
    ///
    /// The scripts for this in `tests/scripts/` catch that as a crash,
    /// which is the likely outcome, but they cannot check a count: a job
    /// that throws rejects the promise its `then` returned and nothing
    /// reports it, so an assertion inside a job is not observable from
    /// there (there is no rejection tracker yet). Draining from the host
    /// does not change that -- `promise::run_job` turns a reaction
    /// handler's throw into a rejection of the capability and returns
    /// `Ok`, and only a host job's throw comes back as an error -- so what
    /// does the checking here is the count, read afterwards from Rust,
    /// where a handler that never ran cannot hide.
    #[test]
    fn a_promoted_queue_keeps_every_job_and_reaction_it_holds() {
        let mut vm = Vm::new();
        vm.set_job_policy(JobPolicy::HostControlled);

        // The queue's own record, eight words: 2,000 jobs left sitting in
        // the queue, which outlives the collections below and is promoted,
        // while nothing but the queue refers to each promise.
        eval(&mut vm, "var ran = 0; function tick() { ran += 1; }");
        eval(&mut vm, "for (let i = 0; i < 2000; ++i) Promise.resolve(i).then(tick); $262.gc(); $262.gc()");
        assert!(vm.jobs_pending(), "2,000 jobs queued under a host-controlled policy");
        let mut drained = 0;
        vm.with_handles(|s| {
            while s.run_next_job().expect("draining the queue must not fail") {
                drained += 1;
            }
        });
        assert_eq!(drained, 2000, "every queued job runs");
        assert_eq!(eval(&mut vm, "ran"), "2000", "every job's handler runs");

        // A reaction's record, six words: the reactions of a promise that
        // stays pending, so they sit on its own list across the
        // collections, and become jobs only when it is resolved.
        eval(&mut vm, "var got = 0; var settle; var pending = new Promise(function (r) { settle = r; })");
        eval(&mut vm, "for (let i = 0; i < 2000; ++i) pending.then(function () { got += 1 }); $262.gc(); $262.gc()");
        assert!(!vm.jobs_pending(), "a pending promise's reactions are not jobs yet");
        eval(&mut vm, "settle(1)");
        let mut settled = 0;
        vm.with_handles(|s| {
            while s.run_next_job().expect("draining the queue must not fail") {
                settled += 1;
            }
        });
        assert_eq!(settled, 2000, "every reaction becomes a job and runs");
        assert_eq!(eval(&mut vm, "got"), "2000", "every reaction's handler runs");
    }

    #[test]
    fn held_tokens_survive_collection_and_drop_cancels() {
        let mut vm = Vm::new();
        vm.set_job_policy(JobPolicy::HostControlled);
        eval(&mut vm, "var total = 0; for (let i = 0; i < 101; ++i) Promise.resolve({n:i}).then(x => total += x.n)");
        let mut tokens = Vec::new();
        while let Some(t) = vm.dequeue_job() {
            tokens.push(t);
        }
        assert_eq!(tokens.len(), 101);
        drop(tokens.pop());
        eval(&mut vm, "$262.gc(); $262.gc()");
        assert!(!vm.jobs_pending());
        for token in tokens {
            vm.run_job(token).unwrap();
        }
        assert_eq!(eval(&mut vm, "total"), "4950");
    }

    /// A token belongs to one VM, and `run_job` refuses a foreign one with
    /// an error (see below). The queries have no error channel, so they
    /// assert instead -- which means the assertions are what stands
    /// between a host's mistake and reading one VM's record through
    /// another's heap. One test each, so that removing one is noticed.
    fn a_foreign_token() -> (Vm, JobToken) {
        let mut a = Vm::new();
        a.set_job_policy(JobPolicy::HostControlled);
        eval(&mut a, "Promise.resolve().then(() => 0)");
        let t = a.dequeue_job().expect("a queued job");
        // (`a` goes with the token: dropping it would free the record.)
        (a, t)
    }

    #[test]
    #[should_panic(expected = "Vm::job_promise: a job token of another VM")]
    fn job_promise_of_a_foreign_token_panics() {
        let (_a, t) = a_foreign_token();
        let mut b = Vm::new();
        let _ = b.job_promise(&t);
    }

    #[test]
    #[should_panic(expected = "Vm::job_incumbent_global: a job token of another VM")]
    fn job_incumbent_global_of_a_foreign_token_panics() {
        let (_a, t) = a_foreign_token();
        let mut b = Vm::new();
        let _ = b.job_incumbent_global(&t);
    }

    #[test]
    #[should_panic(expected = "HandleScope::job_realm: a job token of another VM")]
    fn job_realm_of_a_foreign_token_panics() {
        let (_a, t) = a_foreign_token();
        let mut b = Vm::new();
        b.with_handles(|s| {
            let _ = s.job_realm(&t);
        });
    }

    #[test]
    #[should_panic(expected = "HandleScope::job_global: a job token of another VM")]
    fn job_global_of_a_foreign_token_panics() {
        let (_a, t) = a_foreign_token();
        let mut b = Vm::new();
        b.with_handles(|s| {
            let _ = s.job_global(&t);
        });
    }

    /// The hook's own foreign answer: a `Global` of another VM is an
    /// address in that VM's slice of the shared reservation, which this
    /// VM's collector would trace out of its own heap.
    #[test]
    #[should_panic(expected = "JobHost::incumbent_global: a Global of another VM")]
    fn a_global_of_another_vm_from_the_incumbent_hook_panics() {
        struct Foreign(cloison::vm::Global);
        impl cloison::vm::JobHost for Foreign {
            fn incumbent_global(&self) -> Option<cloison::vm::Global> {
                Some(self.0.clone())
            }
        }
        let mut other = Vm::new();
        let foreign = other.with_handles(|s| {
            let g = s.run(&js("({})")).unwrap();
            s.persist(g)
        });
        let mut vm = Vm::new();
        vm.set_job_host(std::rc::Rc::new(Foreign(foreign)) as std::rc::Rc<dyn cloison::vm::JobHost>);
        // Making any job asks the hook.
        eval(&mut vm, "Promise.resolve().then(() => 0)");
    }

    #[test]
    fn foreign_token_is_rejected_and_can_outlive_its_vm() {
        let mut a = Vm::new();
        a.set_job_policy(JobPolicy::HostControlled);
        eval(&mut a, "var ran = 0; Promise.resolve().then(() => ran = 1)");
        let t = a.dequeue_job().unwrap();
        let mut b = Vm::new();
        let err = b.run_job(t).unwrap_err();
        assert!(err.error().0.contains("another VM"));
        assert!(err.token().is_some());
        assert!(format!("{err}").contains("another VM"));
        // std::error::Error::source exposes the underlying Error.
        assert!(std::error::Error::source(&err).is_some());
        let recovered = err.into_token().expect("foreign-token refusal must return token");
        // Running the recovered token on its owning VM still executes the job.
        a.run_job(recovered).unwrap();
        assert_eq!(eval(&mut a, "ran"), "1");

        // HandleScope::run_job also returns the foreign token in RunJobError::Refused.
        eval(&mut a, "Promise.resolve().then(() => ran = 2)");
        let t2 = a.dequeue_job().unwrap();
        let recovered2 = b.with_handles(|s| {
            let err = s.run_job(t2).unwrap_err();
            assert!(err.error().message().contains("another VM"));
            err.into_token().expect("scoped foreign-token refusal must return token")
        });
        a.run_job(recovered2).unwrap();
        assert_eq!(eval(&mut a, "ran"), "2");

        // A token may be dropped after its VM.
        eval(&mut a, "Promise.resolve().then(() => 3)");
        let t = a.dequeue_job().unwrap();
        drop(a);
        drop(t);
    }

    #[test]
    fn dequeue_job_returns_none_during_js_and_checkpoint_without_removing() {
        let mut vm = Vm::new();
        vm.set_job_policy(JobPolicy::HostControlled);
        vm.with_handles(|s| {
            s.run(&js("var log = [];")).unwrap();
            let try_dequeue = s.host_function("tryDequeue", 0, |cx, _| {
                cx.scope(|s| {
                    assert!(s.jobs_pending());
                    assert!(s.dequeue_job().is_none(), "dequeue_job must return None inside JS/checkpoint");
                    assert!(s.jobs_pending(), "refused dequeue_job must leave the queue intact");
                });
                Ok(Local::UNDEFINED)
            });
            let g = s.global_object();
            let k = s.intern("tryDequeue");
            s.set(g, k, try_dequeue).unwrap();

            // 1. Mid-JS: dequeue_job returns None and leaves the queued job intact.
            s.run(&js("Promise.resolve().then(() => log.push('from-js')); tryDequeue();")).unwrap();
            assert!(s.jobs_pending());
            s.checkpoint().unwrap();
            let out = s.run(&js("log.join(',')")).unwrap();
            assert_eq!(s.display(out), "from-js");

            // 2. Mid-checkpoint: dequeue_job returns None and leaves subsequent jobs intact.
            s.enqueue_host_job(try_dequeue).unwrap();
            s.run(&js("Promise.resolve().then(() => log.push('after-host'));")).unwrap();
            s.checkpoint().unwrap();
            let out = s.run(&js("log.join(',')")).unwrap();
            assert_eq!(s.display(out), "from-js,after-host");
        });
    }

    #[test]
    fn refused_run_job_returns_token_for_later_execution() {
        thread_local! {
            static STASHED: RefCell<Option<JobToken>> = const { RefCell::new(None) };
        }
        let mut vm = Vm::new();
        vm.set_job_policy(JobPolicy::HostControlled);
        vm.with_handles(|s| {
            s.run(&js("var settled = 0; Promise.resolve().then(() => settled = 42);")).unwrap();
            let token = s.dequeue_job().unwrap();
            STASHED.with(|slot| *slot.borrow_mut() = Some(token));

            let try_run = s.host_function("tryRun", 0, |cx, _| {
                cx.scope(|s| {
                    let tok = STASHED.with(|slot| slot.borrow_mut().take()).expect("stashed token");
                    match s.run_job(tok) {
                        Err(RunJobError::Refused { token, error }) => {
                            assert!(error.message().contains("checkpoint"), "{}", error.message());
                            STASHED.with(|slot| *slot.borrow_mut() = Some(token));
                        }
                        other => panic!("expected RunJobError::Refused, got {other:?}"),
                    }
                });
                Ok(Local::UNDEFINED)
            });
            let g = s.global_object();
            let k = s.intern("tryRun");
            s.set(g, k, try_run).unwrap();

            // Attempt inside a host callback invoked by JS: refused, token recovered.
            s.run(&js("tryRun()")).unwrap();
            let before = s.run(&js("settled")).unwrap();
            assert_eq!(s.display(before), "0");

            // Attempt inside a host job invoked by checkpoint: refused, token recovered.
            s.enqueue_host_job(try_run).unwrap();
            s.checkpoint().unwrap();
            let still_before = s.run(&js("settled")).unwrap();
            assert_eq!(s.display(still_before), "0");

            // Now at a job boundary: running the recovered token settles the promise.
            let recovered = STASHED.with(|slot| slot.borrow_mut().take()).expect("recovered token");
            s.run_job(recovered).unwrap();
            let after = s.run(&js("settled")).unwrap();
            assert_eq!(s.display(after), "42");

            // Contrast: when a job runs and throws, RunJobError::Failed consumes the token.
            let thrower = s.run(&js("(() => { throw new Error('boom'); })")).unwrap();
            s.enqueue_host_job(thrower).unwrap();
            let tok = s.dequeue_job().unwrap();
            let err = s.run_job(tok).unwrap_err();
            assert!(matches!(err, RunJobError::Failed(_)));
            assert!(err.token().is_none());
            assert!(err.error().message().contains("boom"));
            assert!(err.into_token().is_none());
        });
    }

    #[test]
    fn atomics_wait_async_notified_from_worker_settles_in_host_controlled_mode() {
        let mut vm = Vm::new();
        vm.set_job_policy(JobPolicy::HostControlled);
        vm.with_handles(|s| {
            s.run(&js("var sab = new SharedArrayBuffer(8); \
                 var ia = new Int32Array(sab); \
                 var first = 'pending', second = 'pending'; \
                 Atomics.waitAsync(ia, 0, 0).value.then(v => first = v); \
                 Atomics.waitAsync(ia, 1, 0).value.then(v => second = v);"))
                .unwrap();
            assert!(!s.jobs_pending(), "unnotified waiters must not report pending");
            // checkpoint must not block waiting for external notification.
            s.checkpoint().unwrap();
            let state = s.run(&js("first + ',' + second")).unwrap();
            assert_eq!(s.display(state), "pending,pending");

            s.run(&js("$262.agent.start(`$262.agent.receiveBroadcast(function (buf) { \
                    var a = new Int32Array(buf); \
                    Atomics.notify(a, 0, 1); \
                    Atomics.notify(a, 1, 1); \
                    $262.agent.report('notified'); \
                    $262.agent.leaving(); \
                });`); \
                $262.agent.broadcast(sab);"))
                .unwrap();

            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                let r = s.run(&js("$262.agent.getReport()")).unwrap();
                if s.string_of(r).as_deref() == Some("notified") {
                    break;
                }
                assert!(Instant::now() < deadline, "timed out waiting for worker notify");
                std::thread::sleep(Duration::from_millis(2));
            }

            assert!(s.jobs_pending(), "notified waitAsync waiters must make jobs_pending() true");
            let token = s.dequeue_job().expect("dequeue_job must poll ready waiters");
            s.run_job(token).unwrap();
            let v1 = s.run(&js("first")).unwrap();
            assert_eq!(s.display(v1), "ok");
            assert!(s.jobs_pending(), "second waiter reaction must still be pending");
            s.checkpoint().unwrap();
            assert!(!s.jobs_pending());
            let both = s.run(&js("first + ',' + second")).unwrap();
            assert_eq!(s.display(both), "ok,ok");
        });
    }

    #[test]
    fn atomics_wait_async_timeout_settles_in_host_controlled_mode() {
        let mut vm = Vm::new();
        vm.set_job_policy(JobPolicy::HostControlled);
        vm.with_handles(|s| {
            // 1. Timed-out waiter settled via dequeue_job() + run_job().
            s.run(&js("var ia = new Int32Array(new SharedArrayBuffer(12)); \
                 var out1 = 'pending', out2 = 'pending', out3 = 'pending'; \
                 Atomics.waitAsync(ia, 0, 0, 10).value.then(v => out1 = v);"))
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !s.jobs_pending() {
                assert!(Instant::now() < deadline, "waiter 1 never became ready");
                std::thread::sleep(Duration::from_millis(2));
            }
            let token = s.dequeue_job().expect("timed-out waiter must be dequeuable");
            s.run_job(token).unwrap();
            let v1 = s.run(&js("out1")).unwrap();
            assert_eq!(s.display(v1), "timed-out");
            assert!(!s.jobs_pending());

            // 2. Timed-out waiter settled via checkpoint().
            s.run(&js("Atomics.waitAsync(ia, 1, 0, 10).value.then(v => out2 = v);")).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !s.jobs_pending() {
                assert!(Instant::now() < deadline, "waiter 2 never became ready");
                std::thread::sleep(Duration::from_millis(2));
            }
            s.checkpoint().unwrap();
            let v2 = s.run(&js("out2")).unwrap();
            assert_eq!(s.display(v2), "timed-out");
            assert!(!s.jobs_pending());

            // 3. Timed-out waiter with no .then() attached yet still settles on checkpoint.
            s.run(&js("var p3 = Atomics.waitAsync(ia, 2, 0, 10).value;")).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !s.jobs_pending() {
                assert!(Instant::now() < deadline, "waiter 3 never became ready");
                std::thread::sleep(Duration::from_millis(2));
            }
            s.checkpoint().unwrap();
            assert!(!s.jobs_pending());
            s.run(&js("p3.then(v => out3 = v);")).unwrap();
            assert!(s.jobs_pending());
            s.checkpoint().unwrap();
            let v3 = s.run(&js("out3")).unwrap();
            assert_eq!(s.display(v3), "timed-out");
        });
    }

    #[test]
    fn thrown_host_job_is_consumed_and_remaining_work_is_preserved() {
        let mut vm = Vm::new();
        vm.set_job_policy(JobPolicy::HostControlled);
        vm.with_handles(|s| {
            let bad = s.run(&js("(() => { throw undefined; })")).unwrap();
            s.enqueue_host_job(bad).unwrap();
            s.run(&js("var done = false; Promise.resolve().then(() => done = true)")).unwrap();
            assert!(s.run_next_job().is_err());
            assert!(s.jobs_pending());
            s.checkpoint().unwrap();
        });
        assert_eq!(eval(&mut vm, "done"), "true");
    }

    #[test]
    fn explicit_one_job_does_not_drain_automatic_queue() {
        let mut vm = Vm::new();
        vm.set_job_policy(JobPolicy::HostControlled);
        eval(&mut vm, "var n = 0; Promise.resolve().then(() => { ++n; Promise.resolve().then(() => ++n); })");
        let token = vm.dequeue_job().unwrap();
        vm.set_job_policy(JobPolicy::Automatic);
        vm.run_job(token).unwrap();
        assert!(vm.jobs_pending());
        vm.set_job_policy(JobPolicy::HostControlled);
        assert_eq!(eval(&mut vm, "n"), "1");
        vm.checkpoint().unwrap();
        assert_eq!(eval(&mut vm, "n"), "2");
    }

    #[test]
    fn nested_checkpoint_is_rejected_without_dequeuing() {
        let mut vm = Vm::new();
        vm.set_job_policy(JobPolicy::HostControlled);
        vm.with_handles(|s| {
            let f = s.host_function("nested", 0, |cx, _| {
                cx.scope(|s| {
                    assert!(s.run_next_job().is_err());
                    assert!(s.jobs_pending());
                });
                Ok(Local::UNDEFINED)
            });
            s.enqueue_host_job(f).unwrap();
            s.run(&js("var nestedDone = false; Promise.resolve().then(() => nestedDone = true)")).unwrap();
            s.checkpoint().unwrap();
        });
        assert_eq!(eval(&mut vm, "nestedDone"), "true");
    }

    #[test]
    fn queue_compacts_without_reordering() {
        let mut vm = Vm::new();
        vm.set_job_policy(JobPolicy::HostControlled);
        eval(
            &mut vm,
            "var n = 0; for (let i = 0; i < 4200; ++i) Promise.resolve(i).then(x => { if (x !== n++) throw Error('order'); });",
        );
        vm.checkpoint().unwrap();
        assert_eq!(eval(&mut vm, "n"), "4200");
    }

    #[test]
    fn policy_getter_and_switching_does_not_drain() {
        let mut vm = Vm::new();
        assert_eq!(vm.job_policy(), JobPolicy::Automatic);
        vm.with_handles(|s| {
            assert_eq!(s.job_policy(), JobPolicy::Automatic);
            s.set_job_policy(JobPolicy::HostControlled);
            assert_eq!(s.job_policy(), JobPolicy::HostControlled);
            s.run(&js("var ran = false; Promise.resolve().then(() => ran = true)")).unwrap();
            assert!(s.jobs_pending());
            // Switching back to Automatic must not drain on its own.
            s.set_job_policy(JobPolicy::Automatic);
            assert_eq!(s.job_policy(), JobPolicy::Automatic);
            assert!(s.jobs_pending());
        });
        assert_eq!(vm.job_policy(), JobPolicy::Automatic);
        assert!(vm.jobs_pending());
        vm.set_job_policy(JobPolicy::HostControlled);
        assert_eq!(eval(&mut vm, "ran"), "false");
        vm.checkpoint().unwrap();
        assert_eq!(eval(&mut vm, "ran"), "true");
    }

    #[test]
    fn enqueue_rejects_non_callables_and_accepts_callable_proxy() {
        let mut vm = Vm::new();
        vm.set_job_policy(JobPolicy::HostControlled);
        vm.with_handles(|s| {
            let undef = s.root(Local::UNDEFINED);
            assert!(s.enqueue_host_job(undef).is_err());
            let obj = s.run(&js("({})")).unwrap();
            assert!(s.enqueue_host_job(obj).is_err());
            let non_call_proxy = s.run(&js("new Proxy({}, {})")).unwrap();
            assert!(s.enqueue_host_job(non_call_proxy).is_err());
            assert!(!s.jobs_pending());

            let call_proxy = s.run(&js("var hit = 0; new Proxy(() => { hit = 7; }, {})")).unwrap();
            s.enqueue_host_job(call_proxy).unwrap();
            assert!(s.jobs_pending());
            s.checkpoint().unwrap();
            let v = s.run(&js("hit")).unwrap();
            assert_eq!(s.display(v), "7");
        });
    }

    #[test]
    fn held_tokens_survive_between_run_evacuating_collection() {
        let mut vm = Vm::new();
        vm.set_job_policy(JobPolicy::HostControlled);
        vm.with_handles(|s| {
            s.run(&js("var sum = 0; var hostHit = 0;")).unwrap();
            for i in 0..100 {
                s.run(&js(&format!(
                    "Promise.resolve({{ payload: 'item-' + {i}, n: {i} }}).then(o => sum += o.n + o.payload.length)"
                )))
                .unwrap();
            }
            let host_cb = s.run(&js("(() => { let box = { v: 13 }; return () => { hostHit += box.v; }; })()")).unwrap();
            s.enqueue_host_job(host_cb).unwrap();
        });
        let mut tokens = Vec::new();
        while let Some(t) = vm.dequeue_job() {
            tokens.push(t);
        }
        assert_eq!(tokens.len(), 101);
        assert!(!vm.jobs_pending());
        // Full between-runs collection (unmovable == 0, cells evacuate under EVACUATE=all)
        // plus in-run collection.
        vm.collect_garbage();
        eval(&mut vm, "for (let i = 0; i < 2000; ++i) ({ k: i }); $262.gc();");
        vm.collect_garbage();
        for token in tokens {
            vm.run_job(token).unwrap();
        }
        let expected_sum: usize = (0..100).map(|i| i + format!("item-{i}").len()).sum();
        assert_eq!(eval(&mut vm, "sum"), expected_sum.to_string());
        assert_eq!(eval(&mut vm, "hostHit"), "13");
    }

    #[test]
    fn thrown_error_object_identity_is_preserved_across_checkpoint() {
        let mut vm = Vm::new();
        vm.set_job_policy(JobPolicy::HostControlled);
        vm.with_handles(|s| {
            let sentinel = s.run(&js("var sentinel = { tag: 'boom' }; sentinel")).unwrap();
            let thrower = s.run(&js("(() => { throw sentinel; })")).unwrap();
            s.enqueue_host_job(thrower).unwrap();
            s.run(&js("var after = 0; Promise.resolve().then(() => after = 1)")).unwrap();

            let err = s.checkpoint().unwrap_err();
            let thrown = err.thrown().expect("thrown sentinel object should be rooted");
            assert_eq!(s.unrooted(thrown).to_bits(), s.unrooted(sentinel).to_bits());
            assert!(s.jobs_pending());
            s.checkpoint().unwrap();
            let v = s.run(&js("after")).unwrap();
            assert_eq!(s.display(v), "1");
        });
    }

    #[test]
    fn checkpoint_allowed_in_direct_host_call_and_rejected_in_js_call() {
        let mut vm = Vm::new();
        vm.set_job_policy(JobPolicy::HostControlled);
        vm.with_handles(|s| {
            s.run(&js("var log = '';")).unwrap();
            let drain = s.host_function("drain", 0, |cx, _| {
                cx.scope(|s| match s.checkpoint() {
                    Ok(()) => Ok(Local::from(true)),
                    Err(_) => Ok(Local::from(false)),
                })
            });
            let g = s.global_object();
            let name = s.intern("drain");
            s.set(g, name, drain).unwrap();

            // Called from JS: must reject without dequeuing.
            s.run(&js("Promise.resolve().then(() => log += 'A');")).unwrap();
            let from_js = s.run(&js("drain()")).unwrap();
            assert_eq!(s.display(from_js), "false");
            assert!(s.jobs_pending());
            let before = s.run(&js("log")).unwrap();
            assert_eq!(s.display(before), "");

            // Called directly from host (no JS frame below): checkpoint succeeds.
            let undef = s.root(Local::UNDEFINED);
            let from_host = s.call(drain, undef, &[]).unwrap();
            assert_eq!(s.display(from_host), "true");
            assert!(!s.jobs_pending());
            let after = s.run(&js("log")).unwrap();
            assert_eq!(s.display(after), "A");
        });
    }

    #[test]
    fn weakref_kept_objects_clear_at_host_controlled_job_boundaries() {
        let mut vm = Vm::new();
        vm.set_job_policy(JobPolicy::HostControlled);
        // After a top-level script finishes, ClearKeptObjects clears kept_alive.
        eval(&mut vm, "var wr = new WeakRef({}); wr.deref();");
        vm.collect_garbage();
        assert_eq!(eval(&mut vm, "wr.deref() === undefined"), "true");

        // Inside a job, a nested script run must NOT clear kept_alive mid-job;
        // after the job itself returns, ClearKeptObjects clears it.
        vm.with_handles(|s| {
            let job = s.host_function("weakJob", 0, |cx, _| {
                cx.scope(|s| {
                    s.run(&js("globalThis.wr2 = new WeakRef({}); wr2.deref();")).unwrap();
                    // Nested run + GC inside the same job: target must still be kept!
                    s.run(&js("$262.gc();")).unwrap();
                    let alive = s.run(&js("wr2.deref() !== undefined")).unwrap();
                    assert_eq!(s.display(alive), "true");
                });
                Ok(Local::UNDEFINED)
            });
            s.enqueue_host_job(job).unwrap();
            s.checkpoint().unwrap();
        });
        vm.collect_garbage();
        assert_eq!(eval(&mut vm, "wr2.deref() === undefined"), "true");
    }

    #[test]
    fn thenable_and_host_jobs_preserve_enqueue_realm() {
        let mut vm = Vm::new();
        vm.set_job_policy(JobPolicy::HostControlled);
        vm.with_handles(|s| {
            // 1. A thenable job whose `then` belongs to realm r — even when
            // enqueued from realm 0 — must run in GetFunctionRealm(then) = r
            // so its resolving functions inherit from r.global.Function.prototype.
            s.run(&js(
                "var r = $262.createRealm(); \
                 var rThen = r.evalScript('(function then(res) { globalThis.resProto = Object.getPrototypeOf(res); res(1); })'); \
                 Promise.resolve({ then: rThen });",
            ))
            .unwrap();
            assert!(s.jobs_pending());
            s.checkpoint().unwrap();
            let same_proto = s
                .run(&js(
                    "r.global.resProto === r.global.Function.prototype && r.global.resProto !== Function.prototype",
                ))
                .unwrap();
            assert_eq!(s.display(same_proto), "true");

            // 2. A reaction job whose handler belongs to realm r — enqueued
            // from realm 0 — runs in GetFunctionRealm(handler) = r, while
            // resolving the derived intrinsic capability still executes in
            // the capability's own creation realm (NewPromiseReactionJob +
            // CreateResolvingFunctions).
            // 2a: returning the derived promise itself produces a chaining-cycle
            // TypeError in the capability's creation realm (realm 0 here, and
            // realm r when the derived promise was created by r.global.Promise).
            s.run(&js(
                "var cycleErr, cycleErrR; \
                 var cycleP = Promise.resolve().then(r.evalScript('() => globalThis.getCycleP()')); \
                 r.global.getCycleP = () => cycleP; \
                 cycleP.catch(e => cycleErr = e); \
                 r.global.getCyclePR = () => r.global.cyclePR; \
                 r.evalScript('var cyclePR = Promise.resolve().then(getCyclePR);'); \
                 r.global.cyclePR.catch(e => cycleErrR = e);",
            ))
            .unwrap();
            assert!(s.jobs_pending());
            s.checkpoint().unwrap();
            let cycle_in_0 = s
                .run(&js("(cycleErr instanceof TypeError) && !(cycleErr instanceof r.global.TypeError)"))
                .unwrap();
            assert_eq!(s.display(cycle_in_0), "true");
            let cycle_in_r = s
                .run(&js("(cycleErrR instanceof r.global.TypeError) && !(cycleErrR instanceof TypeError)"))
                .unwrap();
            assert_eq!(s.display(cycle_in_r), "true");

            // 2b: a revocable proxy handler whose target is in realm r,
            // enqueued from realm 0 and revoked before checkpoint, throws a
            // TypeError from realm r (trampoline runs in the job's recorded realm).
            s.run(&js(
                "var revErr; \
                 var rev = r.evalScript('Proxy.revocable(() => {}, {})'); \
                 var revP = Promise.resolve().then(rev.proxy); \
                 revP.catch(e => revErr = e); \
                 rev.revoke();",
            ))
            .unwrap();
            s.checkpoint().unwrap();
            let rev_in_r =
                s.run(&js("(revErr instanceof r.global.TypeError) && !(revErr instanceof TypeError)")).unwrap();
            assert_eq!(s.display(rev_in_r), "true");

            // 2c: rejecting an intrinsic capability when a foreign handler throws
            // runs in the capability's own creation realm (not the handler's), so
            // a downstream already-revoked proxy rejection handler falls back to
            // the capability's realm in both directions.
            s.run(&js(
                "var rejErr0, rejErrR; \
                 const failR = r.evalScript('() => { throw 42; }'); \
                 const rev0 = Proxy.revocable(() => {}, {}); \
                 const p0 = Promise.resolve().then(failR); \
                 p0.catch(rev0.proxy).catch(e => { rejErr0 = e; }); \
                 rev0.revoke(); \
                 r.global.fail0 = () => { throw 42; }; \
                 const revR = Proxy.revocable(() => {}, {}); \
                 r.global.revRProxy = revR.proxy; \
                 r.evalScript('var pR = Promise.resolve().then(fail0); var qR = pR.catch(revRProxy);'); \
                 r.global.qR.catch(e => { rejErrR = e; }); \
                 revR.revoke();",
            ))
            .unwrap();
            s.checkpoint().unwrap();
            let rej_in_0 = s
                .run(&js("(rejErr0 instanceof TypeError) && !(rejErr0 instanceof r.global.TypeError)"))
                .unwrap();
            assert_eq!(s.display(rej_in_0), "true");
            let rej_in_r = s
                .run(&js("(rejErrR instanceof r.global.TypeError) && !(rejErrR instanceof TypeError)"))
                .unwrap();
            assert_eq!(s.display(rej_in_r), "true");

            // 3. Host jobs record GetFunctionRealm(callback), falling back to
            // the enqueue realm when GetFunctionRealm fails (e.g. an already-
            // revoked callable proxy, whose trampoline has no realm of its own).
            let r2 = s.create_realm();
            let g0 = s.global_object();
            let g2 = s.global_of(r2);
            let k_r2_te = s.intern("r2TypeError");
            let r2_te = s.with_realm(r2, |s| s.run(&js("TypeError")).unwrap());
            s.set(g0, k_r2_te, r2_te).unwrap();

            // 3a: an already-revoked callable proxy created in realm 0,
            // enqueued while in realm r2, falls back to enqueue realm r2 and
            // throws r2's TypeError when executed from realm 0. (Fails without
            // the recorded realm word, since proxy trampolines run in vm.realm.)
            let revoked_proxy = s
                .run(&js("(() => { const p = Proxy.revocable(() => {}, {}); p.revoke(); return p.proxy; })()"))
                .unwrap();
            s.with_realm(r2, |s| s.enqueue_host_job(revoked_proxy)).unwrap();
            let err = s.checkpoint().unwrap_err();
            let thrown = err.thrown().expect("revoked proxy TypeError should be materialized");
            let k_caught = s.intern("caughtErr");
            s.set(g0, k_caught, thrown).unwrap();
            let is_r2_err = s
                .run(&js("(caughtErr instanceof r2TypeError) && !(caughtErr instanceof TypeError)"))
                .unwrap();
            assert_eq!(s.display(is_r2_err), "true");

            // 3b: a revocable proxy targeting a function in r2, enqueued from
            // realm 0 and revoked before checkpoint, records GetFunctionRealm = r2.
            let (proxy2, revoke2) = s.with_realm(r2, |s| {
                let pair = s.run(&js("Proxy.revocable(() => {}, {})")).unwrap();
                let kp = s.intern("proxy");
                let kr = s.intern("revoke");
                (s.get(pair, kp).unwrap(), s.get(pair, kr).unwrap())
            });
            s.enqueue_host_job(proxy2).unwrap();
            let undef = s.root(Local::UNDEFINED);
            s.call(revoke2, undef, &[]).unwrap();
            let err2 = s.checkpoint().unwrap_err();
            let thrown2 = err2.thrown().expect("revoked proxy TypeError should be materialized");
            s.set(g0, k_caught, thrown2).unwrap();
            let is_r2_err2 = s
                .run(&js("(caughtErr instanceof r2TypeError) && !(caughtErr instanceof TypeError)"))
                .unwrap();
            assert_eq!(s.display(is_r2_err2), "true");

            // 3c: a host_function created in realm r2 and enqueued runs with
            // r2 current and restores realm 0 afterwards.
            let host_cb = s.with_realm(r2, |s| {
                s.host_function("inR2", 0, |cx, _| {
                    cx.scope(|s| {
                        let g = s.global_object();
                        let k = s.intern("hostRanInR2");
                        let v = s.run(&js("new TypeError('from-r2')")).map_err(|e| s.owned_error(e))?;
                        s.set(g, k, v).map_err(|e| s.owned_error(e))?;
                        Ok(Local::UNDEFINED)
                    })
                })
            });
            s.enqueue_host_job(host_cb).unwrap();
            s.checkpoint().unwrap();
            // Realm 0 is restored.
            let cur_g = s.global_object();
            assert_eq!(s.unrooted(cur_g).to_bits(), s.unrooted(g0).to_bits());
            let k_ran = s.intern("hostRanInR2");
            let from_r2 = s.get(g2, k_ran).unwrap();
            s.set(g0, k_caught, from_r2).unwrap();
            let is_r2_host_err = s
                .run(&js("(caughtErr instanceof r2TypeError) && !(caughtErr instanceof TypeError)"))
                .unwrap();
            assert_eq!(s.display(is_r2_host_err), "true");
        });
    }

    #[test]
    fn async_continuation_after_foreign_thenable_keeps_coroutine_realm() {
        for policy in [JobPolicy::Automatic, JobPolicy::HostControlled] {
            let mut vm = Vm::new();
            vm.set_job_policy(policy);
            vm.with_handles(|s| {
                s.run(&js("var out = 'pending'; \
                     const r = $262.createRealm(); \
                     const then = r.evalScript('(res => res(1))'); \
                     const second = Promise.resolve(2); \
                     Object.defineProperty(second, 'then', { \
                         get() { throw Error('unexpected lookup'); } \
                     }); \
                     (async () => { \
                         await { then }; \
                         return await second; \
                     })().then(v => { out = 'ok:' + v; }, e => { out = 'err:' + e; });"))
                    .unwrap();
                if policy == JobPolicy::HostControlled {
                    s.checkpoint().unwrap();
                }
                let v = s.run(&js("out")).unwrap();
                assert_eq!(s.display(v), "ok:2", "policy = {policy:?}");
            });
        }
    }

    #[test]
    fn async_from_sync_iterator_keeps_originating_realm_after_foreign_thenable() {
        for policy in [JobPolicy::Automatic, JobPolicy::HostControlled] {
            let mut vm = Vm::new();
            vm.set_job_policy(policy);
            vm.with_handles(|s| {
                s.run(&js("var out = 'pending'; \
                     const r = $262.createRealm(); \
                     const then = r.evalScript(\"\
                         Object.defineProperty(Object.prototype, 'then', {\
                             get() { throw Error('wrong realm'); }\
                         });\
                         res => res(1)\
                     \"); \
                     (async () => { \
                         for await (const x of [{ then }]) return x; \
                     })().then(v => { out = 'ok:' + v; }, e => { out = 'err:' + e; });"))
                    .unwrap();
                if policy == JobPolicy::HostControlled {
                    s.checkpoint().unwrap();
                }
                let v = s.run(&js("out")).unwrap();
                assert_eq!(s.display(v), "ok:1", "policy = {policy:?}");
            });
        }
    }
}

#[test]
fn host_jobs_module_evaluation_leaves_reactions_pending() {
    use cloison::vm::JobPolicy;
    let path = std::env::temp_dir().join(format!("cloison-host-jobs-{}.mjs", std::process::id()));
    std::fs::write(&path, "globalThis.moduleDone = false; Promise.resolve().then(() => globalThis.moduleDone = true);")
        .unwrap();
    let mut vm = Vm::new();
    vm.set_job_policy(JobPolicy::HostControlled);
    let result = vm.run_module(path.to_str().unwrap());
    std::fs::remove_file(path).unwrap();
    result.unwrap();
    vm.with_handles(|s| {
        let v = s.run(&js("moduleDone")).unwrap();
        assert_eq!(s.display(v), "false");
        s.checkpoint().unwrap();
        let v = s.run(&js("moduleDone")).unwrap();
        assert_eq!(s.display(v), "true");
    });
}

#[test]
fn host_jobs_restore_realms_and_recover_from_callback_panic() {
    use cloison::vm::JobPolicy;
    let mut vm = Vm::new();
    vm.set_job_policy(JobPolicy::HostControlled);
    vm.with_handles(|s| {
        s.run(&js("var marker = 'outer'; var r = $262.createRealm(); r.evalScript(\"var marker = 'inner'; Promise.resolve().then(() => globalThis.seen = marker)\");")).unwrap();
        s.checkpoint().unwrap();
        let v = s.run(&js("marker + ',' + r.global.seen")).unwrap();
        assert_eq!(s.display(v), "outer,inner");
        let f = s.host_function("panicJob", 0, |_, _| panic!("job panic"));
        s.enqueue_host_job(f).unwrap();
    });
    assert!(catch_unwind(AssertUnwindSafe(|| vm.run_next_job())).is_err());
    vm.with_handles(|s| {
        s.run(&js("Promise.resolve().then(() => marker = 'recovered')")).unwrap();
        s.checkpoint().unwrap();
        let v = s.run(&js("marker")).unwrap();
        assert_eq!(s.display(v), "recovered");
    });
}

/// A host driving its own queue holds the engine's jobs and its own in
/// one order and has to tell them apart and attribute them: whether a
/// token is the engine's job, which global it runs in, and which promise
/// it will settle. The answers come from the token's own rooted words,
/// so they survive the runs and collections between dequeue and
/// execution.
#[test]
fn host_jobs_say_their_kind_their_global_and_their_promise() {
    let mut vm = Vm::new();
    vm.set_job_policy(cloison::vm::JobPolicy::HostControlled);
    vm.with_handles(|s| {
        let which = s.intern("which");
        s.run(&js("globalThis.which = 'main'; var p = Promise.resolve(1); var q = p.then(x => x);")).unwrap();
        let same_as_q = s.run(&js("(function (x) { return x === q; })")).unwrap();
        let undefined = s.root(Local::UNDEFINED);

        // The reaction `then` queued: the engine's, in the realm of the
        // handler, settling the promise `then` gave back.
        let token = s.dequeue_job().expect("a reaction is queued");
        assert!(token.is_engine_job(), "a promise reaction is the engine's job");
        let p = s.job_promise(&token).expect("a reaction settles a promise");
        let answer = s.call(same_as_q, undefined, &[p]).unwrap();
        assert_eq!(s.display(answer), "true", "the promise is the one `then` returned");
        let g = s.job_global(&token);
        let name = s.get(g, which).unwrap();
        assert_eq!(s.display(name), "main");
        // Collections and runs between dequeue and the questions move the
        // cells; the token's slots are rewritten, so the answers hold.
        s.run(&js(CHURN)).unwrap();
        let p = s.job_promise(&token).expect("a reaction settles a promise");
        let answer = s.call(same_as_q, undefined, &[p]).unwrap();
        assert_eq!(s.display(answer), "true", "still the promise `then` returned");
        s.run_job(token).unwrap();

        // A job of the host's: not the engine's, and no promise of its own.
        let callback = s.run(&js("(function () { globalThis.ran = 'host'; })")).unwrap();
        s.enqueue_host_job(callback).unwrap();
        let token = s.dequeue_job().expect("the host's job is queued");
        assert!(!token.is_engine_job(), "a host job is not the engine's");
        assert!(s.job_promise(&token).is_none(), "a host job settles no promise");
        let g = s.job_global(&token);
        let name = s.get(g, which).unwrap();
        // (Its callback was made here, which is the realm it runs in; a
        // callback of another realm's is `a_host_jobs_realm_is_its_callbacks`.)
        assert_eq!(s.display(name), "main", "a host job runs in its callback's realm");
        s.run_job(token).unwrap();
        let ran = s.run(&js("ran")).unwrap();
        assert_eq!(s.display(ran), "host");

        // A thenable job is the engine's too, and names the promise it
        // will resolve.
        s.run(&js("var t = Promise.resolve({then(resolve) { resolve(7); }});")).unwrap();
        let token = s.dequeue_job().expect("a thenable job is queued");
        assert!(token.is_engine_job(), "a thenable job is the engine's");
        assert!(s.job_promise(&token).is_some(), "a thenable job names its promise");
        s.run_job(token).unwrap();

        // The realm is the handler's, not the one that resolved: a
        // reaction whose handler was made in another realm runs there.
        let r = s.create_realm();
        s.with_realm(r, |s| {
            s.run(&js("globalThis.which = 'other';")).unwrap();
        });
        let there = s.global_of(r);
        let name = s.get(there, which).unwrap();
        assert_eq!(s.display(name), "other");
        let handler = s.with_realm(r, |s| s.run(&js("(function (x) { return x; })")).unwrap());
        let attach = s.run(&js("(function (h) { return Promise.resolve(2).then(h); })")).unwrap();
        s.call(attach, undefined, &[handler]).unwrap();
        let token = s.dequeue_job().expect("the cross-realm reaction is queued");
        let g = s.job_global(&token);
        let name = s.get(g, which).unwrap();
        assert_eq!(s.display(name), "other", "the job runs in its handler's realm");
        s.run_job(token).unwrap();
        assert!(s.dequeue_job().is_none(), "the queue is empty again");
    });
    vm.verify_heap();
}

/// The HTML event loop attributes a job to the settings object that was
/// current when the job's *callback* was made, not when the job runs or
/// when the promise settled: a reaction takes its incumbent global where
/// `then` or `await` created it (HostMakeJobCallback), and every other
/// job takes it where it is queued. The host answers with a `Global`, so
/// answering can neither run JavaScript nor allocate.
#[test]
fn a_reaction_keeps_the_incumbent_of_the_then_that_made_it() {
    use std::cell::RefCell;
    use std::rc::Rc;

    /// A host whose incumbent changes between calls, as a browser's does
    /// from one task to the next.
    struct Incumbent(RefCell<Option<cloison::vm::Global>>);
    impl cloison::vm::JobHost for Incumbent {
        fn incumbent_global(&self) -> Option<cloison::vm::Global> {
            self.0.borrow().clone()
        }
    }

    let mut vm = Vm::new();
    vm.set_job_policy(cloison::vm::JobPolicy::HostControlled);
    let host = Rc::new(Incumbent(RefCell::new(None)));
    vm.set_job_host(Rc::clone(&host) as Rc<dyn cloison::vm::JobHost>);
    vm.with_handles(|s| {
        let tag = s.intern("tag");
        // Two objects standing for two settings objects.
        let first = s.run(&js("({tag: 'first'})")).unwrap();
        let first = s.persist(first);
        let second = s.run(&js("({tag: 'second'})")).unwrap();
        let second = s.persist(second);

        // `then` runs while the first is incumbent, on a promise that is
        // still pending; the second becomes incumbent before anything
        // resolves it.
        *host.0.borrow_mut() = Some(first.clone());
        s.run(&js("var settle; var p = new Promise(r => { settle = r; }); var q = p.then(x => x);")).unwrap();
        assert!(s.dequeue_job().is_none(), "nothing is queued until the promise settles");
        *host.0.borrow_mut() = Some(second.clone());
        s.run(&js("settle(1);")).unwrap();
        let token = s.dequeue_job().expect("the reaction is queued now");
        let g = s.job_incumbent_global(&token).expect("the host gave an incumbent");
        let name = s.get(g, tag).unwrap();
        assert_eq!(s.display(name), "first", "the incumbent is the one `then` was called under");
        s.run_job(token).unwrap();

        // A job the host enqueues takes the incumbent of its own moment.
        let callback = s.run(&js("(function () {})")).unwrap();
        s.enqueue_host_job(callback).unwrap();
        let token = s.dequeue_job().expect("the host's job is queued");
        let g = s.job_incumbent_global(&token).expect("the host gave an incumbent");
        let name = s.get(g, tag).unwrap();
        assert_eq!(s.display(name), "second", "a host job takes the incumbent where it is queued");
        s.run_job(token).unwrap();

        // So does a thenable job, whose callback is its `then`.
        s.run(&js("Promise.resolve({then(r) { r(2); }});")).unwrap();
        let token = s.dequeue_job().expect("a thenable job is queued");
        let g = s.job_incumbent_global(&token).expect("the host gave an incumbent");
        let name = s.get(g, tag).unwrap();
        assert_eq!(s.display(name), "second");
        s.run_job(token).unwrap();

        // No incumbent: the host says so, and the job carries none.
        *host.0.borrow_mut() = None;
        s.run(&js("Promise.resolve(3).then(x => x);")).unwrap();
        let token = s.dequeue_job().expect("the reaction is queued");
        assert!(s.job_incumbent_global(&token).is_none(), "no incumbent, nothing recorded");
        s.run_job(token).unwrap();
    });
    vm.verify_heap();
}

/// A `Local` the incumbent hook makes dies when the hook returns, as one
/// made in any other callback of the host's does. The hook is handed no
/// VM, but `Global::local` needs none, so a host could keep what it made
/// and hand it back later in the same run -- after the JavaScript that
/// resumes has moved the cell. (The same shape as the two P1s of the
/// review of 2026-12-15, one channel further on.)
#[test]
fn a_local_the_incumbent_hook_made_is_stale_when_it_returns() {
    use cloison::cx::{HostCall, RawCx};
    use cloison::vm::Result;
    use std::cell::RefCell;
    use std::rc::Rc;

    thread_local! {
        static KEPT: RefCell<Option<Local>> = const { RefCell::new(None) };
    }

    /// Keeps the `Local` it makes, which is the misuse this refuses.
    struct Keeper(Global);
    impl cloison::vm::JobHost for Keeper {
        fn incumbent_global(&self) -> Option<Global> {
            KEPT.with(|k| *k.borrow_mut() = Some(self.0.local()));
            Some(self.0.clone())
        }
    }

    /// Hands the kept `Local` back to the engine, which checks it at the
    /// boundary: a panic if the hook's values are over, as they must be.
    fn give_back(_: &RawCx, _: &HostCall<'_>) -> Result<Local> {
        Ok(KEPT.with(|k| k.borrow_mut().take().expect("the hook kept one")))
    }

    let mut vm = Vm::new();
    vm.set_job_policy(cloison::vm::JobPolicy::HostControlled);
    let g = vm.with_handles(|s| {
        let o = s.run(&js("({tag: 'incumbent'})")).unwrap();
        s.persist(o)
    });
    vm.set_job_host(Rc::new(Keeper(g)) as Rc<dyn cloison::vm::JobHost>);
    let refused = catch_unwind(AssertUnwindSafe(|| {
        vm.with_handles(|s| {
            let f = s.host_function("give_back", 0, give_back);
            let g = s.global_object();
            let k = s.intern("give_back");
            s.set(g, k, f).unwrap();
            // One run: the hook is asked by `then`, cells move, and the
            // kept `Local` comes back to the engine afterwards.
            s.run(&js("Promise.resolve(1).then(x => x);
                       for (var i = 0; i < 20000; i++) var t = {i: [i]};
                       give_back();"))
                .unwrap();
        });
    }));
    assert!(refused.is_err(), "a Local the hook made must not outlive the hook");
}

/// A host job runs in its callback's realm, not in the realm that was
/// current when the host enqueued it: `job_global` says so, and the job
/// then runs there.
#[test]
fn a_host_jobs_realm_is_its_callbacks() {
    let mut vm = Vm::new();
    vm.set_job_policy(cloison::vm::JobPolicy::HostControlled);
    vm.with_handles(|s| {
        let (which, ran) = (s.intern("which"), s.intern("ran"));
        s.run(&js("globalThis.which = 'main';")).unwrap();
        let r = s.create_realm();
        s.with_realm(r, |s| {
            s.run(&js("globalThis.which = 'other'; globalThis.ran = 'not yet';")).unwrap();
        });
        // Made in the other realm, enqueued from this one.
        let callback = s.with_realm(r, |s| s.run(&js("(function () { globalThis.ran = 'there'; })")).unwrap());
        s.enqueue_host_job(callback).unwrap();
        let token = s.dequeue_job().expect("the host's job is queued");
        let g = s.job_global(&token);
        let name = s.get(g, which).unwrap();
        assert_eq!(s.display(name), "other", "the job's global is its callback's realm's");
        s.run_job(token).unwrap();
        // And that is where it ran.
        let there = s.global_of(r);
        let done = s.get(there, ran).unwrap();
        assert_eq!(s.display(done), "there");
        let here = s.global_object();
        let mine = s.get(here, which).unwrap();
        assert_eq!(s.display(mine), "main");
    });
}

/// What `job_promise` reports is the object `then` handed back, which a
/// `Symbol.species` constructor may have made an ordinary object: the
/// precedent reports it too, and a host that needs a promise checks the
/// class of what it gets.
#[test]
fn a_jobs_promise_is_whatever_the_species_made() {
    let mut vm = Vm::new();
    vm.set_job_policy(cloison::vm::JobPolicy::HostControlled);
    vm.with_handles(|s| {
        s.run(&js("var marker = {};
                   var p = Promise.resolve(1);
                   p.constructor = {};
                   p.constructor[Symbol.species] = function (executor) {
                       executor(function () {}, function () {});
                       return marker;
                   };
                   var q = p.then(x => x);"))
            .unwrap();
        let q = s.run(&js("q")).unwrap();
        assert_eq!(s.display(q), "[object Object]", "the species made a plain object");
        let token = s.dequeue_job().expect("the reaction is queued");
        let got = s.job_promise(&token).expect("the capability object is reported");
        let is_marker = s.run(&js("(function (x) { return x === marker && !(x instanceof Promise); })")).unwrap();
        let undefined = s.root(Local::UNDEFINED);
        let answer = s.call(is_marker, undefined, &[got]).unwrap();
        assert_eq!(s.display(answer), "true", "the object `then` returned, not a promise");
        s.run_job(token).unwrap();
    });
}

/// Without a `JobHost` a job carries no incumbent, and the queue behaves
/// as it did before there was one to ask.
#[test]
fn jobs_carry_no_incumbent_without_a_host() {
    let mut vm = Vm::new();
    vm.set_job_policy(cloison::vm::JobPolicy::HostControlled);
    vm.with_handles(|s| {
        s.run(&js("Promise.resolve(1).then(x => x);")).unwrap();
        let token = s.dequeue_job().expect("the reaction is queued");
        assert!(s.job_incumbent_global(&token).is_none());
        assert!(token.is_engine_job());
        s.run_job(token).unwrap();
    });
}

#[test]
fn host_jobs_thenable_records_remain_distinct_from_host_callbacks() {
    let mut vm = Vm::new();
    vm.set_job_policy(cloison::vm::JobPolicy::HostControlled);
    vm.with_handles(|s| {
        s.run(&js(
            "var thenableResult = 0; Promise.resolve({then(resolve) { resolve(42); }}).then(x => thenableResult = x)",
        ))
        .unwrap();
        s.checkpoint().unwrap();
        let v = s.run(&js("thenableResult")).unwrap();
        assert_eq!(s.display(v), "42");
    });
}

#[test]
fn global_this_is_realm_local_and_replacing_it_invalidates_compiled_calls() {
    let mut vm = Vm::new();
    vm.set_tier_back_edges(1);
    vm.with_handles(|s| {
        let realm = s.create_realm();
        let first = s.run(&js("({tag: 'first'})")).unwrap();
        let second = s.run(&js("({tag: 'second'})")).unwrap();
        s.set_global_this(realm, first).unwrap();
        let bad = s.root(Local::from(1));
        assert!(s.set_global_this(realm, bad).is_err());
        s.with_realm(realm, |s| {
            let result = s.run(&js("function receiverFn() { return this.tag; }\n                function receiverLoop() { let v; for (let i = 0; i < 3000; i++) v = receiverFn(); return v; }\n                receiverLoop()" )).unwrap();
            assert_eq!(s.display(result), "first");
        });
        s.set_global_this(realm, second).unwrap();
        s.with_realm(realm, |s| {
            let result = s.run(&js("receiverLoop()" )).unwrap();
            assert_eq!(s.display(result), "second");
            let result = s.run(&js("this.tag" )).unwrap();
            assert_eq!(s.display(result), "second");
        });
        let outer = s.run(&js("this === globalThis")).unwrap();
        assert_eq!(s.display(outer), "true");
    });
}

#[test]
fn global_this_proxy_forwards_and_survives_without_host_roots() {
    let mut vm = Vm::new();
    vm.set_gc_evacuate_all();
    vm.set_tier_back_edges(1);
    vm.with_handles(|s| {
        let realm = s.create_realm();
        s.with_realm(realm, |s| {
            s.scope(|s, _| {
                let proxy = s.run(&js("new Proxy(globalThis, { get(t, k, r) { if (k === 'forwarded') return 42; return Reflect.get(t, k, r); } })")).unwrap();
                s.set_global_this(realm, proxy).unwrap();
            });
            let result = s.run(&js("$262.gc(); let hiddenBinding = 17; var visibleBinding = 23;\n                function sloppy() { return this; }\n                function strict() { 'use strict'; return this; }\n                let ok = this === globalThis && sloppy() === globalThis &&\n                    strict() === undefined && globalThis.forwarded === 42 &&\n                    globalThis.hiddenBinding === undefined && globalThis.visibleBinding === 23;\n                for (let i = 0; i < 3000; ++i) ok = ok && sloppy() === globalThis;\n                ok && (0, eval)('this === globalThis')")).unwrap();
            assert_eq!(s.display(result), "true");
        });
        let result = s.run(&js("this === globalThis")).unwrap();
        assert_eq!(s.display(result), "true");
    });
}

#[test]
fn global_this_is_rooted_by_the_initial_realm() {
    let mut vm = Vm::new();
    vm.set_gc_evacuate_all();
    vm.with_handles(|s| {
        let realm = s.current_realm();
        s.scope(|s, _| {
            let receiver = s.run(&js("({tag: 123})")).unwrap();
            s.set_global_this(realm, receiver).unwrap();
        });
        let result = s.run(&js("$262.gc(); this.tag")).unwrap();
        assert_eq!(s.display(result), "123");
        // Creating another realm swaps the initial realm's receiver out.
        let other = s.create_realm();
        s.with_realm(other, |s| {
            s.run(&js("$262.gc()")).unwrap();
        });
        let result = s.run(&js("this.tag")).unwrap();
        assert_eq!(s.display(result), "123");
    });
}

#[test]
fn cross_realm_sloppy_calls_use_the_callees_global_this() {
    let mut vm = Vm::new();
    vm.set_tier_back_edges(1);
    vm.with_handles(|s| {
        let realm = s.create_realm();
        let receiver = s.run(&js("({tag: 'other'})")).unwrap();
        s.set_global_this(realm, receiver).unwrap();
        let function = s.with_realm(realm, |s| s.run(&js("(function () { return this; })")).unwrap());
        let global = s.global_object();
        let name = s.intern("foreignReceiverFunction");
        s.set(global, name, function).unwrap();
        let result = s.run(&js("let ok = true; for (let i = 0; i < 3000; ++i) ok = ok && foreignReceiverFunction().tag === 'other'; ok && foreignReceiverFunction.call(globalThis) === globalThis")).unwrap();
        assert_eq!(s.display(result), "true");
    });
}

/// `globalThis` is the realm's global this value, and the engine says so:
/// ECMA-262 19.1.1, and sm, v8 and jsc all define the property themselves
/// rather than leaving it to the embedder. Checked against those three
/// (2026-12-21): in each it is a stored data property, writable,
/// non-enumerable and configurable, and none of them re-derives it -- after
/// `globalThis = 5` the identity is broken there as here. In SpiderMonkey's
/// `newGlobal({useWindowProxy: true})` its value is the proxy, not the
/// Window.
#[test]
fn global_this_is_defined_by_the_engine_and_never_rederived() {
    let mut vm = Vm::new();
    vm.with_handles(|s| {
        let realm = s.create_realm();
        s.with_realm(realm, |s| {
            let receiver = s.run(&js("new Proxy(globalThis, {})")).unwrap();
            s.set_global_this(realm, receiver).unwrap();

            // The property, as the three engines have it, with no second call.
            let r = s
                .run(&js("let d = Object.getOwnPropertyDescriptor(globalThis, 'globalThis');\n\
                     [d.value === globalThis, d.value === this, d.writable, d.enumerable, d.configurable].join(',')"))
                .unwrap();
            assert_eq!(s.display(r), "true,true,true,false,true");

            // Stored, not derived: assigning over it breaks the identity, and
            // `this` keeps the receiver. (sm, v8 and jsc all do this.)
            let r = s.run(&js("globalThis = 5; [globalThis, this === globalThis, typeof this].join(',')")).unwrap();
            assert_eq!(s.display(r), "5,false,object");
        });
    });
}

/// A receiver goes in before any script runs, as it does in the engines
/// where the this value is fixed when the global is made. Set afterwards it
/// can be refused, and then nothing moves: not the property, not the
/// receiver.
#[test]
fn a_frozen_global_refuses_a_receiver_and_keeps_the_old_this() {
    let mut vm = Vm::new();
    vm.with_handles(|s| {
        let realm = s.create_realm();
        s.with_realm(realm, |s| {
            s.run(&js("Object.freeze(globalThis)")).unwrap();
            let receiver = s.run(&js("({ tag: 'refused' })")).unwrap();
            let err = s.set_global_this(realm, receiver).unwrap_err();
            assert!(err.message().contains("cannot be redefined"), "got: {}", err.message());
            let r = s.run(&js("this === globalThis && this.tag === undefined")).unwrap();
            assert_eq!(s.display(r), "true");
        });
    });
}

/// A script's top-level direct eval declares into the global environment
/// record, whose object is the global object -- not the this value. The two
/// used to be the same object, and the bytecode passes register 0 (the
/// script's `this`) as the declaration environment.
#[test]
fn a_direct_eval_declares_vars_on_the_global_object_not_the_receiver() {
    let mut vm = Vm::new();
    vm.with_handles(|s| {
        let realm = s.create_realm();
        s.with_realm(realm, |s| {
            // A plain object: a receiver that forwards nothing, so a
            // declaration landing on it instead of the global object shows.
            let receiver = s.run(&js("({})")).unwrap();
            s.set_global_this(realm, receiver).unwrap();
            let r = s.run(&js("eval('var evalVar = 42'); evalVar")).unwrap();
            assert_eq!(s.display(r), "42");
            // A nested direct eval declares there too.
            let r = s.run(&js("eval('eval(\"var nestedVar = 7\")'); nestedVar")).unwrap();
            assert_eq!(s.display(r), "7");
            // And the global lexicals are still in the way of a `var`.
            let err = s.run(&js("let clashing = 1; eval('var clashing = 2')")).unwrap_err();
            assert!(err.message().contains("already been declared"), "got: {}", err.message());

            // Inside a `with`, where the call site passes the declaration
            // environment rather than taking a specialised path: an
            // uninitialised `var`, so this asks about declaration
            // instantiation alone and not about an assignment.
            let r = s
                .run(&js("with ({}) { eval('var misplaced'); } \
                          [Object.hasOwn(this, 'misplaced'), Object.getOwnPropertyNames(this).length].join(',')"))
                .unwrap();
            assert_eq!(s.display(r), "false,0");
            let g = s.global_object();
            let k = s.intern("misplaced");
            let d = s.get_own_property_descriptor(g, ScopedPropertyKey::Name(k)).unwrap();
            assert!(d.is_some(), "the declaration reached neither the receiver nor the global object");

            // A nested one in a `with` too, and the lexical check still
            // applies through the scope.
            let r = s
                .run(&js("with ({}) { eval('eval(\"var alsoMisplaced\")'); } Object.hasOwn(this, 'alsoMisplaced')"))
                .unwrap();
            assert_eq!(s.display(r), "false");
            let k = s.intern("alsoMisplaced");
            let d = s.get_own_property_descriptor(g, ScopedPropertyKey::Name(k)).unwrap();
            assert!(d.is_some(), "the nested declaration did not reach the global object");
            let err = s.run(&js("let alsoClashing = 1; with ({}) { eval('var alsoClashing = 2') }")).unwrap_err();
            assert!(err.message().contains("already been declared"), "got: {}", err.message());
        });
    });
}

/// The realm's receiver field is a root of its own, and a slot the collector
/// rewrites. Every other edge to the receiver is cut first: the host handle
/// goes with its scope, the `globalThis` property the engine defined is
/// assigned over, and the collection is driven from another realm, so no
/// script of this one is running and its `this` is on no frame. Decisive
/// under `CLOISON_GC_NO_NATIVE_ROOTS=drop`, which the precise-roots job runs
/// this suite in: there a dead Rust stack word pins nothing, so the field is
/// all that is left.
#[test]
fn the_receiver_field_alone_keeps_the_receiver_and_follows_its_move() {
    let mut vm = Vm::new();
    vm.set_gc_evacuate_all();
    vm.with_handles(|s| {
        let realm = s.create_realm();
        s.scope(|s, _| {
            let receiver = s.with_realm(realm, |s| s.run(&js("({ tag: 'kept' })")).unwrap());
            s.set_global_this(realm, receiver).unwrap();
        });
        // The property the engine defined names it too: assign over it.
        s.with_realm(realm, |s| {
            s.run(&js("globalThis = undefined")).unwrap();
            let gone = s.run(&js("globalThis === undefined && this !== globalThis")).unwrap();
            assert_eq!(s.display(gone), "true");
        });
        let other = s.create_realm();
        s.with_realm(other, |s| {
            s.run(&js("$262.gc(); $262.gc()")).unwrap();
        });
        s.with_realm(realm, |s| {
            let r = s.run(&js("this.tag")).unwrap();
            assert_eq!(s.display(r), "kept");
        });
    });
}

/// A top-level arrow captures the script's `this` into a binding of its
/// own (`js::codegen`'s `%this`), so one made before the receiver is
/// replaced keeps the receiver it was made with, where ECMA-262
/// 9.1.1.4.11 GetThisBinding would read the realm's current this value at
/// each call. Pinned here rather than put right: a live read wants a
/// bytecode operation of its own, and the host a WindowProxy is for keeps
/// one receiver and navigates behind it instead of replacing it.
#[test]
fn a_top_level_arrow_keeps_the_receiver_it_captured() {
    let mut vm = Vm::new();
    vm.with_handles(|s| {
        let realm = s.create_realm();
        s.with_realm(realm, |s| {
            let first = s.run(&js("({tag: 'A'})")).unwrap();
            s.set_global_this(realm, first).unwrap();
            s.run(&js("var captured = () => this; var plain = function () { return this; };")).unwrap();
            let second = s.run(&js("({tag: 'B'})")).unwrap();
            s.set_global_this(realm, second).unwrap();
            // The arrow of the earlier run answers with the receiver of
            // that run; everything entered after the replacement, an arrow
            // of its own included, answers with the new one.
            let r = s
                .run(&js("[captured().tag, this.tag, plain().tag, (() => this)().tag, \
                          captured() === this].join(',')"))
                .unwrap();
            assert_eq!(s.display(r), "A,B,B,B,false");
        });
    });
}

/// A host callback that replaces the realm's global this value with a
/// fresh plain object, and leaves it as the global `second`: a receiver
/// swapped while a script of that realm is on the stack.
fn swap_the_receiver(cx: &cloison::cx::RawCx, _call: &cloison::cx::HostCall<'_>) -> cloison::vm::Result<Local> {
    cx.scope(|s| {
        let r = s.current_realm();
        let null = s.root(Local::NULL);
        let other = s.object(null);
        let g = s.global_object();
        let k = s.intern("second");
        if let Err(e) = s.set(g, k, other) {
            return Err(s.owned_error(e));
        }
        match s.set_global_this(r, other) {
            Ok(()) => Ok(Local::UNDEFINED),
            Err(e) => Err(s.owned_error(e)),
        }
    })
}

/// A script's frame holds the receiver it entered with in register 0,
/// which is also what its direct `eval`s pass as their declaration
/// environment. A host that replaces the receiver while such a frame is
/// live leaves the old receiver there, so nothing may recover "this is
/// the global environment" by comparing that value against the realm's
/// current global this value: the call site says so instead (the code
/// generator's `EVAL_GLOBAL_DECL`).
#[test]
fn a_direct_eval_declares_globally_after_the_receiver_is_replaced() {
    let mut vm = Vm::new();
    vm.with_handles(|s| {
        let realm = s.create_realm();
        s.with_realm(realm, |s| {
            // Plain objects, which forward nothing: a declaration landing
            // on either receiver instead of the global object shows.
            let first = s.run(&js("({})")).unwrap();
            s.set_global_this(realm, first).unwrap();
            let swap = s.host_function("swap", 0, swap_the_receiver);
            let g = s.global_object();
            let k = s.intern("swap");
            s.set(g, k, swap).unwrap();
            // The `with` is what makes the call site pass the declaration
            // environment at all, and the `var` is left uninitialised, so
            // this asks about declaration instantiation alone.
            let r = s
                .run(&js("swap(); with ({}) { eval('var misplaced'); } \
                          [Object.hasOwn(this, 'misplaced'), Object.getOwnPropertyNames(this).length, \
                           Object.getOwnPropertyNames(second).length].join(',')"))
                .unwrap();
            // `this` is still the frame's own receiver, the first one, and
            // the declaration is on neither it nor the one installed over it.
            assert_eq!(s.display(r), "false,0,0");
            let k = s.intern("misplaced");
            let d = s.get_own_property_descriptor(g, ScopedPropertyKey::Name(k)).unwrap();
            assert!(d.is_some(), "the declaration reached neither receiver nor the global object");
        });
    });
}
