//! Experiment: what a call from JavaScript into a host function costs.
//!
//! ```text
//! host_call_bench <case> [n]
//!
//! case:
//!   js        a JavaScript function returning its argument
//!   abs       `Math.abs`, which the JIT inlines as a stencil: not a
//!             call at all, the floor of what a call could cost
//!   mapget    `m.get(1)`, a native of the crate's on the `leaf_this`
//!             whitelist called as a method: the direct call, which is
//!             the shape to aim for
//!   builtin   `Array.isArray(1)`, the same whitelist but called as a
//!             plain function: the generic dispatch
//!   isarray_m `A.isArray(1)`, the same whitelisted native as a method:
//!             the direct call with a callee that does almost nothing
//!   bare_m    the bare host function called as a method, `o.host(1)`,
//!             to tell the call's shape from the callee's kind
//!   bare      a host function that returns a constant: the trampoline
//!             and `HostCall` alone, no scope
//!   scope     one that opens a scope and returns a constant
//!   arg       one that opens a scope, roots its argument and returns it
//!   op        one that opens a scope, roots its argument and converts it
//!             (`to_number`: one host operation, which re-enters the VM)
//! ```
//!
//! Each case runs the same loop, `n` rounds (10,000,000 by default), and
//! prints the sum so nothing is optimized away. Measure with
//! `perf stat -e instructions:u`, and with `CLOISON_GC_STW=1` so the
//! concurrent marker doesn't move the counts (see AGENTS.md).
use cloison::cx::{HostCall, RawCx};
use cloison::vm::{Local, Result, Vm};

/// The trampoline and the call's values alone.
fn bare(_: &RawCx, _: &HostCall<'_>) -> Result<Local> {
    Ok(Local::from(1))
}

/// A scope opened and closed around nothing.
fn scope(cx: &RawCx, _: &HostCall<'_>) -> Result<Local> {
    cx.scope(|_| Ok(Local::from(1)))
}

/// The argument rooted in a scope, and given back.
fn arg(cx: &RawCx, call: &HostCall<'_>) -> Result<Local> {
    cx.scope(|s| {
        let v = s.root(call.arg(0));
        Ok(s.unrooted(v))
    })
}

/// One operation of the host's on the argument.
fn op(cx: &RawCx, call: &HostCall<'_>) -> Result<Local> {
    cx.scope(|s| {
        let v = s.root(call.arg(0));
        let n = s.to_number(v).map_err(|e| s.owned_error(e))?;
        Ok(Local::from(n))
    })
}

fn main() {
    let mut args = std::env::args().skip(1);
    let case = args.next().unwrap_or_else(|| "bare".into());
    let n: u64 = args.next().map_or(10_000_000, |s| s.parse().expect("a round count"));
    let f: Option<cloison::cx::HostFn> = match case.as_str() {
        "js" | "builtin" | "abs" | "mapget" | "isarray_m" => None,
        "bare" | "bare_m" => Some(bare),
        "scope" => Some(scope),
        "arg" => Some(arg),
        "op" => Some(op),
        other => panic!("unknown case {other}"),
    };
    // (A prelude, and the call as it is written: the callee is named at
    // the call, as a host's would be.)
    let (prelude, call) = match case.as_str() {
        "js" => ("function jsf(x) { return x; }", "jsf(1)"),
        "abs" => ("", "Math.abs(1)"),
        "mapget" => ("var m = new Map(); m.set(1, 7);", "m.get(1)"),
        "builtin" => ("", "Array.isArray(1)"),
        // (The same native as a method, which is the shape the direct
        // call is emitted for: trivial work, so what is left is the
        // call.)
        "isarray_m" => ("var A = Array;", "A.isArray(1)"),
        "bare_m" => ("var o = { host: host };", "o.host(1)"),
        _ => ("", "host(1)"),
    };
    // (The callee is named at the call, as a host's would be: the site
    // sees one callee, which is what a direct call needs. The sum keeps
    // the result alive; `builtin` gives a boolean, which adds as 0, so
    // every case does the same arithmetic.)
    let src = format!(
        "{prelude}
         (function (n) {{ var s = 0; for (var i = 0; i < n; i++) {{ s += {call} | 0; }} return s; }})({n})"
    );
    let module = cloison::js::compile(&src).expect("the loop compiles");
    let mut vm = Vm::new();
    let sum = vm.with_handles(|s| {
        if let Some(f) = f {
            let h = s.host_function("host", 1, f);
            let g = s.global_object();
            let name = s.intern("host");
            s.set(g, name, h).expect("the global is set");
        }
        let r = s.run(&module).expect("the loop runs");
        s.to_number(r).expect("a number")
    });
    println!("{case}: {n} calls, sum {sum}");
}
