//! `JSON.stringify` (with `toJSON`, a replacer and a gap), `JSON.parse`
//! (with a reviver, which gets each primitive's source text), and
//! `JSON.rawJSON` and `isRawJSON`, as the spec has them. Installed by
//! [`install`].

use crate::brand::{Args, Fresh, Scope};
use crate::interp::{check_native_stack, to_number, to_string_units};
use crate::object::{ACCESSOR, Atom, Class, DONT_ENUM, Obj, RAW_JSON, object_value};
use crate::props::{is_callable, is_object};
use crate::raw::{Live, ObjectPtr};
use crate::value::Value;
use crate::vm::{Error, Key, NativeFn, Result, Vm, check_string_len, is_string, string_len, string_units, wrapped};

pub(crate) fn install(vm: &mut Vm) {
    let g = vm.global_obj();
    let op = object_value(vm.object_prototype);
    // raw: only calls that don't collect follow (allocation, stores, the VM's fields).
    let json = vm.mu().new_plain(op).raw_obj();
    let a_json = vm.intern_name("JSON");
    vm.add_property_with(g, a_json, object_value(json.v().ptr()), DONT_ENUM);
    vm.define_natives(
        json.v(),
        &[
            ("stringify", json_stringify as NativeFn, 3),
            ("parse", json_parse, 2),
            ("rawJSON", json_raw_json, 1),
            ("isRawJSON", json_is_raw_json, 1),
        ],
    );
}

fn arg(a: &[Value], i: usize) -> Value {
    a.get(i).copied().unwrap_or(Value::UNDEFINED)
}

/// What one `stringify` call carries: the replacer, the property list,
/// the gap, and the objects being serialized (for cycles).
struct Stringify {
    replacer: Option<Value>,
    keys: Option<Vec<Value>>,
    gap: Vec<u16>,
    /// The indentation: so many gaps as objects are being serialized.
    indent: Vec<u16>,
    stack: Vec<u64>,
    a_to_json: crate::object::Atom,
}

/// `JSON.stringify(value, replacer, space)`.
fn json_stringify(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    // (No cell moves meanwhile: what it serializes or revives is held in
    // Rust structures, objects by address, see `Vm::unmovable`.)
    vm.unmovable += 1;
    let r = json_stringify_(vm, this, &a);
    vm.unmovable -= 1;
    r
}

fn json_stringify_(vm: &mut Vm, _: Value, a: &[Value]) -> Result<Value> {
    // (The replacer's keys rooted in `vm.handles` from the first: left on
    // every return, errors' too, or a loop of calls would pile them up
    // until the run ends.)
    // (And all of it in a handle scope, where no cell moves: the
    // replacer's keys are copied into a `Vec` as its getters run, which
    // may collect.)
    let depth = vm.handles.len();
    let r = vm.handle_scope(|vm| stringify_rooted(vm, &a));
    vm.handles.truncate(depth);
    r
}

/// [`json_stringify_`], what it roots left to it.
fn stringify_rooted(vm: &mut Vm, a: &[Value]) -> Result<Value> {
    let replacer = arg(a, 1);
    let mut st = Stringify {
        replacer: None,
        keys: None,
        gap: Vec::new(),
        indent: Vec::new(),
        stack: Vec::new(),
        a_to_json: vm.intern_name("toJSON"),
    };
    if is_callable(replacer) {
        st.replacer = Some(replacer);
    } else if crate::proxy::is_array(vm, replacer)? {
        let len = vm.length_of(replacer)?;
        let mut keys: Vec<Value> = Vec::new();
        let mut i = 0.0;
        while i < len {
            let v = vm.get_keyed_b(replacer, Value::number(i))?;
            let item = if is_string(v.peek()) {
                Some(v.peek())
            } else if v.peek().is_number() {
                let u = to_string_units(v.peek());
                Some(vm.mu().new_string(&u).v())
            } else if let Some(p) = wrapped(v.peek())
                && (p.is_number() || is_string(p))
            {
                // (Its exception stops the operation: no next entry read.)
                let u = to_string_units(v.peek());
                if vm.conv_failed() {
                    return Err(vm.take_conv_error());
                }
                Some(vm.mu().new_string(&u).v())
            } else {
                None
            };
            if let Some(item) = item
                && !keys.iter().any(|&k| string_units(k) == string_units(item))
            {
                vm.handles.push(item);
                keys.push(item);
            }
            i += 1.0;
        }
        st.keys = Some(keys);
    }
    let mut space = arg(a, 2);
    if let Some(p) = wrapped(space) {
        if p.is_number() {
            space = Value::number(to_number(space));
        } else if is_string(p) {
            let u = to_string_units(space);
            space = vm.mu().new_string(&u).v();
        }
        if vm.conv_failed() {
            return Err(vm.take_conv_error());
        }
    }
    if let Some(d) = space.as_number() {
        let n = d.clamp(0.0, 10.0) as usize;
        st.gap = vec![b' ' as u16; n];
    } else if let Some(u) = string_units(space) {
        st.gap = u[..u.len().min(10)].to_vec();
    }
    vm.handle_scope(|vm| {
        let op = object_value(vm.object_prototype);
        // (The holder and key a `toJSON` or replacer gets: rooted.)
        let sc = Scope::new(vm);
        let wrapper = vm.mu().new_plain(op).root(&sc);
        let empty = vm.mu().new_string(&[]).root(&sc);
        let a_empty = vm.intern_name("");
        vm.create_data_property(wrapper.v(), Key::Name(a_empty), arg(a, 0))?;
        let mut out = Vec::new();
        Ok(match property(vm, &mut st, empty.v(), wrapper.v(), &mut out)? {
            true => vm.mu().new_string(&out).v(),
            false => Value::UNDEFINED,
        })
    })
}

/// A property's key while it is serialized: its string is made only for a
/// `toJSON` or a replacer to get.
#[derive(Clone, Copy)]
enum PKey {
    Str(Value),
    /// An array's index (an array-like's may be past an element's).
    Num(f64),
    Name(Atom),
}

impl PKey {
    fn string(self, vm: &mut Vm) -> Value {
        match self {
            PKey::Str(s) => s,
            PKey::Num(i) => vm.mu().new_string(&to_string_units(Value::number(i))).v(),
            PKey::Name(a) => vm.atom_string(a),
        }
    }

    fn get(self, vm: &mut Vm, holder: Value) -> Result<Fresh<'_>> {
        match self {
            PKey::Str(s) => vm.get_keyed_b(holder, s),
            PKey::Num(i) => vm.get_keyed_b(holder, Value::number(i)),
            PKey::Name(a) => vm.get_atom_b(holder, a),
        }
    }
}

fn push_ascii(out: &mut Vec<u16>, s: &str) {
    out.extend(s.bytes().map(u16::from));
}

/// SerializeJSONProperty: `holder[key]` as JSON appended to `out`; false
/// if it has none (`undefined`, a function).
fn property(vm: &mut Vm, st: &mut Stringify, key: Value, holder: Value, out: &mut Vec<u16>) -> Result<bool> {
    // take: given at once to the next call.
    let v = vm.get_keyed_b(holder, key)?.take();
    value(vm, st, PKey::Str(key), holder, v, out)
}

/// [`property`] from where `holder[key]` was read: `v`. An array's
/// elements and a plain object's data properties are read where they
/// are, and everything is written to `out` as it comes (a 1 MiB array of
/// small integers made a key string, a part and its copy for each: 19
/// times V8's time).
#[inline]
fn value(vm: &mut Vm, st: &mut Stringify, key: PKey, holder: Value, v: Value, out: &mut Vec<u16>) -> Result<bool> {
    // (A primitive with no replacer, no `toJSON` to look up: written, no
    // JS run, nothing to root.)
    if st.replacer.is_none() {
        if v.is_int32() {
            push_int(out, v.as_i32_unchecked());
            return Ok(true);
        }
        if !v.is_cell() || string_len(v).is_some() {
            if let Some(r) = primitive(v, out) {
                return r;
            }
            // (`undefined`: not written.)
            if v.is_undefined() {
                return Ok(false);
            }
        }
    }
    value_rooted(vm, st, key, holder, v, out)
}

/// A null, boolean, string or number `v` written to `out` (`None` for
/// anything else).
#[inline(always)]
fn primitive(v: Value, out: &mut Vec<u16>) -> Option<Result<bool>> {
    if v.is_null() {
        push_ascii(out, "null");
        return Some(Ok(true));
    }
    if v.is_bool() {
        push_ascii(out, if v == Value::TRUE { "true" } else { "false" });
        return Some(Ok(true));
    }
    if let Some(n) = string_len(v) {
        // (Past the longest string: thrown before a long string's units are
        // read.)
        if let Err(e) = check_string_len(out.len() + n + 2) {
            return Some(Err(e));
        }
        if let Err(e) = quote(string_units(v).unwrap(), out) {
            return Some(Err(e));
        }
        return Some(Ok(true));
    }
    if let Some(d) = v.as_number() {
        if v.is_int32() {
            push_ascii(out, &crate::vm::display_raw(v));
        } else if d.is_finite() {
            push_ascii(out, crate::vm::number_ascii(d).as_str());
        } else {
            push_ascii(out, "null");
        }
        return Some(Ok(true));
    }
    None
}

/// An int32's digits appended to `out`.
#[inline(always)]
fn push_int(out: &mut Vec<u16>, n: i32) {
    let mut b = [0u8; 11];
    let mut n = n as i64;
    let neg = n < 0;
    n = n.abs();
    let mut i = b.len();
    loop {
        i -= 1;
        b[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    if neg {
        i -= 1;
        b[i] = b'-';
    }
    out.extend(b[i..].iter().map(|&c| c as u16));
}

/// [`value`] of anything else: the value, maybe a getter's or a call's
/// only, rooted while it is serialized, and what is pushed for it then.
fn value_rooted(
    vm: &mut Vm,
    st: &mut Stringify,
    key: PKey,
    holder: Value,
    mut v: Value,
    out: &mut Vec<u16>,
) -> Result<bool> {
    // (Each level of nesting goes through here: an object's members, a
    // replacer's or `toJSON`'s new object, an int a replacer replaced.)
    check_native_stack(vm)?;
    let sc = Scope::new(vm);
    // (What `sc` roots already: not rooted again below.)
    let mut rooted = Value::UNDEFINED;
    if v.is_int32() {
        if let Some(r) = st.replacer {
            let k = key.string(vm);
            v = vm.call_b(r, holder, &[k, v])?.take();
        }
        if v.is_int32() {
            push_int(out, v.as_i32_unchecked());
            return Ok(true);
        }
    } else {
        if is_object(v) || crate::bigint::is_bigint(v) {
            // (Maybe a getter's new object, the receiver of a proxy's
            // trap on its prototype chain: rooted across the trap's
            // lookup.)
            let a = st.a_to_json;
            let held = sc.root(v);
            rooted = v;
            // take: checked, then given at once to the call.
            let f = vm.get_atom_b(held.v(), a)?.take();
            if is_callable(f) {
                let k = key.string(vm);
                v = vm.call_b(f, held.v(), &[k])?.take();
            }
        }
        if let Some(r) = st.replacer {
            let k = key.string(vm);
            v = vm.call_b(r, holder, &[k, v])?.take();
        }
    }
    if let Some(p) = wrapped(v) {
        if p.is_number() {
            v = Value::number(to_number(v));
        } else if is_string(p) {
            let u = to_string_units(v);
            v = vm.mu().new_string(&u).v();
        } else if !crate::symbol::is_symbol(p) {
            // (A boolean's or a BigInt's; a symbol's stays an object.)
            v = p;
        }
        if vm.conv_failed() {
            return Err(vm.take_conv_error());
        }
    }
    if is_raw_json(v) {
        let a_raw = vm.intern_name("rawJSON");
        let raw = vm.get_atom_b(v, a_raw)?;
        // (Past the longest string: thrown before a long text is read.)
        check_string_len(out.len() + string_len(raw.peek()).unwrap_or(0))?;
        out.extend_from_slice(&to_string_units(raw.peek()));
        if vm.conv_failed() {
            return Err(vm.take_conv_error());
        }
        check_string_len(out.len())?;
        return Ok(true);
    }
    if let Some(r) = primitive(v, out) {
        return r;
    }
    if crate::bigint::is_bigint(v) {
        return Err(Error::type_error("Do not know how to serialize a BigInt"));
    }
    if !is_object(v) || is_callable(v) {
        return Ok(false);
    }
    if st.stack.contains(&v.to_bits()) {
        return Err(Error::type_error("Converting circular structure to JSON"));
    }
    st.stack.push(v.to_bits());
    if v != rooted {
        sc.root(v);
    }
    let stepback = st.indent.len();
    let gap = !st.gap.is_empty();
    if gap {
        let Stringify { indent, gap, .. } = st;
        indent.extend_from_slice(gap);
    }
    let o = Obj::of(v);
    let array = crate::proxy::is_array(vm, v)?;
    // The units `out` gets after a part: the closing bracket, with a gap
    // after a newline and the indentation. `out` with them is checked
    // against the longest string after each part.
    let tail = if gap { 2 + stepback } else { 1 };
    // Before a part: `,` after another, and with a gap a newline and the
    // indentation.
    let lead = |st: &Stringify, out: &mut Vec<u16>, any: bool| {
        if any {
            out.push(b',' as u16);
        }
        if gap {
            out.push(b'\n' as u16);
            out.extend_from_slice(&st.indent);
        }
    };
    let mut any = false;
    out.push(if array { b'[' } else { b'{' } as u16);
    if array {
        let len = vm.length_of(v)?;
        let mut i = 0.0;
        while i < len {
            lead(st, out, any);
            // (An array's element there, not a hole: no code runs.)
            let own = {
                (o.class() == Class::Array && i < o.elems_len() as f64)
                    .then(|| o.elem(i as usize))
                    .filter(|&e| e != Value::EMPTY)
            };
            let e = match own {
                Some(e) => e,
                None => vm.get_keyed_b(v, Value::number(i))?.take(),
            };
            if !value(vm, st, PKey::Num(i), v, e, out)? {
                push_ascii(out, "null");
            }
            any = true;
            check_string_len(out.len() + tail)?;
            i += 1.0;
        }
    } else {
        // (With its slot in the shape, of a plain object's name.)
        let keys: Vec<(PKey, u32)> = match &st.keys {
            Some(k) => k.iter().map(|&k| (PKey::Str(k), u32::MAX)).collect(),
            None if vm.proxies_exist && crate::proxy::is_proxy(vm, o) => {
                let mut ks = Vec::new();
                for key in crate::proxy::enumerable_own_keys(vm, o)? {
                    let s = vm.mu().key_string(key).root(&sc);
                    ks.push((PKey::Str(s.v()), u32::MAX));
                }
                ks
            }
            None if vm.plain_named(o) => {
                let s = o.shape().live();
                let slots = vm.listed_slots(o, false, false).unwrap_or_default();
                slots
                    .into_iter()
                    .map(|k| {
                        let name = s.keys()[k as usize];
                        // (While a `toJSON` deletes it and collects.)
                        vm.hold_atom(name);
                        (PKey::Name(name), k)
                    })
                    .collect()
            }
            None => {
                let mut ks = Vec::new();
                for (key, enumerable) in vm.own_keys(o) {
                    if enumerable {
                        ks.push(match key {
                            Key::Index(i) => (PKey::Num(i as f64), u32::MAX),
                            Key::Name(a) => {
                                vm.hold_atom(a);
                                (PKey::Name(a), u32::MAX)
                            }
                        });
                    }
                }
                ks
            }
        };
        for (k, slot) in keys {
            let mark = out.len();
            lead(st, out, any);
            match k {
                PKey::Str(s) => quote(string_units(s).unwrap(), out)?,
                PKey::Num(i) => {
                    out.push(b'"' as u16);
                    push_ascii(out, &crate::vm::display_raw(Value::number(i)));
                    out.push(b'"' as u16);
                }
                PKey::Name(a) => {
                    let name = vm.atom_name(a);
                    if name.bytes().all(|b| (0x20..0x80).contains(&b) && b != b'"' && b != b'\\') {
                        out.push(b'"' as u16);
                        push_ascii(out, name);
                        out.push(b'"' as u16);
                    } else {
                        // (Its lone surrogates mapped back: see `property_key`.)
                        let mut u = Vec::new();
                        crate::js::lex::string_units(name, &mut u);
                        quote(&u, out)?;
                    }
                }
            }
            out.push(b':' as u16);
            if gap {
                out.push(b' ' as u16);
            }
            // (The data property that is still at the name's slot.)
            let own = match k {
                PKey::Name(a) => {
                    let s = o.shape().live();
                    (s.keys().get(slot as usize) == Some(&a) && s.attrs()[slot as usize] & ACCESSOR == 0)
                        .then(|| o.slot_value(s.location(slot)))
                }
                _ => None,
            };
            let pv = match own {
                Some(pv) => pv,
                None => k.get(vm, v)?.take(),
            };
            if value(vm, st, k, v, pv, out)? {
                any = true;
                check_string_len(out.len() + tail)?;
            } else {
                out.truncate(mark);
            }
        }
    }
    st.indent.truncate(stepback);
    if any && gap {
        out.push(b'\n' as u16);
        out.extend_from_slice(&st.indent);
    }
    out.push(if array { b']' } else { b'}' } as u16);
    st.stack.pop();
    Ok(true)
}

/// QuoteJSONString; a RangeError past the longest string (an escape is
/// up to 6 units of one: the escaped length counted first if it could
/// be past, before anything is written).
fn quote(u: &[u16], out: &mut Vec<u16>) -> Result<()> {
    if out.len() + 6 * u.len() + 2 > crate::vm::MAX_STRING_LEN {
        check_string_len(out.len() + quoted_len(u))?;
    }
    let hex = |out: &mut Vec<u16>, c: u16| {
        push_ascii(out, "\\u");
        out.extend((0..4).rev().map(|d| b"0123456789abcdef"[(c >> (4 * d)) as usize & 15] as u16));
    };
    // (What is written as it is.)
    let plain = |c: u16| c >= 0x20 && c != 0x22 && c != 0x5C && !(0xD800..0xE000).contains(&c);
    out.reserve(u.len() + 2);
    out.push(b'"' as u16);
    let mut i = 0;
    while i < u.len() {
        let run = u[i..].iter().position(|&c| !plain(c)).unwrap_or(u.len() - i);
        out.extend_from_slice(&u[i..i + run]);
        i += run;
        let Some(&c) = u.get(i) else { break };
        match c {
            0x22 => push_ascii(out, "\\\""),
            0x5C => push_ascii(out, "\\\\"),
            0x08 => push_ascii(out, "\\b"),
            0x0C => push_ascii(out, "\\f"),
            0x0A => push_ascii(out, "\\n"),
            0x0D => push_ascii(out, "\\r"),
            0x09 => push_ascii(out, "\\t"),
            _ if c < 0x20 => hex(out, c),
            // A lone surrogate is escaped; a pair is kept.
            _ if c < 0xDC00 && i + 1 < u.len() && (0xDC00..0xE000).contains(&u[i + 1]) => {
                out.push(c);
                out.push(u[i + 1]);
                i += 1;
            }
            _ => hex(out, c),
        }
        i += 1;
    }
    out.push(b'"' as u16);
    Ok(())
}

/// The units [`quote`] writes for `u`.
fn quoted_len(u: &[u16]) -> usize {
    let mut n = 2;
    let mut i = 0;
    while i < u.len() {
        let c = u[i];
        n += match c {
            0x22 | 0x5C | 0x08 | 0x0C | 0x0A | 0x0D | 0x09 => 2,
            _ if c < 0x20 => 6,
            0xD800..0xDC00 if i + 1 < u.len() && (0xDC00..0xE000).contains(&u[i + 1]) => {
                i += 1;
                2
            }
            0xD800..0xE000 => 6,
            _ => 1,
        };
        i += 1;
    }
    n
}

/// `JSON.parse(text, reviver)`.
fn json_parse(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    // (No cell moves meanwhile: what it serializes or revives is held in
    // Rust structures, objects by address, see `Vm::unmovable`.)
    vm.unmovable += 1;
    let r = json_parse_(vm, this, &a);
    vm.unmovable -= 1;
    r
}

fn json_parse_(vm: &mut Vm, _: Value, a: &[Value]) -> Result<Value> {
    let u = to_string_units(arg(&a, 0));
    if vm.conv_failed() {
        return Err(vm.take_conv_error());
    }
    let reviver = arg(&a, 1);
    if !is_callable(reviver) {
        return parse_text(vm, &u, false).map(|(v, _)| v);
    }
    vm.handle_scope(|vm| {
        // (The records' values in `vm.handles`, their copies valid in this
        // handle scope, where no cell moves.)
        let (v, record) = parse_text(vm, &u, true)?;
        let sc = Scope::new(vm);
        let op = object_value(vm.object_prototype);
        let root = vm.mu().new_plain(op).root(&sc);
        let empty = vm.intern_name("");
        vm.create_data_property(root.v(), Key::Name(empty), v)?;
        let key = vm.mu().new_string(&[]).root(&sc);
        let a_source = vm.intern_name("source");
        internalize(vm, reviver, root.v(), key.v(), Some(&record), &u, a_source).map(Fresh::take)
    })
}

/// `u` parsed as a whole JSON text (a JSON module's).
#[inline(always)]
pub(crate) fn parse_json<'v>(vm: &'v mut Vm, u: &[u16]) -> Result<Fresh<'v>> {
    parse_json_raw(vm, u).map(Fresh::new)
}

fn parse_json_raw(vm: &mut Vm, u: &[u16]) -> Result<Value> {
    parse_text(vm, u, false).map(|(v, _)| v)
}

/// `u` parsed as a whole JSON text; with `track`, its values' records too
/// (each one rooted in `vm.handles` while the caller's scope lasts).
fn parse_text(vm: &mut Vm, u: &[u16], track: bool) -> Result<(Value, Record)> {
    let mut p = Parser { u, i: 0, track, records: Vec::new() };
    let v = p.value(vm)?;
    p.space();
    if p.i != u.len() {
        return Err(p.error());
    }
    let r = p.records.pop().unwrap_or(Record { value: v.peek(), kind: RecordKind::None });
    Ok((v.peek(), r))
}

/// A JSON Parse Record: the value a piece of the text made, and where the
/// text was (a primitive's source) or its elements' or entries' records.
struct Record {
    value: Value,
    kind: RecordKind,
}

enum RecordKind {
    /// Not tracked.
    None,
    /// A primitive, from `start` to `end` in the text.
    Source(usize, usize),
    Elements(Vec<Record>),
    /// By key; the last of a duplicated one.
    Entries(crate::jit::HashMap<Vec<u16>, Record>),
}

/// Dropped by a loop, not recursing into the elements' and entries'
/// records: the text may nest as deep as the heap allows (a million
/// levels overflowed the native stack).
impl Drop for Record {
    fn drop(&mut self) {
        fn children(k: &mut RecordKind, out: &mut Vec<Record>) {
            match std::mem::replace(k, RecordKind::None) {
                RecordKind::Elements(es) => out.extend(es),
                RecordKind::Entries(es) => out.extend(es.into_values()),
                RecordKind::None | RecordKind::Source(..) => {}
            }
        }
        let mut left = Vec::new();
        children(&mut self.kind, &mut left);
        while let Some(mut r) = left.pop() {
            children(&mut r.kind, &mut left);
        }
    }
}

/// InternalizeJSONProperty: `holder[name]` revived, its properties first;
/// `record` what the parse made there, if anything: while `holder[name]`
/// is still that, the reviver gets a primitive's source text in its
/// third argument, `{ source }`.
#[inline(always)]
fn internalize<'v>(
    vm: &'v mut Vm,
    reviver: Value,
    holder: Value,
    name: Value,
    record: Option<&Record>,
    text: &[u16],
    a_source: crate::object::Atom,
) -> Result<Fresh<'v>> {
    internalize_raw(vm, reviver, holder, name, record, text, a_source).map(Fresh::new)
}

#[allow(clippy::too_many_arguments)]
fn internalize_raw(
    vm: &mut Vm,
    reviver: Value,
    holder: Value,
    name: Value,
    record: Option<&Record>,
    text: &[u16],
    a_source: crate::object::Atom,
) -> Result<Value> {
    check_native_stack(vm)?;
    // (Both held across the reviver's calls below: rooted.)
    let sc = Scope::new(vm);
    let v = vm.get_keyed_b(holder, name)?.root(&sc).v();
    let op = object_value(vm.object_prototype);
    let context = vm.mu().new_plain(op).root(&sc);
    internalize_value(vm, reviver, holder, name, v, context.v(), record, text, a_source).map(Fresh::take)
}

/// [`internalize`] of `v`, `holder[name]` as read, with its `context`.
#[inline(always)]
fn internalize_value<'v>(
    vm: &'v mut Vm,
    reviver: Value,
    holder: Value,
    name: Value,
    v: Value,
    context: Value,
    record: Option<&Record>,
    text: &[u16],
    a_source: crate::object::Atom,
) -> Result<Fresh<'v>> {
    internalize_value_raw(vm, reviver, holder, name, v, context, record, text, a_source).map(Fresh::new)
}

#[allow(clippy::too_many_arguments)]
fn internalize_value_raw(
    vm: &mut Vm,
    reviver: Value,
    holder: Value,
    name: Value,
    v: Value,
    context: Value,
    record: Option<&Record>,
    text: &[u16],
    a_source: crate::object::Atom,
) -> Result<Value> {
    let record = record.filter(|r| crate::props::same_value(r.value, v));
    if let Some(&Record { kind: RecordKind::Source(start, end), .. }) = record
        && !is_object(v)
    {
        let sc_source = Scope::new(vm);
        let source = vm.mu().new_string(&text[start..end]).root(&sc_source);
        vm.create_data_property(context, Key::Name(a_source), source.v())?;
    }
    if is_object(v) {
        let o = Obj::of(v);
        let array = crate::proxy::is_array(vm, v)?;
        let keys: Vec<Key> = if array {
            let len = vm.length_of(v)?;
            (0..len as u32).map(Key::Index).collect()
        } else if crate::proxy::is_proxy(vm, o) {
            crate::proxy::enumerable_own_keys(vm, o)?
        } else {
            vm.own_keys(o).into_iter().filter(|&(_, e)| e).map(|(k, _)| k).collect()
        };
        for k in keys {
            let ks = vm.key_string(k);
            let child = match (record.map(|r| &r.kind), k) {
                (Some(RecordKind::Elements(es)), Key::Index(i)) if array => es.get(i as usize),
                (Some(RecordKind::Entries(es)), _) if !array => string_units(ks).and_then(|u| es.get(u)),
                _ => None,
            };
            // (The key across its value's revival; the reviver's new value
            // maybe, held in `d` across a proxy's trap lookup.)
            let step = Scope::new(vm);
            let ks = step.root(ks);
            let nv = internalize(vm, reviver, v, ks.v(), child, text, a_source)?.root(&step).v();
            // (A proxy's traps, and what they throw; a property that can't
            // be deleted or defined stays.)
            if nv.is_undefined() {
                crate::proxy::delete(vm, o, k)?;
            } else {
                let d = crate::props::Desc::data(nv, true, true, true);
                crate::proxy::define_property(vm, o, k, &d)?;
            }
        }
    }
    vm.call_b(reviver, holder, &[name, v, context]).map(Fresh::take)
}

/// Whether `v` is a `JSON.rawJSON` object.
fn is_raw_json(v: Value) -> bool {
    // (A mapped `arguments` object's `MAPPED` is the bit too: it is never
    // frozen.)
    let both = RAW_JSON | crate::object::FROZEN;
    is_object(v) && (Obj::of(v).class() == Class::Plain && Obj::of(v).flags() & both == both)
}

/// `JSON.rawJSON(text)`: a frozen null-prototype object whose `rawJSON`
/// is `text`, which `stringify` writes as it is: a primitive's JSON text,
/// without whitespace around it.
fn json_raw_json(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let u = to_string_units(arg(&a, 0));
    if vm.conv_failed() {
        return Err(vm.take_conv_error());
    }
    let bad_end = |c: Option<&u16>| c.is_none_or(|&c| matches!(c, 0x09 | 0x0A | 0x0D | 0x20));
    if bad_end(u.first()) || bad_end(u.last()) || matches!(u[0], 0x5B | 0x7B) {
        return Err(Error::new_syntax("JSON.rawJSON: not a primitive's JSON text"));
    }
    parse_text(vm, &u, false)?;
    let sc_o = Scope::new(vm);
    let o = vm.mu().new_plain(Value::NULL).root(&sc_o);
    let sc_s = Scope::new(vm);
    let s = vm.mu().new_string(&u).root(&sc_s);
    let a_raw = vm.intern_name("rawJSON");
    vm.create_data_property(object_value(o.obj().ptr()), Key::Name(a_raw), s.v())?;
    unsafe { (*o.obj().ptr()).flags |= RAW_JSON };
    vm.seal(o.obj(), true);
    Ok(object_value(o.obj().ptr()))
}

fn json_is_raw_json(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    Ok(Value::from_bool(is_raw_json(arg(&a, 0))))
}

struct Parser<'a> {
    u: &'a [u16],
    i: usize,
    /// Whether to make each value's [`Record`]: each one parsed is pushed
    /// on `records`, an array's or object's taking its elements' or
    /// entries' off.
    track: bool,
    records: Vec<Record>,
}

/// An array or object the parser is in (see [`Parser::value_raw`]).
struct Open<'a> {
    v: Value,
    obj: bool,
    /// An object's: the key of the value being parsed.
    key: Option<std::borrow::Cow<'a, [u16]>>,
    /// An array's: its elements so far.
    n: usize,
    /// Where its values' records start (if tracking), and an object's
    /// keys, in order.
    base: usize,
    keys: Vec<Vec<u16>>,
}

/// A property's name in the text as a key (`Vm::to_key` of its string).
fn property_key(vm: &mut Vm, k: &[u16]) -> Key {
    if let Some(i) = crate::vm::canonical_index(k) {
        return Key::Index(i);
    }
    let mut b = [0u8; 64];
    if k.len() <= b.len() && k.iter().all(|&c| c < 0x80) {
        k.iter().zip(&mut b).for_each(|(&c, b)| *b = c as u8);
        return Key::Name(vm.intern_name(std::str::from_utf8(&b[..k.len()]).unwrap_or("")));
    }
    Key::Name(vm.intern_name(&crate::js::lex::units_to_string(k)))
}

impl<'a> Parser<'a> {
    fn error(&self) -> Error {
        Error::new_syntax(format!("Unexpected token in JSON at position {}", self.i))
    }

    fn space(&mut self) {
        while self.i < self.u.len() && matches!(self.u[self.i], 0x20 | 0x09 | 0x0A | 0x0D) {
            self.i += 1;
        }
    }

    fn peek(&self) -> Option<u16> {
        self.u.get(self.i).copied()
    }

    fn eat(&mut self, c: u8) -> bool {
        self.space();
        if self.peek() == Some(c as u16) {
            self.i += 1;
            true
        } else {
            false
        }
    }

    fn word(&mut self, w: &str, v: Value) -> Result<Value> {
        let rest = &self.u[self.i..];
        if rest.len() >= w.len() && w.bytes().zip(rest).all(|(b, &c)| b as u16 == c) {
            self.i += w.len();
            Ok(v)
        } else {
            Err(self.error())
        }
    }

    /// A value; if tracking, its record pushed (its value rooted).
    #[inline(always)]
    fn value<'v>(&mut self, vm: &'v mut Vm) -> Result<Fresh<'v>> {
        self.value_raw(vm).map(Fresh::new)
    }

    /// [`Parser::value`]'s: a loop over the text, the arrays and objects
    /// open on a stack of its own, not a call per level. So the depth is
    /// the heap's to bound, not the native stack's: recursing, 3,400
    /// levels exhausted it (V8, SpiderMonkey and JSC parse 200,000).
    /// (Their values held raw in the stack, a `Vec`: parsing only
    /// allocates, nothing collects.)
    fn value_raw(&mut self, vm: &mut Vm) -> Result<Value> {
        let mut open: Vec<Open<'a>> = Vec::new();
        loop {
            self.space();
            let start = self.i;
            // A value made whole: a primitive or an empty container; else
            // a container opened, and on to its first value.
            let mut v = match self.peek().map(|c| c as u8 as char) {
                Some('{') if self.peek() < Some(128) => {
                    self.i += 1;
                    let o = {
                        let arg = object_value(vm.object_prototype);
                        vm.mu().new_plain(arg).v()
                    };
                    if self.eat(b'}') {
                        self.made_container(vm, o, self.records.len(), Some(Vec::new()))
                    } else {
                        let key = self.key()?;
                        open.push(Open {
                            v: o,
                            obj: true,
                            key: Some(key),
                            n: 0,
                            base: self.records.len(),
                            keys: Vec::new(),
                        });
                        continue;
                    }
                }
                Some('[') if self.peek() < Some(128) => {
                    self.i += 1;
                    // take: parsing only allocates, nothing collects (the
                    // open containers are held in `open`, see above).
                    let arr = vm.mu().new_array().v();
                    if self.eat(b']') {
                        self.made_container(vm, arr, self.records.len(), None)
                    } else {
                        open.push(Open {
                            v: arr,
                            obj: false,
                            key: None,
                            n: 0,
                            base: self.records.len(),
                            keys: Vec::new(),
                        });
                        continue;
                    }
                }
                Some('"') if self.peek() < Some(128) => {
                    let s = self.string()?;
                    // take: parsing only allocates: nothing collects before
                    // it is stored into its container.
                    let v = vm.mu().new_string(&s).v();
                    self.made_primitive(vm, v, start)
                }
                Some('t') if self.peek() < Some(128) => {
                    let v = self.word("true", Value::TRUE)?;
                    self.made_primitive(vm, v, start)
                }
                Some('f') if self.peek() < Some(128) => {
                    let v = self.word("false", Value::FALSE)?;
                    self.made_primitive(vm, v, start)
                }
                Some('n') if self.peek() < Some(128) => {
                    let v = self.word("null", Value::NULL)?;
                    self.made_primitive(vm, v, start)
                }
                Some('-' | '0'..='9') if self.peek() < Some(128) => {
                    let v = self.number()?;
                    self.made_primitive(vm, v, start)
                }
                _ => return Err(self.error()),
            };
            // `v` into the innermost container open, and that one, if it
            // ends there, into the next.
            loop {
                let Some(c) = open.last_mut() else { return Ok(v) };
                let ends = if c.obj {
                    let k = c.key.take().expect("an object's value comes after its key");
                    // (A name the object has, stored in its slot, a new
                    // one added: no string of it, no descriptor.)
                    match property_key(vm, &k) {
                        Key::Name(a) => {
                            let ob = Obj::of(c.v);
                            match ob.shape().live().lookup(a) {
                                Some(slot) => vm.store_field(ob, slot, v),
                                None => {
                                    vm.add_property_keyed(ob, a, v);
                                }
                            }
                        }
                        key => vm.create_data_property(c.v, key, v)?,
                    }
                    if self.track {
                        c.keys.push(k.into_owned());
                    }
                    if self.eat(b'}') {
                        true
                    } else if self.eat(b',') {
                        c.key = Some(self.key()?);
                        false
                    } else {
                        return Err(self.error());
                    }
                } else {
                    let ao = Obj::of(c.v);
                    // (Pushed: traced from here on.)
                    vm.reserve_elems(ao, c.n + 1);
                    vm.store_element(ao, c.n, v);
                    c.n += 1;
                    // SAFETY: within the capacity `reserve_elems` made above.
                    unsafe { ao.set_elems_len(c.n as u32) };
                    if self.eat(b']') {
                        true
                    } else if self.eat(b',') {
                        false
                    } else {
                        return Err(self.error());
                    }
                };
                if !ends {
                    break;
                }
                let c = open.pop().expect("the container just ended");
                v = self.made_container(vm, c.v, c.base, c.obj.then_some(c.keys));
            }
        }
    }

    /// An object's next key and its `:`.
    #[inline(always)]
    fn key(&mut self) -> Result<std::borrow::Cow<'a, [u16]>> {
        self.space();
        let k = self.string()?;
        if !self.eat(b':') {
            return Err(self.error());
        }
        Ok(k)
    }

    /// `v`, a primitive from `start` to here in the text: if tracking,
    /// its record pushed.
    #[inline(always)]
    fn made_primitive(&mut self, vm: &mut Vm, v: Value, start: usize) -> Value {
        if self.track {
            if v.is_cell() {
                vm.handles.push(v);
            }
            self.records.push(Record { value: v, kind: RecordKind::Source(start, self.i) });
        }
        v
    }

    /// `v`, an array (`keys` none) or an object (its entries' `keys`)
    /// whose values' records were pushed from `base` on: if tracking, its
    /// record pushed, those taken off into it.
    fn made_container(&mut self, vm: &mut Vm, v: Value, base: usize, keys: Option<Vec<Vec<u16>>>) -> Value {
        if self.track {
            vm.handles.push(v);
            let kind = match keys {
                Some(keys) => RecordKind::Entries(keys.into_iter().zip(self.records.split_off(base)).collect()),
                None => RecordKind::Elements(self.records.split_off(base)),
            };
            self.records.push(Record { value: v, kind });
        }
        v
    }

    /// A JSON number: `-? int frac? exp?`, `int` without leading zeros.
    fn number(&mut self) -> Result<Value> {
        let start = self.i;
        let at = |p: &Self| p.u.get(p.i).copied().map(|c| c as u8 as char).filter(|_| p.u[p.i] < 128);
        if at(self) == Some('-') {
            self.i += 1;
        }
        match at(self) {
            Some('0') => self.i += 1,
            Some('1'..='9') => {
                while matches!(at(self), Some('0'..='9')) {
                    self.i += 1;
                }
            }
            _ => return Err(self.error()),
        }
        if at(self) == Some('.') {
            self.i += 1;
            if !matches!(at(self), Some('0'..='9')) {
                return Err(self.error());
            }
            while matches!(at(self), Some('0'..='9')) {
                self.i += 1;
            }
        }
        if matches!(at(self), Some('e' | 'E')) {
            self.i += 1;
            if matches!(at(self), Some('+' | '-')) {
                self.i += 1;
            }
            if !matches!(at(self), Some('0'..='9')) {
                return Err(self.error());
            }
            while matches!(at(self), Some('0'..='9')) {
                self.i += 1;
            }
        }
        let t = &self.u[start..self.i];
        // (A short integer: its digits' value.)
        if t.len() <= 9 && t.iter().all(|&c| c != b'.' as u16 && c | 0x20 != b'e' as u16) {
            let neg = t[0] == b'-' as u16;
            let n = t[neg as usize..].iter().fold(0i32, |n, &c| n * 10 + (c - b'0' as u16) as i32);
            return Ok(if !neg {
                Value::from_i32(n)
            } else if n == 0 {
                Value::number(-0.0)
            } else {
                Value::from_i32(-n)
            });
        }
        let mut b = [0u8; 64];
        let parsed = if t.len() <= b.len() {
            t.iter().zip(&mut b).for_each(|(&c, b)| *b = c as u8);
            std::str::from_utf8(&b[..t.len()]).ok().and_then(|s| s.parse::<f64>().ok())
        } else {
            String::from_utf16_lossy(t).parse::<f64>().ok()
        };
        parsed.map(Value::number).ok_or_else(|| self.error())
    }

    /// A string's units: the text's own where it has no escape.
    fn string(&mut self) -> Result<std::borrow::Cow<'a, [u16]>> {
        if self.peek() != Some(b'"' as u16) {
            return Err(self.error());
        }
        self.i += 1;
        let u = self.u;
        let run = u[self.i..].iter().position(|&c| c == 0x22 || c == 0x5C || c < 0x20).unwrap_or(u.len() - self.i);
        let plain = &u[self.i..self.i + run];
        self.i += run;
        if self.peek() == Some(0x22) {
            self.i += 1;
            return Ok(plain.into());
        }
        let mut out = plain.to_vec();
        loop {
            let Some(c) = self.peek() else { return Err(self.error()) };
            self.i += 1;
            match c {
                0x22 => return Ok(out.into()),
                0x5C => {
                    let Some(e) = self.peek() else { return Err(self.error()) };
                    self.i += 1;
                    out.push(match e as u8 {
                        b'"' if e < 128 => 0x22,
                        b'\\' if e < 128 => 0x5C,
                        b'/' if e < 128 => 0x2F,
                        b'b' if e < 128 => 0x08,
                        b'f' if e < 128 => 0x0C,
                        b'n' if e < 128 => 0x0A,
                        b'r' if e < 128 => 0x0D,
                        b't' if e < 128 => 0x09,
                        b'u' if e < 128 => {
                            let h = self.u.get(self.i..self.i + 4).ok_or_else(|| self.error())?;
                            if !h.iter().all(|&c| c < 128 && (c as u8).is_ascii_hexdigit()) {
                                return Err(self.error());
                            }
                            let s = String::from_utf16_lossy(h);
                            self.i += 4;
                            u16::from_str_radix(&s, 16).map_err(|_| self.error())?
                        }
                        _ => return Err(self.error()),
                    });
                }
                _ if c < 0x20 => return Err(self.error()),
                _ => out.push(c),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn handles(vm: &mut Vm, _: Value, _: Args<'_>) -> Result<Value> {
        Ok(Value::from_i32(vm.handles.len() as i32))
    }

    /// A replacer's keys, rooted while it runs, are left when it returns,
    /// with its result or its error: none piles up in `vm.handles` over a
    /// run's calls.
    #[test]
    fn stringify_leaves_no_handle() {
        let mut vm = Vm::new();
        let g = Obj::of(object_value(vm.global));
        vm.define_natives(g, &[("handles", handles, 0)]);
        let m = crate::js::compile(
            r#"var n = new Number(2); n.valueOf = function () { throw 1; };
            var x = { a: 1, b: 2 }, before = handles();
            for (var i = 0; i < 100; i++) {
                JSON.stringify(x, ["a", "b", 3, new String("c")]);
                try { JSON.stringify(x, ["a", "b"], n); } catch (e) {}
            }
            handles() - before"#,
        )
        .unwrap();
        assert_eq!(vm.run_raw(&m).map(|v| v.as_number()), Ok(Some(0.0)));
    }
}
