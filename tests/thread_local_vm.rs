//! A VM kept in a thread-local of the embedder's, dropped as its thread
//! ends: after the crate's own thread-locals, which its thread reached
//! later, so are destroyed first. Its shapes then wrote into slab memory
//! already freed, and they and its slot tables panicked on the destroyed
//! thread-locals, which aborts the process. (A file of its own:
//! an abort ends every test in the process.)

use cloison::vm::{Vm, display};
use std::cell::RefCell;

thread_local!(static KEPT: RefCell<Option<Vm>> = const { RefCell::new(None) });

/// Run `src` in a VM on a thread of its own, keep the VM in [`KEPT`] and
/// end the thread; `src`'s completion value.
fn run_and_keep(src: &'static str) -> String {
    std::thread::Builder::new()
        .stack_size(64 << 20)
        .spawn(move || {
            // `KEPT` reached first: its destructor runs last.
            KEPT.with(|_| {});
            let mut vm = Vm::new();
            let v = vm.run(&cloison::js::compile(src).unwrap()).unwrap();
            let r = display(v, &vm);
            KEPT.with(|k| *k.borrow_mut() = Some(vm));
            r
        })
        .unwrap()
        .join()
        .unwrap()
}

#[test]
fn a_vm_in_a_thread_local_drops_at_thread_exit() {
    // Shapes of many lineages (their slot tables, field cells), and
    // compiled code reading them.
    let src = r#"
        var a = [];
        for (var i = 0; i < 20000; i++) { var o = {}; o['k' + (i % 500)] = i; o.z = 1; a.push(o); }
        function f(o) { return o.z; }
        for (var i = 0; i < 20000; i++) f(a[i]);
        a.length"#;
    assert_eq!(run_and_keep(src), "20000");
    // Dictionary shapes (deletes), and shapes the collections condemned.
    let src = r#"
        var n = 0;
        for (var i = 0; i < 3000; i++) {
            var o = { a: 1, b: 2, c: 3 };
            o['x' + i] = i;
            delete o.a;
            delete o.b;
            n += Object.keys(o).length;
        }
        n"#;
    assert_eq!(run_and_keep(src), "6000");
    // Several threads at once, each its own thread-locals.
    let threads: Vec<_> =
        (0..4).map(|_| std::thread::spawn(|| run_and_keep("var o = {p: 1}; o.q = 2; o.p + o.q"))).collect();
    for t in threads {
        assert_eq!(t.join().unwrap(), "3");
    }
}
