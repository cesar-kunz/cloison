//! test262's agents (`$262.agent`): each one a thread with a VM of its
//! own, which shares memory with the main one through `SharedArrayBuffer`s
//! broadcast to it (see `shared`).
//!
//! The main agent's `start(source)` starts one running `source`; there,
//! `receiveBroadcast(callback)` names what gets a buffer the main agent
//! `broadcast`s (it waits for every agent to have taken it), and
//! `report(value)` queues a string the main agent's `getReport()` takes
//! (`null` if there is none yet), and `leaving()` ends the agent once the
//! callback has returned (and its event loop run out). Both sides have
//! `sleep(ms)` and `monotonicNow()`.
//!
//! Agents belong to the VM that starts them: its broadcasts reach those
//! only, and their reports only it; dropping it closes their mailboxes
//! (one waiting for a broadcast ends) and joins their threads, those that
//! end within [`JOIN_WAIT`]. At most [`MAX_AGENTS`] run at once per VM,
//! and a start that finds no heap free (`heap::HEAPS` in a process,
//! agents' agents among them) throws.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::brand::{Args, Fresh};
use crate::builtins::is_class;
use crate::object::{Class, Obj, object_value};
use crate::value::Value;
use crate::vm::{Error, NativeFn, Result, Vm, string_units};

fn arg(a: &[Value], i: usize) -> Value {
    a.get(i).copied().unwrap_or(Value::UNDEFINED)
}

/// A broadcast: the buffer's block (a reference to it for the agent), and
/// whether it's growable, and the number sent with it (if one was). No
/// value: a cell's is of the VM that sent it (see `Vm`'s "Threads").
struct Message {
    block: usize,
    growable: bool,
    id: Option<f64>,
}

/// An agent's mailbox: the broadcast it hasn't taken yet, and whether
/// the agent has ended (then it takes none: a broadcast skips it). And
/// what wakes the agent idling in its event loop (its async waiters'
/// signal, see `shared::idle_until`), which it sets before its script
/// runs: a message is for it to take there too, else a broadcast waiting
/// for it to take one and the agent waiting for a notify only the
/// broadcaster can make, after, would wait forever.
struct Mailbox {
    slot: Mutex<Slot>,
    cv: Condvar,
    signal: std::sync::OnceLock<Arc<Condvar>>,
}

#[derive(Default)]
struct Slot {
    message: Option<Message>,
    closed: bool,
}

impl Mailbox {
    /// Ended: no broadcast waits for it any more (one it had not taken
    /// released).
    fn close(&self) {
        {
            let mut slot = lock(&self.slot);
            slot.closed = true;
            if let Some(m) = slot.message.take() {
                crate::shared::release(m.block as *mut crate::shared::Block);
            }
            self.cv.notify_all();
        }
        self.wake();
    }

    /// The agent woken if it idles in its event loop (the slot's lock
    /// not held: the agent takes it under the waiters', idling).
    fn wake(&self) {
        if let Some(s) = self.signal.get() {
            crate::shared::wake(s);
        }
    }

    /// Whether the agent has something to do: a message, or to end.
    fn ready(&self) -> bool {
        let slot = lock(&self.slot);
        slot.message.is_some() || slot.closed
    }
}

/// When the process started (`monotonicNow`).
static EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Agents one VM runs at once, at most: `start` past them is a
/// `TypeError` (a script starting agents in a loop made a thread, with
/// a 64 MiB stack and a heap, each time).
pub const MAX_AGENTS: usize = 64;
/// How long dropping a VM waits for its agents' threads to end, in all:
/// one still running then (a script that doesn't return, a callback
/// blocked) is left to end on its own.
pub const JOIN_WAIT: Duration = Duration::from_secs(1);

/// An agent a VM started: its mailbox and its thread.
struct Started {
    mailbox: Arc<Mailbox>,
    thread: std::thread::JoinHandle<()>,
}

/// Reports' strings, as their code units (a lone surrogate kept).
type Reports = Arc<Mutex<VecDeque<Vec<u16>>>>;

/// A VM's part: the agents it started and the reports they made; if it
/// is an agent, its `receiveBroadcast` callback, whether it is leaving,
/// and where its reports go (its starter's).
#[derive(Default)]
pub(crate) struct State {
    // gc: root roots, root_slots
    callback: Option<Value>,
    leaving: bool,
    // gc: rust (agents' mailboxes and threads, each agent a VM of its own)
    started: Vec<Started>,
    // gc: none (strings, as code units)
    reports: Reports,
    // gc: none (strings, as code units)
    report_to: Option<Reports>,
}

impl Drop for State {
    fn drop(&mut self) {
        for a in &self.started {
            a.mailbox.close();
        }
        let deadline = Instant::now() + JOIN_WAIT;
        for a in std::mem::take(&mut self.started) {
            while !a.thread.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            if a.thread.is_finished() {
                let _ = a.thread.join();
            }
        }
    }
}

impl State {
    /// [`State::roots`] as slots (see `gc::Root`).
    pub(crate) fn root_slots(&mut self, f: &mut dyn FnMut(crate::gc::Root)) {
        if let Some(v) = &mut self.callback {
            f(crate::gc::Root::Value(v));
        }
    }

    pub(crate) fn roots(&self) -> impl Iterator<Item = Value> + '_ {
        self.callback.iter().copied()
    }
}

fn source_of(v: Value) -> Result<Vec<u16>> {
    match string_units(v) {
        Some(u) => Ok(u.to_vec()),
        None => Err(Error::type_error("$262.agent.start: the source is not a string")),
    }
}

/// `$262.agent.start(source)`.
fn agent_start(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let src = source_of(arg(&a, 0))?;
    // (Those that ended are joined.)
    let (ended, running): (Vec<_>, Vec<_>) =
        std::mem::take(&mut vm.agent.started).into_iter().partition(|a| a.thread.is_finished());
    vm.agent.started = running;
    for a in ended {
        let _ = a.thread.join();
    }
    if vm.agent.started.len() >= MAX_AGENTS {
        return Err(Error::type_error(format!("$262.agent.start: more than {MAX_AGENTS} agents")));
    }
    let mailbox =
        Arc::new(Mailbox { slot: Mutex::new(Slot::default()), cv: Condvar::new(), signal: Default::default() });
    let (agent, reports) = (mailbox.clone(), vm.agent.reports.clone());
    // (Agents start agents too: past the heaps a process has, the start
    // that finds none throws, here rather than in the agent's thread.)
    let Some(slice) = crate::heap::reserve() else {
        return Err(Error::type_error(format!(
            "$262.agent.start: more than {} heaps alive at once",
            crate::heap::HEAPS
        )));
    };
    // (If the thread can't be spawned, the closure is dropped and the
    // slice with it: free again.)
    let spawned = std::thread::Builder::new()
        .name("agent".into())
        .stack_size(64 << 20)
        .spawn(move || run_agent(&src, slice, &agent, reports));
    match spawned {
        Ok(thread) => vm.agent.started.push(Started { mailbox, thread }),
        Err(e) => return Err(Error::type_error(format!("$262.agent.start: {e}"))),
    }
    Ok(Value::UNDEFINED)
}

/// An agent's thread: its script, then each broadcast's callback, until
/// it leaves (or throws, or its starter is dropped). Its heap goes in
/// `slice`, which its starter reserved.
fn run_agent(src: &[u16], slice: crate::heap::Slice, mailbox: &Arc<Mailbox>, reports: Reports) {
    run_agent_vm(Vm::with_heap(crate::heap::Heap::with_slice(slice)), src, mailbox, reports);
    // (A broadcaster may be posting to it: closed, under the lock it
    // posts and waits under, it takes nothing.)
    mailbox.close();
}

/// `line` on standard error, dropped if that fails (`eprintln!` panics,
/// and `panic = "abort"` ended the process).
fn report_error(line: std::fmt::Arguments) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr(), "agent: {line}");
}

fn run_agent_vm(mut vm: Vm, src: &[u16], mailbox: &Mailbox, reports: Reports) {
    vm.agent.report_to = Some(reports);
    let _ = mailbox.signal.set(crate::shared::signal(&vm));
    let module = match crate::js::compile_source(&crate::js::lex::Source::from_units(src)) {
        Ok(m) => m,
        Err(e) => {
            report_error(format_args!("SyntaxError: {e}"));
            return;
        }
    };
    // (Its event loop is the mailbox loop below: a top-level waitAsync's
    // waiter settles there, broadcasts taken meanwhile.)
    if let Err(e) = vm.run_jobs_only(&module) {
        report_error(format_args!("uncaught {}", vm.uncaught_message(&e)));
        return;
    }
    // (Its event loop is this one: between broadcasts, its async waiters
    // settled as they are notified or time out, a broadcast taken
    // meanwhile; see `Mailbox`.)
    loop {
        let m = {
            let mut slot = lock(&mailbox.slot);
            loop {
                if let Some(m) = slot.message.take() {
                    mailbox.cv.notify_all();
                    break Some(m);
                }
                if slot.closed {
                    return;
                }
                if crate::shared::settling(&vm) {
                    break None;
                }
                slot = mailbox.cv.wait(slot).unwrap_or_else(|e| e.into_inner());
            }
        };
        let Some(m) = m else {
            crate::shared::idle_until(&mut vm, || mailbox.ready());
            if let Err(e) = vm.enter_then(false, |vm| crate::shared::poll(vm).map(|_| Value::UNDEFINED)) {
                report_error(format_args!("uncaught {}", vm.uncaught_message(&e)));
                return;
            }
            continue;
        };
        let Some(callback) = vm.agent.callback else {
            crate::shared::release(m.block as *mut crate::shared::Block);
            continue;
        };
        let r = vm.enter_then(false, |vm| {
            // (The new buffer's length is read seq-cst, after the message:
            // a catch-up for both, after the read, as by `read_length`; for
            // the message alone if no buffer was made.)
            // take: pushed to vm.handles below; the catch-up between doesn't
            // collect.
            let sab = crate::shared::new_shared(vm, m.block as *mut crate::shared::Block, m.growable).map(Fresh::take);
            crate::shared::catch_up(vm);
            let sab = sab?;
            vm.handles.push(sab);
            vm.call_b(callback, Value::UNDEFINED, &[sab, m.id.map_or(Value::UNDEFINED, Value::number)]).map(Fresh::take)
        });
        if let Err(e) = r {
            report_error(format_args!("uncaught {}", vm.uncaught_message(&e)));
            return;
        }
        if vm.agent.leaving {
            // (Its event loop run out first, its mailbox closed before:
            // a broadcast skips it rather than waiting for it to take one
            // while it waits for a notify the broadcaster may make only
            // after.)
            mailbox.close();
            if let Err(e) = vm.enter_then(true, |_| Ok(Value::UNDEFINED)) {
                report_error(format_args!("uncaught {}", vm.uncaught_message(&e)));
            }
            return;
        }
    }
}

/// `$262.agent.broadcast(sab, id)`: to every agent, once each has taken
/// it.
fn agent_broadcast(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let b = arg(&a, 0);
    if !is_class(b, Class::SharedArrayBuffer) {
        return Err(Error::type_error("$262.agent.broadcast: not a SharedArrayBuffer"));
    }
    let o = Obj::of(b);
    let block = crate::shared::block_of(o);
    let growable = crate::typed::is_resizable(o);
    let id = arg(&a, 1);
    let id = if id.is_number() { Some(id.to_number()) } else { None };
    let agents: Vec<Arc<Mailbox>> = vm.agent.started.iter().map(|a| a.mailbox.clone()).collect();
    // (An agent that ends meanwhile is closed: skipped, not waited for.)
    for m in &agents {
        let mut slot = lock(&m.slot);
        // (The one before taken first.)
        while slot.message.is_some() && !slot.closed {
            let (s, _) = m.cv.wait_timeout(slot, Duration::from_millis(10)).unwrap_or_else(|e| e.into_inner());
            if s.message.is_some() && !s.closed {
                drop(s);
                vm.poll_interrupt()?;
                slot = lock(&m.slot);
            } else {
                slot = s;
            }
        }
        if slot.closed {
            continue;
        }
        crate::shared::retain(block);
        slot.message = Some(Message { block: block as usize, growable, id });
        m.cv.notify_all();
        drop(slot);
        m.wake();
    }
    for m in &agents {
        let mut slot = lock(&m.slot);
        while slot.message.is_some() && !slot.closed {
            let (s, _) = m.cv.wait_timeout(slot, Duration::from_millis(10)).unwrap_or_else(|e| e.into_inner());
            if s.message.is_some() && !s.closed {
                drop(s);
                vm.poll_interrupt()?;
                slot = lock(&m.slot);
            } else {
                slot = s;
            }
        }
    }
    // (Each agent's taking the message, after what it had done, happens
    // before this: as a report's.)
    crate::shared::catch_up(vm);
    Ok(Value::UNDEFINED)
}

/// `$262.agent.getReport()`: the oldest report not taken, or `null`.
fn agent_get_report(vm: &mut Vm, _: Value, _: Args<'_>) -> Result<Value> {
    let r = lock(&vm.agent.reports).pop_front();
    Ok(match r {
        Some(u) => {
            crate::shared::catch_up(vm);
            vm.mu().new_string(&u).v()
        }
        None => Value::NULL,
    })
}

/// `$262.agent.receiveBroadcast(callback)`.
fn agent_receive_broadcast(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    vm.agent.callback = Some(arg(&a, 0));
    Ok(Value::UNDEFINED)
}

/// `$262.agent.report(value)`: its string queued, for the agent's
/// starter (a VM no agent's: its own).
fn agent_report(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let s = vm.to_string_b(arg(&a, 0))?;
    let s = string_units(s.peek()).unwrap_or(&[]).to_vec();
    lock(vm.agent.report_to.as_ref().unwrap_or(&vm.agent.reports)).push_back(s);
    Ok(Value::UNDEFINED)
}

fn agent_leaving(vm: &mut Vm, _: Value, _: Args<'_>) -> Result<Value> {
    vm.agent.leaving = true;
    Ok(Value::UNDEFINED)
}

/// `$262.agent.sleep(ms)`.
fn agent_sleep(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let ms = crate::typed::integer(vm, arg(&a, 0))?;
    if ms > 0.0 {
        let until = Instant::now() + Duration::from_secs_f64(ms.min(1e9) / 1000.0);
        while let Some(left) = until.checked_duration_since(Instant::now()) {
            vm.poll_interrupt()?;
            std::thread::sleep(left.min(Duration::from_millis(10)));
        }
    }
    Ok(Value::UNDEFINED)
}

/// `$262.agent.monotonicNow()`: milliseconds since the process started.
fn agent_monotonic_now(_: &mut Vm, _: Value, _: Args<'_>) -> Result<Value> {
    let t = EPOCH.get_or_init(Instant::now).elapsed();
    Ok(Value::number(t.as_millis() as f64))
}

/// `$262.agent`, on `$262` (`host`).
pub(crate) fn install(vm: &mut Vm, host: Obj) {
    EPOCH.get_or_init(Instant::now);
    let op = object_value(vm.object_prototype);
    // raw: only calls that don't collect follow (allocation, stores, the VM's fields).
    let agent = vm.mu().new_plain(op).raw_obj();
    let a_agent = vm.intern_name("agent");
    vm.add_property_with(host, a_agent, object_value(agent.v().ptr()), crate::object::DONT_ENUM);
    vm.define_natives(
        agent.v(),
        &[
            ("start", agent_start as NativeFn, 1),
            ("broadcast", agent_broadcast, 2),
            ("getReport", agent_get_report, 0),
            ("receiveBroadcast", agent_receive_broadcast, 1),
            ("report", agent_report, 1),
            ("leaving", agent_leaving, 0),
            ("sleep", agent_sleep, 1),
            ("monotonicNow", agent_monotonic_now, 0),
        ],
    );
}
