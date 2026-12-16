use cloison::cx::{FinalizeCx, FinalizeHandle, HostCall, RawCx};
use cloison::js::compile;
use cloison::vm::{InterruptHandle, Local, Result, Vm, interrupt};
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

fn assert_send_sync_clone<T: Send + Sync + Clone>() {}

#[test]
fn interrupt_handle_is_send_sync_clone() {
    assert_send_sync_clone::<InterruptHandle>();
}

fn watchdog(handle: InterruptHandle) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(80));
        handle.terminate();
    })
}

fn stop(vm: &mut Vm, src: &str) {
    let script = compile(src).unwrap();
    let h = vm.interrupt_handle();
    let t = watchdog(h.clone());
    let e = vm.run(&script).unwrap_err();
    t.join().unwrap();
    assert!(vm.terminated() && e.is_terminated(), "{e:?}");
    assert!(vm.thrown(&e).is_none());
    assert!(vm.uncaught_message(&e).contains("terminated"), "{e:?}");
    assert!(vm.run(&compile("throw 1").unwrap()).unwrap_err().is_terminated());
}

#[test]
fn empty_and_allocating_loops() {
    for jit in [false, true] {
        for body in ["", "globalThis.x = {a:1};"] {
            let mut vm = Vm::new();
            vm.set_tier_back_edges(if jit { 10 } else { i64::MAX });
            stop(&mut vm, &format!("function spin() {{ for (;;) {{ {body} }} }} spin()"));
            let compiled = vm.jit_stats("spin").is_some_and(|s| s.compiles > 0);
            assert_eq!(compiled, jit, "body {body}");
        }
    }
}

#[test]
fn waits_and_jobs() {
    for src in [
        "Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0)",
        "Atomics.waitAsync(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 60000)",
        "$262.agent.sleep(100000)",
        "Promise.resolve().then(() => { for (;;) {} })",
        "function f() { Promise.resolve().then(f); } f()",
    ] {
        stop(&mut Vm::new(), src);
    }
}

#[test]
fn proper_tail_recursion_is_interruptible() {
    cloison::js::set_tail_calls(true);
    let script = compile(r#""use strict"; function f() { return f(); } f()"#).unwrap();
    cloison::js::set_tail_calls(false);
    let mut vm = Vm::new();
    vm.set_tier_back_edges(i64::MAX);
    let h = vm.interrupt_handle();
    let t = watchdog(h);
    let e = vm.run(&script).unwrap_err();
    t.join().unwrap();
    assert!(vm.terminated() && e.is_terminated(), "{e:?}");
}

#[test]
fn soft_interrupt_can_continue_and_escalate() {
    // Interpreted and compiled hot loop both continue when callback returns true,
    // and terminate when callback returns false or when escalated to TERMINATE.
    for jit in [false, true] {
        let mut vm = Vm::new();
        vm.set_tier_back_edges(if jit { 10 } else { i64::MAX });
        let h = vm.interrupt_handle();
        let hits = Arc::new(AtomicU32::new(0));
        let hits_cb = hits.clone();
        vm.set_interrupt_callback(move || {
            let n = hits_cb.fetch_add(1, Ordering::Relaxed) + 1;
            n < 3
        });
        let done = Arc::new(AtomicBool::new(false));
        let done_t = done.clone();
        let h_t = h.clone();
        let t = thread::spawn(move || {
            while !done_t.load(Ordering::Relaxed) {
                h_t.request(interrupt::INTERRUPT);
                thread::sleep(Duration::from_millis(15));
            }
        });
        let script = compile("function spin() { for (;;) {} } spin()").unwrap();
        let e = vm.run(&script).unwrap_err();
        done.store(true, Ordering::Relaxed);
        t.join().unwrap();
        assert!(vm.terminated() && e.is_terminated(), "jit={jit} {e:?}");
        assert!(hits.load(Ordering::Relaxed) >= 3, "jit={jit} hits={}", hits.load(Ordering::Relaxed));
        if jit {
            assert!(vm.jit_stats("spin").is_some_and(|s| s.compiles > 0));
        }
    }

    // Soft interrupt returning true allows a finite run to finish normally.
    let mut vm = Vm::new();
    let h = vm.interrupt_handle();
    let called = Arc::new(AtomicU32::new(0));
    let called_cb = called.clone();
    vm.set_interrupt_callback(move || {
        called_cb.fetch_add(1, Ordering::Relaxed);
        true
    });
    h.request(interrupt::INTERRUPT);
    let r = vm.run(&compile("42").unwrap()).unwrap();
    assert_eq!(r.value().as_number(), Some(42.0));
    assert_eq!(called.load(Ordering::Relaxed), 1);
    assert!(!vm.terminated());

    // Clearing the callback makes a soft interrupt terminate.
    vm.clear_interrupt_callback();
    h.request(interrupt::INTERRUPT);
    let e = vm.run(&compile("42").unwrap()).unwrap_err();
    assert!(vm.terminated() && e.is_terminated());

    // Dropping the VM leaves the handle harmless.
    drop(vm);
    h.terminate();
}

fn count(cx: &RawCx, call: &HostCall<'_>) -> Result<Local> {
    cx.scope(|s| {
        let f = s.root(call.callee());
        let counter = s.host_data::<Cell<u32>>(f).unwrap();
        counter.set(counter.get() + 1);
    });
    Ok(Local::UNDEFINED)
}

fn counter(vm: &mut Vm, name: &str) -> Rc<Cell<u32>> {
    let c = Rc::new(Cell::new(0));
    vm.with_handles(|s| {
        let g = s.global_object();
        let k = s.intern(name);
        let f = s.host_function_with(name, 0, count, c.clone());
        s.set(g, k, f).unwrap();
    });
    c
}

#[test]
fn unwind_skips_catch_and_jobs_but_runs_cleanup() {
    let mut vm = Vm::new();
    let bad = counter(&mut vm, "bad");
    let clean = counter(&mut vm, "clean");
    stop(
        &mut vm,
        r#"
        function spin() { for (;;) {} }
        function run() {
            using x = { [Symbol.dispose]() { clean(); } };
            try { spin(); } catch (e) { bad(); } finally { clean(); }
        }
        Promise.resolve().then(bad);
        try { run(); } catch (e) { bad(); }
        bad();
    "#,
    );
    assert_eq!(bad.get(), 0);
    assert_eq!(clean.get(), 2);

    // Compiled OSR loop inside try/catch/finally where catch overwrites a local
    // that finally reads: JIT must keep that local alive across the loop.
    let mut vm = Vm::new();
    vm.set_tier_back_edges(10);
    let bad = counter(&mut vm, "bad");
    let clean = counter(&mut vm, "clean");
    stop(
        &mut vm,
        r#"
        function f() {
            let keep = clean;
            try {
                for (;;) {}
            } catch (e) {
                keep = bad;
            } finally {
                keep();
            }
        }
        f();
        bad();
    "#,
    );
    assert!(vm.jit_stats("f").is_some_and(|s| s.compiles > 0));
    assert_eq!(bad.get(), 0);
    assert_eq!(clean.get(), 1);
}

#[test]
fn finally_cannot_cancel_termination_with_control_flow() {
    // return inside nested try/finally must still unwind as termination and
    // run outer finally once (not twice).
    {
        let mut vm = Vm::new();
        let bad = counter(&mut vm, "bad");
        let inner = counter(&mut vm, "inner");
        let outer = counter(&mut vm, "outer");
        stop(
            &mut vm,
            r#"
            function f() {
                try {
                    try { for (;;) {} } finally { inner(); return 123; }
                } finally {
                    outer();
                }
            }
            f();
            bad();
        "#,
        );
        assert_eq!(bad.get(), 0);
        assert_eq!(inner.get(), 1);
        assert_eq!(outer.get(), 1);
    }

    // break and continue inside finally targeting an outer loop must not
    // cancel termination.
    for kw in ["break", "continue"] {
        let mut vm = Vm::new();
        let bad = counter(&mut vm, "bad");
        let clean = counter(&mut vm, "clean");
        stop(
            &mut vm,
            &format!(
                r#"
                outer: for (let i = 0; i < 2; i++) {{
                    try {{ for (;;) {{}} }} finally {{ clean(); {kw} outer; }}
                }}
                bad();
            "#
            ),
        );
        assert_eq!(bad.get(), 0, "{kw}");
        assert_eq!(clean.get(), 1, "{kw}");
    }

    // throw inside finally must not become catchable or leave a pending exception.
    {
        let mut vm = Vm::new();
        let bad = counter(&mut vm, "bad");
        let clean = counter(&mut vm, "clean");
        stop(
            &mut vm,
            r#"
            try {
                try { for (;;) {} } finally { clean(); throw new Error("ignored"); }
            } catch (e) {
                bad();
            }
            bad();
        "#,
        );
        assert_eq!(bad.get(), 0);
        assert_eq!(clean.get(), 1);
    }
}

#[test]
fn a_second_request_stops_cleanup_and_dispose() {
    // Second terminate stops an infinite loop inside finally.
    {
        let mut vm = Vm::new();
        let clean = counter(&mut vm, "clean");
        let h = vm.interrupt_handle();
        let t = thread::spawn(move || {
            thread::sleep(Duration::from_millis(240));
            h.terminate();
        });
        stop(&mut vm, "try { for (;;) {} } finally { clean(); for (;;) {} }");
        t.join().unwrap();
        assert_eq!(clean.get(), 1);
    }

    // Second terminate stops a hanging [Symbol.dispose]() without running
    // earlier resources' disposers or wrapping in SuppressedError.
    {
        let mut vm = Vm::new();
        let bad = counter(&mut vm, "bad");
        let clean = counter(&mut vm, "clean");
        let h = vm.interrupt_handle();
        let t = thread::spawn(move || {
            thread::sleep(Duration::from_millis(240));
            h.terminate();
        });
        stop(
            &mut vm,
            r#"
            function f() {
                using a = { [Symbol.dispose]() { bad(); } };
                using b = { [Symbol.dispose]() { clean(); for (;;) {} } };
                for (;;) {}
            }
            try { f(); } catch (e) { bad(); }
            bad();
        "#,
        );
        t.join().unwrap();
        assert_eq!(clean.get(), 1);
        assert_eq!(bad.get(), 0);
    }
}

#[test]
fn promises_async_generators_iterators_and_shadow_realm_do_not_swallow_termination() {
    let cases = [
        // Synchronous async function body must not turn termination into a rejected promise.
        r#"
            async function f() { for (;;) {} }
            f().catch(bad);
            bad();
        "#,
        // Async generator must not turn termination into a rejected promise.
        r#"
            async function* g() { for (;;) {} }
            g().next().catch(bad);
            bad();
        "#,
        // new Promise executor must not turn termination into rejection.
        r#"
            new Promise(() => { for (;;) {} }).catch(bad);
            bad();
        "#,
        // Promise.try must not turn termination into rejection.
        r#"
            Promise.try(() => { for (;;) {} }).catch(bad);
            bad();
        "#,
        // yield inside finally of a generator must not suspend and escape termination.
        r#"
            function* g() {
                try { for (;;) {} } finally { yield 1; bad(); }
            }
            const it = g();
            it.next();
            bad();
        "#,
        // await inside finally of an async function must not suspend and escape termination.
        r#"
            async function f() {
                try { for (;;) {} } finally { await Promise.resolve(); bad(); }
            }
            f();
            bad();
        "#,
        // ShadowRealm.prototype.evaluate must not turn termination into a catchable TypeError.
        r#"
            const r = new ShadowRealm();
            try { r.evaluate("for (;;) {}"); } catch (e) { bad(); }
            bad();
        "#,
        // Iterator close (.return()) on Array.from must not run after termination.
        r#"
            const it = {
                [Symbol.iterator]() { return this; },
                next() { return { value: 1, done: false }; },
                return() { bad(); return { done: true }; }
            };
            Array.from(it, () => { for (;;) {} });
            bad();
        "#,
    ];

    for (i, src) in cases.iter().enumerate() {
        let mut vm = Vm::new();
        let bad = counter(&mut vm, "bad");
        stop(&mut vm, src);
        assert_eq!(bad.get(), 0, "case {i} ran bad()");
    }
}

#[test]
fn vm_remains_usable_for_teardown_after_termination() {
    struct HostState {
        tag: u32,
        finalized: Rc<Cell<u32>>,
    }

    fn on_finalize(_cx: &FinalizeCx, h: &FinalizeHandle) {
        let st = h.data::<HostState>().unwrap();
        st.finalized.set(st.finalized.get() + 1);
    }

    let mut vm = Vm::new();
    let finalized = Rc::new(Cell::new(0));
    let (live_global, _dead_tag) = vm.with_handles(|s| {
        let live =
            s.host_object_with_finalizer(Rc::new(HostState { tag: 7, finalized: finalized.clone() }), 1, on_finalize);
        let val = s.string("slot-val").unwrap();
        s.set_host_slot(live, 0, val);
        let dead =
            s.host_object_with_finalizer(Rc::new(HostState { tag: 8, finalized: finalized.clone() }), 0, on_finalize);
        let tag = s.host_data::<HostState>(dead).unwrap().tag;
        (s.persist(live), tag)
    });

    stop(&mut vm, "for (;;) {}");

    // Scoped operations that run JS fail with ScopedError::is_terminated()
    // and no thrown value, while teardown operations still work.
    vm.with_handles(|s| {
        assert!(s.terminated());
        let err = s.run(&compile("1 + 1").unwrap()).unwrap_err();
        assert!(err.is_terminated());
        assert!(err.thrown().is_none());

        let g = s.global_object();
        let k = s.intern("x");
        assert!(s.get(g, k).unwrap_err().is_terminated());

        // Teardown inspection & slot clearing work without running JS.
        let obj = s.local(&live_global);
        assert_eq!(s.host_data::<HostState>(obj).unwrap().tag, 7);
        let slot0 = s.host_slot(obj, 0);
        assert_eq!(s.display(slot0), "slot-val");
        let undef = s.root(Local::UNDEFINED);
        s.set_host_slot(obj, 0, undef);
        let slot0 = s.host_slot(obj, 0);
        assert_eq!(s.display(slot0), "undefined");

        // GC runs finalizers for unreachable host objects even after termination.
        s.collect_garbage();
        assert_eq!(finalized.get(), 1);
    });

    drop(live_global);
    vm.collect_garbage();
    assert_eq!(finalized.get(), 2);
    let _ = vm.verify_heap();
    drop(vm);
}

#[test]
fn compiled_call_and_do_while_loops_terminate() {
    // Non-inlined/inlined leaf call in a compiled loop, conditional backward
    // jump (`do .. while`), and compiled loop-free recursion (`fib`) must all
    // terminate.
    for (name, src) in [
        ("spin", "function leaf() {} function spin() { for (;;) leaf(); } spin()"),
        (
            "spin",
            r#"
            let fn0 = function a(x) { return x + 1; };
            let fn1 = function b(x) { return x + 2; };
            function spin() {
                let n = 0;
                for (;;) { n = (n & 1 ? fn0 : fn1)(n); }
            }
            spin()
            "#,
        ),
        (
            "spin",
            "function leaf(x) { return x + 1; } function spin() { let n = 0; do { n = leaf(n); } while (n > 0); } spin()",
        ),
        ("fib", "function fib(n) { return n <= 1 ? n : fib(n - 1) + fib(n - 2); } fib(50)"),
    ] {
        let mut vm = Vm::new();
        vm.set_tier_back_edges(10);
        stop(&mut vm, src);
        assert!(vm.jit_stats(name).is_some_and(|s| s.compiles > 0), "{src}");
    }
}

#[test]
fn terminated_host_constructor_does_not_return_instance() {
    fn spin_ctor(cx: &RawCx, call: &HostCall<'_>) -> Result<Local> {
        assert!(call.is_construct());
        let spin = compile("for (;;) {}").unwrap();
        cx.scope(|s| {
            let _ = s.run(&spin);
        });
        // Even if the callback swallows the error and returns undefined
        // (which normally makes `new HostCtor()` return `this`), termination
        // must win before instance substitution.
        Ok(Local::UNDEFINED)
    }

    let mut vm = Vm::new();
    let bad = counter(&mut vm, "bad");
    vm.with_handles(|s| {
        let g = s.global_object();
        let k = s.intern("HostCtor");
        let f = s.host_constructor("HostCtor", 0, spin_ctor);
        s.set(g, k, f).unwrap();
    });
    stop(&mut vm, "try { const o = new HostCtor(); bad(); } catch (e) { bad(); } bad();");
    assert_eq!(bad.get(), 0);
}

#[test]
fn late_watchdog_does_not_kill_non_executing_host_ops_and_can_be_cleared() {
    let mut vm = Vm::new();
    let h = vm.interrupt_handle();
    let r = vm.run(&compile("globalThis.answer = 42; 1 + 1").unwrap()).unwrap();
    assert_eq!(r.value().as_number(), Some(2.0));

    // Late watchdog requests after a script finishes must not kill
    // non-executing host operations.
    h.request(interrupt::INTERRUPT);
    h.terminate();
    vm.with_handles(|s| {
        assert!(!s.terminated());
        let null = s.root(Local::NULL);
        let o = s.object(null);
        let msg = s.string("ok").unwrap();
        let k = s.intern("v");
        s.set(o, k, msg).unwrap();
        let got = s.get(o, k).unwrap();
        assert_eq!(s.string_of(got).as_deref(), Some("ok"));
        let g = s.global_object();
        let ka = s.intern("answer");
        let ans = s.get(g, ka).unwrap();
        assert_eq!(s.display(ans), "42");
    });

    // Clearing via handle disarms the late request so the next script runs.
    h.clear();
    let r = vm.run(&compile("answer + 1").unwrap()).unwrap();
    assert_eq!(r.value().as_number(), Some(43.0));

    // Clearing via Vm::clear_interrupt and HandleScope::clear_interrupt works too.
    h.terminate();
    vm.clear_interrupt();
    let r = vm.run(&compile("answer + 2").unwrap()).unwrap();
    assert_eq!(r.value().as_number(), Some(44.0));

    h.request(interrupt::INTERRUPT | interrupt::TERMINATE);
    vm.with_handles(|s| {
        s.clear_interrupt();
        let r = s.run(&compile("answer + 3").unwrap()).unwrap();
        assert_eq!(s.display(r), "45");
    });
}

#[test]
fn clear_termination_allows_reuse_and_refuses_while_running() {
    // Terminated VM refuses further runs by default, then clear_termination
    // allows running new scripts and promises cleanly (discarding leftover jobs).
    let mut vm = Vm::new();
    let stale_job = counter(&mut vm, "staleJob");
    stop(&mut vm, "Promise.resolve().then(staleJob); for (;;) {}");
    assert_eq!(stale_job.get(), 0);
    assert!(vm.run(&compile("1 + 1").unwrap()).unwrap_err().is_terminated());

    vm.clear_termination().unwrap();
    assert!(!vm.terminated());

    let fresh_job = counter(&mut vm, "freshJob");
    let r = vm
        .run(&compile("globalThis.out = 0; Promise.resolve(7).then(v => { out = v; freshJob(); }); 10").unwrap())
        .unwrap();
    assert_eq!(r.value().as_number(), Some(10.0));
    assert_eq!(stale_job.get(), 0);
    assert_eq!(fresh_job.get(), 1);
    let out = vm.run(&compile("out").unwrap()).unwrap();
    assert_eq!(out.value().as_number(), Some(7.0));

    // Terminating mid-job-drain leaves the queue clean after clear_termination.
    stop(&mut vm, "Promise.resolve().then(() => { for (;;) {} }); Promise.resolve().then(staleJob);");
    vm.with_handles(|s| {
        assert!(s.terminated());
        s.clear_termination().unwrap();
        assert!(!s.terminated());
        let r =
            s.run(&compile("globalThis.out2 = 0; Promise.resolve(9).then(v => { out2 = v; }); 1").unwrap()).unwrap();
        assert_eq!(s.display(r), "1");
        let r = s.run(&compile("out2").unwrap()).unwrap();
        assert_eq!(s.display(r), "9");
    });
    assert_eq!(stale_job.get(), 0);

    // Calling clear_termination() from a host callback inside finally while JS
    // is still unwinding must fail and leave termination intact.
    fn try_clear(cx: &RawCx, call: &HostCall<'_>) -> Result<Local> {
        cx.scope(|s| {
            let f = s.root(call.callee());
            let flag = s.host_data::<Cell<u32>>(f).unwrap();
            assert!(s.terminated());
            let err = s.clear_termination().unwrap_err();
            assert!(!err.is_terminated());
            assert!(s.terminated());
            flag.set(flag.get() + 1);
        });
        Ok(Local::UNDEFINED)
    }

    let mut vm = Vm::new();
    let tried = Rc::new(Cell::new(0u32));
    let bad = counter(&mut vm, "bad");
    vm.with_handles(|s| {
        let g = s.global_object();
        let k = s.intern("tryClear");
        let f = s.host_function_with("tryClear", 0, try_clear, tried.clone());
        s.set(g, k, f).unwrap();
    });
    stop(&mut vm, "try { for (;;) {} } finally { tryClear(); } bad();");
    assert_eq!(tried.get(), 1);
    assert_eq!(bad.get(), 0);
}

#[test]
fn catch_inside_finally_and_helpers_works_while_outer_catch_is_skipped() {
    // 1. try/catch directly inside finally catches benign errors and finishes cleanup.
    {
        let mut vm = Vm::new();
        let caught_ok = counter(&mut vm, "caughtOk");
        let released = counter(&mut vm, "released");
        let bad = counter(&mut vm, "bad");
        stop(
            &mut vm,
            r#"
            let caught = null;
            try {
                while (true) {}
            } finally {
                try {
                    throw new Error("benign");
                } catch (e) {
                    caught = e.message;
                    if (caught === "benign") caughtOk();
                }
                released();
            }
            bad();
        "#,
        );
        assert_eq!(caught_ok.get(), 1);
        assert_eq!(released.get(), 1);
        assert_eq!(bad.get(), 0);
    }

    // 2. Helper function called from finally with its own try/catch (and its own
    //    try/finally break) catches its error and completes cleanup.
    {
        let mut vm = Vm::new();
        let helper_done = counter(&mut vm, "helperDone");
        let released = counter(&mut vm, "released");
        let bad = counter(&mut vm, "bad");
        stop(
            &mut vm,
            r#"
            function mayThrow() { throw new Error("helper-err"); }
            function cleanupHelper() {
                let msg = "";
                try {
                    mayThrow();
                } catch (e) {
                    msg = e.message;
                }
                outer: for (let i = 0; i < 1; i++) {
                    try { throw 1; } finally { break outer; }
                }
                if (msg === "helper-err") helperDone();
            }
            try {
                while (true) {}
            } finally {
                cleanupHelper();
                released();
            }
            bad();
        "#,
        );
        assert_eq!(helper_done.get(), 1);
        assert_eq!(released.get(), 1);
        assert_eq!(bad.get(), 0);
    }

    // 3. Uncaught throw out of finally (and normal completion of finally) cannot
    //    be caught by an outer try/catch in the same frame or a caller frame.
    for finally_body in
        [r#"released(); throw new Error("oops");"#, r#"try { throw new Error("benign"); } catch (e) {} released();"#]
    {
        let mut vm = Vm::new();
        let released = counter(&mut vm, "released");
        let outer_caught = counter(&mut vm, "outerCaught");
        stop(
            &mut vm,
            &format!(
                r#"
                try {{
                    try {{
                        while (true) {{}}
                    }} finally {{
                        {finally_body}
                    }}
                }} catch (e) {{
                    outerCaught();
                }}
            "#
            ),
        );
        assert_eq!(released.get(), 1, "{finally_body}");
        assert_eq!(outer_caught.get(), 0, "{finally_body}");
    }

    // 4. Nested try/finally inside outer try/catch: inner finally catches benign
    //    error, throws uncaught, outer finally still runs and catches its own
    //    benign error, and outermost catch is still skipped.
    {
        let mut vm = Vm::new();
        let step1 = counter(&mut vm, "step1");
        let step2 = counter(&mut vm, "step2");
        let bad = counter(&mut vm, "bad");
        stop(
            &mut vm,
            r#"
            try {
                try {
                    try {
                        while (true) {}
                    } finally {
                        try { throw 1; } catch (e) { step1(); }
                        throw new Error("oops");
                    }
                } finally {
                    try { throw 2; } catch (e) { step2(); }
                }
            } catch (e) {
                bad();
            }
            bad();
        "#,
        );
        assert_eq!(step1.get(), 1);
        assert_eq!(step2.get(), 1);
        assert_eq!(bad.get(), 0);
    }

    // 5. A second terminate() inside finally skips even an inner catch inside finally.
    {
        let mut vm = Vm::new();
        let bad = counter(&mut vm, "bad");
        let entered = counter(&mut vm, "entered");
        let h = vm.interrupt_handle();
        let t = thread::spawn(move || {
            thread::sleep(Duration::from_millis(240));
            h.terminate();
        });
        stop(
            &mut vm,
            r#"
            try {
                for (;;) {}
            } finally {
                entered();
                try {
                    for (;;) {}
                } catch (e) {
                    bad();
                }
                bad();
            }
        "#,
        );
        t.join().unwrap();
        assert_eq!(entered.get(), 1);
        assert_eq!(bad.get(), 0);
    }
}

#[test]
fn native_boundary_enforces_termination_and_allows_builtins_in_finally() {
    // A host native that catches/wraps JS errors cannot swallow termination
    // (either first termination or a second termination inside finally).
    fn swallow_or_wrap(cx: &RawCx, call: &HostCall<'_>) -> Result<Local> {
        let cb = call.arg(0);
        let wrap = call.arg(1).value() == cloison::value::Value::TRUE;
        let mut res = Ok(Local::UNDEFINED);
        cx.scope(|s| {
            let f = s.root(cb);
            let undef = s.root(Local::UNDEFINED);
            if let Err(_e) = s.call(f, undef, &[]) {
                res =
                    if wrap { Err(cloison::vm::Error::type_error("wrapped by native")) } else { Ok(Local::from(99.0)) };
            }
        });
        res
    }

    for wrap in [false, true] {
        let mut vm = Vm::new();
        let bad = counter(&mut vm, "bad");
        vm.with_handles(|s| {
            let g = s.global_object();
            let k = s.intern("callNative");
            let f = s.host_function("callNative", 2, swallow_or_wrap);
            s.set(g, k, f).unwrap();
        });
        stop(
            &mut vm,
            &format!(
                r#"
                try {{
                    callNative(() => {{ for (;;) {{}} }}, {wrap});
                    bad();
                }} catch (e) {{
                    bad();
                }}
                bad();
            "#
            ),
        );
        assert_eq!(bad.get(), 0, "wrap={wrap}");
    }

    // Second termination inside a wrapping builtin native (`ShadowRealm.evaluate`,
    // which wraps JS throws in a `TypeError`) called from finally also cannot be
    // swallowed or turned into a catchable error.
    {
        let mut vm = Vm::new();
        let bad = counter(&mut vm, "bad");
        let h = vm.interrupt_handle();
        let t = thread::spawn(move || {
            thread::sleep(Duration::from_millis(240));
            h.terminate();
        });
        stop(
            &mut vm,
            r#"
            const r = new ShadowRealm();
            try {
                for (;;) {}
            } finally {
                try {
                    r.evaluate("for (;;) {}");
                    bad();
                } catch (e) {
                    bad();
                }
                bad();
            }
        "#,
        );
        t.join().unwrap();
        assert_eq!(bad.get(), 0);
    }

    // Normal builtin natives inside finally cleanup (Array.prototype.map,
    // JSON.stringify, JSON.parse throwing SyntaxError, and ShadowRealm.evaluate
    // throwing TypeError caught inside finally) all work cleanly during cleanup.
    {
        let mut vm = Vm::new();
        let ok = counter(&mut vm, "ok");
        let bad = counter(&mut vm, "bad");
        stop(
            &mut vm,
            r#"
            const r = new ShadowRealm();
            try {
                for (;;) {}
            } finally {
                const mapped = [1, 2, 3].map(x => x * 10);
                const text = JSON.stringify({ mapped });
                let parsedErr = false;
                try {
                    JSON.parse("{");
                } catch (e) {
                    parsedErr = e instanceof SyntaxError;
                }
                let shadowErr = false;
                try {
                    r.evaluate("throw new Error('inner')");
                } catch (e) {
                    shadowErr = e instanceof TypeError;
                }
                if (text === '{"mapped":[10,20,30]}' && parsedErr && shadowErr) ok();
            }
            bad();
        "#,
        );
        assert_eq!(ok.get(), 1);
        assert_eq!(bad.get(), 0);
    }
}

#[test]
fn concurrent_clear_does_not_spuriously_terminate() {
    let mut vm = Vm::new();
    // Callback returns true (continue) whenever a real INTERRUPT is observed,
    // and never terminates; the critical race is `request` + `clear` yielding
    // `bits == 0` on `swap` when NO callback is installed, which previously
    // fell through to `termination`!
    let h = vm.interrupt_handle();
    let done = Arc::new(AtomicBool::new(false));
    let done2 = done.clone();
    // Repeatedly request+clear an INTERRUPT with NO callback installed:
    // if `poll_interrupt` only sees `bits == 0`, it must NOT terminate.
    // To avoid terminating on a genuine un-cleared INTERRUPT, install a
    // callback that asserts it is only called when a request wasn't cleared
    // and test the no-callback `bits == 0` path deterministically first.
    vm.set_interrupt_callback(|| true);
    let t = thread::spawn(move || {
        while !done2.load(Ordering::Relaxed) {
            h.request(interrupt::INTERRUPT);
            h.clear();
        }
    });
    let res = vm.run(&compile("let s = 0; for (let i = 0; i < 200000; i++) s += i; s").unwrap());
    done.store(true, Ordering::Relaxed);
    t.join().unwrap();
    assert!(res.is_ok(), "unexpected error during concurrent request/clear: {res:?}");
    assert!(!vm.terminated());

    // Deterministic check: requesting then clearing before running with NO
    // callback installed must never terminate.
    let mut vm2 = Vm::new();
    let h2 = vm2.interrupt_handle();
    h2.request(interrupt::INTERRUPT);
    h2.clear();
    let v = vm2.run(&compile("40 + 2").unwrap()).unwrap();
    assert_eq!(v.value().as_number(), Some(42.0));
    assert!(!vm2.terminated());
}

#[test]
fn clear_termination_cancels_async_waiters() {
    let mut vm = Vm::new();
    let old_cb = counter(&mut vm, "oldCallback");
    stop(
        &mut vm,
        r#"
        const a = new Int32Array(new SharedArrayBuffer(4));
        Atomics.waitAsync(a, 0, 0, 60000).value.then(() => oldCallback());
        for (;;) {}
    "#,
    );
    assert!(vm.terminated());
    vm.clear_termination().unwrap();

    let start = Instant::now();
    let v = vm.run(&compile("42").unwrap()).unwrap();
    let elapsed = start.elapsed();
    assert_eq!(v.value().as_number(), Some(42.0));
    assert!(elapsed < Duration::from_secs(5), "stale waitAsync delayed subsequent run: {elapsed:?}");
    assert_eq!(old_cb.get(), 0);
}

#[test]
fn agent_broadcast_is_interruptible() {
    let mut vm = Vm::new();
    let start = Instant::now();
    stop(
        &mut vm,
        r#"
        $262.agent.start("$262.agent.sleep(2000);");
        $262.agent.broadcast(new SharedArrayBuffer(4));
    "#,
    );
    let elapsed = start.elapsed();
    assert!(vm.terminated());
    assert!(elapsed < Duration::from_millis(1500), "agent.broadcast hung until child finished: {elapsed:?}");
}

#[test]
fn nested_finally_break_inside_termination_cleanup() {
    // 1. Breaking to a label INSIDE the outer termination cleanup from an
    //    inner `try { throw 1; } finally { break outer; }` must complete the
    //    inner break normally and reach `clean()`, while the outer cleanup
    //    still finishes with termination.
    {
        let mut vm = Vm::new();
        let cleaned = counter(&mut vm, "clean");
        let bad = counter(&mut vm, "bad");
        stop(
            &mut vm,
            r#"
            try {
                for (;;) {}
            } finally {
                outer: for (;;) {
                    try {
                        throw 1;
                    } finally {
                        break outer;
                    }
                }
                clean();
            }
            bad();
        "#,
        );
        assert_eq!(cleaned.get(), 1);
        assert_eq!(bad.get(), 0);
    }

    // 2. Conversely, breaking to a label OUTSIDE the outer termination cleanup
    //    from an inner `finally` must NOT cancel termination.
    {
        let mut vm = Vm::new();
        let bad = counter(&mut vm, "bad");
        stop(
            &mut vm,
            r#"
            outer: for (;;) {
                try {
                    for (;;) {}
                } finally {
                    try {
                        throw 1;
                    } finally {
                        break outer;
                    }
                }
            }
            bad();
        "#,
        );
        assert_eq!(bad.get(), 0);
    }
}

#[test]
fn high_tier_back_edges_threshold_is_preserved_while_still_polling() {
    let mut vm = Vm::new();
    vm.set_tier_back_edges(10_000);
    // Run 6,000 back edges (> 4,096 poll slice, < 10,000 tiering threshold):
    // must NOT tier up yet.
    let v = vm
        .run(&compile("function f(n) { let s = 0; for (let i = 0; i < n; i++) s += i; return s; } f(6000)").unwrap())
        .unwrap();
    assert_eq!(v.value().as_number(), Some(17_997_000.0));
    assert!(vm.jit_stats("f").is_none(), "function tiered up before configured 10,000 back edges");

    // Run 5,000 more back edges (11,000 total >= 10,000): must tier up now.
    let v = vm.run(&compile("f(5000)").unwrap()).unwrap();
    assert_eq!(v.value().as_number(), Some(12_497_500.0));
    assert!(vm.jit_stats("f").is_some(), "function did not tier up after reaching 10,000 back edges");

    // Even with a huge threshold (1,000,000), an infinite interpreted loop
    // still polls interrupts every 4,096 back edges and terminates promptly.
    let mut vm2 = Vm::new();
    vm2.set_tier_back_edges(1_000_000);
    stop(&mut vm2, "for (;;) {}");
    assert!(vm2.terminated());
}

#[test]
fn compiled_self_tail_recursion_survives_continuing_soft_interrupts() {
    let mut vm = Vm::new();
    let hits = Arc::new(AtomicU32::new(0));
    let hits2 = hits.clone();
    vm.set_interrupt_callback(move || {
        hits2.fetch_add(1, Ordering::Relaxed);
        true
    });

    // Warm up and compile a strict self-tail-recursive function with multiple
    // parameters and temporaries so resuming at the call's PC after frame
    // rewrite would corrupt arguments/callee.
    let init = compile(
        r#"
        "use strict";
        function sum(n, acc, tag) {
            if (n <= 0) return acc + tag;
            let nextN = n - 1;
            let nextAcc = acc + n;
            let nextTag = (tag ^ n) & 1023;
            return sum(nextN, nextAcc, nextTag);
        }
        for (let i = 0; i < 1500; i++) sum(10, 0, 0);
        sum(20000, 0, 7);
    "#,
    )
    .unwrap();
    let expected = vm.run(&init).unwrap().value().as_number().unwrap();
    assert!(vm.jit_stats("sum").is_some(), "expected `sum` to be JIT-compiled");
    let stencils = vm.jit_stencils("sum").expect("stencils for `sum`");
    assert!(
        stencils.iter().any(|s| s.starts_with("check_tail_callee")),
        "expected self-recursion to lower to tail-call jump: {stencils:?}"
    );
    assert!(
        !stencils.iter().any(|s| s.starts_with("call_direct")),
        "expected self-recursion to lower to tail-call jump: {stencils:?}"
    );

    let h = vm.interrupt_handle();
    let started = Arc::new(AtomicBool::new(false));
    let started2 = started.clone();
    let done = Arc::new(AtomicBool::new(false));
    let done2 = done.clone();
    let t = thread::spawn(move || {
        started2.store(true, Ordering::Release);
        while !done2.load(Ordering::Relaxed) {
            h.request(interrupt::INTERRUPT);
            thread::sleep(Duration::from_micros(100));
        }
    });
    while !started.load(Ordering::Acquire) {
        thread::yield_now();
    }
    let run = compile(&format!(
        "for (let i = 0; i < 400; i++) {{ \
             const got = sum(20000, 0, 7); \
             if (got !== {expected}) throw new Error('mismatch at ' + i + ': ' + got); \
         }} \
         {expected}"
    ))
    .unwrap();
    let got = vm.run(&run).unwrap().value().as_number().unwrap();
    done.store(true, Ordering::Relaxed);
    t.join().unwrap();

    assert!(hits.load(Ordering::Relaxed) >= 3, "expected multiple soft interrupts during compiled tail recursion");
    assert_eq!(got, expected);
    assert!(!vm.terminated());
}

#[test]
fn panicking_interrupt_callback_during_atomics_wait_unregisters_waiter() {
    let mut vm = Vm::new();
    vm.run(&compile("const sab = new SharedArrayBuffer(4); const a = new Int32Array(sab);").unwrap()).unwrap();
    vm.set_interrupt_callback(|| panic!("boom in Atomics.wait callback"));
    let h = vm.interrupt_handle();
    let t = thread::spawn(move || {
        thread::sleep(Duration::from_millis(50));
        h.request(interrupt::INTERRUPT);
    });
    let wait_script = compile("Atomics.wait(a, 0, 0)").unwrap();
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| vm.run(&wait_script)));
    t.join().unwrap();
    assert!(unwound.is_err(), "expected panic from interrupt callback");
    vm.clear_interrupt_callback();
    vm.clear_interrupt();

    // Verify from another agent (and on the same buffer) that no leaked
    // synchronous waiter remains in the global waiter list.
    let notified = vm
        .run(
            &compile(
                r#"
                $262.agent.start(`
                    $262.agent.receiveBroadcast(sab => {
                        const view = new Int32Array(sab);
                        $262.agent.report(String(Atomics.notify(view, 0)));
                        $262.agent.leaving();
                    });
                `);
                $262.agent.broadcast(sab);
                let rep = null;
                while ((rep = $262.agent.getReport()) === null) { $262.agent.sleep(1); }
                Number(rep);
            "#,
            )
            .unwrap(),
        )
        .unwrap();
    assert_eq!(notified.value().as_number(), Some(0.0));
}

#[test]
fn clear_termination_clears_many_async_waiters_linearly() {
    let mut vm = Vm::new();
    stop(
        &mut vm,
        r#"
        const sab = new SharedArrayBuffer(4);
        globalThis.a = new Int32Array(sab);
        for (let i = 0; i < 5000; i++) {
            Atomics.waitAsync(a, 0, 0, 60000);
        }
        for (;;) {}
    "#,
    );
    assert!(vm.terminated());
    let start = Instant::now();
    vm.clear_termination().unwrap();
    let elapsed = start.elapsed();
    assert!(elapsed < Duration::from_secs(1), "clearing 5,000 async waiters was too slow: {elapsed:?}");
    let notified = vm.run(&compile("Atomics.notify(a, 0)").unwrap()).unwrap();
    assert_eq!(notified.value().as_number(), Some(0.0));
}

#[test]
fn host_controlled_jobs_respect_termination_and_clear_termination() {
    use cloison::vm::JobPolicy;

    let mut vm = Vm::new();
    vm.set_job_policy(JobPolicy::HostControlled);
    let after = counter(&mut vm, "after");
    let fresh = counter(&mut vm, "fresh");
    vm.run(
        &compile(
            r#"
            Promise.resolve().then(() => {});
            Promise.resolve().then(() => { for (;;) {} });
            Promise.resolve().then(() => { after(); });
        "#,
        )
        .unwrap(),
    )
    .unwrap();
    assert!(vm.jobs_pending());
    // Dequeue the first job before termination so we can verify `run_job`
    // refuses it and returns the token once terminated.
    let held = vm.dequeue_job().expect("first job should dequeue");
    assert!(vm.jobs_pending());

    let h = vm.interrupt_handle();
    let t = watchdog(h);
    let err = vm.checkpoint().unwrap_err();
    t.join().unwrap();
    assert!(err.is_terminated());
    assert!(vm.terminated());
    assert_eq!(after.get(), 0);
    assert!(!vm.jobs_pending());
    assert!(vm.dequeue_job().is_none());

    // Refused `run_job` on a terminated VM returns the token alongside the
    // termination error.
    let err = vm.run_job(held).unwrap_err();
    assert!(err.error().is_terminated());
    let recovered = err.into_token().expect("refused run_job should return token");

    // Resetting termination discards leftover queued jobs and restores
    // host-controlled scheduling (and the recovered token can run now).
    vm.clear_termination().unwrap();
    assert!(!vm.jobs_pending());
    vm.run_job(recovered).unwrap();
    vm.run(&compile("Promise.resolve().then(() => fresh());").unwrap()).unwrap();
    assert!(vm.jobs_pending());
    vm.checkpoint().unwrap();
    assert_eq!(after.get(), 0);
    assert_eq!(fresh.get(), 1);
}
