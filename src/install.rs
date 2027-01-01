//! What a realm's builtins are made with (`Vm::init_realm_with`), and
//! what the realms share of them.
//!
//! Every realm makes the same builtins in the same order, each a function
//! object, prototype or property of its own: what JavaScript can tell
//! apart or change is never shared. What it can't see is kept from the
//! first realm for the next ones, which find it by its place in that
//! order:
//!
//! - the natives' codes (`Vm::native_code`), a realm's function objects
//!   having its number themselves (`realm::of_function`);
//! - the names' atoms, found without hashing;
//! - how many properties each object got, so that its slot table is made
//!   once, of the right size.
//!
//! A place is a guess, checked where a wrong one would matter: a realm may
//! have a builtin another lacks.
//!
//! And an object being made gets one shape of its own, which its
//! properties are added to in place, rather than one a property: no
//! script has run on it, so no cache nor compiled code has seen the
//! shape, and no transition leads to it. Once the realm is made these are
//! ordinary shapes.

use crate::object::{Atom, DONT_ENUM, FieldType, Obj, Object, Shape, object_value};
use crate::raw::{Live, ObjectPtr};
use crate::value::Value;
use crate::vm::{Code, NativeFn, Vm, as_field};

/// What the realms share, and what one being made has used of it.
#[derive(Default)]
pub(crate) struct Builtins {
    /// The builtins are being made.
    pub(crate) installing: bool,
    /// A realm was made since a full marking last collected shapes (see
    /// `gc::SHAPE_SWEEP_MIN`).
    pub(crate) shapes_unswept: bool,
    /// The natives' codes, every realm's (pinned: see `Code::pinned`), and
    /// how many of them this realm has.
    codes: Vec<*const Code>,
    codes_at: usize,
    /// The names the first realm asked for.
    names: Vec<Atom>,
    names_at: usize,
    /// The properties of each object with a shape of its own, in the
    /// order of their shapes.
    sizes: Vec<u32>,
    /// The objects' own shapes, for a look by address and in order.
    own: crate::jit::HashSet<usize>,
    own_order: Vec<*const Shape>,
    /// The shape of this realm's natives, without properties.
    native_shape: Option<*const Shape>,
}

/// How far past its place a name is looked for: a few are only some
/// realms'.
const NAMES_AHEAD: usize = 8;

impl Vm {
    /// The current realm's builtins are about to be made.
    pub(crate) fn start_builtins(&mut self) {
        let b = &mut self.builtins;
        b.installing = true;
        (b.codes_at, b.names_at) = (0, 0);
        b.own.reserve(b.sizes.len());
    }

    /// They are made: their shapes are like any other from here on.
    pub(crate) fn finish_builtins(&mut self) {
        let b = &mut self.builtins;
        b.installing = false;
        b.shapes_unswept = true;
        if b.sizes.is_empty() {
            b.sizes = b.own_order.iter().map(|s| s.live().keys().len() as u32).collect();
        }
        (b.own, b.own_order, b.native_shape) = Default::default();
    }

    /// The code of a builtin, which every realm's function object of it
    /// runs: the one at its place, if `f`'s and named `prefix` and `name`,
    /// else a new one. `realm` is the function object's (`realm::SHARED`)
    /// or the caller's (`realm::NONE`).
    pub(crate) fn builtin_code(
        &mut self,
        prefix: &str,
        name: &str,
        f: NativeFn,
        nparams: u32,
        ret: crate::jit::Ty,
        constructs: bool,
        realm: u32,
    ) -> *const Code {
        let same = |c: &*const Code| {
            let c = c.live();
            c.native.is_some_and(|g| std::ptr::fn_addr_eq(g, f))
                && c.nparams == nparams
                && c.constructs == constructs
                && c.ret_hint.get() == ret
                && c.realm == realm
                && c.name.len() == prefix.len() + name.len()
                && c.name.ends_with(name)
                && c.name.starts_with(prefix)
        };
        let at = self.builtins.codes_at;
        if let Some(k) = self.builtins.codes[at..].iter().position(same) {
            self.builtins.codes_at = at + k + 1;
            return self.builtins.codes[at + k];
        }
        let code =
            self.native_code_with(&[prefix, name].concat(), f, nparams, ret, constructs, false, None, None, realm);
        self.builtins.codes.insert(at, code);
        self.builtins.codes_at = at + 1;
        code
    }

    /// `Vm::intern_name` of a builtin's name: likely the atom at its
    /// place. (Its text is compared: this realm may ask for its names in
    /// another order. The atoms stay, interned before `atoms_fixed`.)
    pub(crate) fn intern_builtin_name(&mut self, s: &str) -> Atom {
        let at = self.builtins.names_at;
        let end = self.builtins.names.len().min(at + NAMES_AHEAD);
        for k in at..end {
            let a = self.builtins.names[k];
            if self.atom_is(a, s) {
                self.builtins.names_at = k + 1;
                self.use_atom(a);
                return a;
            }
        }
        let a = self.intern_hashed(s);
        if self.realms.is_empty() {
            self.builtins.names.push(a);
            self.builtins.names_at = self.builtins.names.len();
        }
        a
    }

    /// The shape of native function objects without properties.
    pub(crate) fn builtin_native_shape(&mut self) -> *const Shape {
        if let Some(s) = self.builtins.native_shape {
            return s;
        }
        let fp = object_value(self.function_prototype);
        let s = self.root_shape(crate::object::Class::Native, fp, 0);
        self.builtins.native_shape = Some(s);
        s
    }

    /// `Vm::add_property_with` to `o`, an object being made: its shape is
    /// its own, changed in place. (An object's first property makes the
    /// shared transition, a constructor's `prototype` being often its only
    /// one; its second a shape of its own.)
    pub(crate) fn add_builtin_property(&mut self, o: Obj, name: Atom, value: Value, attrs: u8) -> u32 {
        let shape = o.shape();
        let s = shape.live();
        if !self.builtins.own.contains(&(shape as usize)) {
            let new = self.builtin_shape(shape, name, attrs);
            return self.add_property_shaped(o, new, value);
        }
        self.note_property(s, name);
        let cell = self.new_field_cell();
        let slot = s.keys().len() as u32;
        let slots = s.slots.with(name, attrs, cell);
        // SAFETY: a builtin's own shape, and no reference into its slots
        // is used past here.
        unsafe { s.slots.set(slots) };
        // (A lookup made since may have found no such property.)
        self.proto_epoch = self.proto_epoch.wrapping_add(1);
        if slot >= s.capacity.get() {
            self.reserve_props(o, slot - s.capacity.get());
        }
        // The first store to a field that no code knows yet: its type is
        // the value's.
        let t = FieldType::of(value);
        // SAFETY: the field's cell, just made, and `o`'s slot for it, which
        // it has room for.
        unsafe {
            (*cell).set(t);
            crate::heap::store(o.ptr().cast(), Object::slot(o.ptr(), s.location(slot)), as_field(t, value));
        }
        slot
    }

    /// The shape of an object being made, of shape `shape`, which isn't
    /// its own, with property `name` too.
    fn builtin_shape(&mut self, shape: *const Shape, name: Atom, attrs: u8) -> *const Shape {
        let s = shape.live();
        if s.keys().is_empty() || s.fixed || s.dictionary {
            return self.transition_with(shape, name, attrs);
        }
        self.note_property(s, name);
        let size = self.builtins.sizes.get(self.builtins.own_order.len()).copied().unwrap_or(0);
        let slots = s.slots.with_room(name, attrs, self.new_field_cell(), size);
        self.unique_left(s);
        // (A script's object may have the shape left, its first property's.)
        self.shape_extended_apart(s);
        let t = self.add_shape(Vm::successor(s, slots));
        self.builtins.own.insert(t as usize);
        self.builtins.own_order.push(t);
        t
    }

    /// Define builtin `o`'s property `name`, which it doesn't have.
    pub(crate) fn define_builtin(&mut self, o: Obj, name: Atom, v: Value, attrs: u8) {
        debug_assert!(o.shape().live().lookup(name).is_none(), "a builtin's property defined twice");
        self.add_property_with(o, name, v, attrs);
    }

    /// The constant string of `s`, a builtin's (ASCII), made without a
    /// buffer of the heap's for its units.
    pub(crate) fn builtin_string(&mut self, s: &str) -> Value {
        let mut units = [0u16; 48];
        if !s.is_ascii() || s.len() > units.len() {
            return self.string_constant(&s.encode_utf16().collect::<Vec<_>>());
        }
        for (u, b) in units.iter_mut().zip(s.bytes()) {
            *u = b.into();
        }
        self.string_constant(&units[..s.len()])
    }

    /// A builtin accessor's function, named `prefix` ("get " or "set ")
    /// and `name`.
    pub(crate) fn accessor_function(&mut self, prefix: &str, name: &str, f: NativeFn, nparams: u32) -> Obj {
        if !self.builtins.installing {
            return self.native_function(&[prefix, name].concat(), f, nparams, crate::jit::Ty::Any, false);
        }
        let code = self.builtin_code(prefix, name, f, nparams, crate::jit::Ty::Any, false, crate::realm::SHARED);
        self.native_object(code)
    }

    /// Define natives `fs` on builtin `o`, being made (see
    /// `Vm::define_natives`).
    pub(crate) fn define_builtin_natives(&mut self, o: Obj, fs: &[(&str, NativeFn, u32)]) {
        for &(name, f, n) in fs {
            let fo = self.native_function(name, f, n, crate::jit::Ty::Any, false);
            let a = self.intern_builtin_name(name);
            self.add_property_with(o, a, object_value(fo.ptr()), DONT_ENUM);
        }
    }
}
