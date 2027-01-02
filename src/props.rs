//! The property model past plain data properties, for `Object`'s functions
//! (installed by [`install`]): property descriptors, elements with
//! attributes, extensibility, and the own properties objects have without
//! a slot for them (an array's `length`, a function's `length` and `name`,
//! a string's characters).
//!
//! An element with attributes other than a plain data property's (or an
//! accessor at an index) is kept as a named property under its decimal
//! string, with the object's `SPARSE` flag set, as far keys are
//! (`Vm::set_keyed`); its element slot, if within the elements, is a hole.
//! The object then gets a unique shape no value's store fits
//! ([`Vm::slow_elements`]), so that every element store takes the runtime
//! path, which looks such properties up. Attributes all elements share
//! are the object's flags (`SEALED`, `FROZEN`, from `Object.seal` and
//! `Object.freeze`), as is an array's read-only `length`.

use crate::object::Obj;
use crate::raw::{Live, ObjectPtr};
use std::cell::Cell;

use crate::brand::{Args, Fresh, RootedDesc, Scope};
use crate::interp::{strict_equals, to_boolean, to_number};
use crate::object::{
    ACCESSOR, Atom, Class, DONT_DELETE, DONT_ENUM, FN_LENGTH_DELETED, FN_NAME_DELETED, FROZEN, FieldType,
    LENGTH_READ_ONLY, NOT_EXTENSIBLE, READ_ONLY, SEALED, SPARSE, Shape, Slots, as_object, object_value,
};
use crate::value::Value;
use crate::vm::{Error, Key, NO_ELEMENTS, NativeFn, Result, Vm, string_units, wrapped};

/// The key of a shape's transition to the shape objects of it share once
/// made not extensible, sealed or frozen (its attributes byte: the level,
/// see `Vm::fix_shape`). No property has it.
pub(crate) const FIXED_KEY: Atom = Atom(u32::MAX);

/// A property descriptor: each field `None` where the descriptor leaves
/// it out. A property's own ([`Vm::own_property`]) has every field of its
/// kind.
#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct Desc {
    pub value: Option<Value>,
    pub get: Option<Value>,
    pub set: Option<Value>,
    pub writable: Option<bool>,
    pub enumerable: Option<bool>,
    pub configurable: Option<bool>,
}

impl Desc {
    pub(crate) fn data(value: Value, writable: bool, enumerable: bool, configurable: bool) -> Desc {
        Desc {
            value: Some(value),
            writable: Some(writable),
            enumerable: Some(enumerable),
            configurable: Some(configurable),
            ..Desc::default()
        }
    }

    pub(crate) fn accessor(get: Value, set: Value, enumerable: bool, configurable: bool) -> Desc {
        Desc {
            get: Some(get),
            set: Some(set),
            enumerable: Some(enumerable),
            configurable: Some(configurable),
            ..Desc::default()
        }
    }

    pub(crate) fn is_accessor(&self) -> bool {
        self.get.is_some() || self.set.is_some()
    }

    /// Its values (`undefined` where it has none), to root.
    pub(crate) fn values(&self) -> [Value; 3] {
        [self.value, self.get, self.set].map(|v| v.unwrap_or(Value::UNDEFINED))
    }

    pub(crate) fn is_data(&self) -> bool {
        self.value.is_some() || self.writable.is_some()
    }

    /// The attributes of a complete descriptor, as a shape keeps them.
    fn attrs(&self) -> u8 {
        let mut a = 0;
        if self.is_accessor() {
            a |= ACCESSOR;
        } else if self.writable != Some(true) {
            a |= READ_ONLY;
        }
        if self.enumerable != Some(true) {
            a |= DONT_ENUM;
        }
        if self.configurable != Some(true) {
            a |= DONT_DELETE;
        }
        a
    }

    /// A complete descriptor from attributes and a slot's value (an
    /// accessor's pair).
    fn from_attrs(attrs: u8, v: Value) -> Desc {
        let (enumerable, configurable) = (attrs & DONT_ENUM == 0, attrs & DONT_DELETE == 0);
        if attrs & ACCESSOR != 0 {
            let pair = Obj::of(v);
            Desc::accessor(pair.elem(0), pair.elem(1), enumerable, configurable)
        } else {
            Desc::data(v, attrs & READ_ONLY == 0, enumerable, configurable)
        }
    }
}

/// SameValue: `===` but NaN is itself and the zeros differ.
pub(crate) fn same_value(a: Value, b: Value) -> bool {
    if let (Some(x), Some(y)) = (a.as_number(), b.as_number()) {
        return if x.is_nan() { y.is_nan() } else { x == y && x.is_sign_negative() == y.is_sign_negative() };
    }
    strict_equals(a, b)
}

/// Whether `v` is callable.
pub(crate) fn is_callable(v: Value) -> bool {
    if !v.is_cell() {
        return false;
    }
    let o = Obj::of(v);
    matches!(o.class(), Class::Function | Class::Native)
        || (o.class() == Class::Host && crate::host_exotic::is_callable_host(o))
}

/// Whether native function object `o` (of class `Native`) has the
/// [[IsHTMLDDA]] internal slot (ECMA-262 B.3.6): test262's
/// `$262.IsHTMLDDA`, which exists only with `js::set_html_dda`.
#[inline]
pub(crate) fn native_is_html_dda(o: Obj) -> bool {
    o.code().live().html_dda
}

/// Whether `v` is an object with the [[IsHTMLDDA]] internal slot.
pub(crate) fn is_html_dda(v: Value) -> bool {
    v.is_cell() && Obj::of(v).class() == Class::Native && native_is_html_dda(Obj::of(v))
}

/// Whether `v` is an object (not a primitive: strings are cells too).
pub(crate) fn is_object(v: Value) -> bool {
    v.is_cell() && !matches!(Obj::of(v).class(), Class::String | Class::Symbol | Class::BigInt)
}

/// The canonical array index `name` is, if any.
pub(crate) fn index_of_name(name: &str) -> Option<u32> {
    let i = name.parse::<u32>().ok()?;
    (i != u32::MAX && i.to_string() == name).then_some(i)
}

impl Vm {
    /// Make `o`'s shape its own (unique), with attributes `attrs` for its
    /// slots if given, and if `no_elements`, one no element store's fast
    /// path fits (see the module docs). Compiled code relying on the old
    /// shape is dropped.
    pub(crate) fn unique_shape(&mut self, o: Obj, attrs: Option<Vec<u8>>, no_elements: bool) {
        self.unique_shape_with(o, attrs, no_elements, true);
    }

    /// `unique_shape`, dropping compiled code relying on the old shape only
    /// if `drop_code`.
    fn unique_shape_with(&mut self, o: Obj, attrs: Option<Vec<u8>>, no_elements: bool, drop_code: bool) {
        self.leave_dictionary(o);
        let s = o.shape().live();
        let same_attrs = attrs.as_ref().is_none_or(|a| a == s.attrs());
        // (With no store's fast path for good: elements typed `Any`, so
        // no store generalizes them, which would give the shape an
        // `elems_code` of a type again, as `elements_transition` does.)
        if s.unique && same_attrs && (!no_elements || s.elems_code.get() == NO_ELEMENTS && s.elems == FieldType::Any) {
            return;
        }
        let is_proto = o.flags() & crate::object::PROTOTYPE != 0;
        let relied = is_proto && !drop_code && self.prototype_relied(o);
        self.shape_left(s);
        let exotic = s.exotic.get();
        let u = Shape {
            class: s.class,
            proto: s.proto,
            capacity: Cell::new(s.capacity.get()),
            slots: match attrs {
                Some(a) if a != s.attrs() => Slots::new(s.keys(), &a, s.fields()).into(),
                _ => s.slots.clone().into(),
            },
            elems: if no_elements { FieldType::Any } else { s.elems },
            elems_code: Cell::new(if no_elements || exotic != 0 { NO_ELEMENTS } else { s.elems_code.get() }),
            family: std::ptr::null(),
            push: Cell::new(std::ptr::null_mut()),
            unique: true,
            fixed: false,
            transitions: Default::default(),
            elem_transitions: Default::default(),
            relied: Cell::new(false),
            left: Cell::new(false),
            lineage_relied: Cell::new(false),
            parent: std::ptr::null(),
            mark: Default::default(),
            traced: Cell::new(0),
            pinned: Cell::new(false),
            dictionary: false,
            proto_relied: Cell::new(0),
            proto_lineage: Cell::new(false),
            ext_store_relied: Cell::new(false),
            from_delete: false,
            exotic: Cell::new(exotic),
        };
        crate::object::set_shape(o.ptr(), self.add_shape(u));
        if !is_proto {
            if drop_code {
                self.bump_code_epoch();
            }
        } else if drop_code {
            self.prototypes_changed();
        } else {
            // (Its named lookups find what they found: compiled code is
            // dropped only if it relied on it, as for any change.)
            self.prototype_reshaped(relied);
        }
    }

    /// Give `o`, made not extensible (`level` 0), sealed (1) or frozen (2),
    /// a shape with attributes `attrs` for its slots if given that no
    /// element store's fast path fits: from a shared shape, its successor
    /// for that level, which every such object of it shares (a transition
    /// under [`FIXED_KEY`]: unique shapes, one each, would never be freed,
    /// see `Vm::sweep_shapes`); else a unique one (`unique_shape`).
    /// Compiled code relying on the old shape is dropped (`shape_left`):
    /// the rest checks shapes, which the new one fails, so for an object
    /// that is no prototype nothing else is (as for any other change of
    /// shape). Dropping all compiled code at each freeze, as before,
    /// recompiled TiddlyWiki's hot functions 417,000 times (it freezes
    /// each tiddler's fields), out of compilations, and more than half
    /// its time ran interpreted.
    fn fix_shape(&mut self, o: Obj, attrs: Option<Vec<u8>>, level: u8) {
        self.leave_dictionary(o);
        let s = o.shape().live();
        let is_proto = o.flags() & crate::object::PROTOTYPE != 0;
        if s.unique {
            return self.unique_shape_with(o, attrs, true, is_proto);
        }
        if s.fixed && attrs.as_ref().is_none_or(|a| a == s.attrs()) {
            return;
        }
        self.shape_left(s);
        let found = self.find_transition(s, FIXED_KEY, level);
        let t = match found {
            Some(t) => t,
            None => {
                let t = self.add_shape(Shape {
                    class: s.class,
                    proto: s.proto,
                    capacity: Cell::new(s.capacity.get()),
                    slots: match attrs {
                        Some(a) if a != s.attrs() => Slots::new(s.keys(), &a, s.fields()).into(),
                        _ => s.slots.clone().into(),
                    },
                    elems: FieldType::Any,
                    elems_code: Cell::new(NO_ELEMENTS),
                    family: std::ptr::null(),
                    push: Cell::new(std::ptr::null_mut()),
                    unique: false,
                    fixed: true,
                    transitions: Default::default(),
                    elem_transitions: Default::default(),
                    relied: Cell::new(false),
                    left: Cell::new(false),
                    lineage_relied: Cell::new(false),
                    parent: std::ptr::null(),
                    mark: Default::default(),
                    traced: Cell::new(0),
                    pinned: Cell::new(false),
                    dictionary: false,
                    proto_relied: Cell::new(0),
                    proto_lineage: Cell::new(false),
                    ext_store_relied: Cell::new(false),
                    from_delete: false,
                    exotic: Cell::new(s.exotic.get()),
                });
                self.add_transition(s, FIXED_KEY, level, t);
                t
            }
        };
        crate::object::set_shape(o.ptr(), t);
        if is_proto {
            self.bump_code_epoch();
        }
    }

    /// A shape as `s` (shared), but no element store's fast path fits it
    /// (its elements typed `Any`, as `unique_shape`'s): for objects made
    /// with it, which compiled code hasn't seen (see
    /// `builtins::mapped_arguments_object`).
    pub(crate) fn no_elements_copy(&mut self, s: *const Shape) -> *const Shape {
        debug_assert!(!s.live().dictionary);
        let s = s.live();
        self.add_shape(Shape {
            class: s.class,
            proto: s.proto,
            capacity: Cell::new(s.capacity.get()),
            slots: s.slots.clone().into(),
            elems: FieldType::Any,
            elems_code: Cell::new(NO_ELEMENTS),
            family: std::ptr::null(),
            push: Cell::new(std::ptr::null_mut()),
            unique: false,
            fixed: false,
            transitions: Default::default(),
            elem_transitions: Default::default(),
            relied: Cell::new(false),
            left: Cell::new(false),
            lineage_relied: Cell::new(false),
            parent: std::ptr::null(),
            mark: Default::default(),
            traced: Cell::new(0),
            pinned: Cell::new(false),
            dictionary: false,
            proto_relied: Cell::new(0),
            proto_lineage: Cell::new(false),
            ext_store_relied: Cell::new(false),
            from_delete: false,
            exotic: Cell::new(s.exotic.get()),
        })
    }

    /// Every element store to `o` takes the runtime path from now on.
    pub(crate) fn slow_elements(&mut self, o: Obj) {
        self.unique_shape(o, None, true);
    }

    /// `slow_elements` for an array going far (see `far`): compiled code
    /// stays. It may store in place into the dense prefix, whose elements
    /// are the array's, but appends and pushes check the shape's
    /// `elems_code`, and the `length` reads and `pop` exit on `FAR`.
    pub(crate) fn far_elements(&mut self, o: Obj) {
        self.unique_shape_with(o, None, true, false);
    }

    /// Array `o`, far until now, given a shape whose elements take the
    /// stores' fast paths again: the array shape moved to its elements'
    /// type if it has no properties, else a unique shape of that type.
    pub(crate) fn dense_elements(&mut self, o: Obj) {
        self.leave_dictionary(o);
        let mut elems = FieldType::None;
        for k in 0..o.elems_len() as usize {
            let v = o.elem(k);
            if v != Value::EMPTY {
                elems = elems.join(FieldType::of(v));
            }
        }
        let s = o.shape().live();
        let root = self.array_shape.live();
        // (A prototype keeps a shape of its own: see `Vm::make_prototype`.)
        if s.keys().is_empty()
            && s.proto == root.proto
            && s.capacity.get() == root.capacity.get()
            && o.flags() & crate::object::PROTOTYPE == 0
        {
            let t = if elems == FieldType::None {
                self.array_shape
            } else {
                self.elements_transition(self.array_shape, elems)
            };
            crate::object::set_shape(o.ptr(), t);
            return;
        }
        let is_proto = o.flags() & crate::object::PROTOTYPE != 0;
        let relied = is_proto && self.prototype_relied(o);
        self.shape_left(s);
        let exotic = s.exotic.get();
        let u = Shape {
            class: s.class,
            proto: s.proto,
            capacity: Cell::new(s.capacity.get()),
            slots: s.slots.clone().into(),
            elems,
            elems_code: Cell::new(if exotic != 0 { NO_ELEMENTS } else { elems.encode() }),
            family: std::ptr::null(),
            push: Cell::new(std::ptr::null_mut()),
            unique: true,
            fixed: false,
            transitions: Default::default(),
            elem_transitions: Default::default(),
            relied: Cell::new(false),
            left: Cell::new(false),
            lineage_relied: Cell::new(false),
            parent: std::ptr::null(),
            mark: Default::default(),
            traced: Cell::new(0),
            pinned: Cell::new(false),
            dictionary: false,
            proto_relied: Cell::new(0),
            proto_lineage: Cell::new(false),
            ext_store_relied: Cell::new(false),
            from_delete: false,
            exotic: Cell::new(exotic),
        };
        crate::object::set_shape(o.ptr(), self.add_shape(u));
        if is_proto {
            self.prototype_reshaped(relied);
        }
    }

    /// `o`'s own property `name` kept in a slot, if any.
    fn own_named(&self, o: Obj, name: Atom) -> Option<Desc> {
        let s = o.shape().live();
        let slot = s.lookup(name)?;
        Some(Desc::from_attrs(s.attrs()[slot as usize], o.slot_value(s.location(slot))))
    }

    /// The number of parameters of function `f`, its `length`.
    fn function_length(f: Obj) -> Value {
        Value::from_i32(f.code().live().length as i32)
    }

    /// Function `f`'s `name`: its code's, empty for an anonymous one.
    fn function_name(&mut self, f: Obj) -> Value {
        let name = unsafe { &(*f.code()).name };
        let name = if name.starts_with('<') { "" } else { name.as_str() };
        let u = crate::js::lex::to_units(name);
        self.mu().new_string(&u).v()
    }

    /// The string a string object (a wrapper) or a string `o` holds.
    fn string_of(o: Obj) -> Option<&'static [u16]> {
        let v = object_value(o.ptr());
        string_units(v).or_else(|| string_units(wrapped(v)?))
    }

    /// `o`'s own property `key`, fully described, if it has it.
    pub(crate) fn own_property(&mut self, o: Obj, key: Key) -> Option<Desc> {
        // A mapped `arguments` element's value is its parameter's.
        if let Key::Index(i) = key
            && let Some(v) = self.mapped_get(o, i)
        {
            let mut d = self.own_property_inner(o, key)?;
            d.value = Some(v);
            return Some(d);
        }
        self.own_property_inner(o, key)
    }

    /// Whether element `i` of `o` is a writable data property (or absent).
    pub(crate) fn writable_element(&mut self, o: Obj, i: u32) -> bool {
        self.own_property_inner(o, Key::Index(i)).is_none_or(|d| d.writable != Some(false))
    }

    fn own_property_inner(&mut self, o: Obj, key: Key) -> Option<Desc> {
        unsafe {
            let class = o.class();
            let flags = o.flags();
            match key {
                Key::Index(i) => {
                    if let Some(u) = Self::string_of(o) {
                        if (i as usize) < u.len() {
                            let c = self.single_char(u[i as usize]);
                            return Some(Desc::data(c, false, true, false));
                        }
                        if class == Class::String {
                            return None;
                        }
                    }
                    match class {
                        Class::TypedArray => {
                            return ((i as usize) < crate::typed::ta_length(o).unwrap_or(0)).then(|| {
                                let kind = crate::object::TypedKind::from_u8(o.kind());
                                // (An immutable buffer's: neither writable nor
                                // configurable.)
                                let mutable = !crate::typed::is_immutable_view(o);
                                Desc::data(kind.load(o.elems().cast(), i as usize), mutable, true, mutable)
                            });
                        }
                        // (Their `elems` word is theirs: an index key is a
                        // named property, `SPARSE`, kept as an ordinary
                        // object's is, §10.1.)
                        c if c.no_elements() => {
                            if flags & SPARSE == 0 {
                                return None;
                            }
                            let a = self.intern_name(&i.to_string());
                            return self.own_named(o, a);
                        }
                        _ => {}
                    }
                    if Self::has_element(o, i) {
                        let v = o.elem(i as usize);
                        return Some(Desc::data(v, flags & FROZEN == 0, true, flags & SEALED == 0));
                    }
                    if crate::far::is_far(o)
                        && let Some(v) = crate::far::get(o, i)
                    {
                        return Some(Desc::data(v, flags & FROZEN == 0, true, flags & SEALED == 0));
                    }
                    if flags & SPARSE != 0 {
                        let a = self.intern_name(&i.to_string());
                        return self.own_named(o, a);
                    }
                    None
                }
                Key::Name(a) => {
                    if self.typed_numeric(o, a) {
                        return None;
                    }
                    if let Some(d) = self.own_named(o, a) {
                        return Some(d);
                    }
                    if a == self.a_length {
                        if let Some(u) = Self::string_of(o) {
                            let n = Value::from_i32(u.len() as i32);
                            return Some(Desc::data(n, false, false, false));
                        }
                        return match class {
                            Class::Array => {
                                let n = Value::number(crate::far::array_length(o) as f64);
                                Some(Desc::data(n, flags & LENGTH_READ_ONLY == 0, false, false))
                            }
                            Class::Function | Class::Native if flags & FN_LENGTH_DELETED == 0 => {
                                let c = flags & (SEALED | FROZEN) == 0;
                                Some(Desc::data(Self::function_length(o), false, false, c))
                            }
                            _ => None,
                        };
                    }
                    if a == self.a_name
                        && matches!(class, Class::Function | Class::Native)
                        && flags & FN_NAME_DELETED == 0
                    {
                        let n = self.function_name(o);
                        return Some(Desc::data(n, false, false, flags & (SEALED | FROZEN) == 0));
                    }
                    None
                }
            }
        }
    }

    /// `o`'s own property keys: indices in order, then names in insertion
    /// order (the ones without a slot first), each with whether it is
    /// enumerable.
    pub(crate) fn own_keys(&mut self, o: Obj) -> Vec<(Key, bool)> {
        let mut out = Vec::new();
        let class = o.class();
        let s = o.shape().live();
        let mut indices: Vec<u32> = Vec::new();
        if let Some(u) = Self::string_of(o) {
            indices.extend(0..u.len() as u32);
        }
        match class {
            // (Its record made seq-cst: 10.4.5.7.)
            Class::TypedArray => indices.extend(0..crate::typed::ta_length_seq_cst(self, o).unwrap_or(0) as u32),
            Class::String => {}
            c if c.no_elements() => {}
            _ => {
                for i in 0..o.elems_len() {
                    if Self::has_element(o, i) {
                        indices.push(i);
                    }
                }
            }
        }
        let sparse = o.flags() & SPARSE != 0;
        let mut far: Vec<(u32, bool)> = Vec::new();
        if sparse {
            for (k, &name) in s.keys().iter().enumerate() {
                if let Some(i) = index_of_name(self.atom_name(name)) {
                    far.push((i, s.attrs()[k] & DONT_ENUM == 0));
                }
            }
        }
        indices.extend(far.iter().map(|&(i, _)| i));
        if crate::far::is_far(o) {
            indices.extend(crate::far::keys(o));
        }
        indices.sort_unstable();
        indices.dedup();
        // (Sorted, so that each index finds its attributes in log time: a
        // linear search per index made a sparse object's keys O(n²).)
        far.sort_unstable_by_key(|&(i, _)| i);
        let far_enum = |i: u32| far.binary_search_by_key(&i, |&(j, _)| j).ok().is_none_or(|at| far[at].1);
        out.extend(indices.into_iter().map(|i| (Key::Index(i), far_enum(i))));
        // The properties without slots (see `own_property`). A function's
        // `length` and `name` are its first (OrdinaryFunctionCreate's
        // SetFunctionLength, then SetFunctionName, before MakeConstructor's
        // `prototype`), and redefining a property keeps its place in
        // OrdinaryOwnPropertyKeys (10.1.11.1 step 3): listed here even once
        // a slot holds them, unless deleted (a property added again after a
        // delete is a new one, listed with the slots).
        let flags = o.flags();
        let function = matches!(class, Class::Function | Class::Native);
        // (Enumerable only once a slot made it so.)
        let slot_enum = |a: Atom| s.lookup(a).is_some_and(|k| s.attrs()[k as usize] & DONT_ENUM == 0);
        let first_length = function && flags & FN_LENGTH_DELETED == 0;
        let first_name = function && flags & FN_NAME_DELETED == 0;
        let length = Self::string_of(o).is_some() || class == Class::Array;
        if first_length || length && s.lookup(self.a_length).is_none() {
            out.push((Key::Name(self.a_length), first_length && slot_enum(self.a_length)));
        }
        if first_name {
            out.push((Key::Name(self.a_name), slot_enum(self.a_name)));
        }
        for (k, &name) in s.keys().iter().enumerate() {
            if sparse && index_of_name(self.atom_name(name)).is_some() {
                continue;
            }
            if first_length && name == self.a_length || first_name && name == self.a_name {
                continue;
            }
            // (Symbols' keys apart: see `symbol::own_symbol_keys`.)
            if crate::symbol::is_symbol_atom(self, name) {
                continue;
            }
            out.push((Key::Name(name), s.attrs()[k] & DONT_ENUM == 0));
        }
        // (A native may hold them across user code: see `Vm::held_atoms`.)
        for &(k, _) in &out {
            if let Key::Name(a) = k {
                self.hold_atom(a);
            }
        }
        out
    }

    /// A key as a string value.
    pub(crate) fn key_string(&mut self, key: Key) -> Value {
        let mut u = Vec::new();
        match key {
            Key::Index(i) => u.extend(i.to_string().encode_utf16()),
            Key::Name(a) => return self.atom_string(a),
        }
        self.string_constant(&u)
    }

    /// Atom `a`'s name as a string value, kept by the atom: listing an
    /// object's keys doesn't convert and hash each name again (Snap!'s
    /// `Object.keys` took 7,000 cycles a call).
    pub(crate) fn atom_string(&mut self, a: Atom) -> Value {
        let i = a.0 as usize;
        if let Some(&v) = self.atom_strings.get(i)
            && v != Value::EMPTY
        {
            return v;
        }
        let mut u = Vec::new();
        // (Its lone surrogates mapped back: see `property_key`.)
        crate::js::lex::string_units(self.atom_name(a), &mut u);
        let v = self.string_constant(&u);
        if self.atom_strings.len() <= i {
            self.atom_strings.resize(i + 1, Value::EMPTY);
        }
        self.atom_strings[i] = v;
        v
    }

    /// The slots of [`Vm::plain_named`] object `o` that `Object.keys` lists
    /// (`all`: `getOwnPropertyNames`), in order; `data`: or none if one of
    /// them is an accessor.
    pub(crate) fn listed_slots(&self, o: Obj, all: bool, data: bool) -> Option<Vec<u32>> {
        let s = o.shape().live();
        let mut out = Vec::with_capacity(s.keys().len());
        for (k, (&name, &attrs)) in s.keys().iter().zip(s.attrs()).enumerate() {
            if !all && attrs & DONT_ENUM != 0 || crate::symbol::is_symbol_atom(self, name) {
                continue;
            }
            if data && attrs & ACCESSOR != 0 {
                return None;
            }
            out.push(k as u32);
        }
        Some(out)
    }

    /// Whether `o` is a plain object whose own keys are its shape's, in
    /// order: no elements, no index among its names, not a proxy.
    #[inline]
    pub(crate) fn plain_named(&self, o: Obj) -> bool {
        o.class() == Class::Plain && o.flags() & SPARSE == 0 && o.elems_len() == 0
    }

    /// A new array of `values` (on the native stack, which the collector
    /// scans): its elements' type found once, then each only written.
    pub(crate) fn array_of(&mut self, values: &[Value]) -> Value {
        // raw: only calls that don't collect follow (allocation, stores, filling it).
        let a = self.mu().new_array().raw();
        if values.is_empty() {
            return a.v();
        }
        let o = Obj::of(a.v());
        unsafe {
            self.reserve_elems(o, values.len());
            let s = o.shape().live();
            let elems = values.iter().fold(s.elems, |t, &v| t.join(FieldType::of(v)));
            if elems != s.elems {
                let t = self.elements_transition(o.shape(), elems);
                crate::object::set_shape(o.ptr(), t);
            }
            let e = o.elems();
            for (i, &v) in values.iter().enumerate() {
                crate::heap::store(e.cast::<u8>().sub(8), e.add(i), v);
            }
            o.set_elems_len(values.len() as u32);
        }
        a.v()
    }

    /// A new array of the `n` values `at` gives (it may allocate).
    pub(crate) fn array_of_with(&mut self, n: usize, mut at: impl FnMut(&mut Vm, usize) -> Value) -> Value {
        // raw: only allocation and stores into it follow: nothing collects.
        let a = self.mu().new_array().raw();
        let o = Obj::of(a.v());
        self.reserve_elems(o, n);
        for i in 0..n {
            let v = at(self, i);
            self.store_element(o, i, v);
            // (What `at` makes next may collect: this one is traced.)
            // SAFETY: within the capacity `reserve_elems` made above.
            unsafe { o.set_elems_len(i as u32 + 1) };
        }
        a.v()
    }

    /// A key as a property-access key value (an index as a number).
    pub(crate) fn key_value(&mut self, key: Key) -> Value {
        if let Key::Name(a) = key
            && let Some(s) = crate::symbol::atom_symbol(self, a)
        {
            return s;
        }
        match key {
            Key::Index(i) if i <= i32::MAX as u32 => Value::from_i32(i as i32),
            Key::Index(i) => Value::number(i as f64),
            Key::Name(_) => self.key_string(key),
        }
    }

    /// `key` as error messages name it: a symbol's as `Symbol(desc)`, not
    /// its atom's internal name (see `symbol`), which starts with a mark.
    pub(crate) fn shown_key(&mut self, key: Key) -> String {
        let v = self.key_value(key);
        crate::vm::shown(v)
    }

    /// Whether `o` may get new properties.
    pub(crate) fn is_extensible(o: Obj) -> bool {
        o.flags() & NOT_EXTENSIBLE == 0
    }

    /// `Object.preventExtensions(o)`.
    pub(crate) fn prevent_extensions(&mut self, o: Obj) {
        if o.flags() & NOT_EXTENSIBLE != 0 {
            return;
        }
        // SAFETY: the object's extensibility, which nothing else implies.
        unsafe { o.set_flags(o.flags() | NOT_EXTENSIBLE) };
        self.fix_shape(o, None, 0);
    }

    /// `Object.seal(o)` (`freeze`: `Object.freeze(o)`).
    pub(crate) fn seal(&mut self, o: Obj, freeze: bool) {
        // (First: a dictionary shape's buried slots go, see `Vm::dict_compact`.)
        self.leave_dictionary(o);
        let s = o.shape().live();
        // (Not private names' properties, which stay as they are.)
        let attrs: Vec<u8> = s
            .attrs()
            .iter()
            .zip(s.keys().iter())
            .map(|(&a, &key)| {
                if crate::symbol::is_private_atom(self, key) {
                    return a;
                }
                let mut a = a | DONT_DELETE;
                if freeze && a & ACCESSOR == 0 {
                    a |= READ_ONLY;
                }
                a
            })
            .collect();
        // SAFETY: set with the sealed shape just given.
        unsafe { o.set_flags(o.flags() | NOT_EXTENSIBLE | SEALED) };
        // Read-only elements only affect other objects' stores when
        // this object is on their prototype chain.
        if freeze
            && o.flags() & crate::object::PROTOTYPE != 0
            && (o.elems_len() > 0 || o.flags() & SPARSE != 0 || crate::far::is_far(o))
        {
            self.protect_indices();
        }
        if freeze {
            self.unmap_arguments(o);
            // SAFETY: set with the frozen shape just given.
            unsafe { o.set_flags(o.flags() | FROZEN) };
            // (The bit is a function's `FN_LENGTH_DELETED`.)
            if o.class() == Class::Array {
                // SAFETY: an array's own flag, with its length made read-only by the freeze.
                unsafe { o.set_flags(o.flags() | LENGTH_READ_ONLY) };
            }
        }
        self.fix_shape(o, Some(attrs), 1 + freeze as u8);
    }

    /// A prototype has an indexed accessor or a read-only element, or is a
    /// proxy: from now on a store adding an element
    /// looks for one (or the proxy) on the prototype chain
    /// (see `Vm::set_new_element`), and compiled code (which stores
    /// elements without looking) is dropped and compiles them through the
    /// interpreter.
    pub(crate) fn protect_indices(&mut self) {
        if !self.indices_protected {
            self.indices_protected = true;
            self.bump_code_epoch();
        }
    }

    /// `o` has become a prototype. If it already has an indexed accessor or
    /// read-only element, or is a typed array or a string object, stores
    /// through objects inheriting from it must use [`Vm::set_new_element`].
    pub(crate) fn protect_prototype_indices(&mut self, o: Obj) {
        debug_assert!((o.flags() & crate::object::PROTOTYPE != 0));
        // Do not use `own_keys` here: a typed array's keys include each of
        // its elements, and promoting a large typed array must not
        // allocate or sort all of them. Dense and far elements share the
        // object's frozen flag; indexed properties with their own attributes
        // are the sparse shape keys.
        let protected = {
            let flags = o.flags();
            let dense_or_far = flags & FROZEN != 0 && (o.elems_len() != 0 || crate::far::is_far(o));
            // A typed array takes an inherited store of an index outside
            // its length (doing nothing: its [[Set]]); a string object's
            // characters are read-only.
            let typed = o.class() == Class::TypedArray;
            let chars = Self::string_of(o).is_some_and(|u| !u.is_empty());
            let s = o.shape().live();
            let sparse = flags & SPARSE != 0
                && s.keys().iter().zip(s.attrs()).any(|(&name, &attrs)| {
                    index_of_name(self.atom_name(name)).is_some() && attrs & (ACCESSOR | READ_ONLY) != 0
                });
            dense_or_far || typed || chars || sparse
        };
        if protected {
            self.protect_indices();
        }
    }

    /// Whether `o` is sealed (`frozen`: frozen): not extensible, and no
    /// own property configurable (nor, frozen, writable).
    pub(crate) fn is_sealed(&mut self, o: Obj, frozen: bool) -> bool {
        if Self::is_extensible(o) {
            return false;
        }
        for (key, _) in self.own_keys(o) {
            let Some(d) = self.own_property(o, key) else { continue };
            if d.configurable == Some(true) || frozen && d.writable == Some(true) {
                return false;
            }
        }
        true
    }

    /// Define `o`'s own property `key` by descriptor `d`, as
    /// `Object.defineProperty`: whether it could be (ValidateAndApply-
    /// PropertyDescriptor; a `RangeError` for an array's bad `length`).
    pub(crate) fn define_own_property(&mut self, o: Obj, key: Key, d: &Desc) -> Result<bool> {
        if crate::host_exotic::is_host_exotic(o) {
            return crate::host_exotic::define_own_property(self, o, key, d);
        }
        if self.proxies_exist && crate::proxy::is_proxy(self, o) {
            // (The proxy, and the values its checks read after the trap,
            // may be Rust's alone: rooted.)
            let [v, g, s] = d.values();
            let sc = Scope::new(self);
            let _held = sc.roots([object_value(o.ptr()), v, g, s]);
            return crate::proxy::proxy_define(self, o, key, d);
        }
        self.define_own_property_ordinary(o, key, d)
    }

    /// Ordinary `[[DefineOwnProperty]]`, bypassing proxy and host traps.
    pub(crate) fn define_own_property_ordinary(&mut self, o: Obj, key: Key, d: &Desc) -> Result<bool> {
        // A mapped `arguments` element: its parameter set too, and unmapped
        // by an accessor or a non-writable value.
        if let Key::Index(i) = key
            && self.mapped_get(o, i).is_some()
        {
            let ok = self.define_own_property_inner(o, key, d)?;
            if ok {
                if d.get.is_some() || d.set.is_some() {
                    self.unmap_argument(o, i);
                } else {
                    if let Some(v) = d.value {
                        self.mapped_set(o, i, v);
                    }
                    if d.writable == Some(false) {
                        self.unmap_argument(o, i);
                    }
                }
                // (Made an element again, of an object whose frame ended:
                // hidden again, see `Vm::hide_element`.)
                if self.released_mark.is_some()
                    && !self.mapped_args.iter().any(|m| m.o == o.ptr())
                    && self.mapped_get(o, i).is_some()
                {
                    self.hide_element(o, i);
                }
            }
            return Ok(ok);
        }
        self.define_own_property_inner(o, key, d)
    }

    fn define_own_property_inner(&mut self, o: Obj, key: Key, d: &Desc) -> Result<bool> {
        let class = o.class();
        if class == Class::Array && key == Key::Name(self.a_length) {
            return self.define_array_length(o, d);
        }
        // (A typed array's numeric property that is no index: none to
        // define.)
        if let Key::Name(a) = key
            && self.typed_numeric(o, a)
        {
            return Ok(false);
        }
        let Some(cur) = self.own_property(o, key) else {
            if !Self::is_extensible(o) {
                return Ok(false);
            }
            let full = if d.is_accessor() {
                Desc::accessor(
                    d.get.unwrap_or(Value::UNDEFINED),
                    d.set.unwrap_or(Value::UNDEFINED),
                    d.enumerable.unwrap_or(false),
                    d.configurable.unwrap_or(false),
                )
            } else {
                Desc::data(
                    d.value.unwrap_or(Value::UNDEFINED),
                    d.writable.unwrap_or(false),
                    d.enumerable.unwrap_or(false),
                    d.configurable.unwrap_or(false),
                )
            };
            return self.store_own(o, key, full, None);
        };
        // Validate against the current property.
        if cur.configurable == Some(false) {
            if d.configurable == Some(true) {
                return Ok(false);
            }
            if d.enumerable.is_some() && d.enumerable != cur.enumerable {
                return Ok(false);
            }
            if (d.is_accessor() || d.is_data()) && d.is_accessor() != cur.is_accessor() {
                return Ok(false);
            }
            if cur.is_accessor() {
                if d.get.is_some_and(|g| !same_value(g, cur.get.unwrap()))
                    || d.set.is_some_and(|s| !same_value(s, cur.set.unwrap()))
                {
                    return Ok(false);
                }
            } else if cur.writable == Some(false) {
                if d.writable == Some(true) {
                    return Ok(false);
                }
                if d.value.is_some_and(|v| !same_value(v, cur.value.unwrap())) {
                    return Ok(false);
                }
            }
        }
        // Merge.
        let enumerable = d.enumerable.or(cur.enumerable).unwrap_or(false);
        let configurable = d.configurable.or(cur.configurable).unwrap_or(false);
        let full = if d.is_accessor() || (!d.is_data() && cur.is_accessor()) {
            let (g, s) = if cur.is_accessor() { (cur.get, cur.set) } else { (None, None) };
            Desc::accessor(
                d.get.or(g).unwrap_or(Value::UNDEFINED),
                d.set.or(s).unwrap_or(Value::UNDEFINED),
                enumerable,
                configurable,
            )
        } else {
            let (v, w) = if cur.is_data() { (cur.value, cur.writable) } else { (None, None) };
            Desc::data(
                d.value.or(v).unwrap_or(Value::UNDEFINED),
                d.writable.or(w).unwrap_or(false),
                enumerable,
                configurable,
            )
        };
        self.store_own(o, key, full, Some(cur))
    }

    /// Store `o`'s own property `key`, now `full` (a complete descriptor),
    /// `cur` being what it was.
    fn store_own(&mut self, o: Obj, key: Key, full: Desc, cur: Option<Desc>) -> Result<bool> {
        unsafe {
            let class = o.class();
            match key {
                Key::Index(i) => {
                    if Self::string_of(o).is_some_and(|u| (i as usize) < u.len()) {
                        // Validated above: nothing changes.
                        return Ok(true);
                    }
                    // (An array whose `length` is read-only doesn't grow.)
                    if class == Class::Array && i >= crate::far::array_length(o) && o.flags() & LENGTH_READ_ONLY != 0 {
                        return Ok(false);
                    }
                    match class {
                        Class::String => return Ok(false),
                        // (A named property: see `own_property`.)
                        c if c.no_elements() => {
                            if o.flags() & crate::object::PROTOTYPE != 0
                                && (full.is_accessor() || full.writable == Some(false))
                            {
                                self.protect_indices();
                            }
                            o.set_flags(o.flags() | SPARSE);
                            let a = self.intern_name(&i.to_string());
                            self.store_named(o, a, full);
                            return Ok(true);
                        }
                        // (An immutable buffer's element: what validating it
                        // against its current one let through changes nothing.)
                        Class::TypedArray if crate::typed::is_immutable_view(o) => {
                            return Ok((i as usize) < crate::typed::ta_length(o).unwrap_or(0));
                        }
                        Class::TypedArray => {
                            let valid = (i as usize) < crate::typed::ta_length(o).unwrap_or(0);
                            if !valid || full.is_accessor() || full.attrs() != 0 {
                                return Ok(false);
                            }
                            let kind = crate::object::TypedKind::from_u8(o.kind());
                            let v = crate::typed::to_element(self, kind, full.value.unwrap())?;
                            kind.store_value(o.elems().cast(), i as usize, v.peek());
                            return Ok(true);
                        }
                        _ => {}
                    }
                    let plain = full.attrs() == 0 && o.flags() & (SEALED | FROZEN) == 0;
                    let named = o.flags() & SPARSE != 0 && {
                        let a = self.intern_name(&i.to_string());
                        o.shape().live().lookup(a).is_some()
                    };
                    let far = class != Class::Array && self.sparse_key(o, i);
                    if plain && !far {
                        if named {
                            let a = self.intern_name(&i.to_string());
                            self.delete_named(o, a);
                        }
                        self.set_element(o, i, full.value.unwrap());
                        return Ok(true);
                    }
                    // A named property, its element slot a hole. An accessor
                    // or read-only one matters to other objects only when it
                    // is on their prototype chain.
                    if o.flags() & crate::object::PROTOTYPE != 0 && (full.is_accessor() || full.writable == Some(false))
                    {
                        self.protect_indices();
                    }
                    if class == Class::Array && i >= crate::far::array_length(o) {
                        self.grow_elements(o, i as usize + 1)?;
                    }
                    if i < o.elems_len() && Self::has_element(o, i) {
                        o.clear_elem(i as usize);
                    }
                    if crate::far::is_far(o) {
                        crate::far::remove(o, i);
                    }
                    o.set_flags(o.flags() | SPARSE);
                    if !far {
                        self.slow_elements(o);
                    }
                    let a = self.intern_name(&i.to_string());
                    self.store_named(o, a, full);
                    Ok(true)
                }
                Key::Name(a) => {
                    if let Some(cur) = cur
                        && o.shape().live().lookup(a).is_none()
                    {
                        // A property without a slot (a function's `length`,
                        // …) gets one if it changes; a string's or an
                        // array's `length` can't change here.
                        if !matches!(class, Class::Function | Class::Native) {
                            return Ok(full.is_data()
                                && cur.is_data()
                                && same_value(full.value.unwrap(), cur.value.unwrap())
                                && full.attrs() == cur.attrs());
                        }
                    }
                    self.store_named(o, a, full);
                    Ok(true)
                }
            }
        }
    }

    /// Store `o`'s named own property `a`, now `full`, in its slot
    /// (added if new).
    fn store_named(&mut self, o: Obj, a: Atom, full: Desc) {
        let attrs = full.attrs();
        if full.is_accessor() {
            self.define_accessor(o, a, full.get, full.set, attrs & !ACCESSOR);
        } else {
            self.define_property(o, a, full.value, attrs);
        }
    }

    /// `o[i] = v` as a plain data element (`o` not a string, typed array
    /// or buffer), the elements grown to hold it.
    fn set_element(&mut self, o: Obj, i: u32, v: Value) {
        unsafe {
            // (Past an array's dense elements: far if it is, or if they
            // would be too sparse: see `far::Density`.)
            if o.class() == Class::Array
                && i >= o.elems_len()
                && (crate::far::is_far(o) || crate::far::goes_far(self, o, i as usize + 1, 1))
            {
                if !crate::far::is_far(o) {
                    crate::far::make_far(self, o, o.elems_len());
                }
                crate::far::set(self, o, i, v);
                return;
            }
            if i >= o.elems_len() {
                self.reserve_elems(o, i as usize + 1);
                let at = o.elems().add(o.elems_len() as usize);
                self.heap.fill_values(at, i.saturating_sub(o.elems_len()) as usize, Value::EMPTY);
                o.set_elems_len(i + 1);
            }
            self.store_element(o, i as usize, v);
        }
    }

    /// Grow array `o` to length `n` with holes: its elements, or its far
    /// store's length where it is or goes far (see `far::Density`).
    fn grow_elements(&mut self, o: Obj, n: usize) -> Result<()> {
        if crate::far::is_far(o) {
            if n as u32 > crate::far::length(o) {
                crate::far::set_length(o, n as u32);
            }
            return Ok(());
        }
        if crate::far::goes_far(self, o, n, 0) {
            crate::far::make_far(self, o, n as u32);
            return Ok(());
        }
        unsafe {
            let len = o.elems_len() as usize;
            self.reserve_elems(o, n);
            self.heap.fill_values(o.elems().add(len), n.saturating_sub(len), Value::EMPTY);
            o.set_elems_len(n as u32);
        }
        Ok(())
    }

    /// ArraySetLength's steps 3-5: `v` as an array's length, ToUint32(v)
    /// and ToNumber(v) the same number, or a RangeError. (Two conversions,
    /// each observable of an object, which runs its `valueOf` twice.)
    #[inline(always)]
    pub(crate) fn array_length_of(&mut self, v: Value) -> Result<u32> {
        let (d, n) = if v.is_cell() {
            self.array_length_converted(v)?
        } else {
            let d = v.to_number();
            (d, d)
        };
        let u = crate::interp::to_int32(d) as u32;
        // (SameValueZero: a -0 is 0.)
        if u as f64 != n {
            return Err(Error::range_error("Invalid array length"));
        }
        Ok(u)
    }

    /// [`Vm::array_length_of`]'s conversions of a cell `v`: ToUint32's
    /// number, then ToNumber's.
    #[inline(never)]
    fn array_length_converted(&mut self, v: Value) -> Result<(f64, f64)> {
        let d = self.to_number(v)?;
        let n = if is_object(v) { self.to_number(v)? } else { d };
        Ok((d, n))
    }

    /// `Object.defineProperty(array, "length", d)` (ArraySetLength).
    pub(crate) fn define_array_length(&mut self, o: Obj, d: &Desc) -> Result<bool> {
        unsafe {
            // The new length converted first (steps 3-5), its `valueOf`
            // free to change the array: the old length's descriptor read
            // after (step 7), and what the descriptor may not ask (steps
            // 11-12 or 15-16) checked against it then.
            let new_len = match d.value {
                None => None,
                Some(v) => Some(self.array_length_of(v)?),
            };
            let read_only = o.flags() & LENGTH_READ_ONLY != 0;
            if d.is_accessor() || d.configurable == Some(true) || d.enumerable == Some(true) {
                return Ok(false);
            }
            let old_len = crate::far::array_length(o);
            if read_only {
                if d.writable == Some(true) {
                    return Ok(false);
                }
                return Ok(new_len.is_none_or(|n| n == old_len));
            }
            if let Some(n) = new_len {
                if n > old_len {
                    self.grow_elements(o, n as usize)?;
                } else if n < old_len {
                    // Truncate, from the end, stopping at an element
                    // that can't be deleted.
                    let mut stop = n;
                    if o.flags() & SEALED != 0 {
                        stop = old_len;
                    } else if o.flags() & SPARSE != 0 {
                        // The index names at `n` or past it, from the
                        // highest (not each index: a far array's length
                        // may be 2^32 - 1).
                        let s = o.shape().live();
                        let mut named: Vec<(u32, Atom)> = s
                            .keys()
                            .iter()
                            .filter_map(|&a| index_of_name(self.atom_name(a)).filter(|&k| k >= n).map(|k| (k, a)))
                            .collect();
                        named.sort_unstable_by_key(|x| std::cmp::Reverse(x.0));
                        for (k, a) in named {
                            let s = o.shape().live();
                            if let Some(slot) = s.lookup(a) {
                                if s.attrs()[slot as usize] & DONT_DELETE != 0 {
                                    stop = k + 1;
                                    break;
                                }
                                self.delete_named(o, a);
                            }
                        }
                    }
                    if crate::far::is_far(o) {
                        crate::far::truncate(o, stop);
                        crate::far::maybe_dense(self, o);
                    } else {
                        let at = o.elems().add(stop as usize);
                        self.heap.fill_values(at, old_len.saturating_sub(stop) as usize, Value::EMPTY);
                        o.set_elems_len(stop);
                    }
                    if stop != n {
                        if d.writable == Some(false) {
                            o.set_flags(o.flags() | LENGTH_READ_ONLY);
                            self.slow_elements(o);
                        }
                        return Ok(false);
                    }
                }
            }
            if d.writable == Some(false) {
                o.set_flags(o.flags() | LENGTH_READ_ONLY);
                self.slow_elements(o);
            }
            Ok(true)
        }
    }

    /// `delete o[key]`: whether it is gone.
    pub(crate) fn delete_own(&mut self, o: Obj, key: Key) -> bool {
        let r = self.delete_own_inner(o, key);
        if r && let Key::Index(i) = key {
            self.unmap_argument(o, i);
        }
        r
    }

    fn delete_own_inner(&mut self, o: Obj, key: Key) -> bool {
        let class = o.class();
        match key {
            Key::Index(i) => {
                if Self::string_of(o).is_some_and(|u| (i as usize) < u.len()) {
                    return false;
                }
                match class {
                    Class::String => return i >= o.elems_len(),
                    Class::TypedArray => {
                        return i as usize >= crate::typed::ta_length(o).unwrap_or(0);
                    }
                    // (A named property: see `own_property`.)
                    c if c.no_elements() => {
                        if o.flags() & SPARSE == 0 {
                            return true;
                        }
                        let a = self.intern_name(&i.to_string());
                        return self.delete_named(o, a);
                    }
                    _ => {}
                }
                if i < o.elems_len() && Self::has_element(o, i) {
                    if o.flags() & SEALED != 0 {
                        return false;
                    }
                    o.clear_elem(i as usize);
                    return true;
                }
                if crate::far::is_far(o) && crate::far::has(o, i) {
                    if o.flags() & SEALED != 0 {
                        return false;
                    }
                    crate::far::remove(o, i);
                    return true;
                }
                if o.flags() & SPARSE != 0 {
                    let a = self.intern_name(&i.to_string());
                    return self.delete_named(o, a);
                }
                true
            }
            Key::Name(a) => {
                if self.typed_numeric(o, a) {
                    return true;
                }
                if o.shape().live().lookup(a).is_none() {
                    if o == self.global_obj() && !crate::host_exotic::is_host_exotic(o) {
                        return self.delete_global(a);
                    }
                    if matches!(class, Class::Function | Class::Native) {
                        if (a == self.a_length || a == self.a_name) && o.flags() & (SEALED | FROZEN) != 0 {
                            return false;
                        }
                        if a == self.a_length {
                            // SAFETY: a function's own flag: its `length` deleted.
                            unsafe { o.set_flags(o.flags() | FN_LENGTH_DELETED) };
                        } else if a == self.a_name {
                            // SAFETY: a function's own flag: its `name` deleted.
                            unsafe { o.set_flags(o.flags() | FN_NAME_DELETED) };
                        }
                        return true;
                    }
                    let length = a == self.a_length && (Self::string_of(o).is_some() || class == Class::Array);
                    return !length;
                }
                let deleted = self.delete_named(o, a);
                if deleted && matches!(class, Class::Function | Class::Native) {
                    if a == self.a_length {
                        // SAFETY: a function's own flag: its `length` deleted.
                        unsafe { o.set_flags(o.flags() | FN_LENGTH_DELETED) };
                    } else if a == self.a_name {
                        // SAFETY: a function's own flag: its `name` deleted.
                        unsafe { o.set_flags(o.flags() | FN_NAME_DELETED) };
                    }
                }
                deleted
            }
        }
    }

    /// Change `o`'s prototype to `proto` (an object or null): whether it
    /// could be (not when `o` isn't extensible, nor to a cycle).
    pub(crate) fn set_prototype_of(&mut self, o: Obj, proto: Value) -> bool {
        self.leave_dictionary(o);
        unsafe {
            let s = o.shape().live();
            if s.proto == proto {
                return true;
            }
            if !Self::is_extensible(o) {
                return false;
            }
            let mut p = proto;
            while p.is_cell() {
                if as_object(p) == o.ptr() {
                    return false;
                }
                p = (*Obj::of(p).shape()).proto;
            }
            if proto.is_cell() {
                self.make_prototype(Obj::of(proto));
            }
            if s.class == Class::TypedArray {
                crate::typed::note_proto(self, o.kind(), proto);
            }
            let is_proto = o.flags() & crate::object::PROTOTYPE != 0;
            let relied = is_proto && self.prototype_relied(o);
            let old_exotic = s.exotic.get();
            let own_exotic = old_exotic & crate::object::SHAPE_HOST_OWN;
            let proto_exotic = if proto.is_cell()
                && Obj::of(proto).shape().live().exotic.get() & crate::object::SHAPE_EXOTIC_MOP != 0
            {
                crate::object::SHAPE_EXOTIC_PROTO
            } else {
                0
            };
            let new_exotic = own_exotic | proto_exotic;
            self.shape_left(s);
            let u = Shape {
                class: s.class,
                proto,
                capacity: Cell::new(s.capacity.get()),
                slots: s.slots.clone().into(),
                elems: s.elems,
                elems_code: Cell::new(if new_exotic & crate::object::SHAPE_EXOTIC_MOP != 0 {
                    NO_ELEMENTS
                } else {
                    s.elems_code.get()
                }),
                family: std::ptr::null(),
                push: Cell::new(std::ptr::null_mut()),
                unique: true,
                fixed: false,
                transitions: Default::default(),
                elem_transitions: Default::default(),
                relied: Cell::new(false),
                left: Cell::new(false),
                lineage_relied: Cell::new(false),
                parent: std::ptr::null(),
                mark: Default::default(),
                traced: Cell::new(0),
                pinned: Cell::new(false),
                dictionary: false,
                proto_relied: Cell::new(0),
                proto_lineage: Cell::new(false),
                ext_store_relied: Cell::new(false),
                from_delete: false,
                exotic: Cell::new(new_exotic),
            };
            crate::object::set_shape(o.ptr(), self.add_shape(u));
            // Lookups through `o` find others now: if it is a prototype,
            // code that relied on it is dropped. Another object leaves its
            // shape for one of its own, which no cache or compiled code has
            // seen; code that took objects of at least the old shape to
            // keep its slots (or exactly it: stable) is dropped by
            // `shape_left`. (A class's prototype gets its parent's, an
            // object a native constructor made for a subclass its
            // prototype: dropping every compiled function for each made
            // them recompile till out of compilations.)
            if is_proto {
                if new_exotic & crate::object::SHAPE_EXOTIC_MOP != 0
                    && old_exotic & crate::object::SHAPE_EXOTIC_MOP == 0
                {
                    self.propagate_exotic_proto(o);
                } else {
                    self.prototype_reshaped(relied);
                }
            }
            true
        }
    }

    /// ToPropertyDescriptor: descriptor object `v` as a [`Desc`].
    pub(crate) fn to_descriptor(&mut self, v: Value) -> Result<Desc> {
        if !is_object(v) {
            return Err(Error::type_error("Property description must be an object"));
        }
        // (`v`, and the values read before the next getter runs: rooted
        // until it returns them, its caller's to root.)
        let sc = Scope::new(self);
        let v = sc.root(v).v();
        self.to_descriptor_rooted(&sc, v)
    }

    /// [`Vm::to_descriptor`] of object `v`, each value read rooted in `sc`.
    fn to_descriptor_rooted(&mut self, sc: &Scope, v: Value) -> Result<Desc> {
        let mut d = Desc::default();
        let has = |vm: &mut Vm, a: Atom| {
            let k = vm.key_string(Key::Name(a));
            vm.has_property(v, k)
        };
        let (a_enumerable, a_configurable) = (self.a_enumerable, self.a_configurable);
        let (a_value, a_writable, a_get, a_set) = (self.a_value, self.a_writable, self.a_get, self.a_set);
        if has(self, a_enumerable)? {
            d.enumerable = Some(to_boolean(self.get_atom_b(v, a_enumerable)?.take()));
        }
        if has(self, a_configurable)? {
            d.configurable = Some(to_boolean(self.get_atom_b(v, a_configurable)?.take()));
        }
        if has(self, a_value)? {
            d.value = Some(self.get_atom_b(v, a_value)?.root(sc).v());
        }
        if has(self, a_writable)? {
            d.writable = Some(to_boolean(self.get_atom_b(v, a_writable)?.take()));
        }
        if has(self, a_get)? {
            let g = self.get_atom_b(v, a_get)?.root(sc).v();
            if !g.is_undefined() && !is_callable(g) {
                return Err(Error::type_error("Getter must be a function"));
            }
            d.get = Some(g);
        }
        if has(self, a_set)? {
            let s = self.get_atom_b(v, a_set)?;
            if !s.peek().is_undefined() && !is_callable(s.peek()) {
                return Err(Error::type_error("Setter must be a function"));
            }
            d.set = Some(s.peek());
        }
        if d.is_accessor() && d.is_data() {
            return Err(Error::type_error(
                "Invalid property descriptor. Cannot both specify accessors and a value or writable attribute",
            ));
        }
        Ok(d)
    }

    /// FromPropertyDescriptor: `d` as an object.
    pub(crate) fn from_descriptor(&mut self, d: &Desc) -> Value {
        let op = object_value(self.object_prototype);
        self.descriptor_object(d, op)
    }

    /// A descriptor record as a native proxy trap passes it (a module
    /// namespace's, whose [[GetOwnProperty]] returns a record): its fields
    /// as own properties of an object with no prototype, so that reading
    /// it back (ToPropertyDescriptor) finds no inherited `get` or `value`,
    /// nor runs a getter of `Object.prototype`.
    pub(crate) fn descriptor_record(&mut self, d: &Desc) -> Value {
        self.descriptor_object(d, Value::NULL)
    }

    /// The fields of the descriptor object a proxy made of a record
    /// (FromPropertyDescriptor) and passed to a native trap: its own data
    /// properties only, as the record was (ToPropertyDescriptor would
    /// read `Object.prototype`'s too, and run their getters).
    pub(crate) fn own_descriptor(&mut self, o: Value) -> Desc {
        let field = |vm: &mut Vm, a: Atom| {
            if !is_object(o) {
                return None;
            }
            vm.own_property(Obj::of(o), Key::Name(a)).filter(|d| !d.is_accessor()).and_then(|d| d.value)
        };
        Desc {
            value: field(self, self.a_value),
            writable: field(self, self.a_writable).map(to_boolean),
            get: field(self, self.a_get),
            set: field(self, self.a_set),
            enumerable: field(self, self.a_enumerable).map(to_boolean),
            configurable: field(self, self.a_configurable).map(to_boolean),
        }
    }

    fn descriptor_object(&mut self, d: &Desc, proto: Value) -> Value {
        let fields: [(Atom, Option<Value>); 6] = [
            (self.a_value, d.value),
            (self.a_writable, d.writable.map(Value::from_bool)),
            (self.a_get, d.get),
            (self.a_set, d.set),
            (self.a_enumerable, d.enumerable.map(Value::from_bool)),
            (self.a_configurable, d.configurable.map(Value::from_bool)),
        ];
        let mu = self.mu();
        let o = mu.new_plain(proto);
        for (a, v) in fields {
            if let Some(v) = v {
                mu.add_property(o, a, v);
            }
        }
        o.v()
    }

    /// ToObject: a `TypeError` for `undefined` and `null`, a wrapper for
    /// another primitive.
    pub(crate) fn to_object(&mut self, v: Value) -> Result<Obj> {
        if is_object(v) {
            return Ok(Obj::of(v));
        }
        if v.is_undefined() || v.is_null() {
            return Err(Error::type_error(format!("Cannot convert {} to object", crate::vm::shown(v))));
        }
        Ok(Obj::of(self.mu().new_wrapper(v).v()))
    }

    /// ToPropertyKey of `v` (§7.1.19): an object's ToPrimitive, which
    /// may give a symbol, its errors thrown.
    pub(crate) fn to_key(&mut self, v: Value) -> Result<Key> {
        crate::intrinsics::to_property_key(self, v)
    }

    /// `o[key]`, generically.
    pub(crate) fn get_key(&mut self, o: Value, key: Key) -> Result<Value> {
        match key {
            Key::Name(a) => self.get(o, a),
            Key::Index(_) => {
                let k = self.key_value(key);
                self.get_keyed(o, k)
            }
        }
    }

    /// Whether `o` or its prototypes have `key`.
    pub(crate) fn has_key(&mut self, o: Value, key: Key) -> Result<bool> {
        let k = self.key_value(key);
        self.has_property(o, k)
    }

    /// `o[key] = v`, generically.
    pub(crate) fn set_key(&mut self, o: Value, key: Key, v: Value) -> Result<()> {
        match key {
            Key::Name(a) => self.set(o, a, v),
            Key::Index(_) => {
                let k = self.key_value(key);
                self.set_keyed(o, k, v)
            }
        }
    }

    /// `o[key] = v` where sloppy mode's silence is an error (a `TypeError`
    /// where the store couldn't happen): the spec's `Set` with `Throw`
    /// true, as the builtins use it.
    pub(crate) fn put_key(&mut self, o: Value, key: Key, v: Value) -> Result<()> {
        if is_object(o) && crate::host_exotic::chain_has_exotic(self, Obj::of(o)) {
            if !crate::proxy::generic_set(self, o, key, v, o)? {
                let k = self.shown_key(key);
                return Err(Error::type_error(format!("Cannot assign to property '{k}' of object")));
            }
            return Ok(());
        }
        // A plain object's own writable data property stored, or a name
        // no object of its chain has added (`Object.assign({}, …)`), by
        // the lookup cache. (Not `length` or `name`, which have no slot,
        // nor what may be a canonical numeric string, which a typed array
        // up the chain takes.)
        if let Key::Name(name) = key
            && is_object(o)
            && Obj::of(o).class() == Class::Plain
            && self.realms_empty()
            && name != self.a_length
            && name != self.a_name
        {
            let obj = Obj::of(o);
            match self.lookup(obj, name) {
                Some((h, slot)) if h == obj => {
                    if unsafe { (&(*obj.shape()).attrs())[slot as usize] } & (ACCESSOR | READ_ONLY) == 0 {
                        self.store_field(obj, slot, v);
                        return Ok(());
                    }
                }
                None if Self::is_extensible(obj)
                    && !matches!(self.atom_name(name).as_bytes().first(), Some(b'0'..=b'9' | b'-' | b'I' | b'N')) =>
                {
                    self.add_property_keyed(obj, name, v);
                    return Ok(());
                }
                _ => {}
            }
        }
        if is_object(o) {
            let obj = Obj::of(o);
            let own = self.own_property(obj, key);
            let blocked = match own {
                Some(d) if d.is_data() => d.writable == Some(false),
                Some(d) => d.set.is_some_and(|s| s.is_undefined()),
                None => {
                    // An inherited read-only or a setter-less accessor
                    // blocks too, and an inherited setter is called whatever
                    // the object's own state (OrdinarySet); else the property
                    // is made on the object (one inherited writable or none),
                    // which must be extensible, and an array whose `length`
                    // is read-only doesn't grow.
                    let inherited = self.inherited_property(obj, key);
                    let made = || {
                        !Self::is_extensible(obj)
                            || matches!(key, Key::Index(i) if {
                                obj.class() == Class::Array
                                    && i >= crate::far::array_length(obj)
                                    && obj.flags() & LENGTH_READ_ONLY != 0
                            })
                    };
                    match inherited {
                        Some(d) if d.is_data() => d.writable == Some(false) || made(),
                        Some(d) => d.set.is_some_and(|s| s.is_undefined()),
                        None => made(),
                    }
                }
            };
            if blocked {
                let k = self.shown_key(key);
                return Err(Error::type_error(format!("Cannot assign to read only property '{k}' of object")));
            }
        }
        self.set_key(o, key, v)
    }

    /// `key`'s property on `o`'s prototype chain, `o` excluded.
    fn inherited_property(&mut self, o: Obj, key: Key) -> Option<Desc> {
        let mut p = o.shape().live().proto;
        while p.is_cell() {
            let po = Obj::of(p);
            if let Some(d) = self.own_property(po, key) {
                return Some(d);
            }
            p = po.shape().live().proto;
        }
        None
    }

    /// `delete o[key]` where failure is a `TypeError` (the builtins').
    pub(crate) fn delete_key(&mut self, o: Value, key: Key) -> Result<()> {
        if is_object(o) && !crate::proxy::delete(self, Obj::of(o), key)? {
            let k = self.shown_key(key);
            return Err(Error::type_error(format!("Cannot delete property '{k}' of object")));
        }
        Ok(())
    }

    /// CreateDataPropertyOrThrow: `o[key] = v` as a new plain property.
    pub(crate) fn create_data_property(&mut self, o: Value, key: Key, v: Value) -> Result<()> {
        let obj = Obj::of(o);
        // (A big table's new key makes no shape: `Vm::keyed_table`.)
        if let Key::Name(a) = key
            && (obj.class() == Class::Plain && obj.shape().live().lookup(a).is_none())
        {
            self.keyed_table(obj, a);
        }
        let d = Desc::data(v, true, true, true);
        if !self.define_own_property(obj, key, &d)? {
            let k = self.shown_key(key);
            return Err(Error::type_error(format!("Cannot define property '{k}'")));
        }
        Ok(())
    }

    /// `{...src}` into `target` (CopyDataProperties) where no code runs and
    /// nothing is listed but named data properties: both plain objects,
    /// `src` without elements, accessors or symbol keys, `target`
    /// extensible. Its slots are read in order, with no list of keys made
    /// nor a descriptor per key (as the general walk in
    /// `intrinsics::copy_data_properties`, which is left the rest: `false`).
    pub(crate) fn copy_plain_properties(&mut self, target: Obj, src: Obj) -> Result<bool> {
        let plain = |o: Obj| o.class() == Class::Plain && o.flags() & SPARSE == 0;
        if !plain(src) || !plain(target) || src.elems_len() != 0 || !Self::is_extensible(target) || src == target {
            return Ok(false);
        }
        // (The shape stays `src`'s: only `target` changes.)
        let s = src.shape().live();
        // (A dictionary's buried slot is no property: skipped below,
        // not enumerable.)
        let hole = self.a_hole;
        let listed = |vm: &Vm, k: usize| {
            s.keys()[k] == hole || s.attrs()[k] & ACCESSOR == 0 && !crate::symbol::is_symbol_atom(vm, s.keys()[k])
        };
        if !(0..s.keys().len()).all(|k| listed(self, k)) {
            return Ok(false);
        }
        for (k, &name) in s.keys().iter().enumerate() {
            if s.attrs()[k] & DONT_ENUM != 0 {
                continue;
            }
            let v = src.slot_value(s.location(k as u32));
            if target.shape().live().lookup(name).is_some() {
                self.create_data_property(object_value(target.ptr()), Key::Name(name), v)?;
            } else {
                self.add_property_keyed(target, name, v);
            }
        }
        Ok(true)
    }

    /// `o.length` as a length (LengthOfArrayLike: `? ToLength(? Get(o,
    /// "length"))`, an integer from 0 to 2^53 - 1), what its conversion
    /// threw thrown before the caller goes on.
    pub(crate) fn length_of(&mut self, o: Value) -> Result<f64> {
        let n = self.get(o, self.a_length)?;
        let n = if n.is_cell() { self.converted(to_number(n))? } else { n.to_number() };
        Ok(if n.is_nan() || n <= 0.0 { 0.0 } else { n.trunc().min(9007199254740991.0) })
    }
}

/// `Object`'s functions and `Object.prototype`'s methods over descriptors.
pub(crate) fn install(vm: &mut Vm) {
    let g = vm.global;
    let op = vm.object_prototype_obj();
    let a_object = vm.intern_name("Object");
    let object = Obj::of(vm.get_atom_b(object_value(g), a_object).unwrap().take());
    vm.define_natives(
        object,
        &[
            ("defineProperty", object_define_property as NativeFn, 3),
            ("defineProperties", object_define_properties, 2),
            ("getOwnPropertyDescriptor", object_get_own_property_descriptor, 2),
            ("getOwnPropertyNames", object_get_own_property_names, 1),
            ("create", object_create, 2),
            ("keys", object_keys, 1),
            ("getPrototypeOf", object_get_prototype_of, 1),
            ("setPrototypeOf", object_set_prototype_of, 2),
            ("preventExtensions", object_prevent_extensions, 1),
            ("isExtensible", object_is_extensible, 1),
            ("seal", object_seal, 1),
            ("isSealed", object_is_sealed, 1),
            ("freeze", object_freeze, 1),
            ("isFrozen", object_is_frozen, 1),
            ("is", object_is, 2),
            ("assign", object_assign, 2),
            ("values", object_values, 1),
            ("entries", object_entries, 1),
            ("getOwnPropertyDescriptors", object_get_own_property_descriptors, 1),
            ("fromEntries", object_from_entries, 1),
            ("hasOwn", object_has_own, 2),
            ("groupBy", object_group_by, 2),
        ],
    );
    vm.define_natives(
        op,
        &[
            ("hasOwnProperty", object_has_own_property as NativeFn, 1),
            ("isPrototypeOf", object_is_prototype_of, 1),
            ("propertyIsEnumerable", object_property_is_enumerable, 1),
            ("toLocaleString", object_to_locale_string, 0),
            ("__defineGetter__", object_define_getter, 2),
            ("__defineSetter__", object_define_setter, 2),
            ("__lookupGetter__", object_lookup_getter, 1),
            ("__lookupSetter__", object_lookup_setter, 1),
        ],
    );
    let get = vm.native_function("get __proto__", object_get_proto, 0, crate::jit::Ty::Any, false);
    let set = vm.native_function("set __proto__", object_set_proto, 1, crate::jit::Ty::Any, false);
    let a = vm.intern_name("__proto__");
    vm.define_accessor(op, a, Some(object_value(get.ptr())), Some(object_value(set.ptr())), DONT_ENUM);
}

fn arg(a: &[Value], i: usize) -> Value {
    a.get(i).copied().unwrap_or(Value::UNDEFINED)
}

/// The object argument of an `Object` function that takes only objects.
fn object_arg(v: Value, what: &str) -> Result<Obj> {
    if !is_object(v) {
        return Err(Error::type_error(format!("{what} called on non-object")));
    }
    Ok(Obj::of(v))
}

/// `Object.defineProperty(o, key, descriptor)`.
fn object_define_property(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let o = object_arg(arg(&a, 0), "Object.defineProperty")?;
    let key = vm.to_key(arg(&a, 1))?;
    // (Its values, maybe getters' new objects, held across a proxy's
    // trap lookup: rooted.)
    let sc = Scope::new(vm);
    let d = vm.to_descriptor_b(arg(&a, 2))?.root(&sc);
    if !vm.define_own_property(o, key, &d.desc())? {
        let k = vm.shown_key(key);
        return Err(Error::type_error(format!("Cannot redefine property: {k}")));
    }
    Ok(arg(&a, 0))
}

/// The descriptors of `props`' own enumerable properties, for
/// `Object.defineProperties` and `Object.create`.
fn descriptors(vm: &mut Vm, props: Value) -> Result<Fresh<'_, Vec<(Key, Desc)>>> {
    descriptors_raw(vm, props).map(Fresh::new)
}

fn descriptors_raw(vm: &mut Vm, props: Value) -> Result<Vec<(Key, Desc)>> {
    // take: pushed to vm.handles below; nothing between collects.
    let po = vm.to_obj_b(props)?.take();
    let mut out = Vec::new();
    // (Each descriptor's values in `vm.handles` while the next are read, the
    // `Vec`'s copies valid in this handle scope, where no cell moves.)
    vm.handle_scope(|vm| {
        vm.handles.push(object_value(po.ptr()));
        // (A proxy's through its traps; symbols too.)
        for key in crate::proxy::own_keys(vm, po)? {
            // (Enumerability as of now: a getter may have changed it.)
            let Some(d) = crate::proxy::get_own_property(vm, po, key)? else { continue };
            if d.enumerable != Some(true) {
                continue;
            }
            // take: given at once to the next call.
            let v = vm.get_key_b(object_value(po.ptr()), key)?.take();
            // take: its values pushed to vm.handles at once.
            let d = vm.to_descriptor_b(v)?.take();
            for v in [d.value, d.get, d.set].into_iter().flatten() {
                vm.handles.push(v);
            }
            out.push((key, d));
        }
        Ok(())
    })?;
    Ok(out)
}

fn define_all(vm: &mut Vm, o: Obj, descs: &[(Key, RootedDesc)]) -> Result<()> {
    for (key, d) in descs {
        let key = *key;
        if !vm.define_own_property(o, key, &d.desc())? {
            let k = vm.shown_key(key);
            return Err(Error::type_error(format!("Cannot redefine property: {k}")));
        }
    }
    Ok(())
}

/// `Object.defineProperties(o, props)`.
fn object_define_properties(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let o = object_arg(arg(&a, 0), "Object.defineProperties")?;
    let sc = Scope::new(vm);
    let descs = descriptors(vm, arg(&a, 1))?.root(&sc);
    define_all(vm, o, &descs)?;
    Ok(arg(&a, 0))
}

/// `Object.create(proto, props)`.
fn object_create(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let proto = arg(&a, 0);
    if !(proto.is_null() || is_object(proto)) {
        return Err(Error::type_error("Object prototype may only be an Object or null"));
    }
    let sc = Scope::new(vm);
    let o = vm.mu().new_plain(proto).root(&sc);
    if !arg(&a, 1).is_undefined() {
        let descs = descriptors(vm, arg(&a, 1))?.root(&sc);
        define_all(vm, Obj::of(o.v()), &descs)?;
    }
    Ok(o.v())
}

/// `Object.getOwnPropertyDescriptor(o, key)`.
fn object_get_own_property_descriptor(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    // (A wrapper held across the key's conversion: rooted.)
    let sc = Scope::new(vm);
    let o = Obj::of(vm.to_object_b(arg(&a, 0))?.root(&sc).v());
    let key = crate::intrinsics::to_property_key(vm, arg(&a, 1))?;
    // (Its object made where nothing collects.)
    Ok(match vm.own_property_b(o, key)?.take() {
        Some(d) => vm.mu().from_descriptor(&d).v(),
        None => Value::UNDEFINED,
    })
}

/// An array of `o`'s own keys (`all`: including the non-enumerable).
#[inline(always)]
fn keys_array(vm: &mut Vm, o: Obj, all: bool) -> Result<Fresh<'_>> {
    keys_array_raw(vm, o, all).map(Fresh::new)
}

fn keys_array_raw(vm: &mut Vm, o: Obj, all: bool) -> Result<Value> {
    // (A proxy's or exotic host object's through its traps.)
    if crate::host_exotic::is_exotic(vm, o) {
        let keys = if all {
            let ks = crate::proxy::own_keys(vm, o)?;
            ks.into_iter().filter(|k| !matches!(k, Key::Name(a) if crate::symbol::is_symbol_atom(vm, *a))).collect()
        } else {
            crate::proxy::enumerable_own_keys(vm, o)?
        };
        let values: Vec<Value> = keys.into_iter().map(|k| vm.key_string(k)).collect();
        return crate::array::new_array_of(vm, &values).map(Fresh::take);
    }
    if vm.plain_named(o) {
        let slots = vm.listed_slots(o, all, false).unwrap_or_default();
        // (The shape read at each: a string made may collect, not change it.)
        return Ok(vm
            .mu()
            .array_of_with(slots.len(), |vm, i| {
                let a = o.shape().live().keys()[slots[i] as usize];
                vm.atom_string(a)
            })
            .v());
    }
    let keys = vm.own_keys(o);
    // raw: only allocation and stores into it follow: nothing collects.
    let arr = vm.mu().new_array().raw();
    let mut values = Vec::with_capacity(keys.len());
    vm.handle_scope(|vm| {
        for (key, enumerable) in keys {
            if all || enumerable {
                let s = vm.key_string(key);
                vm.handles.push(s);
                values.push(s);
            }
        }
        crate::vm::array_push(vm, arr.v(), &values)
    })?;
    Ok(arr.v())
}

/// `Object.getOwnPropertyNames(o)`.
fn object_get_own_property_names(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    // take: given at once to the next call.
    let o = vm.to_obj_b(arg(&a, 0))?.take();
    keys_array(vm, o, true).map(Fresh::take)
}

/// `Object.keys(o)`: its own enumerable keys.
fn object_keys(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    // take: given at once to the next call.
    let o = vm.to_obj_b(arg(&a, 0))?.take();
    keys_array(vm, o, false).map(Fresh::take)
}

/// `Object.getPrototypeOf(o)`.
fn object_get_prototype_of(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    // take: given at once to the next call.
    let o = vm.to_obj_b(arg(&a, 0))?.take();
    crate::proxy::get_prototype_of(vm, o)
}

/// `Object.setPrototypeOf(o, proto)`.
fn object_set_prototype_of(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let (o, proto) = (arg(&a, 0), arg(&a, 1));
    if o.is_undefined() || o.is_null() {
        return Err(Error::type_error("Object.setPrototypeOf called on null or undefined"));
    }
    if !(proto.is_null() || is_object(proto)) {
        return Err(Error::type_error("Object prototype may only be an Object or null"));
    }
    if is_object(o) && !crate::proxy::set_prototype_of(vm, Obj::of(o), proto)? {
        return Err(Error::type_error("Cannot set prototype"));
    }
    Ok(o)
}

fn object_prevent_extensions(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let o = arg(&a, 0);
    if is_object(o) && !crate::proxy::prevent_extensions(vm, Obj::of(o))? {
        return Err(Error::type_error("Cannot prevent extensions"));
    }
    Ok(o)
}

fn object_is_extensible(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let o = arg(&a, 0);
    Ok(Value::from_bool(is_object(o) && crate::proxy::is_extensible(vm, Obj::of(o))?))
}

fn object_seal(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let o = arg(&a, 0);
    // (A typed array's elements can't be made non-configurable, and one
    // whose length may change not non-extensible: SetIntegrityLevel's
    // steps, which fail there.)
    if is_object(o) && (crate::host_exotic::is_exotic(vm, Obj::of(o)) || Obj::of(o).class() == Class::TypedArray) {
        integrity(vm, Obj::of(o), false)?;
        return Ok(o);
    }
    if is_object(o) {
        vm.seal(Obj::of(o), false);
    }
    Ok(o)
}

fn object_freeze(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let o = arg(&a, 0);
    // (A typed array: as `object_seal`.)
    if is_object(o) && (crate::host_exotic::is_exotic(vm, Obj::of(o)) || Obj::of(o).class() == Class::TypedArray) {
        integrity(vm, Obj::of(o), true)?;
        return Ok(o);
    }
    if is_object(o) {
        vm.seal(Obj::of(o), true);
    }
    Ok(o)
}

fn object_is_sealed(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let o = arg(&a, 0);
    if is_object(o) && crate::host_exotic::is_exotic(vm, Obj::of(o)) {
        return test_integrity(vm, Obj::of(o), false).map(Value::from_bool);
    }
    Ok(Value::from_bool(!is_object(o) || vm.is_sealed(Obj::of(o), false)))
}

fn object_is_frozen(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let o = arg(&a, 0);
    if is_object(o) && crate::host_exotic::is_exotic(vm, Obj::of(o)) {
        return test_integrity(vm, Obj::of(o), true).map(Value::from_bool);
    }
    Ok(Value::from_bool(!is_object(o) || vm.is_sealed(Obj::of(o), true)))
}

/// TestIntegrityLevel of proxy `o` (`frozen` or sealed), through its
/// traps.
fn test_integrity(vm: &mut Vm, o: Obj, frozen: bool) -> Result<bool> {
    if crate::proxy::is_extensible(vm, o)? {
        return Ok(false);
    }
    for key in crate::proxy::own_keys(vm, o)? {
        if let Some(d) = crate::proxy::get_own_property(vm, o, key)?
            && (d.configurable == Some(true) || frozen && d.writable == Some(true))
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `Object.is(a, b)`: SameValue.
fn object_is(_: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    Ok(Value::from_bool(same_value(arg(&a, 0), arg(&a, 1))))
}

/// `Object.assign(target, …sources)`.
fn object_assign(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    // (A wrapper `target`, and each source's, held across getters and
    // setters: rooted.)
    let sc = Scope::new(vm);
    let t = vm.to_object_b(arg(&a, 0))?.root(&sc).v();
    assign_rooted(vm, t, &a)?;
    Ok(t)
}

/// [`object_assign`]'s sources into `t`.
fn assign_rooted(vm: &mut Vm, t: Value, a: &[Value]) -> Result<()> {
    for &src in a.iter().skip(1) {
        if src.is_undefined() || src.is_null() {
            continue;
        }
        let sc = Scope::new(vm);
        let so = Obj::of(vm.to_object_b(src)?.root(&sc).v());
        assign_from(vm, t, so)?;
    }
    Ok(())
}

/// [`object_assign`]'s source `so` into `t`.
fn assign_from(vm: &mut Vm, t: Value, so: Obj) -> Result<()> {
    let s = object_value(so.ptr());
    // A plain object's data properties, read from their slots while it
    // keeps its shape (a setter of the target's may change it); not
    // with a symbol among its keys, which come after the strings. All
    // its names are walked, each one's enumerability read at its
    // turn: a setter may have made a later one enumerable.
    let symbols = |vm: &Vm| so.shape().live().keys().iter().any(|&a| crate::symbol::is_symbol_atom(vm, a));
    if vm.plain_named(so)
        && (!so.shape().live().dictionary)
        && !symbols(vm)
        && let Some(slots) = vm.listed_slots(so, true, true)
    {
        let shape = so.shape();
        let names: Vec<Atom> = slots.iter().map(|&k| shape.live().keys()[k as usize]).collect();
        // (Held before any setter runs: one may delete a later name
        // and collect, and the atom freed be another name's.)
        names.iter().for_each(|&name| vm.hold_atom(name));
        for (&k, &name) in slots.iter().zip(&names) {
            let key = Key::Name(name);
            // (The slot checked too: a shape freed gives its address to
            // the next one made.)
            let cur = so.shape().live();
            let same = std::ptr::eq(cur, shape) && cur.keys().get(k as usize) == Some(&name);
            let attrs = if same { cur.attrs()[k as usize] } else { ACCESSOR };
            let v = if attrs & (ACCESSOR | DONT_ENUM) == DONT_ENUM {
                continue;
            } else if attrs & ACCESSOR == 0 {
                so.slot_value(cur.location(k))
            } else {
                match crate::proxy::get_own_property(vm, so, key)? {
                    Some(d) if d.enumerable == Some(true) => vm.get_key_b(s, key)?.take(),
                    _ => continue,
                }
            };
            // (Maybe a getter's new value, or one a setter of the
            // target's took out of `so`, held across a proxy's trap
            // lookup: rooted.)
            let step = Scope::new(vm);
            let v = step.root(v);
            vm.put_key(t, key, v.v())?;
        }
        return Ok(());
    }
    // (String keys, then symbols.)
    let keys = crate::proxy::own_keys(vm, so)?;
    for key in keys {
        let Some(d) = crate::proxy::get_own_property(vm, so, key)? else { continue };
        if d.enumerable != Some(true) {
            continue;
        }
        // (Maybe a getter's new value, held across a proxy's trap lookup:
        // rooted.)
        let step = Scope::new(vm);
        let v = vm.get_key_b(s, key)?.root(&step);
        vm.put_key(t, key, v.v())?;
    }
    Ok(())
}

/// `Object.values(o)` (`entries`: `Object.entries(o)`): the own
/// enumerable string-keyed properties' values, or `[key, value]` pairs.
fn values_or_entries(vm: &mut Vm, a: &[Value], entries: bool) -> Result<Value> {
    // take: rooted below with out; the plain path doesn't collect.
    let o = vm.to_obj_b(arg(a, 0))?.take();
    let ov = object_value(o.ptr());
    // A plain object's data properties, read from their slots: nothing
    // here runs user code.
    if vm.plain_named(o)
        && let Some(slots) = vm.listed_slots(o, false, true)
    {
        return Ok(vm
            .mu()
            .array_of_with(slots.len(), |vm, i| {
                let k = slots[i];
                let value = |o: Obj| o.field(k);
                if !entries {
                    return value(o);
                }
                let name = vm.atom_string(o.shape().live().keys()[k as usize]);
                let pair = [name, value(o)];
                // (Within `array_of_with`'s maker, where nothing collects.)
                #[allow(clippy::disallowed_methods)]
                let pair = vm.array_of(&pair);
                pair
            })
            .v());
    }
    // (A wrapper `o`, and `out`, held across getters: rooted.)
    let sc = Scope::new(vm);
    let _ = sc.root(ov);
    let out = vm.mu().new_array().root(&sc).v();
    let mut n = 0;
    for key in crate::proxy::own_keys(vm, o)? {
        if matches!(key, Key::Name(a) if crate::symbol::is_symbol_atom(vm, a)) {
            continue;
        }
        // (Enumerability as of now.)
        let Some(d) = crate::proxy::get_own_property(vm, o, key)? else { continue };
        if d.enumerable != Some(true) {
            continue;
        }
        // raw: stored in the pair where nothing collects.
        let v = vm.get_key_b(ov, key)?.raw();
        // (The pair made, and filled, where nothing collects.)
        let item = if entries {
            let k = vm.key_string(key);
            // raw: only calls that don't collect follow (allocation, stores, filling it).
            let pair = vm.mu().new_array().raw();
            crate::vm::array_push(vm, pair.v(), &[k, v.v()])?;
            pair
        } else {
            v
        };
        vm.create_data_property(out, Key::Index(n), item.v())?;
        n += 1;
    }
    Ok(out)
}

fn object_values(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    values_or_entries(vm, &a, false)
}

fn object_entries(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    values_or_entries(vm, &a, true)
}

/// `Object.getOwnPropertyDescriptors(o)`.
fn object_get_own_property_descriptors(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    // (A wrapper `o`, and `out`, held across a proxy's traps: rooted.)
    let sc = Scope::new(vm);
    let o = Obj::of(vm.to_object_b(arg(&a, 0))?.root(&sc).v());
    let op = object_value(vm.object_prototype);
    let out = vm.mu().new_plain(op).root(&sc);
    for key in crate::proxy::own_keys(vm, o)? {
        if let Some(d) = vm.own_property_b(o, key)?.take() {
            // (Its object made where nothing collects; defined on a new
            // ordinary object, which runs no JS.)
            // raw: only calls that don't collect follow (allocation, stores, filling it).
            let dv = vm.mu().from_descriptor(&d).raw();
            vm.create_data_property(out.v(), key, dv.v())?;
        }
    }
    Ok(out.v())
}

/// `Object.fromEntries(iterable)`: a plain object of its `[key, value]`
/// entries.
fn object_from_entries(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let it = arg(&a, 0);
    if it.is_undefined() || it.is_null() {
        return Err(Error::type_error(format!("{} is not iterable", crate::vm::shown(it))));
    }
    // (`out`, and the entry's key and value, each held across the getters
    // and conversion after it: rooted.)
    let sc = Scope::new(vm);
    let op = object_value(vm.object_prototype);
    let out = vm.mu().new_plain(op).root(&sc);
    crate::symbol::iterate(vm, it, |vm, entry| {
        if !is_object(entry) {
            return Err(Error::type_error(format!(
                "Iterator value {} is not an entry object",
                crate::vm::shown(entry)
            )));
        }
        let step = Scope::new(vm);
        let k = vm.get_key_b(entry, Key::Index(0))?.root(&step);
        let v = vm.get_key_b(entry, Key::Index(1))?.root(&step);
        let key = crate::intrinsics::to_property_key(vm, k.v())?;
        vm.create_data_property(out.v(), key, v.v())
    })?;
    Ok(out.v())
}

/// `Object.hasOwn(o, key)`.
fn object_has_own(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let sc = Scope::new(vm);
    let o = Obj::of(vm.to_object_b(arg(&a, 0))?.root(&sc).v());
    let key = crate::intrinsics::to_property_key(vm, arg(&a, 1))?;
    Ok(Value::from_bool(crate::proxy::get_own_property(vm, o, key)?.is_some()))
}

/// GroupBy(items, callback): each item with the key the callback gives it
/// (in order of first appearance), to `add`.
pub(crate) fn group_by(
    vm: &mut Vm,
    a: &[Value],
    mut add: impl FnMut(&mut Vm, Value, Value) -> Result<()>,
) -> Result<()> {
    let (items, f) = (arg(a, 0), arg(a, 1));
    if items.is_undefined() || items.is_null() {
        return Err(Error::type_error(format!("{} is not iterable", crate::vm::shown(items))));
    }
    if !is_callable(f) {
        return Err(Error::type_error(format!("{} is not a function", crate::vm::shown(f))));
    }
    let mut k = 0.0;
    crate::symbol::iterate(vm, items, |vm, v| {
        // (`v` held across the callback and `add`'s conversion of the key,
        // the key across `add`: rooted.)
        let step = Scope::new(vm);
        let v = step.root(v);
        let key = vm.call_b(f, Value::UNDEFINED, &[v.v(), Value::number(k)])?.root(&step);
        k += 1.0;
        add(vm, key.v(), v.v())
    })
}

/// `Object.groupBy(items, callback)`: a null-prototype object of arrays.
fn object_group_by(vm: &mut Vm, _: Value, a: Args<'_>) -> Result<Value> {
    let sc = Scope::new(vm);
    let out = vm.mu().new_plain(Value::NULL).root(&sc);
    group_by(vm, &a, |vm, key, v| {
        let key = crate::intrinsics::to_property_key(vm, key)?;
        // (`out` has no prototype and only these arrays: reading, defining
        // and pushing run no JS.)
        let group = match vm.own_property(Obj::of(out.v()), key) {
            Some(_) => vm.get_key_b(out.v(), key)?.take(),
            None => {
                // raw: only calls that don't collect follow (allocation, stores, filling it).
                let g = vm.mu().new_array().raw();
                vm.create_data_property(out.v(), key, g.v())?;
                g.v()
            }
        };
        crate::vm::array_push(vm, group, &[v])?;
        Ok(())
    })?;
    Ok(out.v())
}

/// `Object.prototype.hasOwnProperty(key)`.
fn object_has_own_property(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let key = vm.to_key(arg(&a, 0))?;
    // take: given at once to the next call.
    let o = vm.to_obj_b(this)?.take();
    if crate::host_exotic::is_exotic(vm, o) {
        return Ok(Value::from_bool(crate::proxy::get_own_property(vm, o, key)?.is_some()));
    }
    Ok(Value::from_bool(vm.own_property(o, key).is_some()))
}

/// SetIntegrityLevel of proxy `o` (`frozen` or sealed), through its traps.
fn integrity(vm: &mut Vm, o: Obj, frozen: bool) -> Result<()> {
    if !crate::proxy::prevent_extensions(vm, o)? {
        return Err(Error::type_error("Cannot prevent extensions"));
    }
    for key in crate::proxy::own_keys(vm, o)? {
        let mut d = Desc { configurable: Some(false), ..Desc::default() };
        if frozen {
            let Some(current) = crate::proxy::get_own_property(vm, o, key)? else {
                continue;
            };
            if current.is_data() {
                d.writable = Some(false);
            }
        }
        if !crate::proxy::define_property(vm, o, key, &d)? {
            return Err(Error::type_error("Cannot redefine property"));
        }
    }
    Ok(())
}

/// `Object.prototype.isPrototypeOf(v)`.
fn object_is_prototype_of(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let v = arg(&a, 0);
    if !is_object(v) {
        return Ok(Value::FALSE);
    }
    // (A primitive's new wrapper, compared after the traps: rooted, its
    // address not another's meanwhile.)
    let sc = Scope::new(vm);
    let o = Obj::of(vm.to_object_b(this)?.root(&sc).v());
    // (Each step V.[[GetPrototypeOf]](), 20.1.3.3: a proxy's trap runs.)
    let mut hops = 0;
    let sc_p = Scope::new(vm);
    let p = crate::proxy::walk_prototype(vm, Obj::of(v), &mut hops)?.root(&sc_p);
    while p.peek().is_cell() {
        if as_object(p.peek()) == o.ptr() {
            return Ok(Value::TRUE);
        }
        p.set(crate::proxy::walk_prototype(vm, Obj::of(p.peek()), &mut hops)?.take());
    }
    Ok(Value::FALSE)
}

/// `Object.prototype.propertyIsEnumerable(key)`.
fn object_property_is_enumerable(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let key = crate::intrinsics::to_property_key(vm, arg(&a, 0))?;
    // take: given at once to the lookup, which roots what it holds.
    let o = vm.to_obj_b(this)?.take();
    Ok(Value::from_bool(crate::proxy::get_own_property(vm, o, key)?.is_some_and(|d| d.enumerable == Some(true))))
}

/// `Object.prototype.toLocaleString()`: `this.toString()`.
fn object_to_locale_string(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    if this.is_undefined() || this.is_null() {
        return Err(Error::type_error("Object.prototype.toLocaleString called on null or undefined"));
    }
    let sc_f = Scope::new(vm);
    let f = vm.get_atom_b(this, vm.a_to_string)?.root(&sc_f);
    vm.call_b(f.peek(), this, &[]).map(Fresh::take)
}

/// `Object.prototype.__proto__`'s getter.
fn object_get_proto(vm: &mut Vm, this: Value, _: Args<'_>) -> Result<Value> {
    // take: given at once to the next call.
    let o = Obj::of(vm.to_object_b(this)?.take());
    vm.prototype_of_b(o).map(Fresh::take)
}

/// `Object.prototype.__proto__`'s setter.
fn object_set_proto(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    let proto = arg(&a, 0);
    if this.is_undefined() || this.is_null() {
        return Err(Error::type_error("Object.prototype.__proto__ called on null or undefined"));
    }
    if !(proto.is_null() || is_object(proto)) || !is_object(this) {
        return Ok(Value::UNDEFINED);
    }
    if !crate::proxy::set_prototype_of(vm, Obj::of(this), proto)? {
        return Err(Error::type_error("Cannot set prototype"));
    }
    Ok(Value::UNDEFINED)
}

fn define_accessor_half(vm: &mut Vm, this: Value, a: &[Value], setter: bool) -> Result<Value> {
    // (A wrapper `o` held across the key's conversion: rooted.)
    let sc = Scope::new(vm);
    let o = Obj::of(vm.to_object_b(this)?.root(&sc).v());
    let f = arg(a, 1);
    if !is_callable(f) {
        return Err(Error::type_error("Getter must be a function"));
    }
    let key = vm.to_key(arg(a, 0))?;
    let d = Desc {
        get: (!setter).then_some(f),
        set: setter.then_some(f),
        enumerable: Some(true),
        configurable: Some(true),
        ..Desc::default()
    };
    if !vm.define_own_property(o, key, &d)? {
        return Err(Error::type_error("Cannot redefine property"));
    }
    Ok(Value::UNDEFINED)
}

fn object_define_getter(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    define_accessor_half(vm, this, &a, false)
}

fn object_define_setter(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    define_accessor_half(vm, this, &a, true)
}

fn lookup_accessor_half(vm: &mut Vm, this: Value, a: &[Value], setter: bool) -> Result<Value> {
    let sc = Scope::new(vm);
    let o = vm.to_object_b(this)?.root(&sc).v();
    let key = vm.to_key(arg(a, 0))?;
    // (A proxy's through its traps: each object held across them, rooted.)
    let p = sc.root(o);
    while p.v().is_cell() {
        let po = Obj::of(p.v());
        // take: used at once: its getter given to the call, or its value returned.
        let (d, next) = match vm.own_property_b(po, key)?.take() {
            Some(d) => (Some(d), Value::NULL),
            None => (None, vm.prototype_of_b(Obj::of(p.v()))?.take()),
        };
        if let Some(d) = d {
            return Ok(if d.is_accessor() {
                if setter { d.set.unwrap() } else { d.get.unwrap() }
            } else {
                Value::UNDEFINED
            });
        }
        p.set(next);
    }
    Ok(Value::UNDEFINED)
}

fn object_lookup_getter(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    lookup_accessor_half(vm, this, &a, false)
}

fn object_lookup_setter(vm: &mut Vm, this: Value, a: Args<'_>) -> Result<Value> {
    lookup_accessor_half(vm, this, &a, true)
}
