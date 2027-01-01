# Object model

How cloison represents JS objects: their layout, their shapes, their
elements, the inline caches that read them, and what the JIT and the
collector rely on. Goals, in order:

1. **DeltaBlue-class code runs fast**: class hierarchies, prototype methods,
   polymorphic calls, object graphs held in collections.
2. **Dispatch stays cheap**: a property access that hits its cache is a
   shape compare and a load, and handlers that don't deal with objects pay
   nothing for them.
3. **Objects compiled code proves local cost nothing**: `const o = {x: a,
   y: b}; return o.x + o.y` runs as `a + b` (scalar replacement, below).

The code: `src/object.rs` (objects, shapes, field types),
`src/layout.rs` (what compiled code reads of them), `src/vm.rs`
(transitions, deletes, inline-cache misses), `src/props.rs` (property
attributes, freezing), `src/far.rs` (far elements), `src/jit.rs`. The
heap and the collector are in `docs/gc.md`; far arrays in
`docs/sparse-arrays.md`; calls in `docs/direct-calls.md`.

## Objects

### Header and layout

Every object is a heap cell: a 32-byte header, then words that depend on
the class, then its in-object slots.

```text
 0  shape       *const Shape     names → slots, prototype, in-object capacity
 8  class u8, flags u8, kind u8, cap_hi u8, elems_len u32
16  props       *mut Value       out-of-line slots
24  elems       *mut Value       elements (a string's units, a typed array's bytes)
32  code        not in plain objects and arrays: a function's code, …
40  aux         buffers, views, collection iterators, BigInts, native functions
                             (their realm)
32, 40 or 48    in-object slots …
```

`object::Object` is the runtime's view, `layout::Header` compiled code's,
and `same_layout!` checks that they agree. Plain objects and arrays, most
of what programs make, have no `code` word: their slots start at 32.
Other classes have it, and a few an `aux` word too
(`layout::extra_words`), so where the slots start depends on the class
(`layout::slots_offset`).

`kind` and `cap_hi` hold the number of in-object slots the object was
allocated with (`Object::inline_cap`). A shape's capacity may shrink
after the object is made (slack tracking, below), so the collector sizes
the cell from the header, not from the shape. A typed array has no
in-object slots and keeps its element type in `kind` instead.

`props` and `elems` point at arrays of values: separate cells whose
header word holds their capacity (`VALUES | cap << 32`). `elems_len` is
the number of elements in use.

The flags (`layout.rs`, `object.rs`):

| flag | meaning |
|---|---|
| `EXTERNAL` | always set; a leftover of an abandoned two-heap design |
| `PROTOTYPE` | the object is some shape's prototype |
| `SPARSE` | it has integer keys stored as named properties (see Elements) |
| `NOT_EXTENSIBLE`, `SEALED`, `FROZEN` | `Object.preventExtensions`, `seal`, `freeze` |
| `LENGTH_READ_ONLY` | an array's `length` is read-only |
| `FAR` | an array's `length` and its elements past the dense prefix are in the far store |

Bits 64 and 128 mean other things in other classes (`MAPPED`,
`RAW_JSON`, `ERROR`, `DETACHED`, `FN_NAME_DELETED`…), each documented
in `object.rs`.

The marker thread reads objects while the mutator writes them. So
`shape`, `props`, `elems` and `code` are `layout::Racy` or
`layout::Published` words: a shape changes only through
`object::set_shape`, and slots through `layout::store_word` or
`heap::store`. `layout::Header`'s docs give the contract.

### In-object and out-of-line slots

A shape's first `capacity` slots are in the object, the rest in `props`.
An inline cache that checked the shape knows where a property lives, and
keeps it as one `i32` (`Shape::location`): a byte offset from the object
if non-negative, else `!index` into `props`. `props` grows by doubling
(`Vm::reserve_props`).

How many slots an object gets in itself is decided per allocation site:

- **Constructors** use slack tracking (`Code::ctor_capacity`,
  `Vm::construct_done`). Until the first `new` returns, objects get
  `MAX_INLINE_CAPACITY` (64) slots and a root shape of their own. Then
  the shapes reached from that root shrink, in place, to the most
  properties any object has (at least 1), and later objects get that.
  The capacity grows again, with a new root, if an object outgrows it. A
  constructor shared by several prototypes (`CtorProto`) settles once 8
  objects have been made, so it counts properties added after the
  constructor too (Raytrace's `IntersectionInfo`).
- **Object literals** get room for their properties (`CreateObject`'s
  count).

## Shapes

### Transitions and slot tables

A shape (`object::Shape`, V8's map, JSC's structure) holds the class, the
prototype, the in-object capacity and the slots: for each, the property,
its attributes (`READ_ONLY`, `DONT_ENUM`, `DONT_DELETE`, `ACCESSOR`) and
its field cell (see Field types). Shapes are Rust allocations
(`ShapeSlab`), not heap cells.

Objects built the same way share shapes. Roots are keyed by class,
prototype and capacity (`Vm::roots`). Adding a property follows the
transition for that name and those attributes, or makes it
(`Vm::transition_with`). A shape with many transitions (16,
`WIDE_TRANSITIONS`) also keeps them in a hash table
(`Vm::wide_transitions`).

A lineage of shapes shares one slot table (`object::SlotTable`), each
shape a prefix of it (`object::Slots`), as V8's maps share descriptor
arrays. A transition from the shape that has all of the table appends in
place; a branch copies. So an object's properties cost one slot each, not
one copy of the slots per shape. Lookups scan up to 8 slots linearly,
then use an index the table builds once linear scans have cost about as
much.

Each shape knows the one it was made from (`Shape::parent`), and what
compiled code assumed of it:

- **Stable** (`Shape::is_stable`, V8's stable maps): no object of it has
  gained a property or moved to other elements yet. Compiled code may then
  treat an object of at least this shape as one of exactly it; the first
  transition from it drops that code (`Shape::relied`,
  `Vm::shape_left_stable`).
- **Left** (`Shape::left`): an object of it or of a descendant lost a
  property, or changed attributes or its prototype. An object "of at least
  this shape" may then lack its slots, and code that assumed otherwise is
  dropped (`lineage_relied`, `Vm::shape_left`).
- **Fixed** (`Shape::fixed`): shared by objects that take no new
  properties (`fix_shape`, for `preventExtensions`, `seal`, `freeze`).
  A property added anyway gets an unshared successor.

### Prototypes

An object that becomes a prototype (`Vm::make_prototype`) gets the
`PROTOTYPE` flag and a **unique** shape: never shared, never cached as a
transition source. A property added to it makes a fresh unique successor.

Every change to a prototype's shape bumps `Vm::proto_epoch`. Inline
caches for prototype loads hold the holder object and the epoch they were
filled under, so one counter invalidates every cached prototype-chain
load at once. V8 and JSC invalidate per prototype with validity cells;
the global epoch is the simple version. A store transition is cached with
the epoch too: a prototype may have gained a setter or a read-only
property of that name since. A property found nowhere is cached as a load
from `Vm::missing_holder`, an object whose one slot holds `undefined`.

Compiled code keeps working across most prototype changes. A lookup it
compiled marks the shapes of the prototypes on its way
(`jit::rely_on_protos`, `Shape::proto_relied`), and a prototype slot whose
value it folded (a method, say) goes in `Vm::relied_slots`. A change to
such a prototype or slot drops all compiled code
(`Vm::prototypes_changed`, which bumps `jit_proto_epoch` too). A change to
any other prototype, such as a class being set up, bumps `proto_epoch`
alone (`Vm::prototype_reshaped`). A prototype moving to a new shape
carries its `proto_relied` mark along (`set_shape`).

A proxy is an object whose shape has no properties and a null
prototype; its traps answer instead. Until one is made a prototype
(`Vm::proxy_protos`, set by `make_prototype`), only a receiver itself can
be a proxy: no chain has one past its first object, so a walk of the
chain (`proxy::chain_has_proxy`, the megamorphic tables below) needs no
proxy check, however many proxies exist. Setting the flag bumps both
prototype epochs and drops compiled code, so every chain cached before is
looked up again.

A prototype with an indexed accessor or a read-only element, or a proxy
as a prototype, sets `Vm::indices_protected` (`protect_indices`): from
then on a store adding an element looks up the chain, and compiled code
that stores elements without looking is dropped.

### Deletes and dictionary mode

A `delete` gives the object a shape without the property
(`Vm::delete_named`):

- Deleting the property added **last** takes the object back to the
  shared shape it got it from (`Vm::parent_without_last`), as V8 rolls a
  map back. Without it, each of MathJax's 430,000 bound functions (whose
  closure's last property is `prototype`) got two shapes of its own.
- Otherwise, from a **shared** shape, a plain object takes that shape's
  successor for the delete: a transition under the name with attributes
  `DELETED`, which keeps the other fields' cells and which every object of
  that shape deleting that property shares. Caches still hold it, so an
  object that deletes once and is read after keeps its reads cached.
- Other objects get a **unique** shape, with a table and field cells of
  their own.

A plain object deleting **again** (from a unique shape, or from a delete's
successor or a shape made from one, `Shape::from_delete`) goes to
**dictionary mode** (`Shape::dictionary`, `Vm::to_dictionary`). Not a
prototype, nor the global object, nor one with flags
(`may_be_dictionary`). Its shape is its own and changes in place: a
delete buries the property's slot (`Vm::dict_remove`), an add appends one
(`Vm::transition_with`), and the fields all share one cell typed `Any`
(`Vm::dictionary_cell`). So one object's add/delete churn makes no
shapes, tables or cells.

A buried slot keeps its place. Its key is `Vm::a_hole`, a private name's
atom no lookup asks for and no key listing shows; its value is
`undefined`. The slots after it don't move, so a delete's time doesn't
grow with the object. The last slot deleted is dropped, with the buried
ones before it. Once more than 8 slots are buried and they are over half
of them, the others move down in order (`Vm::dict_compact`), as they do
before the shape is copied.

An object used as a **table** goes there without a delete: a plain object
with 128 properties (`DICTIONARY_AT`; `CLOISON_DICTIONARY_AT` sets it, 0
for never) that gets one more by a computed key, one no object of its
shape got before (`Vm::keyed_table`, from `Vm::set` and
`Vm::create_data_property`: `o[k] = v`, `JSON.parse`,
`Object.fromEntries`, `Object.groupBy`, spreads). Keyed by names made at
run time, such an object would make a shape, a transition and a field
cell per key (the SheetJS app made 705,000 shapes). An object whose next
shape exists already (named stores or a literal made it) takes it, and
named stores always add a shape: caches and the JIT read such objects by
shape. V8 normalizes past 128 properties out of the object, and past 12
on a keyed store (`Map::TooManyFastProperties`).

Since a dictionary shape's slots change without its address changing,
nothing may rely on one: no inline cache holds one (`install`,
`note_accessor`), nor the lookup and megamorphic tables (`Vm::lookup`,
`mega_note`, `mega_store_note`, `Vm::interp_megas`), nor a constructor's
result (`construct_done`), nor a field's or the elements' type
(`FieldType::of`, `push_key`), nor the JIT's types (`Ty::of`). Its
elements are `Any`, so no elements transition copies it. Every access to
it takes the miss path. Anything that would copy its shape (attributes,
extensibility, the prototype, becoming a prototype, elements with
attributes) first takes it out of dictionary mode, to a unique shape
(`Vm::leave_dictionary`).

V8 (`LookupIterator::Delete`, `Map::Normalize`) normalizes at the first
delete instead, to a dictionary map shared by objects normalized alike,
each with its own hash table; its caches keep that map with handlers that
look the name up (`LoadNormal`, `StoreNormal`). Here the shape's slots
stay what every generic path reads (keys, descriptors, `for-in`, JSON,
freezing), and the miss path does the lookup. A handler of V8's kind
would help if objects in dictionary mode turn out hot at cached sites.

### Field types

Each slot has a field cell (`object::FieldCell`), made by the transition
that added the field and shared by every shape descending from it. It
holds a `FieldType`: what every value stored in the field has been.

| type | meaning |
|---|---|
| `None` | nothing stored yet |
| `Int` | int32s |
| `Num` | numbers, stored as doubles (V8's double fields, boxed the NaN way) |
| `Obj(s)` | objects that had shape `s` when stored |
| `Any` | anything |

A type only generalizes: `Vm::store_field` joins the stored value's type
in. Generalizing a type that compiled code relied on
(`Shape::field_type_relied`, recorded in `Vm::field_deps`) drops that
code. In a `Num` field every store converts int32s, so compiled code reads
a double in the object without a check. A field that was `Int` keeps its
int32s until the JIT compiles a load from it; then those in objects' own
memory become doubles (`Vm::int_fields_to_doubles`). Out-of-line ones may
stay int32s, so loads from there check.

`Obj(s)` gives the JIT `Ty::Ext(s)` for a load: the object may have gained
properties since it was stored, but transitions only append slots, so
`s`'s own properties are where `s` has them. A prototype has its own copy
of its shape: a lineage one of whose objects became a prototype
(`Shape::proto_lineage`) makes stores into objects typed by it go
through `store_field`.

A cell also says whether the field is **constant**: every store either
filled it (it held `undefined`) or stored what it held. On the global
object and on functions (constructors' statics, DeltaBlue's
`Direction.FORWARD`), compiled code takes a constant field's value as a
constant without a check (`jit::fold_constant_loads`). A store that
changes it makes it mutable and drops that code; inline caches cache
stores to such fields only once they are mutable. So do a hundred stores
of what the field holds, if no compiled code took its value
(`FieldCell::kept`), for them to be cached. Stores to a prototype are
never cached, the global object's neither once an object is made from it.

## Elements

An object's elements are a dense array of values in `elems`, with
`elems_len` in use. A hole is `Value::EMPTY`; there is no separate holey
kind. A load that finds a hole looks the index up the prototype chain. A
store into a hole takes the fast path unless `Vm::indices_protected` is
set (see Prototypes).

**Elements' type.** The shape holds the type of every element stored in
objects of it (`Shape::elems`, a `FieldType`, with `elems_code` the encoded
form stores check). Unlike a field's type it is part of the shape, as
V8's elements kinds are part of the map: an element store that doesn't
fit moves the object to a shape with a more general type
(`Vm::store_element`, `Vm::elements_transition`). So a shape guard also
guarantees the elements' type. An array with no elements yet has
`NO_ELEMENTS`, which no value fits, so its first store picks a type. A
shape has at most 8 element transitions to object shapes
(`MAX_ELEM_SHAPES`); past them, elements are `Any`.

Shapes that differ only by their elements' type form a **family**
(`Shape::family`). They find the same property in the same prototype, so
a polymorphic load can guard on the family rather than on each shape
(`family_*` stencils). Element transitions made by pushes are cached in
the shape (`Shape::push`, a `layout::PushCache` keyed by the pushed
value's `object::push_key`), so the `array_push` stencils make them
without calling the runtime.

**Sparse keys.** An integer key too far past an object's elements
(`SPARSE_GAP`), or an element with attributes of its own or an accessor,
is a named property of the shape, and the object gets the `SPARSE` flag:
keyed accesses check those after the elements.

**Far arrays.** An array whose elements are a small share of its length,
or longer than `MAX_ELEMENTS` (2^28), is **far** (`far.rs`,
`docs/sparse-arrays.md`): the `FAR` flag, a dense prefix in `elems` as
usual, and the length and the other elements in a hash table (the far
store) kept in the last word of the elements' cell. `far::Density`
decides when an array goes far and back. Compiled code exits on `FAR`
where it reads a length, and a far array's shape takes no store's fast
path.

`SEALED` and `FROZEN` cover the dense and far elements; `elems` of
buffers, views and strings hold bytes or units, and those classes have no
own indexed properties of the usual kind (`Class::no_elements`).

## Inline caches

Property bytecodes carry an inline-cache slot: `GetNamed`, `SetNamed`,
`GetKeyed`, `SetKeyed`, `LdaGlobal`, `StaGlobal`, `CreateObject`, `Call`
and `Construct`, among others. A method call is a `GetNamed` and a `Call`
with the receiver as `this`. The property name lives apart, in
`Code::ic_names`, as only misses need it.

A slot (`vm::Ic`, 32 bytes) has 4 ways (`IC_WAYS`): a named access is
polymorphic up to four receiver shapes. A way holds:

- `shape`: the receiver's;
- `loc`: where the property is (`Shape::location`), or a special value:
  an array's `length` (`LENGTH_LOC`), a typed array's, buffer's or
  string's bytes (`BYTES_LOC`), an append at an array's length
  (`APPEND_LOC`), an accessor in a prototype (`ACCESSOR_LOC`, which the
  JIT inlines);
- `holder`: for a prototype load, the prototype holding the property; for
  a store, the field's type, encoded (`FieldType::encode`), which the
  stored value must fit or the store takes the slow path;
- `new_shape`: for a store, a cached transition (in the interpreter,
  always to an in-object slot);
- `epoch`: the prototype epoch, for prototype loads and transitions.

The interpreter's hit path checks way 0 only: load the receiver's shape,
compare, load the slot, dispatch. A miss checks the other ways before the
lookup. Global loads use way 0 only, with the global object's shape.

**Megamorphic sites.** When all ways are taken, a new shape replaces way
0 (`install`). Behind the caches:

- `Vm::lookups`: a table of lookups by shape and name, for the miss path
  (`Vm::lookup`);
- `Vm::interp_megas`: the interpreter's table of own data properties by
  shape and name, probed before a miss's lookup;
- `Vm::megas` and `Vm::mega_stores` (`layout::MegaEntry`, `MegaStore`):
  the tables compiled code probes inline at sites given up on as
  megamorphic (`Vm::megamorphic`; the `get_named_rt` and `set_named_rt`
  stencils), filled by `mega_note` and `mega_store_note`.

`Vm::megas` and `Vm::mega_stores` are each 1 + 2048 entries long
(`layout::MEGAS`): entry 0 holds the address of `Vm::proto_epoch`, which
the stencils load next to the entry they probe, and the others are
indexed by the top bits of (shape ^ name << 32) times a Fibonacci
constant (`mega_index`), so that every bit of the shape's address
reaches the index. `Vm::megas` is direct-mapped. `Vm::mega_stores` is
two-way: a store entry also goes in its neighbour (`mega_pair`, the
index's low bit flipped) when a new entry takes its place, and the
stencils probe both.

A load entry (`MegaEntry`) holds the receiver's shape and the name's
atom, then one of three answers:

- an own data property: `addr` 0, and `off` the slot's byte offset in the
  object, or `!off` bytes into its out-of-line slots; the shape alone
  guards it;
- a prototype's data property: `addr` the holder's slot, valid while
  `proto_epoch` is the entry's `epoch` (a prototype that moves, or whose
  shape changes, moves the epoch or clears the table: `forget_lookups`);
- a property the receiver lacks: `addr` a static `undefined` (`ABSENT`),
  read as a prototype's slot is, under the same epoch. A property added
  to the receiver changes its shape; one added to a prototype moves the
  epoch. `name` (a function's has no slot), names that may be numeric (by
  their first character, `maybe_numeric`: a typed array on the chain
  answers for those) and a proxy receiver (its trap) are never cached as
  absent.

A hit is a probe, a shape and name compare, the epoch's compare for a
prototype's or an absent entry, and one load. `mega_note` fills an entry
after the runtime did a load, from the lookup's answer: plain objects,
and typed arrays for their named properties (they keep those in slots;
`Vm::typed_named` leaves out `length`, a getter, and canonical numeric
names, their elements). It leaves out accessors, dictionary shapes,
`length`, other realms, and everything once a proxy has been made a
prototype.

The runtime's keyed loads (`rt_get_keyed`, behind a `GetKeyed` given up
on) read a string key that keeps its atom (no index: `property_key`)
through the same table, `Vm::mega_get` as the stencils' probe, before
`Vm::get_keyed`. Keys there can outnumber the table: thousands of names,
mostly absent, tested on a few shapes. So a keyed miss notes its entry
only if that entry is empty or the same (shape, name) missed it last
(`Vm::mega_misses`, a key per entry, `mega_note_keyed`): a key that
recurs is cached on its second miss, while a stream of keys that would
only evict each other, and named loads' entries, writes nothing and
costs no second lookup.

A store entry (`MegaStore`) holds the shape and the name, the slot's
location, the field's type (`FieldType::encode`, or a shape) the value
must fit, and for a transition the new shape and the epoch it was taken
under (a prototype may have gained a setter or a read-only property of
that name since), the out-of-line room checked when the store runs. An
int32 stored into a field that holds doubles is converted and stored, out
of the hot path, as the runtime would. Each entry has two ways: a new
entry moves the one in its place to its neighbour (`mega_pair`).
`mega_store_note` takes plain objects, functions' own properties (not a
new one) and typed arrays' named properties only, no prototypes, global
object, constant fields or dictionaries, and nothing once a proxy has been
made a prototype.

The caches are the JIT's **type feedback**: the types of values at a
function's entry say nothing of the shapes its loops will see, but the
caches do.

## The JIT

- **Shape guards.** Property accesses compile to stencils with the shape
  and the offset patched in, fed by the inline caches. A mismatch exits to
  the interpreter. A polymorphic access dispatches on up to four shapes or
  families.
- **Types.** The JIT's lattice has `Obj(s)` (exactly shape `s`) and
  `Ext(s)` (`s` or a descendant). A guard that passed, a shape seen at
  entry, a field's type or an array's elements' type mean no further
  guard. A transitioning store forgets every `Obj` fact but its
  receiver's.
- **Constants.** Loads of globals, of constant fields and of prototype
  methods fold to their values (`fold_constant_loads`), guarded by the
  epochs and the relied marks above.
- **Calls** are inlined behind a guard on the callee (or a dispatch on up
  to four), called straight into the callee's compiled code, or through
  the runtime (`docs/direct-calls.md`). `f.call(r, …)` is compiled as a
  call of `f` (`VIA_CALL`).

### Scalar replacement

An inlined `new` whose object never escapes is not allocated
(`jit::scalar_replace`). "Never escapes": no call, store, comparison or
return sees it, only loads and stores of its own properties, on every
path from the allocation while a register holding it is live, and it is
not live into a loop header (code may be entered there with a real
object). The allocation becomes a check that what the object's shape
depends on is unchanged (`ctor_check`), each property a register: a store
is a `Star`, a load an `Ldar`.

Where the object is live, an exit allocates it first. `Lowered::mats`
lists, per instruction, the objects to rebuild (`jit::Mat`: the shape it
has there, the registers holding its fields, those holding it); the
exit's `materialize` stencils call `rt_materialize`, which allocates the
object and stores its fields through `Vm::store_field`, so their types
stay right. A `catch` or `finally` that may read the object counts as a
use where an exception goes there, so an exit there allocates it too.

So `const o = {x: a, y: b}`-style temporaries made by inlined
constructors cost nothing on the paths that don't exit. What this
doesn't cover: object literals, objects passed to calls that aren't
inlined, objects stored anywhere, and objects live across a loop header.

## How the collector sees objects

The collector (`docs/gc.md`) sizes an object from its class and
`inline_cap`, with no need for its shape (`heap::cell_size`), and traces
its in-object slots, `props`, `elems` and the class's extra words
(`gc::trace_with`). `docs/gc.md`'s "Cells" table lists what each kind of
cell refers to.

Shapes and field cells are not cells. An object keeps its shape alive,
with the shapes it was made from and their prototypes
(`gc::mark_object_shape`, which sets `Shape::mark`). Compiled code pins
the shapes it gives objects (`Shape::pinned`). After a full collection,
shapes no object can have any more become zombies (`Vm::sweep_shapes`):
their transitions, push caches and prototypes dropped, their capacity
impossible, so no comparison with one succeeds. Zombies are freed once
no cache, table or compiled code may compare a shape with them
(`free_zombies`, `free_condemned_shapes`), and field cells with them once
no slot table has them.

The collector may move objects (evacuation). Tables keyed by or holding
object addresses, such as inline caches' holders and the lookup tables,
are updated or forgotten when cells move (`docs/gc.md`, "Tables that keep
addresses").

## Designs not built

These were designed before the JIT did scalar replacement, and stay
candidates.

**Scalar replacement in the bytecode compiler.** For a site whose object
provably never leaves its function and whose shape is static, the
bytecode compiler would emit registers instead of an allocation, and a
`Materialize` instruction with a descriptor on rare escaping paths. The
interpreter would then run `a + b` for `const o = {x: a, y: b}; return
o.x + o.y`. It pays only when:

- every use is a constant-key read or write, a `===`, or an inlined call;
- the shape is the same at every use (no conditional adds, `delete` or
  computed keys);
- the paths that escape are cold (`throw`, `catch`, error branches): a
  hot escaping path allocates anyway, plus the copies;
- at most one instance of the site is live at the allocation (no
  `prev = cur; cur = {…}`);
- the object has few fields (8 to 16): each is a register, and in the JIT
  they compete for machine registers.

Small helpers (`add(p, q)`) and returned objects (`return {q, r}`) need
inlining at the bytecode level, or callee variants that take fields as
arguments. Decisions that need profiles ("this escaping path is cold in
practice") belong to the JIT, which has the feedback and the exits to
back out: that is why scalar replacement landed there first.

**Compact layouts.** For objects whose type is known at every access and
that nothing can observe the layout of (no enumeration, no reflection),
which needs a whole-program view:

- static offsets with no shape check;
- slots assigned by class hierarchy (a field declared by a base class at
  the same offset in every subclass), with the enumeration order kept in
  the shape apart from the slot order;
- fields written but never read dropped;
- **object inlining** (Dolby & Chien): a child uniquely owned by its
  parent (`rect.topLeft = {x, y}`, never aliased or compared) laid out
  inside it, saving a header, a pointer and an indirection.

## DeltaBlue, in its own code

A constraint solver: `Variable`s, a `Constraint` hierarchy
(`UnaryConstraint` → `StayConstraint`, `EditConstraint`; `BinaryConstraint`
→ `ScaleConstraint`, `EqualityConstraint`), `Strength` constants, `Plan`,
`Planner`, and an `OrderedCollection` that wraps a JS array. The excerpts
below are quoted from Octane's `deltablue.js` (Copyright 2008 the V8 project
authors, Copyright 1996 John Maloney and Mario Wolczko, GPL-2.0-or-later;
not vendored here). Line numbers refer to that file.

### Constants behind property loads

```js
// deltablue.js:335
var Direction = new Object();
Direction.NONE     = 0;
// deltablue.js:414
BinaryConstraint.prototype.output = function () {
  return (this.direction == Direction.FORWARD) ? this.v2 : this.v1;
}
```

`Direction.FORWARD` and `Strength.REQUIRED` are reloaded in every hot
method: a global load plus a named load for what is the constant `1`.
The bytecode compiler can't fold it, since a later script may write
`Direction.FORWARD = 7`. Compiled code does: `Direction` is a global that
holds what it held, and `FORWARD` an int32 field of an object so loaded,
so both loads become constants after a check (`fold_constant_loads`).

`inheritsFrom` lives on `Object.prototype`, so every prototype chain
ends at an object with a user property. Prototype loads are cached with
the holder and the epoch, so hits don't walk the chain; DeltaBlue's
constructors initialize every field they read, so misses don't happen on
hot paths.

### Same methods, different shapes

```js
// deltablue.js:344
function BinaryConstraint(var1, var2, strength) {
  BinaryConstraint.superConstructor.call(this, strength);  // this.strength
  this.v1 = var1;
  this.v2 = var2;
  this.direction = Direction.NONE;
  this.addConstraint();
}
// deltablue.js:458
function ScaleConstraint(src, scale, offset, dest, strength) {
  this.direction = Direction.NONE;
  this.scale = scale;
  this.offset = offset;
  ScaleConstraint.superConstructor.call(this, src, dest, strength);
}
```

An `EqualityConstraint` gets fields in the order `strength, v1, v2,
direction`, a `ScaleConstraint` `direction, scale, offset, strength, v1,
v2`. Shared methods such as `BinaryConstraint.prototype.output` load
`this.direction` and `this.v1` at **different offsets** depending on the
receiver.

- The inline caches in every `BinaryConstraint` method are polymorphic:
  two shapes in `projectionTest`. `c.execute()` in `Plan.execute` sees an
  `EditConstraint` plus `EqualityConstraint`s or `ScaleConstraint`s;
  `chooseMethod`, `isSatisfied` and `output`, called from `Planner` on
  every constraint kind, see 4 shapes. Four ways cover them.
- Slots assigned by class hierarchy (Designs not built) would make
  these loads monomorphic in offset; DeltaBlue never enumerates its
  instances, so the order isn't observable.
- `superConstructor.call(this, …)` goes through `Function.prototype.call`
  on every construction. The call cache records the function `call`
  called (`VIA_CALL`), and the JIT compiles it as a direct call with `r`
  as `this`.

### Wrappers

`OrderedCollection` is a one-field wrapper around an array, and its methods
are one-liners:

```js
// deltablue.js:59
function OrderedCollection() {
  this.elms = new Array();
}
OrderedCollection.prototype.add = function (elm) {
  this.elms.push(elm);
}
OrderedCollection.prototype.size = function () {
  return this.elms.length;
}
OrderedCollection.prototype.removeFirst = function () {
  return this.elms.pop();      // despite the name, LIFO
}
```

The worklists in `Planner` are local wrappers:

```js
// deltablue.js:694
Planner.prototype.addPropagate = function (c, mark) {
  var todo = new OrderedCollection();
  todo.add(c);
  while (todo.size() > 0) {
    var d = todo.removeFirst();
    if (d.output().mark == mark) {
      this.incrementalRemove(c);
      return false;
    }
    d.recalculate();
    this.addConstraintsConsumingTo(d.output(), todo);
  }
  return true;
}
```

- `todo` never leaves `addPropagate` but as the argument to
  `addConstraintsConsumingTo`, which only calls `coll.add`. With those
  calls inlined, the wrapper could be one register holding `elms`; the
  array stays a heap object, its length being dynamic. That saves an
  allocation per call and a dependent load per access, in the solver's
  inner loop.
- The JIT's scalar replacement doesn't take it: `todo` is live into the
  `while` loop's header. The bytecode-level version would, but needs
  `add`, `size` and `removeFirst` inlined, which is safe only with a
  guard on `OrderedCollection.prototype` or a whole-program view.
- The same class is local at one site (`addPropagate`'s `todo`), returned
  at another (`removePropagateFrom`'s `unsatisfied`), and owned by an
  object at a third (below): such decisions belong to allocation sites,
  not classes.

### Owned children

```js
// deltablue.js:540
function Variable(name, initialValue) {
  this.value = initialValue || 0;
  this.constraints = new OrderedCollection();
  this.determinedBy = null;
  this.mark = 0;
  this.walkStrength = Strength.WEAKEST;
  this.stay = true;
  this.name = name;
}
// deltablue.js:760
function Plan() {
  this.v = new OrderedCollection();
}
```

Each `Variable` and `Plan` uniquely owns its `OrderedCollection`. Object
inlining would turn `v.constraints.elms.length` into `v.elms.length`: a
header and a dependent load less in the loops that walk constraints. But
`var cc = v.constraints;` (in `addConstraintsConsumingTo`) takes a
reference to the child, so every use of `cc` must be rewritten too, and
the analysis has to check every read of the field, not just the
allocation. `Variable.name` is written and never read: a compact layout
could drop it, and with it the `"v" + i` string built for each variable.

### Numbers in fields

```js
// deltablue.js:490
ScaleConstraint.prototype.execute = function () {
  if (this.direction == Direction.FORWARD) {
    this.v2.value = this.v1.value * this.scale.value + this.offset.value;
  } else {
    this.v1.value = (this.v2.value - this.offset.value) / this.scale.value;
  }
}
```

`Variable.value` holds int32s in this benchmark (the division,
`(1050 - 1000) / 10`, is exact), but nothing guarantees it statically.
The field's type (`Int`, generalizing to `Num` if a double is stored)
lets compiled code load it without a type check, and `this.v1`, typed
`Obj` of `Variable`'s shape, needs no shape guard before `.value`.
