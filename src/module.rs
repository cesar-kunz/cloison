//! ECMAScript modules (ECMA-262 §16.2): a module graph loaded from files,
//! linked, and evaluated (top-level `await` too); namespace objects;
//! `import()` and `import.meta`; JSON, text and bytes modules (`with {
//! type: "json" }`, `"text"`, `"bytes"`).
//!
//! A module compiles to a script whose value is the module's function
//! (see `parse::Parser::module_body`): a generator whose call (linking)
//! fills the module's scope object, made here, with its bindings (its
//! functions made, its other variables uninitialized) and stops, and
//! whose resumption (evaluation) runs the module's body; an async
//! module's runs as an async function's coroutine. An import reads the
//! exporter's scope object, which the importing module's function gets
//! as a parameter (see `ast::Import`), so imports are live, and see their
//! exporter's uninitialized variables as such.
//!
//! The records live in `Vm::modules` ([`Modules`]), by path (and type: a
//! JSON module's file is another module than its JavaScript one), each
//! loaded once. Linking and evaluation follow the spec's algorithms
//! (§16.2.1.5), a module's index its identity.
//!
//! A namespace object is a proxy (see `proxy`) of a frozen-shaped target
//! (each export a non-configurable property, `Symbol.toStringTag`) whose
//! handler's traps (natives reading the module's index in a hidden slot:
//! see `promise::native_closure`) read the bindings live, as §10.4.6's
//! internal methods do.
//!
//! `import defer * as ns` (and `import.defer()`) links a module without
//! evaluating it (only its asynchronous dependencies are, beforehand); its
//! deferred namespace's traps evaluate it the first time a key that isn't
//! a symbol (or `"then"`) is used. `import source x` (and
//! `import.source()`) binds a module's source object: a JavaScript module
//! has none (a SyntaxError); the specifier `<module source>` is a module
//! of the host's that has one, an `%AbstractModuleSource%` (test262's).

use crate::brand::{Args, Fresh, Handle, Scope};
use crate::js::ast::{IMPORT_PARAMS, ImportName, ModuleInfo, Phase};
use crate::object::{Obj, Object, object_value};
use crate::promise::{native_closure, slot};
use crate::props::{Desc, same_value};
use crate::raw::ObjectPtr;
use crate::value::Value;
use crate::vm::{Error, Key, NativeFn, Result, Vm, is_string, string_units};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Status {
    /// Loaded, not linked (or its linking failed).
    New,
    Linking,
    Linked,
    Evaluating,
    EvaluatingAsync,
    Evaluated,
}

/// What a module is, by its request's `type`.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Kind {
    Js,
    Json,
    /// Its file as a string (UTF-8).
    Text,
    /// Its file's bytes, a `Uint8Array` on an immutable `ArrayBuffer`.
    Bytes,
    /// The host's module with a source object (`<module source>`): no
    /// exports.
    HostSource,
}

/// The specifier of [`Kind::HostSource`]'s module.
const HOST_SOURCE: &str = "<module source>";

/// A module record (a Cyclic Module Record's fields).
pub(crate) struct Record {
    /// Its file, canonical.
    path: String,
    /// What it is: a JSON, text or bytes one's only export, `default`, is
    /// its value.
    kind: Kind,
    source: String,
    info: ModuleInfo,
    /// Each request's module (see `ModuleInfo::requests`).
    requested: Vec<usize>,
    status: Status,
    /// Its scope object: its variables, which its importers read.
    env: Value,
    namespace: Value,
    /// Its deferred namespace (`import defer`'s), once made.
    deferred: Value,
    /// Its source object (a [`Kind::HostSource`] one's).
    source_object: Value,
    /// Its function's generator (see the module docs), once linked.
    generator: Value,
    /// What its evaluation threw.
    error: Option<Value>,
    dfs_index: usize,
    dfs_ancestor: usize,
    cycle_root: usize,
    /// [[AsyncEvaluation]]: when it was marked so (its order), while it is.
    async_order: Option<u64>,
    /// Ever marked [[AsyncEvaluation]] (an evaluated module stays async).
    was_async: bool,
    pending_deps: usize,
    async_parents: Vec<usize>,
    /// [[TopLevelCapability]]: a promise and its resolving functions.
    capability: Option<(Value, Value, Value)>,
    /// `import.meta`, once read.
    meta: Value,
    /// Its namespace's names, sorted, each with its binding.
    exports: Vec<(Vec<u16>, Resolution)>,
}

impl Record {
    fn values(&self) -> impl Iterator<Item = Value> + '_ {
        let cap = self.capability.iter().flat_map(|&(p, f, r)| [p, f, r]);
        [self.env, self.namespace, self.deferred, self.source_object, self.generator, self.meta]
            .into_iter()
            .chain(self.error)
            .chain(cap)
    }

    /// Its request `i`'s phase.
    fn phase(&self, i: usize) -> Phase {
        self.info.requests[i].2
    }
}

/// The VM's modules.
#[derive(Default)]
pub(crate) struct Modules {
    // gc: root roots, root_slots
    records: Vec<Record>,
    /// Each module's index, by its path and whether it is JSON.
    // gc: none (indices into `records`)
    by_path: std::collections::HashMap<(String, Kind), usize>,
    /// The natives the closures here are made of (see [`Template`]).
    // gc: root roots, root_slots
    templates: Vec<*mut Object>,
    /// The next [[AsyncEvaluation]] order.
    // gc: none (a counter)
    async_order: u64,
    /// The script's file (a script's `import()`s resolve from it).
    pub(crate) script_path: Option<String>,
    /// Who resolves and reads modules, if not the filesystem
    /// (`Vm::set_module_loader`).
    // gc: none (the host's own, holding no cell)
    pub(crate) loader: Option<std::rc::Rc<dyn crate::vm::ModuleLoader>>,
    /// `%AbstractModuleSource%` and its prototype (see [`install`]).
    // gc: realm; root roots, root_slots
    pub(crate) abstract_source: Vec<Value>,
    /// A walk of re-exports stopped near the stack's end (see
    /// [`resolve_export`]): its caller throws a RangeError.
    too_deep: std::cell::Cell<bool>,
}

/// The RangeError of a walk of re-exports stopped (`Modules::too_deep`).
fn re_exports_ok(vm: &Vm) -> Result<()> {
    if vm.modules.too_deep.replace(false) {
        return Err(Error::range_error("Maximum call stack size exceeded"));
    }
    Ok(())
}

impl Modules {
    /// The values the records hold (GC roots).
    /// [`Modules::roots`] as slots (see `gc::Root`).
    pub(crate) fn root_slots(&mut self, f: &mut dyn FnMut(crate::gc::Root)) {
        use crate::gc::Root;
        for r in &mut self.records {
            for v in
                [&mut r.env, &mut r.namespace, &mut r.deferred, &mut r.source_object, &mut r.generator, &mut r.meta]
            {
                f(Root::Value(v));
            }
            if let Some(e) = &mut r.error {
                f(Root::Value(e));
            }
            for (p, g, h) in r.capability.iter_mut() {
                for v in [p, g, h] {
                    f(Root::Value(v));
                }
            }
        }
        for t in &mut self.templates {
            f(Root::Object(t));
        }
        for v in &mut self.abstract_source {
            f(Root::Value(v));
        }
    }

    pub(crate) fn roots(&self) -> Vec<Value> {
        let mut v: Vec<Value> = self.records.iter().flat_map(|r| r.values()).filter(|v| v.is_cell()).collect();
        v.extend(self.templates.iter().map(|&t| object_value(t)));
        v.extend_from_slice(&self.abstract_source);
        v
    }
}

/// The natives of closures here, indices into `Modules::templates`.
#[derive(Clone, Copy)]
enum Template {
    Get,
    Set,
    Has,
    Delete,
    Define,
    GetOwn,
    OwnKeys,
    /// An async module's evaluation's reactions (slot: the module).
    Fulfilled,
    Rejected,
    /// `import()`'s job (slots: the specifier, its type, the referrer,
    /// resolve, reject) and its namespace's (slots: the module, resolve).
    ImportJob,
    ImportDone,
    /// `import.defer()`'s module's asynchronous dependencies evaluated
    /// (slots: the module, resolve).
    DeferDone,
}

fn template(vm: &mut Vm, t: Template) -> Obj {
    if vm.modules.templates.is_empty() {
        let any = crate::jit::Ty::Any;
        let fs: [(NativeFn, u32); 12] = [
            (ns_get, 3),
            (ns_set, 4),
            (ns_has, 2),
            (ns_delete, 2),
            (ns_define, 3),
            (ns_get_own, 2),
            (ns_own_keys, 1),
            (async_fulfilled, 1),
            (async_rejected, 1),
            (import_job, 0),
            (import_done, 0),
            (defer_done, 0),
        ];
        let names = [
            "get",
            "set",
            "has",
            "deleteProperty",
            "defineProperty",
            "getOwnPropertyDescriptor",
            "ownKeys",
            "",
            "",
            "",
            "",
            "",
        ];
        for ((f, n), name) in fs.into_iter().zip(names) {
            let o = vm.native_function(name, f, n, any, false);
            // (Every realm's: they run in their caller's.)
            unsafe { (*o.code().cast_mut()).realm = crate::realm::NONE };
            vm.modules.templates.push(o.ptr());
        }
    }
    unsafe { Obj::from_ptr(vm.modules.templates[t as usize]) }
}

fn closure(vm: &mut Vm, t: Template, data: &[Value]) -> Value {
    let t = template(vm, t);
    native_closure(vm, t, data)
}

fn rec(vm: &Vm, m: usize) -> &Record {
    &vm.modules.records[m]
}

fn rec_mut(vm: &mut Vm, m: usize) -> &mut Record {
    &mut vm.modules.records[m]
}

fn string(vm: &mut Vm, s: &str) -> Value {
    let u: Vec<u16> = s.encode_utf16().collect();
    vm.mu().new_string(&u).v()
}

/// A SyntaxError (an early one, of a module's text or its links).
fn syntax(msg: impl std::fmt::Display) -> Error {
    Error::new_syntax(msg)
}

// ---- Loading ----

/// `specifier` from `referrer`'s file: a path, relative to its directory
/// (bare ones too: there are no packages), made canonical.
fn resolve_path(referrer: &str, specifier: &str) -> String {
    if specifier == HOST_SOURCE {
        return HOST_SOURCE.into();
    }
    let base = std::path::Path::new(referrer).parent().unwrap_or(std::path::Path::new("."));
    let p = base.join(specifier);
    match std::fs::canonicalize(&p) {
        Ok(c) => c.to_string_lossy().into_owned(),
        Err(_) => p.to_string_lossy().into_owned(),
    }
}

/// Where `specifier` points, as written in `referrer`: the host's
/// loader decides if it installed one (`Vm::set_module_loader`), and
/// otherwise it is a path from the referrer's directory. A host that
/// refuses one refuses the import, which is how it keeps `import()`
/// inside a tree of its own.
fn resolve_module(vm: &Vm, referrer: &str, specifier: &str) -> Result<String> {
    // (`HOST_SOURCE` is handled by `resolve_path`, the default loader's
    // half: a host that installed one owns the whole key namespace, so
    // the engine reserves no specifier inside it.)
    match vm.modules.loader.clone() {
        Some(l) => l
            .resolve(referrer, specifier)
            .map_err(|m| Error::type_error(format!("Cannot resolve module '{specifier}' from '{referrer}': {m}"))),
        None => Ok(resolve_path(referrer, specifier)),
    }
}

/// What is at `key`: the host's loader reads it if it installed one,
/// and otherwise it is the file there.
fn read_module(vm: &Vm, key: &str) -> Result<Vec<u8>> {
    match vm.modules.loader.clone() {
        Some(l) => l.load(key).map_err(|m| Error::type_error(format!("Cannot load module '{key}': {m}"))),
        None => read_file(key).map_err(|e| Error::type_error(format!("Cannot load module '{key}': {e}"))),
    }
}

/// The bytes of the regular file at `path`, at most a string's length
/// of them: a device or a pipe is refused (`/dev/zero` read until memory
/// ran out, a FIFO blocked), and a file growing as it is read is cut off.
/// It is checked before it is opened, as opening one can do something
/// (release a FIFO's writer waiting for a reader, take a terminal as the
/// process's own), and again once open, where nothing can replace it.
fn read_file(path: &str) -> std::io::Result<Vec<u8>> {
    use std::io::{Error, ErrorKind, Read};
    use std::os::unix::fs::OpenOptionsExt;
    let not_regular = || Error::new(ErrorKind::InvalidInput, "not a regular file");
    if !std::fs::metadata(path)?.is_file() {
        return Err(not_regular());
    }
    // (Replaced by a FIFO meanwhile, it doesn't block the open.)
    let f = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY).open(path)?;
    if !f.metadata()?.is_file() {
        return Err(not_regular());
    }
    let max = crate::vm::MAX_STRING_LEN as u64;
    let mut bytes = Vec::new();
    f.take(max + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err(Error::new(ErrorKind::FileTooLarge, "file too large"));
    }
    Ok(bytes)
}

/// A RangeError if the thread's stack is nearly out: a module graph's
/// walks recurse as deep as its imports go. (The thread's own end, not
/// the run's budget for compiled calls, `Vm::native_limit`: a graph a few
/// thousand deep must load, as the front end parses a deep program.)
fn check_stack() -> Result<()> {
    if crate::stack::low() {
        return Err(Error::range_error("Maximum call stack size exceeded"));
    }
    Ok(())
}

/// The module at `path` (of kind `kind`), loaded with the modules it
/// requests (their graph), each once: its index. A file that can't be
/// read is an error; a syntax error in one, a SyntaxError.
fn load(vm: &mut Vm, path: &str, kind: Kind) -> Result<usize> {
    // (A graph as deep as the native stack allows: past it, a RangeError.
    // So for linking and evaluating, which recurse as deep.)
    check_stack()?;
    // (Only the default loader's: a host's key is its own, and one that
    // happens to read `<module source>` names a module of the host's,
    // not the engine's synthetic one.)
    let kind = if path == HOST_SOURCE && vm.modules.loader.is_none() { Kind::HostSource } else { kind };
    if let Some(&m) = vm.modules.by_path.get(&(path.to_string(), kind)) {
        return Ok(m);
    }
    let bytes = if kind == Kind::HostSource { Vec::new() } else { read_module(vm, path)? };
    let m = vm.modules.records.len();
    let mut info = ModuleInfo::default();
    let sc_env = Scope::new(vm);
    let env = vm.mu().new_plain(Value::NULL).root(&sc_env);
    let source = if kind == Kind::Bytes { String::new() } else { String::from_utf8_lossy(&bytes).into_owned() };
    let mut source_object = Value::UNDEFINED;
    if kind == Kind::Js {
        info = crate::js::module_info(&source, m as i32).map_err(|e| syntax(format!("{path}:{e}")))?;
    } else if kind == Kind::HostSource {
        source_object = {
            let arg = vm.modules.abstract_source[1];
            vm.mu().new_plain(arg).v()
        };
    } else {
        let v = match kind {
            Kind::Json => {
                let u: Vec<u16> = source.encode_utf16().collect();
                // take: stored in the environment at once.
                crate::json::parse_json(vm, &u)?.take()
            }
            Kind::Text => {
                let u: Vec<u16> = source.encode_utf16().collect();
                vm.mu().new_string(&u).v()
            }
            // take: stored in the environment at once.
            _ => crate::typed::immutable_bytes(vm, &bytes)?.take(),
        };
        let a = vm.intern_name("default");
        vm.set(env.v(), a, v)?;
        info.local_exports.push(("default".into(), "default".into()));
    }
    vm.modules.records.push(Record {
        path: path.to_string(),
        kind,
        source,
        info,
        requested: Vec::new(),
        status: if kind == Kind::Js { Status::New } else { Status::Linked },
        env: env.v(),
        namespace: Value::UNDEFINED,
        deferred: Value::UNDEFINED,
        source_object,
        generator: Value::UNDEFINED,
        error: None,
        dfs_index: 0,
        dfs_ancestor: 0,
        cycle_root: m,
        async_order: None,
        was_async: false,
        pending_deps: 0,
        async_parents: Vec::new(),
        capability: None,
        meta: Value::UNDEFINED,
        exports: Vec::new(),
    });
    vm.modules.by_path.insert((path.to_string(), kind), m);
    let requests = rec(vm, m).info.requests.clone();
    let r = (|| {
        for (specifier, ty, _) in &requests {
            let k = request_type(ty.as_deref())?;
            let p = resolve_module(vm, path, specifier)?;
            let dep = load(vm, &p, k)?;
            rec_mut(vm, m).requested.push(dep);
        }
        Ok(())
    })();
    if let Err(e) = r {
        // Not kept (loading it again fails again, or not), nor any module
        // loaded since, as part of its graph: one may request it, through
        // a cycle, and its requests stopped at the failure. (One loaded
        // before, complete then, requests only modules loaded before.)
        vm.modules.by_path.retain(|_, &mut k| k < m);
        return Err(e);
    }
    Ok(m)
}

/// The kind of module a request's `type` attribute asks for (none: a
/// JavaScript one); another is unsupported, a TypeError.
fn request_type(ty: Option<&str>) -> Result<Kind> {
    match ty {
        None => Ok(Kind::Js),
        Some("json") => Ok(Kind::Json),
        Some("text") => Ok(Kind::Text),
        Some("bytes") => Ok(Kind::Bytes),
        Some(t) => Err(Error::type_error(format!("Unsupported module type \"{t}\""))),
    }
}

// ---- Exports ----

/// What an export resolves to (ResolveExport's result).
#[derive(Clone, PartialEq)]
enum Resolution {
    /// A module's variable.
    Binding(usize, String),
    /// A module's namespace (`export * as ns from "m"`), deferred or not.
    Namespace(usize, bool),
    /// A module's source object.
    Source(usize),
    Ambiguous,
}

/// ResolveExport (§16.2.1.6.3): what module `m`'s export `name` is, if
/// anything (`None`: nothing, or a cycle of re-exports).
fn resolve_export(vm: &Vm, m: usize, name: &str, set: &mut Vec<(usize, String)>) -> Option<Resolution> {
    // (Re-exports as deep as the stack allows: see `re_exports_ok`.)
    if crate::stack::low() {
        vm.modules.too_deep.set(true);
        return None;
    }
    if set.iter().any(|(k, n)| *k == m && n == name) {
        return None;
    }
    set.push((m, name.to_string()));
    let r = rec(vm, m);
    if let Some((_, local)) = r.info.local_exports.iter().find(|(e, _)| e == name) {
        return Some(Resolution::Binding(m, local.clone()));
    }
    if let Some((_, req, imported)) = r.info.indirect_exports.iter().find(|(e, ..)| e == name) {
        let dep = r.requested[*req];
        return match imported {
            ImportName::Namespace => Some(Resolution::Namespace(dep, r.phase(*req) == Phase::Defer)),
            ImportName::Source => Some(Resolution::Source(dep)),
            ImportName::Name(n) => resolve_export(vm, dep, n, set),
        };
    }
    if name == "default" {
        return None;
    }
    let mut star: Option<Resolution> = None;
    for &req in &r.info.star_exports {
        let dep = r.requested[req];
        match resolve_export(vm, dep, name, set) {
            Some(Resolution::Ambiguous) => return Some(Resolution::Ambiguous),
            Some(res) => match &star {
                None => star = Some(res),
                Some(s) if *s != res => return Some(Resolution::Ambiguous),
                Some(_) => {}
            },
            None => {}
        }
    }
    star
}

/// GetExportedNames (§16.2.1.6.2).
fn exported_names(vm: &Vm, m: usize, set: &mut Vec<usize>) -> Vec<String> {
    if crate::stack::low() {
        vm.modules.too_deep.set(true);
        return Vec::new();
    }
    if set.contains(&m) {
        return Vec::new();
    }
    set.push(m);
    let r = rec(vm, m);
    let mut names: Vec<String> = r.info.local_exports.iter().map(|(e, _)| e.clone()).collect();
    names.extend(r.info.indirect_exports.iter().map(|(e, ..)| e.clone()));
    for &req in &r.info.star_exports {
        let dep = r.requested[req];
        for n in exported_names(vm, dep, set) {
            if n != "default" && !names.contains(&n) {
                names.push(n);
            }
        }
    }
    names
}

/// GetModuleNamespace (§16.2.1.10): module `m`'s namespace object, made
/// once (see the module docs).
#[inline(always)]
pub(crate) fn namespace(vm: &mut Vm, m: usize) -> Result<Fresh<'_>> {
    namespace_raw(vm, m).map(Fresh::new)
}

fn namespace_raw(vm: &mut Vm, m: usize) -> Result<Value> {
    if !rec(vm, m).namespace.is_undefined() {
        return Ok(rec(vm, m).namespace);
    }
    namespace_of(vm, m, false).map(Fresh::take)
}

/// Module `m`'s deferred namespace (`import defer`'s), made once.
#[inline(always)]
fn deferred_namespace(vm: &mut Vm, m: usize) -> Result<Fresh<'_>> {
    namespace_of(vm, m, true)
}

/// Module `m`'s namespace, or its deferred one: a proxy whose traps have
/// the module and whether it's deferred in their slots.
#[inline(always)]
fn namespace_of(vm: &mut Vm, m: usize, deferred: bool) -> Result<Fresh<'_>> {
    namespace_of_raw(vm, m, deferred).map(Fresh::new)
}

fn namespace_of_raw(vm: &mut Vm, m: usize, deferred: bool) -> Result<Value> {
    let made = if deferred { rec(vm, m).deferred } else { rec(vm, m).namespace };
    if !made.is_undefined() {
        return Ok(made);
    }
    if rec(vm, m).exports.is_empty() {
        let mut exports: Vec<(Vec<u16>, Resolution)> = Vec::new();
        for n in exported_names(vm, m, &mut Vec::new()) {
            match resolve_export(vm, m, &n, &mut Vec::new()) {
                None | Some(Resolution::Ambiguous) => {}
                Some(res) => exports.push((crate::js::lex::to_units(&n), res)),
            }
        }
        re_exports_ok(vm)?;
        exports.sort_by(|a, b| a.0.cmp(&b.0));
        rec_mut(vm, m).exports = exports;
    }
    let names: Vec<Vec<u16>> = rec(vm, m).exports.iter().map(|(n, _)| n.clone()).collect();
    // The target: what the proxy's invariants check its traps against
    // (a deferred namespace's `"then"` is an ordinary property's key: it
    // has none).
    let sc_target = Scope::new(vm);
    let target = vm.mu().new_plain(Value::NULL).root(&sc_target);
    for name in &names {
        if deferred && name.as_slice() == "then".encode_utf16().collect::<Vec<u16>>().as_slice() {
            continue;
        }
        let sc_s = Scope::new(vm);
        let s = vm.mu().new_string(name).root(&sc_s);
        let key = crate::intrinsics::to_property_key(vm, s.v())?;
        vm.define_own_property(target.obj(), key, &Desc::data(Value::UNDEFINED, true, true, false))?;
    }
    let tag = string(vm, if deferred { "Deferred Module" } else { "Module" });
    let a_tag = vm.a_sym_to_string_tag;
    vm.define_own_property(target.obj(), Key::Name(a_tag), &Desc::data(tag, false, false, false))?;
    vm.prevent_extensions(target.obj());
    let sc_handler = Scope::new(vm);
    let handler = vm.mu().new_plain(Value::NULL).root(&sc_handler);
    let traps = [
        Template::Get,
        Template::Set,
        Template::Has,
        Template::Delete,
        Template::Define,
        Template::GetOwn,
        Template::OwnKeys,
    ];
    let trap_names = ["get", "set", "has", "deleteProperty", "defineProperty", "getOwnPropertyDescriptor", "ownKeys"];
    for (t, n) in traps.into_iter().zip(trap_names) {
        let f = closure(vm, t, &[Value::from_i32(m as i32), Value::from_bool(deferred)]);
        let a = vm.intern_name(n);
        vm.set(object_value(handler.obj().ptr()), a, f)?;
    }
    let sc_ns = Scope::new(vm);
    let ns =
        crate::proxy::create(vm, object_value(target.obj().ptr()), object_value(handler.obj().ptr()))?.root(&sc_ns);
    let r = rec_mut(vm, m);
    if deferred {
        r.deferred = ns.peek();
    } else {
        r.namespace = ns.peek();
    }
    Ok(ns.peek())
}

/// The namespace's module (its traps' slot), its exports made available:
/// a deferred namespace's module evaluated now if it wasn't
/// (GetModuleExportsList).
fn ns_module(vm: &mut Vm) -> Result<usize> {
    let m = slot(vm.callee_obj(), 0).as_i32_unchecked() as usize;
    if slot(vm.callee_obj(), 1) == Value::TRUE {
        evaluate_sync(vm, m)?;
    }
    Ok(m)
}

/// A trap's key: `None` for a symbol (the target's), or a deferred
/// namespace's `"then"`; else its string's units.
fn ns_key(vm: &mut Vm, k: Value) -> Result<Option<Vec<u16>>> {
    if crate::symbol::is_symbol(k) {
        return Ok(None);
    }
    let s = if k.is_number() { vm.to_string_b(k)?.take() } else { k };
    let u = string_units(s).unwrap_or(&[]).to_vec();
    if slot(vm.callee_obj(), 1) == Value::TRUE && u == "then".encode_utf16().collect::<Vec<u16>>() {
        return Ok(None);
    }
    Ok(Some(u))
}

/// The binding of export `key` of the namespace's module, if it has one.
fn ns_binding(vm: &Vm, m: usize, key: &[u16]) -> Option<Resolution> {
    let e = &rec(vm, m).exports;
    e.binary_search_by(|(n, _)| n.as_slice().cmp(key)).ok().map(|i| e[i].1.clone())
}

/// A binding's value: module `k`'s variable, live (a ReferenceError while
/// uninitialized), or a namespace, or a source object.
#[inline(always)]
fn binding_value<'v>(vm: &'v mut Vm, res: &Resolution, name: &[u16]) -> Result<Fresh<'v>> {
    binding_value_raw(vm, res, name).map(Fresh::new)
}

fn binding_value_raw(vm: &mut Vm, res: &Resolution, name: &[u16]) -> Result<Value> {
    let (k, local) = match res {
        Resolution::Binding(k, local) => (*k, local),
        Resolution::Namespace(k, deferred) => return namespace_of(vm, *k, *deferred).map(Fresh::take),
        Resolution::Source(k) => return module_source(vm, *k),
        Resolution::Ambiguous => return Ok(Value::UNDEFINED),
    };
    let env = rec(vm, k).env;
    let a = vm.intern_name(local);
    let v = vm.get_atom_b(env, a)?;
    if v.peek() == Value::HOLE {
        let n = String::from_utf16_lossy(name);
        return Err(Error::reference_error(format!("Cannot access '{n}' before initialization")));
    }
    Ok(v.peek())
}

/// GetModuleSource: module `k`'s source object; a JavaScript module has
/// none (a SyntaxError).
fn module_source(vm: &Vm, k: usize) -> Result<Value> {
    let r = rec(vm, k);
    if r.kind == Kind::HostSource {
        return Ok(r.source_object);
    }
    Err(syntax(format!("{}: a module of this type has no source phase representation", r.path)))
}

fn arg(a: &[Value], i: usize) -> Value {
    a.get(i).copied().unwrap_or(Value::UNDEFINED)
}

/// [[Get]]: the binding's value; a symbol's, the target's.
fn ns_get(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let Some(key) = ns_key(vm, arg(&a, 1))? else {
        return crate::reflect::reflect_get(vm, this, a);
    };
    let m = ns_module(vm)?;
    match ns_binding(vm, m, &key) {
        Some(res) => binding_value(vm, &res, &key).map(Fresh::take),
        None => Ok(Value::UNDEFINED),
    }
}

/// [[Set]]: never.
fn ns_set(_: &mut Vm, _: Value, _: Args<'_>) -> Result<Value> {
    Ok(Value::FALSE)
}

/// [[HasProperty]]: an export (a symbol: the target's).
fn ns_has(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let Some(key) = ns_key(vm, arg(&a, 1))? else {
        return crate::reflect::reflect_has(vm, this, a);
    };
    let m = ns_module(vm)?;
    Ok(Value::from_bool(ns_binding(vm, m, &key).is_some()))
}

/// [[Delete]]: anything but an export.
fn ns_delete(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let Some(key) = ns_key(vm, arg(&a, 1))? else {
        return crate::reflect::reflect_delete_property(vm, this, a);
    };
    let m = ns_module(vm)?;
    Ok(Value::from_bool(ns_binding(vm, m, &key).is_none()))
}

/// [[DefineOwnProperty]]: true only if the descriptor is the export's
/// (writable, enumerable, not configurable, its value).
///
/// It gets the record as the object the proxy made of it, and reads its
/// own fields only: a namespace's [[DefineOwnProperty]] reads no property,
/// so no getter of `Object.prototype` runs (nor makes an inherited `get`
/// a field).
fn ns_define(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let Some(key) = ns_key(vm, arg(&a, 1))? else {
        // (A symbol, or a deferred namespace's `then`: the target's own,
        // OrdinaryDefineOwnProperty.)
        let k = crate::intrinsics::to_property_key(vm, arg(&a, 1))?;
        let d = vm.own_descriptor(arg(&a, 2));
        return vm.define_own_property(Obj::of(arg(&a, 0)), k, &d).map(Value::from_bool);
    };
    let m = ns_module(vm)?;
    let Some(res) = ns_binding(vm, m, &key) else {
        return Ok(Value::FALSE);
    };
    let sc_current = Scope::new(vm);
    let current = binding_value(vm, &res, &key)?.root(&sc_current);
    let d = vm.own_descriptor(arg(&a, 2));
    let ok = d.configurable != Some(true)
        && d.enumerable != Some(false)
        && !d.is_accessor()
        && d.writable != Some(false)
        && d.value.is_none_or(|v| same_value(v, current.peek()));
    Ok(Value::from_bool(ok))
}

/// [[GetOwnProperty]]: an export's value, writable, enumerable, not
/// configurable. As a record (`descriptor_record`): the proxy reads it
/// back, and must find no `Object.prototype` field.
fn ns_get_own(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let Some(key) = ns_key(vm, arg(&a, 1))? else {
        let k = crate::intrinsics::to_property_key(vm, arg(&a, 1))?;
        return Ok(match vm.own_property(Obj::of(arg(&a, 0)), k) {
            Some(d) => vm.descriptor_record(&d),
            None => Value::UNDEFINED,
        });
    };
    let m = ns_module(vm)?;
    match ns_binding(vm, m, &key) {
        Some(res) => {
            let sc_v = Scope::new(vm);
            let v = binding_value(vm, &res, &key)?.root(&sc_v);
            Ok(vm.descriptor_record(&Desc::data(v.peek(), true, true, false)))
        }
        None => Ok(Value::UNDEFINED),
    }
}

/// [[OwnPropertyKeys]]: the exports' names, in order, then
/// `Symbol.toStringTag` (a deferred namespace's `"then"`, an ordinary
/// key's, has no property: not one).
fn ns_own_keys(vm: &mut Vm, _: Value, _: Args<'_>) -> Result<Value> {
    let m = ns_module(vm)?;
    let deferred = slot(vm.callee_obj(), 1) == Value::TRUE;
    let then: Vec<u16> = "then".encode_utf16().collect();
    let names: Vec<Vec<u16>> =
        rec(vm, m).exports.iter().map(|(n, _)| n.clone()).filter(|n| !deferred || *n != then).collect();
    // take: rooted below; nothing between collects.
    let out = vm.mu().new_array().v();
    vm.handle_scope(|vm| {
        vm.handles.push(out);
        for n in names {
            let sc_s = Scope::new(vm);
            let s = vm.mu().new_string(&n).root(&sc_s);
            crate::vm::array_push(vm, out, &[s.v()])?;
        }
        let tag = vm.key_value(Key::Name(vm.a_sym_to_string_tag));
        crate::vm::array_push(vm, out, &[tag])?;
        Ok(out)
    })
}

// ---- Linking ----

/// Link module `root` and the modules it requests (§16.2.1.5.1): each
/// one's imports resolved (a SyntaxError if one can't be), its code
/// compiled and its function called (its bindings made). If one fails,
/// those linked here are unlinked again.
fn link(vm: &mut Vm, root: usize) -> Result<()> {
    let mut done = Vec::new();
    let r = link_from(vm, root, &mut done);
    if r.is_err() {
        for m in done {
            let r = rec_mut(vm, m);
            r.status = Status::New;
            r.generator = Value::UNDEFINED;
        }
    }
    r
}

fn link_from(vm: &mut Vm, m: usize, done: &mut Vec<usize>) -> Result<()> {
    check_stack()?;
    if rec(vm, m).status != Status::New {
        return Ok(());
    }
    rec_mut(vm, m).status = Status::Linking;
    done.push(m);
    for (i, dep) in rec(vm, m).requested.clone().into_iter().enumerate() {
        // (A source's module isn't linked: only its source object is.)
        if rec(vm, m).phase(i) != Phase::Source {
            link_from(vm, dep, done)?;
        }
    }
    initialize(vm, m)?;
    rec_mut(vm, m).status = Status::Linked;
    Ok(())
}

/// InitializeEnvironment (§16.2.1.6.4): module `m`'s re-exports checked,
/// its imports resolved, its function made and called with its scope
/// object and its imports' holders.
fn initialize(vm: &mut Vm, m: usize) -> Result<()> {
    let r = rec(vm, m);
    let path = r.path.clone();
    let indirect: Vec<String> = r.info.indirect_exports.iter().map(|(e, ..)| e.clone()).collect();
    let imports = r.info.imports.clone();
    let requested = r.requested.clone();
    for e in indirect {
        let res = resolve_export(vm, m, &e, &mut Vec::new());
        re_exports_ok(vm)?;
        match res {
            Some(Resolution::Binding(..) | Resolution::Namespace(..) | Resolution::Source(_)) => {}
            Some(Resolution::Ambiguous) => return Err(syntax(format!("{path}: the export '{e}' is ambiguous"))),
            None => return Err(syntax(format!("{path}: the export '{e}' can't be resolved"))),
        }
    }
    let mut holders = vec![rec(vm, m).env];
    let mut links = Vec::new();
    for (req, name, _) in &imports {
        let dep = requested[*req];
        let res = match name {
            ImportName::Namespace => Resolution::Namespace(dep, rec(vm, m).phase(*req) == Phase::Defer),
            ImportName::Source => Resolution::Source(dep),
            ImportName::Name(n) => match (resolve_export(vm, dep, n, &mut Vec::new()), re_exports_ok(vm)?).0 {
                Some(Resolution::Ambiguous) => {
                    return Err(syntax(format!(
                        "{path}: the requested module '{}' has an ambiguous export '{n}'",
                        rec(vm, dep).path
                    )));
                }
                None => {
                    return Err(syntax(format!(
                        "{path}: the requested module '{}' provides no export named '{n}'",
                        rec(vm, dep).path
                    )));
                }
                Some(res) => res,
            },
        };
        match res {
            Resolution::Binding(k, local) => {
                holders.push(rec(vm, k).env);
                links.push(Some(local));
            }
            Resolution::Namespace(k, deferred) => {
                let ns = namespace_of(vm, k, deferred)?;
                holders.push(ns.peek());
                links.push(None);
            }
            Resolution::Source(k) => {
                let s = module_source(vm, k)?;
                holders.push(s);
                links.push(None);
            }
            Resolution::Ambiguous => unreachable!(),
        }
    }
    let module = crate::js::compile_module(&rec(vm, m).source, m as i32, &links).map_err(|e| {
        if e.contains("unsupported") {
            Error::unsupported(format!("{path}:{e}"))
        } else {
            syntax(format!("{path}:{e}"))
        }
    })?;
    let code = vm.load(module);
    vm.handle_scope(|vm| {
        vm.handles.extend_from_slice(&holders);
        // (Past `IMPORT_PARAMS`, the holders in one array: see
        // `ast::Import`.)
        if imports.len() > IMPORT_PARAMS {
            // take: pushed to vm.handles on the next line.
            let rest = crate::array::new_array_of(vm, &holders[1 + IMPORT_PARAMS..])?.take();
            vm.handles.push(rest);
            holders.truncate(1 + IMPORT_PARAMS);
            holders.push(rest);
        }
        let f = crate::interp::run_script_at(vm, code)?;
        vm.handles.push(f);
        let g = vm.call_b(f, Value::UNDEFINED, &holders)?;
        rec_mut(vm, m).generator = g.peek();
        Ok(())
    })
}

// ---- Evaluation ----

/// Evaluate (§16.2.1.5.3): a promise of module `m`'s evaluation (and its
/// graph's), settled now if none of it is async.
#[inline(always)]
fn evaluate(vm: &mut Vm, m: usize) -> Result<Fresh<'_>> {
    evaluate_raw(vm, m).map(Fresh::new)
}

fn evaluate_raw(vm: &mut Vm, m: usize) -> Result<Value> {
    let mut m = m;
    if matches!(rec(vm, m).status, Status::EvaluatingAsync | Status::Evaluated) {
        m = rec(vm, m).cycle_root;
    }
    if let Some((p, ..)) = rec(vm, m).capability {
        return Ok(p);
    }
    let cap = crate::promise::new_with_resolvers(vm);
    rec_mut(vm, m).capability = Some(cap);
    let mut stack = Vec::new();
    match inner_evaluate(vm, m, &mut stack, 0) {
        Err(e) => {
            let sc_v = Scope::new(vm);
            let v = thrown(vm, e)?.root(&sc_v);
            for k in stack {
                let r = rec_mut(vm, k);
                r.status = Status::Evaluated;
                r.error = Some(v.peek());
            }
            vm.call_b(cap.2, Value::UNDEFINED, &[v.peek()])?.take();
        }
        Ok(_) => {
            if rec(vm, m).async_order.is_none() {
                vm.call_b(cap.1, Value::UNDEFINED, &[Value::UNDEFINED])?.take();
            }
        }
    }
    Ok(cap.0)
}

/// The value thrown for `e` (an error object for the runtime's own); an
/// `unsupported` error stays one.
#[inline(always)]
fn thrown(vm: &mut Vm, e: Error) -> Result<Fresh<'_>> {
    thrown_raw(vm, e).map(Fresh::new)
}

fn thrown_raw(vm: &mut Vm, e: Error) -> Result<Value> {
    if e.is_terminated() {
        return Err(e);
    }
    match e.1 {
        Some(v) => Ok(v),
        None if e.0.starts_with("unsupported") => Err(e),
        None => Ok(crate::builtins::caught(vm, &e)),
    }
}

/// InnerModuleEvaluation (§16.2.1.5.3.1).
fn inner_evaluate(vm: &mut Vm, m: usize, stack: &mut Vec<usize>, index: usize) -> Result<usize> {
    let mut index = index;
    match rec(vm, m).status {
        Status::EvaluatingAsync | Status::Evaluated => {
            return match rec(vm, m).error {
                Some(v) => Err(Error::thrown(v)),
                None => Ok(index),
            };
        }
        Status::Evaluating => return Ok(index),
        _ => {}
    }
    check_stack()?;
    {
        let r = rec_mut(vm, m);
        r.status = Status::Evaluating;
        r.dfs_index = index;
        r.dfs_ancestor = index;
        r.pending_deps = 0;
    }
    index += 1;
    stack.push(m);
    for dep in evaluation_list(vm, m)? {
        index = inner_evaluate(vm, dep, stack, index)?;
        let mut dep = dep;
        if rec(vm, dep).status == Status::Evaluating {
            let a = rec(vm, dep).dfs_ancestor.min(rec(vm, m).dfs_ancestor);
            rec_mut(vm, m).dfs_ancestor = a;
        } else {
            dep = rec(vm, dep).cycle_root;
            if let Some(v) = rec(vm, dep).error {
                return Err(Error::thrown(v));
            }
        }
        if rec(vm, dep).async_order.is_some() {
            rec_mut(vm, m).pending_deps += 1;
            rec_mut(vm, dep).async_parents.push(m);
        }
    }
    if rec(vm, m).pending_deps > 0 || rec(vm, m).info.has_await {
        let order = vm.modules.async_order;
        vm.modules.async_order += 1;
        let r = rec_mut(vm, m);
        r.async_order = Some(order);
        r.was_async = true;
        if r.pending_deps == 0 {
            execute_async(vm, m)?;
        }
    } else {
        execute(vm, m)?;
    }
    if rec(vm, m).dfs_ancestor == rec(vm, m).dfs_index {
        loop {
            let k = stack.pop().unwrap();
            let r = rec_mut(vm, k);
            r.status = if r.async_order.is_none() { Status::Evaluated } else { Status::EvaluatingAsync };
            r.cycle_root = m;
            if k == m {
                break;
            }
        }
    }
    Ok(index)
}

/// The modules module `m`'s evaluation evaluates first: those it
/// requests, but for a deferred request, its module's asynchronous
/// dependencies (the module itself if it is async), and nothing for a
/// source.
fn evaluation_list(vm: &Vm, m: usize) -> Result<Vec<usize>> {
    let mut list = Vec::new();
    for (i, &dep) in rec(vm, m).requested.iter().enumerate() {
        let add = match rec(vm, m).phase(i) {
            Phase::Evaluation => vec![dep],
            Phase::Defer => async_dependencies(vm, dep, &mut Vec::new())?,
            Phase::Source => Vec::new(),
        };
        for k in add {
            if !list.contains(&k) {
                list.push(k);
            }
        }
    }
    Ok(list)
}

/// GatherAsynchronousTransitiveDependencies: the async modules module
/// `m`'s evaluation would wait for (`m` itself if it is one), not
/// evaluating or evaluated yet. (Recursing as deep as the graph goes
/// unevaluated, which loading in parts, a deferred import a part, makes
/// deeper than one load did: the stack checked.)
fn async_dependencies(vm: &Vm, m: usize, seen: &mut Vec<usize>) -> Result<Vec<usize>> {
    check_stack()?;
    let mut out = Vec::new();
    if seen.contains(&m) {
        return Ok(out);
    }
    seen.push(m);
    let r = rec(vm, m);
    if r.kind != Kind::Js || r.status == Status::Evaluating || scc_evaluated(vm, m) {
        return Ok(out);
    }
    if r.info.has_await {
        out.push(m);
        return Ok(out);
    }
    for (i, &dep) in r.requested.iter().enumerate() {
        if r.phase(i) == Phase::Source {
            continue;
        }
        for k in async_dependencies(vm, dep, seen)? {
            if !out.contains(&k) {
                out.push(k);
            }
        }
    }
    Ok(out)
}

/// IsModuleSCCEvaluated: whether module `m`'s strongly connected
/// component is evaluated (its cycle root's status: a module of it may be
/// evaluated while the root, async, isn't).
fn scc_evaluated(vm: &Vm, m: usize) -> bool {
    let root = rec(vm, m).cycle_root;
    rec(vm, root).status == Status::Evaluated && rec(vm, m).status == Status::Evaluated
}

/// ReadyForSyncExecution: whether module `m` (and what it requests)
/// can be evaluated now, synchronously. (As deep as
/// [`async_dependencies`]: the stack checked.)
fn ready_for_sync(vm: &Vm, m: usize, seen: &mut Vec<usize>) -> Result<bool> {
    check_stack()?;
    if seen.contains(&m) {
        return Ok(true);
    }
    seen.push(m);
    if scc_evaluated(vm, m) {
        return Ok(true);
    }
    let r = rec(vm, m);
    if matches!(r.status, Status::Evaluating | Status::EvaluatingAsync) {
        return Ok(false);
    }
    if r.info.has_await {
        return Ok(false);
    }
    for (i, &dep) in r.requested.iter().enumerate() {
        if r.phase(i) != Phase::Source && !ready_for_sync(vm, dep, seen)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// A deferred namespace's module evaluated, if it wasn't (a TypeError if
/// it can't be now, synchronously): EvaluateSync, what it threw thrown.
fn evaluate_sync(vm: &mut Vm, m: usize) -> Result<()> {
    if rec(vm, m).kind != Kind::Js {
        return Ok(());
    }
    if rec(vm, m).status != Status::Evaluated && !ready_for_sync(vm, m, &mut Vec::new())? {
        return Err(Error::type_error("A deferred module can't be evaluated now: it is evaluating, or async"));
    }
    let p = evaluate(vm, m)?;
    match crate::promise::state(p.peek()) {
        (2, v) => Err(Error::thrown(v)),
        _ => Ok(()),
    }
}

/// ExecuteModule, synchronously: its body run.
fn execute(vm: &mut Vm, m: usize) -> Result<()> {
    if rec(vm, m).kind != Kind::Js {
        return Ok(());
    }
    let g = rec(vm, m).generator;
    with_budget(vm, |vm| crate::generator::run_module(vm, g))
}

/// Run `f`, a module's body, with the run's native stack budget for its
/// calls (`Vm::native_limit`) from here, as deep in a graph's evaluation
/// as it is: what is left of the thread's stack bounds it.
fn with_budget<T>(vm: &mut Vm, f: impl FnOnce(&mut Vm) -> Result<T>) -> Result<T> {
    let here = 0u8;
    let saved = vm.native_limit;
    vm.native_limit = crate::stack::limit(&raw const here as usize, crate::interp::NATIVE_STACK);
    let r = f(vm);
    vm.native_limit = saved;
    r
}

/// ExecuteAsyncModule (§16.2.1.5.3.2): its body run as an async function
/// is, its end or exception continuing the evaluation of the modules
/// waiting for it.
fn execute_async(vm: &mut Vm, m: usize) -> Result<()> {
    let g = rec(vm, m).generator;
    // take: rooted on the lines after.
    let p = with_budget(vm, |vm| crate::generator::async_start(vm, g).map(Fresh::take))?;
    // (The promise, then the first closure, rooted while the next is made.)
    let held = Scope::new(vm);
    let _rooted = held.roots([p]);
    let on_fulfilled = closure(vm, Template::Fulfilled, &[Value::from_i32(m as i32)]);
    let on_rejected = {
        let held = Scope::new(vm);
        let _held = held.roots([on_fulfilled]);
        closure(vm, Template::Rejected, &[Value::from_i32(m as i32)])
    };
    crate::promise::await_then(vm, p, on_fulfilled, on_rejected)
}

/// GatherAvailableAncestors (§16.2.1.5.3.3). A worklist, not a call an
/// ancestor: the modules waiting on an async one, imported in parts while
/// it waits, chain as long as memory lets them, deeper than any one load
/// recursed. (`out` is sorted after: the order found doesn't matter.)
fn gather_ancestors(vm: &mut Vm, m: usize, out: &mut Vec<usize>) {
    let mut work = vec![m];
    while let Some(m) = work.pop() {
        for parent in rec(vm, m).async_parents.clone() {
            let root = rec(vm, parent).cycle_root;
            if !out.contains(&parent) && rec(vm, root).error.is_none() {
                let r = rec_mut(vm, parent);
                r.pending_deps -= 1;
                if r.pending_deps == 0 {
                    out.push(parent);
                    if !r.info.has_await {
                        work.push(parent);
                    }
                }
            }
        }
    }
}

/// AsyncModuleExecutionFulfilled (§16.2.1.5.3.4), module in slot 0.
fn async_fulfilled(vm: &mut Vm, _: Value, _: Args<'_>) -> Result<Value> {
    let m = slot(vm.callee_obj(), 0).as_i32_unchecked() as usize;
    module_fulfilled(vm, m)?;
    Ok(Value::UNDEFINED)
}

fn module_fulfilled(vm: &mut Vm, m: usize) -> Result<()> {
    if rec(vm, m).status == Status::Evaluated {
        return Ok(());
    }
    {
        let r = rec_mut(vm, m);
        r.async_order = None;
        r.status = Status::Evaluated;
    }
    if let Some((_, resolve, _)) = rec(vm, m).capability {
        vm.call_b(resolve, Value::UNDEFINED, &[Value::UNDEFINED])?.take();
    }
    let mut ready = Vec::new();
    gather_ancestors(vm, m, &mut ready);
    // (In the order they were found async.)
    ready.sort_by_key(|&k| rec(vm, k).async_order);
    for k in ready {
        if rec(vm, k).status == Status::Evaluated {
            continue;
        }
        if rec(vm, k).info.has_await {
            execute_async(vm, k)?;
            continue;
        }
        match execute(vm, k) {
            Err(e) => {
                let sc_v = Scope::new(vm);
                let v = thrown(vm, e)?.root(&sc_v);
                module_rejected(vm, k, v.peek())?;
            }
            Ok(()) => {
                let r = rec_mut(vm, k);
                r.async_order = None;
                r.status = Status::Evaluated;
                if let Some((_, resolve, _)) = r.capability {
                    vm.call_b(resolve, Value::UNDEFINED, &[Value::UNDEFINED])?.take();
                }
            }
        }
    }
    Ok(())
}

/// AsyncModuleExecutionRejected (§16.2.1.5.3.5), module in slot 0.
fn async_rejected(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let m = slot(vm.callee_obj(), 0).as_i32_unchecked() as usize;
    module_rejected(vm, m, arg(&a, 0))?;
    Ok(Value::UNDEFINED)
}

fn module_rejected(vm: &mut Vm, m: usize, error: Value) -> Result<()> {
    // (Depth first, by a worklist: the modules waiting chain as long as
    // [`gather_ancestors`] says. A module's parents pushed last first, to
    // go in their order.)
    let mut work = vec![m];
    while let Some(m) = work.pop() {
        if rec(vm, m).status == Status::Evaluated {
            continue;
        }
        {
            let r = rec_mut(vm, m);
            r.error = Some(error);
            r.status = Status::Evaluated;
            r.async_order = None;
        }
        // (Its own promise first, then those of the modules waiting.)
        if let Some((_, _, reject)) = rec(vm, m).capability {
            vm.call_b(reject, Value::UNDEFINED, &[error])?.take();
        }
        work.extend(rec(vm, m).async_parents.iter().rev());
    }
    Ok(())
}

// ---- The host ----

/// Run module `path` (the program's): loaded, linked, evaluated, its
/// jobs run (by the caller). `Err(Ok(message))`: an early error (a
/// syntax error, an import that can't be resolved); `Err(Err(e))`: what
/// it threw. Else: the promise of its evaluation.
pub(crate) fn run_main(vm: &mut Vm, path: &str) -> std::result::Result<Value, std::result::Result<String, Error>> {
    let path = resolve_module(vm, ".", path).map_err(early)?;
    let m = load(vm, &path, Kind::Js).map_err(early)?;
    link(vm, m).map_err(early)?;
    evaluate(vm, m).map(Fresh::take).map_err(Err)
}

/// An error of loading or linking: its message, unless it isn't early
/// (`unsupported`, a file that can't be read).
fn early(e: Error) -> std::result::Result<String, Error> {
    if e.0.starts_with("SyntaxError") { Ok(e.0) } else { Err(e) }
}

/// `import(specifier, options)` from module `referrer` (-1: the script):
/// a promise of the module's namespace. The specifier and the options are
/// read now (what that throws rejects it), the module loaded, linked and
/// evaluated in a job (what fails there rejects it too).
///
/// `phase`: 0 for `import()`, 1 for `import.defer()` (a deferred
/// namespace, the module's async dependencies evaluated first), 2 for
/// `import.source()` (the module's source object).
/// The module `specifier` names (from the script's directory) loaded,
/// linked and evaluated now (`ShadowRealm.prototype.importValue`'s): it,
/// and the promise of its evaluation.
pub(crate) fn import_now(vm: &mut Vm, specifier: Value) -> Result<(usize, Value)> {
    let spec = String::from_utf16_lossy(string_units(specifier).unwrap_or(&[]));
    let from = vm.modules.script_path.clone().unwrap_or_else(|| "./script".into());
    let path = resolve_module(vm, &from, &spec)?;
    let m = load(vm, &path, request_type(None)?)?;
    link(vm, m)?;
    let p = evaluate(vm, m)?;
    Ok((m, p.peek()))
}

#[inline(always)]
pub(crate) fn dynamic_import(
    vm: &mut Vm,
    specifier: Value,
    options: Value,
    referrer: Value,
    phase: Value,
) -> Result<Fresh<'_>> {
    dynamic_import_raw(vm, specifier, options, referrer, phase).map(Fresh::new)
}

fn dynamic_import_raw(vm: &mut Vm, specifier: Value, options: Value, referrer: Value, phase: Value) -> Result<Value> {
    let (p, resolve, reject) = crate::promise::new_with_resolvers(vm);
    // (The promise and its functions rooted across the specifier's and the
    // options' conversions and getters, then the specifier and the type
    // while the job is made.)
    let held = Scope::new(vm);
    let _rooted = held.roots([p, resolve, reject]);
    // (Its values rooted at once.)
    match import_request(vm, specifier, options).map(Fresh::take) {
        Ok((spec, ty)) => {
            let job = vm.rooted(&[spec, ty], |vm| {
                closure(vm, Template::ImportJob, &[spec, ty, referrer, resolve, reject, phase])
            });
            crate::promise::await_then(vm, Value::UNDEFINED, job, Value::UNDEFINED)?;
        }
        Err(e) => {
            let sc_v = Scope::new(vm);
            let v = thrown(vm, e)?.root(&sc_v);
            vm.call_b(reject, Value::UNDEFINED, &[v.peek()])?.take();
        }
    }
    Ok(p)
}

/// `import()`'s specifier, a string, and its `type` attribute (or
/// undefined), from its options (`{ with: { type: "json" } }`: each
/// attribute a string).
#[inline(always)]
fn import_request(vm: &mut Vm, specifier: Value, options: Value) -> Result<Fresh<'_, (Value, Value)>> {
    import_request_raw(vm, specifier, options).map(Fresh::new)
}

fn import_request_raw(vm: &mut Vm, specifier: Value, options: Value) -> Result<(Value, Value)> {
    // (`spec`, a new string maybe, `attrs`, maybe a getter's only, and the
    // type found rooted across the getters and traps.)
    let sc = Scope::new(vm);
    let spec = vm.to_string_b(specifier)?.root(&sc);
    let [attrs, found] = sc.roots([Value::UNDEFINED, Value::UNDEFINED]);
    import_attributes(vm, spec.v(), attrs, found, options)
}

/// [`import_request`] of the string `spec`, `attrs` and `found` the
/// handles to root the attributes and the type in.
fn import_attributes(
    vm: &mut Vm,
    spec: Value,
    attrs_root: Handle,
    found: Handle,
    options: Value,
) -> Result<(Value, Value)> {
    let mut ty = Value::UNDEFINED;
    if !options.is_undefined() {
        if !crate::props::is_object(options) {
            return Err(Error::type_error("The second argument of import() must be an object"));
        }
        let a_with = vm.intern_name("with");
        let attrs = vm.get_atom_b(options, a_with)?;
        attrs_root.set(attrs.peek());
        let attrs = attrs_root;
        if !attrs.peek().is_undefined() {
            if !crate::props::is_object(attrs.peek()) {
                return Err(Error::type_error("The 'with' option of import() must be an object"));
            }
            // (EnumerableOwnProperties: through a proxy's traps too.)
            let o = Obj::of(attrs.peek());
            for key in crate::proxy::own_keys(vm, o)? {
                if crate::symbol::is_symbol(vm.key_value(key)) {
                    continue;
                }
                if !crate::proxy::get_own_property(vm, o, key)?.is_some_and(|d| d.enumerable == Some(true)) {
                    continue;
                }
                let sc_v = Scope::new(vm);
                let v = vm.get_key_b(attrs.peek(), key)?.root(&sc_v);
                if !is_string(v.peek()) {
                    return Err(Error::type_error("Import attribute values must be strings"));
                }
                let k = vm.key_string(key);
                if string_units(k) == Some(&"type".encode_utf16().collect::<Vec<u16>>()[..]) {
                    ty = v.peek();
                    found.set(v.peek());
                }
            }
        }
    }
    Ok((spec, ty))
}

/// `import()`'s job (slots: the specifier, its type, the referrer,
/// resolve, reject, the phase): the module loaded and linked, its
/// evaluation's promise then resolving `import()`'s with its namespace
/// (see [`dynamic_import`] for the other phases).
fn import_job(vm: &mut Vm, _: Value, _: Args<'_>) -> Result<Value> {
    let me = vm.callee_obj();
    let (spec, ty, referrer, resolve, reject) = (slot(me, 0), slot(me, 1), slot(me, 2), slot(me, 3), slot(me, 4));
    let phase = slot(me, 5).to_number() as i32;
    let r = (|| {
        let spec = String::from_utf16_lossy(string_units(spec).unwrap_or(&[]));
        let ty = string_units(ty).map(String::from_utf16_lossy);
        let kind = request_type(ty.as_deref())?;
        let k = referrer.as_i32_unchecked();
        let from = if k >= 0 {
            rec(vm, k as usize).path.clone()
        } else {
            vm.modules.script_path.clone().unwrap_or_else(|| "./script".into())
        };
        let path = resolve_module(vm, &from, &spec)?;
        let m = load(vm, &path, kind)?;
        if phase == 2 {
            let s = module_source(vm, m)?;
            return vm.call_b(resolve, Value::UNDEFINED, &[s]).map(drop);
        }
        link(vm, m)?;
        if phase == 1 {
            // (Each one's evaluation awaited, as by `Promise.all`, with no
            // `then` called.)
            let deps = async_dependencies(vm, m, &mut Vec::new())?;
            // take: rooted on the next line.
            let count = vm.mu().new_array().v();
            // (`count`, then `done`, rooted across the evaluations, which
            // run the modules.)
            let done = vm.rooted(&[count], |vm| {
                crate::vm::array_push(vm, count, &[Value::from_i32(deps.len() as i32 + 1)])?;
                Ok::<_, Error>(closure(vm, Template::DeferDone, &[Value::from_i32(m as i32), resolve, count]))
            })?;
            return vm.rooted(&[done], |vm| {
                for k in deps {
                    let sc_p = Scope::new(vm);
                    let p = evaluate(vm, k)?.root(&sc_p);
                    crate::promise::await_then(vm, p.peek(), done, reject)?;
                }
                vm.call_b(done, Value::UNDEFINED, &[]).map(drop)
            });
        }
        let sc_p = Scope::new(vm);
        let p = evaluate(vm, m)?.root(&sc_p);
        // (Rooted while the closure is made.)
        let done = {
            let held = Scope::new(vm);
            let _held = held.roots([p.peek()]);
            closure(vm, Template::ImportDone, &[Value::from_i32(m as i32), resolve])
        };
        crate::promise::await_then(vm, p.peek(), done, reject)
    })();
    if let Err(e) = r {
        let sc_v = Scope::new(vm);
        let v = thrown(vm, e)?.root(&sc_v);
        vm.call_b(reject, Value::UNDEFINED, &[v.peek()])?.take();
    }
    Ok(Value::UNDEFINED)
}

/// `import()`'s module evaluated (slots: the module, resolve): its
/// namespace resolves the promise.
fn import_done(vm: &mut Vm, _: Value, _: Args<'_>) -> Result<Value> {
    let me = vm.callee_obj();
    let (m, resolve) = (slot(me, 0).as_i32_unchecked() as usize, slot(me, 1));
    // take: given at once to `resolve`.
    match namespace(vm, m).map(Fresh::take) {
        Ok(ns) => vm.call_b(resolve, Value::UNDEFINED, &[ns]).map(Fresh::take),
        Err(e) => Err(e),
    }
}

/// One of `import.defer()`'s module's async dependencies evaluated
/// (slots: the module, resolve, `[how many to go]`): after the last, its
/// deferred namespace resolves the promise.
fn defer_done(vm: &mut Vm, _: Value, _: Args<'_>) -> Result<Value> {
    let me = vm.callee_obj();
    let (m, resolve, count) = (slot(me, 0).as_i32_unchecked() as usize, slot(me, 1), slot(me, 2));
    let left = vm.get_keyed_b(count, Value::from_i32(0))?.take().as_i32_unchecked() - 1;
    vm.set_keyed(count, Value::from_i32(0), Value::from_i32(left))?;
    if left > 0 {
        return Ok(Value::UNDEFINED);
    }
    let sc_ns = Scope::new(vm);
    let ns = deferred_namespace(vm, m)?.root(&sc_ns);
    vm.call_b(resolve, Value::UNDEFINED, &[ns.peek()]).map(Fresh::take)
}

/// `%AbstractModuleSource%`: a constructor that always throws, whose
/// prototype's `@@toStringTag` getter names a module source's class
/// (`$262.AbstractModuleSource`, on `host`: not a global).
pub(crate) fn install(vm: &mut Vm, host: Obj) {
    let any = crate::jit::Ty::Any;
    let op = object_value(vm.object_prototype);
    // raw: only calls that don't collect follow (allocation, stores, filling it).
    let proto = vm.mu().new_plain(op).raw_obj();
    let c = vm.native_function("AbstractModuleSource", abstract_source_ctor, 0, any, true);
    crate::builtins::link_constructor(vm, c, proto.v());
    let a = vm.intern_name("AbstractModuleSource");
    vm.add_property_with(host, a, object_value(c.ptr()), crate::object::DONT_ENUM);
    vm.modules.abstract_source = vec![object_value(c.ptr()), object_value(proto.v().ptr())];
}

/// `[@@toStringTag]` of `%AbstractModuleSource%.prototype` (see
/// `symbol::install`).
pub(crate) fn install_symbols(vm: &mut Vm) {
    let Some(&proto) = vm.modules.abstract_source.get(1) else { return };
    // raw: only calls that don't collect follow (allocation, stores, the VM's fields).
    let holder = vm.mu().new_plain(Value::NULL).raw_obj();
    let f =
        vm.define_native(holder.v(), "get [Symbol.toStringTag]", abstract_source_tag, 0, crate::jit::Ty::Any, false);
    let a_tag = vm.a_sym_to_string_tag;
    vm.define_accessor(Obj::of(proto), a_tag, Some(object_value(f.ptr())), None, crate::object::DONT_ENUM);
}

fn abstract_source_ctor(vm: &mut Vm, _: Value, _: Args<'_>) -> Result<Value> {
    vm.is_construct();
    Err(Error::type_error("AbstractModuleSource is not a constructor of instances"))
}

/// `get %AbstractModuleSource%.prototype[@@toStringTag]`: a module source's
/// class name, `undefined` for anything else.
fn abstract_source_tag(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    if this.is_cell() && vm.modules.records.iter().any(|r| r.source_object == this) {
        return Ok(string(vm, "ModuleSource"));
    }
    Ok(Value::UNDEFINED)
}

/// `import.meta` of module `m`: an object of its own, with a null
/// prototype, made once.
#[inline(always)]
pub(crate) fn import_meta(vm: &mut Vm, m: Value) -> Result<Fresh<'_>> {
    import_meta_raw(vm, m).map(Fresh::new)
}

fn import_meta_raw(vm: &mut Vm, m: Value) -> Result<Value> {
    let m = m.as_i32_unchecked() as usize;
    if rec(vm, m).meta.is_undefined() {
        let o = vm.mu().new_plain(Value::NULL);
        rec_mut(vm, m).meta = o.v();
    }
    Ok(rec(vm, m).meta)
}
