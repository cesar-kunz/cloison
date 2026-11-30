//! The recursion analysis' fixtures (tools/gc-hazards/src/recursion.rs):
//! scripts/gc-hazards.sh analyzes this file as a crate of its own and
//! checks the cycles found against recursion.expected, then again with
//! `--cfg plant`, which adds edges to two components (`ring_a`'s and
//! `spawn`'s): their keys must change.
#![allow(dead_code, incomplete_features, clippy::all)]
#![feature(explicit_tail_calls)]

/// Stand-ins for the engine's checks, by path (`CHECKS`, `PROBES`).
pub mod stack {
    pub fn low() -> bool {
        std::hint::black_box(false)
    }
}

pub mod interp {
    pub fn check_native_stack() -> Result<(), ()> {
        if crate::stack::low() { Err(()) } else { Ok(()) }
    }
}

// Checked: no cycle found.

/// A probe tested, returning when low.
pub fn tested(n: u32) -> Result<(), ()> {
    if stack::low() {
        return Err(());
    }
    if n > 0 {
        tested(n - 1)?;
    }
    Ok(())
}

/// Negated, recursing when not low.
pub fn tested_negated(n: u32) {
    if !stack::low() {
        tested_negated(n);
    }
}

/// After another condition.
pub fn tested_or(a: bool, n: u32) -> Result<(), ()> {
    if a || stack::low() {
        return Err(());
    }
    tested_or(a, n)
}

/// Its result in a local first.
pub fn tested_later(n: u32) -> Result<(), ()> {
    let low = stack::low();
    if low {
        return Err(());
    }
    tested_later(n)
}

/// Its result copied on both paths of a join the probe dominates.
pub fn tested_joined(b: bool, n: u32) {
    let low = stack::low();
    let x = if b {
        std::hint::black_box(n);
        low
    } else {
        let y = low;
        !!y
    };
    if !x {
        tested_joined(b, n);
    }
}

/// A check that returns an error.
pub fn checked(n: u32) -> Result<(), ()> {
    interp::check_native_stack()?;
    checked(n)
}

/// Its result matched, recursing where it was `Ok`.
pub fn checked_matched(n: u32) {
    match interp::check_native_stack() {
        Ok(()) => checked_matched(n + 1),
        Err(()) => {}
    }
}

/// Its result in a local first.
pub fn checked_later(n: u32) -> Result<(), ()> {
    let r = interp::check_native_stack();
    std::hint::black_box(n);
    r?;
    checked_later(n + 1)
}

// Unchecked: each a cycle found.

/// A probe's result ignored.
pub fn ignored(n: u32) {
    let _ = stack::low();
    ignored(n);
}

/// Recursing when low.
pub fn reversed(n: u32) {
    if stack::low() {
        reversed(n);
    }
}

/// Both branches merging before the call.
pub fn merged(n: u32) {
    if stack::low() {
        std::hint::black_box(n);
    }
    merged(n);
}

/// Recursing when low, negated.
pub fn reversed_negated(n: u32) {
    if !stack::low() {
        return;
    }
    reversed_negated(n);
}

/// A bounded ring, reviewed: `--cfg plant` adds a self-call to `b`, a
/// cycle its review didn't see, in a component of the same functions.
pub fn ring_a(n: u32) {
    if n > 0 {
        ring_b(n - 1);
    }
}

pub fn ring_b(n: u32) {
    ring_c(n);
    #[cfg(plant)]
    ring_b(n);
}

pub fn ring_c(n: u32) {
    ring_a(n);
}

/// Two closures of one function, both calling it, the second through a
/// pointer either may be, bounded, reviewed: `--cfg plant` makes the
/// first call the pointer too, cycles its review didn't see among the
/// same functions.
fn noop(_: u32) {}

static mut HOOK: fn(u32) = noop;

pub fn spawn(n: u32) {
    let a: fn(u32) = |x| {
        if x > 0 {
            spawn(x - 1);
        }
        #[cfg(plant)]
        unsafe {
            HOOK(x)
        }
    };
    let b: fn(u32) = |x| {
        if x > 0 {
            spawn(x - 1);
        }
        unsafe { HOOK(x) }
    };
    unsafe { HOOK = a };
    std::hint::black_box((a, b, n));
}

/// A path that doesn't probe joining the one that does before the test:
/// recursing unchecked when `b`.
pub fn bypass(b: bool, n: u32) {
    let x = if b { std::hint::black_box(false) } else { stack::low() };
    if !x {
        bypass(b, n + 1);
    }
}

/// Copied after the join.
pub fn bypass_copied(b: bool, n: u32) {
    let x = if b { std::hint::black_box(false) } else { stack::low() };
    let y = x;
    let z = y;
    if !z {
        bypass_copied(b, n + 1);
    }
}

/// Negated.
pub fn bypass_negated(b: bool, n: u32) {
    let ok = if b { std::hint::black_box(true) } else { !stack::low() };
    if ok {
        bypass_negated(b, n + 1);
    }
}

/// Assigned again on one path after the probe.
pub fn bypass_overwritten(b: bool, n: u32) {
    let mut x = stack::low();
    if b {
        x = std::hint::black_box(false);
    }
    if !x {
        bypass_overwritten(b, n + 1);
    }
}

// What the first analysis didn't see.

/// A check's error ignored: it checks nothing.
pub fn result_ignored(n: u32) {
    let _ = interp::check_native_stack();
    result_ignored(n + 1);
}

/// Recursing on a check's error (through a reference: not followed).
pub fn result_err(n: u32) {
    if interp::check_native_stack().is_err() {
        result_err(n + 1)
    }
}

/// A function passed to a generic function of std's, which calls it.
pub struct Node {
    pub kids: Vec<Node>,
}

pub fn depth(v: &Node) -> usize {
    v.kids.iter().map(depth).max().unwrap_or(0) + 1
}

pub fn then_a(n: Option<u32>) -> Option<u32> {
    n.and_then(then_b)
}

pub fn then_b(n: u32) -> Option<u32> {
    then_a(Some(n))
}

/// To one of the crate's.
#[inline(never)]
pub fn each<F: Fn(u32)>(f: F, n: u32) {
    f(n)
}

pub fn generic(n: u32) {
    each(generic, n)
}

/// A pointer made in a static (each pointer case of a type of its own,
/// so they make components of their own).
pub static TABLE: [fn(u8); 1] = [static_b];

pub fn static_a(n: u8) {
    (TABLE[0])(n)
}

pub fn static_b(n: u8) {
    static_a(n)
}

/// In a promoted constant, as `define_natives(o, &[(…, f as NativeFn,
/// …)])` makes natives' pointers.
pub fn promoted_a(n: u16) {
    let t: &'static [fn(u16)] = &[promoted_b];
    (t[0])(n)
}

pub fn promoted_b(n: u16) {
    promoted_a(n)
}

/// A safe function's pointer cast to an `unsafe fn`.
pub fn unsafe_a(n: u64) {
    let p: fn(u64) = unsafe_b;
    let q: unsafe fn(u64) = p;
    unsafe { q(n) }
}

pub fn unsafe_b(n: u64) {
    unsafe_a(n)
}

/// Tail calls only, through a table as the interpreter's handlers
/// dispatch: the frame reused, no growth, no cycle found.
pub static HANDLERS: [fn(u128); 2] = [tail_a, tail_b];

pub fn tail_a(n: u128) {
    become (HANDLERS[1])(n)
}

pub fn tail_b(n: u128) {
    become tail_a(n)
}

/// A call keeping its frame among them: a cycle found.
pub static MIXED: [fn(i32); 2] = [mixed_a, mixed_b];

pub fn mixed_a(n: i32) {
    become (MIXED[1])(n)
}

pub fn mixed_b(n: i32) {
    mixed_a(n);
}

/// A closure passed to a thread's spawning runs on a stack of its own:
/// no cycle found.
pub fn thread(n: u32) {
    let _ = std::thread::spawn(move || thread(n + 1)).join();
}
