//! Runs on host threads whose stack is smaller than the native stack a
//! run lets compiled calls use: a deep recursion throws a RangeError, as
//! on a large stack, rather than overflowing the thread's stack (which
//! aborts the process: each case runs in a child process).

use cloison::vm::{Vm, display};
use std::process::Command;

/// Set in a child: the case to run, `<kib> <program>`.
const CASE: &str = "CLOISON_SMALL_STACK_CASE";

/// What every program but the last ends with.
const OVERFLOW: &str = "RangeError: Maximum call stack size exceeded";

/// Recursion through a constructor, the simplest self-recursion (each
/// warmed up so that the JIT compiles it before it recurses deep), through
/// a native's callback, through `JSON.stringify`'s nesting, and through the
/// front end's over an `eval`'d program's; then a recursion that doesn't
/// overflow, past where compiled calls stop on a small thread, calling a
/// native at its deepest (natives keep some of the stack left).
const PROGRAMS: [&str; 6] = [
    "function g(n) { return n === 0 ? 0 : new F(n).v }
     function F(n) { this.v = g(n - 1) + 1 }
     for (var i = 0; i < 300; i++) g(20);
     var r; try { r = g(1e6) } catch (e) { r = String(e) } r",
    "function f(n) { return n === 0 ? 0 : f(n - 1) + 1 }
     for (var i = 0; i < 300; i++) f(20);
     var r; try { r = f(1e6) } catch (e) { r = String(e) } r",
    "function h(n) { return n === 0 ? 0 : [n - 1].map(h)[0] + 1 }
     for (var i = 0; i < 300; i++) h(20);
     var r; try { r = h(1e6) } catch (e) { r = String(e) } r",
    "var a = []; for (var i = 0; i < 1e6; i++) a = [a];
     var r; try { r = JSON.stringify(a) } catch (e) { r = String(e) } r",
    "var r; try { r = eval('('.repeat(1e5) + '1' + ')'.repeat(1e5)) }
     catch (e) { r = e instanceof SyntaxError || e instanceof RangeError
       ? 'RangeError: Maximum call stack size exceeded' : String(e) } r",
    "function r(n) { if (n == 0) { var s = 0; [1, 2, 3].forEach(function (x) { s += x }); return s }
       return r(n - 1) + 1 }
     for (var i = 0; i < 300; i++) r(20);
     var v; try { v = r(5000) } catch (e) { v = String(e) } v",
];

/// What program `i` ends with.
fn expected(i: usize) -> &'static str {
    if i == PROGRAMS.len() - 1 { "5006" } else { OVERFLOW }
}

/// In a child, the case it was asked to run: program `i` on a thread of
/// `kib` KiB of stack, its completion value printed.
fn run_case(spec: &str) {
    let (kib, i) = spec.split_once(' ').unwrap();
    let (kib, i): (usize, usize) = (kib.parse().unwrap(), i.parse().unwrap());
    let r = std::thread::Builder::new()
        .stack_size(kib << 10)
        .spawn(move || {
            let m = cloison::js::compile(PROGRAMS[i]).map_err(|e| e.to_string())?;
            let mut vm = Vm::new();
            vm.run(&m).map(|v| display(v, &vm)).map_err(|e| e.0)
        })
        .unwrap()
        .join()
        .unwrap();
    println!("result: {r:?}");
}

#[test]
fn deep_recursion_on_a_small_thread_stack_throws() {
    if let Ok(spec) = std::env::var(CASE) {
        run_case(&spec);
        return;
    }
    let mut failed = vec![];
    for env in [None, Some(("CLOISON_NO_JIT", "1")), Some(("CLOISON_TIER", "1"))] {
        for kib in [128, 192, 256, 384, 512, 768, 1024] {
            for i in 0..PROGRAMS.len() {
                let mut c = Command::new(std::env::current_exe().unwrap());
                c.args(["--exact", "deep_recursion_on_a_small_thread_stack_throws", "--nocapture", "--test-threads=1"]);
                c.env(CASE, format!("{kib} {i}"));
                if let Some((k, v)) = env {
                    c.env(k, v);
                }
                let out = c.output().unwrap();
                let stdout = String::from_utf8_lossy(&out.stdout);
                // (A debug build's frames are many times larger: there the
                // program may not compile, or its warm-up reach the limit,
                // on the smaller stacks; it must still not overflow.)
                let want = match cfg!(debug_assertions) {
                    false => format!("result: Ok(\"{}\")", expected(i)),
                    true => "result: ".to_string(),
                };
                if !out.status.success() || !stdout.contains(&want) {
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    let line = stdout.lines().find(|l| l.contains("result:")).unwrap_or("");
                    failed.push(format!("{env:?} {kib} KiB, program {i}: {} {line} {}", out.status, stderr.trim()));
                }
            }
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}
