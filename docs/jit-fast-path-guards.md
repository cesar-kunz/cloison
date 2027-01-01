# JIT fast paths and the guards they check

Every property access and inlined builtin that compiled code runs inline,
with what it checks and what makes the cases it doesn't check safe. Look
here first when adding a fast path, and keep these properties true when
changing the object model. As of 2026-12-05: stencils by name
(`stencils/stencils.rs`), their selection by function (`src/jit.rs`:
`select_types`, `select_cached`, `stencil_for` and the `Lowering`
methods).

The questions each fast path must answer:

- **frozen, sealed, non-extensible**: a store to a read-only property, a
  new property on a non-extensible object, must fail (throw in strict
  code);
- **accessor**: a getter or setter runs instead of a slot access;
- **proxy**: the receiver, or an object on its prototype chain, has
  traps;
- **elements kind**: the elements' type the stencil assumes (int32,
  double, objects of a shape, any), holey or not, sparse, far
  (`src/far.rs`), mapped `arguments`;
- **typed-array kind**, and detached, immutable or resizable buffers;
- **receiver and `this`**: a primitive receiver (boxed for a sloppy
  callee), `undefined` or `null`;
- **holes**: a hole read goes to the prototype chain; a hole store may
  meet a prototype's setter or read-only element;
- **length writability** (`defineProperty(a, "length", {writable:
  false})`);
- **prototype chain**: a prototype gaining, losing or changing a
  property, `setPrototypeOf`.

## What makes most of them hold

Few stencils test flags. Most of these cases change the receiver's
**shape**, which every fast path checks or knows from its type, or bump an
**epoch** compiled code checks at entry and after calls:

- **Shapes.** Freezing, sealing, `preventExtensions`, `writable: false`,
  `defineProperty`, `setPrototypeOf` and a delete give the object a new
  shape (`fix_shape`, `unique_shape`, `props.rs`) and bump the code epoch.
  An array flagged frozen, sealed, non-extensible, length read-only,
  `SPARSE` or far has a shape whose `elems_code` is `NO_ELEMENTS` (3),
  which no fast element store or push accepts (`slow_elements`,
  `far_elements`). A far array whose element has an accessor or is
  read-only keeps that element as a named property and is `SPARSE`; made
  dense again (`far::maybe_dense`), it keeps its slow shape, so stores
  still find the property.
- **Caches.** Accessors, read-only properties, prototypes' own stores and
  proxies' misses are never cached as slots (`Feedback::way` and the
  caches it reads); a proxy has a root shape of its own.
- **`proto_epoch`.** A property added to or deleted from a prototype, a
  relied-on slot changing, `setPrototypeOf` of a prototype bump it; a way
  cached under another epoch is `Prop::None`. Compiled code is dropped
  only if it relied on that prototype (`Shape::proto_relied`,
  `relied_slots`; `Vm::jit_proto_epoch`).
- **`indices_protected`.** An indexed accessor or read-only element on any
  prototype, a proxy, typed array or `String` object as a prototype
  (`Vm::protect_indices`): keyed stores bail and `push` isn't inlined.
- **Exact types.** A register typed `Obj(s)` is known to have shape `s`;
  `Ext(s)` is `s` or a descendant, valid while no object left `s`
  (`Shape::left`, `lineage_relied`) and none became a prototype
  (`Shape::proto_lineage`). The `_nc` ("no check") stencils run
  on these types, so whatever may change an object's shape must widen
  `Obj` to `Ext` (or forget it) in every register that may hold it: a
  call, a runtime store, an append, an inlined `push`.

## Named loads

| Stencils | Checks | Why the rest is safe |
|---|---|---|
| `get_own_*`, `get_oop_*` | `guard_shape` (cell, shape word) | Shape changes cover freezing, deletes, redefinition, `setPrototypeOf`. Accessors aren't cached. |
| `get_own_nc_*`, `get_oop_nc_*` | nothing | The type is `Obj(s)`, or `Ext(s)` with `s` not left (relied on). |
| `get_proto_*`, `_nc` | the receiver's shape; the holder's slot address is embedded | `proto_epoch`; a prototype load never takes the known-shape path (an own property could shadow it). |
| polymorphic (`emit_poly`) | `guard_cell`, then `shape_jeq`/`family_jeq` per case, `shape_guard`/`family_guard` last | Families only for prototype loads; family members differ by elements' type only. |
| `check_shape` | the shape (a load kept for its check only) | `nop` where the type shows it. |
| `get_named_rt*`, `get_named_rt_cold` (megamorphic, soft) | `mega_load`: shape and name, prototype entries also `proto_epoch` | `mega_note` leaves out accessors (but a prototype's bytecode getter for a plain object, an entry whose name is tagged with `MEGA_GETTER`, which only `get_named_rt_j*` reads: `mega_load` and `mega_get` miss it by its name), dictionaries, `length`, a typed array's numeric names (its elements), proxies (a proxy's shape has no properties), primitive cells while another realm exists (a load of one walks the current realm's prototype, not the one its shape names), and every chain once a proxy has been made a prototype (`Vm::proxy_protos`, which bumps the epochs); a property the receiver lacks points at a static `undefined`, as a prototype's slot (the epoch checked), but for `name`, numeric names and a proxy receiver; the runtime exits where a bytecode getter would run. |
| `get_named_rt_j*` (a given-up load that kept exiting at a getter: `via_call`) | as `get_named_rt*`; a getter's entry (its name tagged): `proto_epoch`, then the getter in the slot's pair a cell of class `Function` | It jumps to a call, with no argument and the receiver as `this` (in registers past the root's own), of the function in `acc`: a getter's entry's getter, or what the runtime returns tagged with `CALL_TAG` (top 16 bits 1, which no value has) where `get_named_rt` would exit: the bytecode getter `Vm::get` would call (`Vm::getter_of`, which declines a proxy on the chain, a realm's primitive, `length`, `name`, a typed array's numeric name: as `Vm::get`'s order; a getter's call on a mapped `arguments` notes it, `may_keep`, so the table's getter entries are for plain receivers but mapped `arguments`, left out by their flag), else the native `get_named_via`, which loads `Vm::via_name` (set just before) through `Vm::get`. The getter's entry: a redefinition makes a new pair or moves the epoch; the slot is read at each load, so a pair whose getter is now something else (`undefined`, a native) misses. The call is an ordinary one (direct, bound to a getter the load's cache saw, dispatching to the others: `CallSite`'s checks); compiled code goes on after it as after any call. Only where the compiled function's frame has its `ACCESSOR_EXTRA` registers. |
| folded loads (`Prop::Const`: `lda_constant` and `guard_word`) | a global's slot word; a prototype's slot or a constant field: nothing (relied on); another object's field: its slot word, and the object's shape relied on | `hoist_guards` hoists the checks only out of loops without calls, deletes, runtime or keyed stores, stores to that shape. The slot word alone is not enough: a delete moves later properties' values down a slot, possibly an equal value into the folded one; the object then leaves its shape (`Shape::left`), which drops the code. |
| inlined getters and setters (`Lowering::accessor`) | a check-only load on each receiver shape seen; the accessor's slot relied on | Redefining an accessor makes a new pair. A sloppy getter reading `this` isn't inlined on a primitive. The call takes `ACCESSOR_EXTRA` registers past the frame's own, counted when checking that an inlined frame fits (`frame_extra`); the compiled function's own frame gets them only if they fit, else its accessors are left to the interpreter. |

## Named stores

| Stencils | Checks | Why the rest is safe |
|---|---|---|
| `set_own*`, `set_oop*` (`_n`, `_d`) | shape; the value against the field's type (`check_acc_int`, `_dbl`, `_shape`) unless its type proves it | Read-only properties aren't cached; prototypes' and functions' constant fields go to `set_named_rt`; freezing changes the shape. A store by an `Ext` type takes the object for no prototype; code making one is dropped when an object of that shape becomes a prototype (`Shape::ext_store_relied`, `Shape::proto_lineage`), so it can't bypass `store_field`'s drop of code relying on the prototype's slot. |
| `set_tr*`, `set_tro*` (transitions) | the old shape; `set_tro` the out-of-line room (`rt_props_room`) | A non-extensible object has a fixed shape, no transitions. A setter or read-only property added to a prototype bumps both epochs. `exact_transition` checks the chain and `proxy_protos` when compiling. After it, `Obj` facts become `Ext`. |
| `_nc` forms | nothing | The exact type `Obj(s)`. |
| `set_named_rt*` (megamorphic) | `mega_store`: shape, name, field type (an int32 into a double field converted, out of line); for a transition the epoch and room | `mega_store_note` records plain objects, functions' own properties (not a new one) and typed arrays' non-numeric names only, no prototypes, globals or constant fields, nothing once a proxy has been made a prototype (`Vm::proxy_protos`); the runtime refuses accessors and exits when an epoch moved. |

## `length`

`get_length_*`: generic, one load of the class (Array, String or
TypedArray) and `FAR` (`RUNTIME_LENGTH` for typed arrays); `_nc` nothing
(a known string or typed array); `_na` `FAR`; `_td` `FAR` and a detached
buffer; `_d` class and detached; `_rt` a typed array's through the
runtime. A typed array's length is read from its header only while
`typed_lengths_standard()` / `typed_length_known()` hold (no subclass
getter, no own or prototype `length`, the %TypedArray% getter's slot
relied on). Detaching or making a buffer immutable sets `views_detached`
and bumps the code epoch; resizing refreshes the views' `elems_len`.

## Keyed loads and stores

| Stencils | Checks | Why the rest is safe |
|---|---|---|
| `get_keyed_*`, `_i` | cell; `values_in_place` (class up to `NATIVE` or `DATE`, not `MAPPED`); int32 key; in bounds; **a hole exits** | The prototype chain is the interpreter's for every hole. |
| `get_keyed_*_nc`, `_np`, `_sh` | `_nc` nothing (typed); `_np` `MAPPED`; `_sh` the shape, which then types the receiver | The result's type is the shape's `elems`: the receiver's exact type must be right. |
| `get_keyed_i_nc_rt`, `get_keyed_rt` | as above; a hole or out of bounds through the runtime | |
| `set_keyed_*`, `_i`, `_o` | `is_array`, int32 key, in bounds, the value fits `elems_code` | `NO_ELEMENTS` for frozen, sealed, non-extensible, length read-only, `SPARSE`, far, typed arrays, mapped `arguments`. Keyed stores bail under `indices_protected`. |
| `set_keyed_*_nc`, `_nc_i`, `_nc_o`; `_nc_a`, `_nc_n`, `_nc_ia` | the first without `is_array`; the last without the elements' check | The exact type; elements only widen. |
| `set_keyed_ap*` (append) | as `set_keyed_*`, and `len < cap`; else `rt_set_keyed` | `Obj` becomes `Ext` after it. |
| `set_keyed_rt*` (given up: `Prop::Runtime`) | `own_element_store`: cell, int32 key, fits, in bounds; then (in `__slow`, as `set_keyed_*`'s for a typed array) `typed_store_any`: a typed array of a compiled kind, read from its header, an int32 key in bounds, a number value, not `view_unwritable`; else `rt_set_keyed` | `Obj` becomes `Ext` after it. The runtime stores a string or symbol key as a named property, an index past a plain object's elements that is a named property (`Vm::sparse_key`; not on a prototype or the global object) the same way, and exits if an epoch moved or the store failed; a number naming an index within a typed array's length takes a number value. It exits for a typed array's value whose conversion may run code, a negative int32 or double key on an object or array, and any receiver not a plain object, array or typed array. |
| `get_keyed_rt` (given up) | an own element in place, a flat string's unit below 256; then (in `__slow`) `typed_load_any`: a typed array of a compiled kind, read from its header, an int32 key in bounds, its buffer not detached | Else `rt_get_keyed`: an object key exits; a number naming a typed array's index reads it; a string key that keeps its atom (no index) on a cell probes `Vm::megas` as `get_named_rt` does (`mega_get`; the same entries, so the same exclusions), and on a miss takes `Vm::get_keyed`, noting the entry only if it is empty or the same key missed it last (`mega_note_keyed`); anything else `Vm::get_keyed`. |
| `key_m`, `key_g*`, `key_u*` | the key an int32 (zero-extended: a negative one fails the bounds check) | |
| `check_acc_key` (a `tget_*`'s key typed nothing) | an int32; in `__slow`, a double naming an index (`f64_index`, up to `i32::MAX`) made that int32 in `acc`; else an exit | The load consumes the key; where it exits, the interpreter reads an equivalent key (-0 read as 0, both the key `"0"`). |
| `tget_*`, `tset_*` (typed arrays) | bounds; `_chk` class and kind; `_fk` a double key (`f64_index`); `_d`, `_dchk` the buffer, after any detach; `tset` also `view_unwritable`; `tset_*_a` a value typed nothing: an int32 or a double, else an exit | The kind from the shape's prototype (`typed_kind`), dropped when kinds' prototypes cross (`note_proto`). BigInt and Float16 kinds aren't compiled. A store converts as the spec's: ToInt32 (a double past ±2^63 exits), ToUint8Clamp (`u8_clamp`: round half to even, out of range by the sign), the double narrowed. A `tset` (not `_d*`, nor `_a`, whose value converts first) out of bounds takes its branch target: the next instruction, a store that does nothing (TypedArraySetElement), while no view's buffer was detached or made immutable and none tracks a growable shared buffer (`views_detached`, `checked_length_views`, which drop the code when set: `jit::PAST_END`); else a stub that exits. |
| `str_get*` | a known string; flat, unit below 256, in bounds take the table | Anything else through the runtime. |

## Globals

`lda_global*`, `sta_global*`: the global object's (or the global lexicals')
shape word. Read-only, accessor and prototype-held globals aren't cached;
a lexical declaration changes the global object's shape.

## Inlined builtins (`Insn::native`)

Chosen in `Lowering::emit_frame` for a monomorphic `Call` whose cached
callee is the VM's builtin (`vm.array_push_fn`, …) with that many
arguments, not after `MAX_PROPERTY_EXITS` exits there. Each has a callee
guard (`check_callee_*`, exits before the call) unless the callee was
loaded from a prototype slot holding it (`proven_callee`, valid under
the prototype epoch); a replaced builtin fails the guard or drops the
code. Another realm's builtin is another object.

An exit at an inlined builtin counts toward giving its site up, as an
exit at a guard does (`callee_exits`): past `MAX_PROPERTY_EXITS`, the
next lowering compiles a call. Exits are counted to the instruction
they leave at, looked up by frame and bytecode offset
(`Snapshot::exit_at`): the first instruction at that place, but the
builtin's own call (`Insn::inlined_native`) when the first there is
neither a guard, a bail nor a builtin. With the callee proven, the
first instruction there is the argument's load the lowering puts
before the call, a plain move: counted to it, an exit on a non-number
would count as a check's, leave the builtin chosen, and the site exit
again at each lowering until the function is out of compilations.

| Builtin | Stencils | Checks | Why the rest is safe |
|---|---|---|---|
| `push` (1) | `array_push_*`, `_i`, `_knc` | `is_array` (not `_nc`, `_knc`); the value fits `elems_code`; `len < cap`; else `push_transition` (none for a value that fits) or `rt_array_push`, after exiting on any flag but `EXTERNAL`, `PROTOTYPE`, and for `_knc` on a value that doesn't fit | Not inlined under `indices_protected`. Flagged arrays have `NO_ELEMENTS`. **The push may change the array's shape**: onto a receiver whose elements are numbers (`Int`, `Num`), `_knc` exits instead, and the push is compiled as widening once it did (`widened`); otherwise an array's `Obj` type becomes `Ext` after it in every register, but where its elements take the value (`push_keeps_shape`), and only for the receiver's shape where that is exact. |
| array literals, inlined `arguments` (`own_push`) | as `push`, no callee | define semantics are right for a new array | |
| `pop` (2) | `array_pop_*` | class and `POP_EXIT_FLAGS` (sparse, sealed, frozen, length read-only, far); a hole at the end exits | `undefined` for an empty array; a non-extensible array may pop. |
| `charCodeAt` (4) | `char_code_at_*` | a string, flat, index in bounds (int32 for the boxed form) | Else `rt_char_code_at` (ropes), exiting on what it can't do. |
| `fromCharCode` (5) | `from_char_code*` | an int32 below 256 takes the table | Else the runtime (ToUint16); a non-number exits. |
| `Math.sqrt` (6), `max`/`min` of two (8, 9) | `math_sqrt*`, `math_max*`, `math_min*` | numbers; a non-number exits (its conversion may run code) | NaN and ±0 handled. Of two int32s typed int32 (one of them); of two doubles `math_max_ff_m`/`math_min_ff_m`, typed double. |
| `Math.pow` (7) | `math_pow*` | | Always `math::pow`, the builtin's and `**`'s. |
| `Math.abs` (12) | `math_abs*` | numbers; a non-number exits; `_i` exits at -2**31 (`acc` unchanged) | The sign bit cleared: -0 is +0, NaN stays NaN; the boxed form boxes `abs(-2**31)` as a double. |
| a leaf native of one argument (13: `Math.floor`, `Math.sin`, …; `Code::leaf`) | `call_leaf` | the callee guarded; a cell argument exits before the call (`cloison_rt_leaf` returns 0: its conversion may run code), the interpreter calls it | A leaf is a native marked so (`Code::leaf`) because, given no cell, it runs no JS, allocates no cell, throws nothing and doesn't recurse. Only a native of the calling code's realm (`leaf_native`, at lowering: the interpreter's `leaf_call` checks it as it calls; compiled code's realm is its code's). `cloison_rt_leaf` calls its Rust function with `vm.callee` the function (`Prop::Leaf`), without a frame, safepoint or callee record; no epoch check after. |
| a native of a receiver and at most one argument that may allocate (17: `Set.prototype.add`, `trim`, `toLowerCase`, `charAt`, `indexOf`, `String.fromCodePoint`, …; `Code::alloc_this`) | `call_alloc_this_m` | the callee guarded; a receiver or argument of a kind its `alloc_this` doesn't admit (a string receiver, an argument a string or no cell, for the string methods) exits before the call (`cloison_rt_alloc_this` returns 0: its conversion may run code), as does an error, which the interpreter throws | Such a native runs no JS, recurses not, and called again with the same values changes nothing more (a second `add` of a key). `cloison_rt_alloc_this` takes the frame (`TAKES_FRAME`): a safepoint before the native, which may allocate, as the call through `cloison_rt_call` had. A native that moved the VM's code epoch (an elements transition of a collection's entries) returns 0 after it ran: the interpreter makes the call again, to no further effect. No call-site bookkeeping, `f.call`/`f.apply` cases or ownership checks; a missing argument is passed as `undefined` (never for `fromCodePoint`, whose none differs). |

## Numbers of no known type

A value the lowering has no type for is boxed, and the generic
stencils test it. Their fast paths take int32s; their slow pieces
(`__slow` helpers, out of line) take two numbers before the runtime
call, which converts anything else and may run code:

- **Relations and `==`** (`jlt_*`, `tlt_*`, `test_lt_*`, their forms
  against a constant, `jrel_smi`): two numbers, one a double, compare as
  doubles, NaN unordered and unequal, as the runtime has them. Not `===`'s
  helpers, which keep their runtime call.
- **Against a number kept unboxed**: a double in an `_f` slot
  (`add_f*`, `jlt_f*`, `tlt_j?_f*`, `teq_*_f*`, `test_eq_f*`) is added
  to or compared with a boxed number in `acc` as doubles (an int32
  converted), inline; anything else goes to the runtime from the
  `__slow` helper, so the numbers' path makes no stack adjustment. An
  int32 in a `_u` slot, whose fast path takes an int32 `acc`, does the
  same for a double (or an overflow) in its `__slow` helper.
- **`Math.max`, `Math.min`** of two: of two int32s typed int32 (the
  result is one of them); of two doubles `math_max_ff_m`/`math_min_ff_m`,
  typed double: NaN if either is, `max(-0, +0)` +0 (the bits and-ed),
  `min`'s -0 (or-ed). Other mixes take the generic stencil, its result
  typed nothing (a double where an int32 field was would widen it).
- **Typed arrays' keys and values** (above): `check_acc_key` takes a
  double key naming an index; `tset_*_a` stores an untyped number;
  `get_keyed_rt` and `set_keyed_rt` read and write any compiled kind
  (`typed_load_any`, `typed_store_any`) where a site met several.

## Iteration

`IteratorOpen`, `IteratorNext`, and the iterator closes are runtime calls
from compiled code (`Insn::rt_intrinsic`), as are the intrinsics that read
only their arguments (`intrinsics::runs_compiled`). The lowering treats
each as a call: arguments spilled, shapes widened, the epoch checked
after it, an exit on an error. The iterator's state (`[iterated, index]`)
stays in memory, typed `Any`. Each stencil first tries the step itself:

| Stencil | Checks | Why the rest is safe |
|---|---|---|
| `iter_open` | the VM's `IterGuard.fast`; the object's shape family is `IterGuard.family`, the current realm's plain arrays' (`Array.prototype` the prototype, no own property): index 0 | `IterGuard` is set by `symbol::protector` only while arrays iterate by the builtins and no iterator prototype has `return` (`ITER_ARRAY`, `ITER_NO_RETURN`; a proxy on a chain clears both), and cleared when the prototype epoch moves or the realm changes. An own `Symbol.iterator` changes the shape out of the family. |
| `iter_next` | an array (class with `FAR` clear); an int32 index below `elems_len`; no hole: the element, the index stepped | The builtin `next` was taken at the open, as the interpreter steps it. An index past the elements (the end), a hole (an inherited element) or anything else goes through the runtime. |
| `iter_close` | a done state (`undefined`), or an array while `IterGuard.fast`: nothing to do | No iterator prototype has `return` then. Anything else through the runtime. |

## Calls and `this`

- **`this` of a sloppy callee that reads it** (`Lowering::boxes_this`):
  `guard_this` (`guard_object_*`, exits to the call on a primitive) before
  a direct or inlined call, or a self tail call, unless the receiver is
  known to be an object (`receiver_is_object`: the frame's own `this`, or
  the callee loaded from it under object shapes). A direct site records
  whether its receiver is an object (`CallSite::this_object`); its
  dispatch table enters a sloppy callee reading `this` only if it is. A
  polymorphic inlined call with such a case on a primitive's shape keeps
  the callee's load and dispatches on the callee, so the guard's exit
  finds the method there.
- **`undefined` or `null` `this`** (`f.call(null, …)`, `nullable_this`):
  such a call to a callee reading `this` isn't inlined, called directly or
  tail-called; the runtime converts it. A call without a receiver passes
  the global object or `undefined` (`global_this`); polymorphic inlined
  cases don't mix strict and sloppy callees that read `this`, nor does a
  dispatch table.
- **`f.call(that, …)`**: a guard on `Function.prototype.call` (unless
  proven), the window shifted.
- **Direct calls** (`direct_target`): bytecode functions not kept
  interpreted (`Code::interpreted`), or kept so only for their exception
  handlers (`Code::catches_only`): an exception there exits the callee's
  code, its frame written as by any exit, and unwinds in the interpreter
  from where it left, its handlers included (`direct_exit`, `drive_from`).
  Not a function reading its arguments from its frame's header
  (`frame_args`), nor `new` of a non-constructor (the runtime throws). A
  callee whose frame doesn't fit past the caller's registers (256) is
  called through the runtime.
- **Inlining** (`inline_target`, `inlinable`): bytecode functions not
  interpreted (no handlers, rest, `new.target`, `CloseUpvalue`, tail
  calls, an intrinsic that exits not on an error's path, mapped
  `arguments`, generators, async, lazy), no captures, not passing their
  arguments on (but to a method of `this`), not a closure with upvalues
  made by a frame being inlined; guarded on the function or, by code, any
  closure of it. The frame, its registers and those past them
  (`frame_extra`: a forwarding call's window, `ACCESSOR_EXTRA`) end below
  register 256, with one left for the scratch register. A site whose
  inlined callee bailed `MAX_INLINE_BAILS` times in a row at one
  instruction, each within `INLINE_BAIL_WINDOW` entries, is no longer
  inlined (`no_inline`): the function is lowered again, the callee
  called. Each site is given up once.
- **`LdaCallee`** (a named function expression's own name): in an
  inlined frame whose guard checked the function, a constant; in one
  inlined by code, `lda_callee_fr`, read where the guard wrote it; in the
  compiled function, `lda_callee`, from its header. A direct call to such
  a function writes it in the frame (`set_frame_func`).
- **Polymorphic inlined calls** (`inline_poly`, `receiver_shapes`): cases
  dispatch on the callee, or on the receiver's shape when the callee's
  load is dropped. A case assumes the receiver's shape (`assume`) the
  callee was found under only when nothing but moves and constants run
  between the callee's load and the call: an argument may store to the
  receiver (`o.m(o.x = v)`) and change its shape.
- **`new`**: `inline_ctor`, `inline_construct` (`guard_word` on the
  constructor's `prototype` slot, then `create_object`); `direct_target`
  refuses non-constructors; `new Array()` a guard on `Array`. Scalar
  replacement rechecks the `prototype` slot (`ctor_check`); setters on the
  chain bump `proto_epoch`.
- **Self tail calls** (`tail_call`, `emit_tail_call`): a self call whose
  result is returned at once is a jump to the function's start.
  `check_tail_callee` (the callee and not a `new` frame), `guard_this`.
  No more arguments than parameters, no overlap of window and receiver,
  no `nullable_this`, no upvalues, captures or frame arguments, not after
  `MAX_PROPERTY_EXITS` exits at its guard, and no handler covering the
  call: in a `try`, the callee's exception goes to this frame's handler,
  so the call needs the frame. A function using `LdaCallee` does it only
  while its code has one closure (`Code::upvalues_folded`: a second drops
  the code). The jump stores `undefined` to every register the function
  may read before writing it (`entry_live`); such a register is never
  folded to a constant int (`smi_registers`).
- **Dropped setup** (`drop_setup`, `drop_callee_load`): only registers
  dead after the call, the dropped callee's own register checked (not that
  of the `call` method in `X.push.call(a, v)`); exits restore them
  (`Restore`, `exit_const`).
- **`g.apply(x, arguments)`** in an inlined frame: `apply` and `g` loaded
  from prototype slots, `x` through `guard_this`; in the function's own
  frame through the runtime.
- **`arguments`**: the function's own from the runtime; an inlined frame's
  an array (`own_push`), made an arguments object by `arguments_of`, or
  kept an array where only `length` and elements are read (exits make the
  object).
- **`instanceof`** (`test_instanceof_m`): for a function of the shape
  of the site's fourth entry (the plain function shape) or third (any
  other: a bytecode function whose prototype is `Function.prototype`, no
  `Symbol.hasInstance` of its own, `prototype` a data property in the
  object: `jit::plain_has_instance`, as a shape fixes all of it), so that
  a site seeing plain functions and one other shape hits with both, a
  two-entry cache of (receiver shape, `F.prototype`), filled by the
  runtime; once both are full, on a miss, if `F.prototype` is an object
  (else the runtime, which throws), the receiver's chain walked from
  shape to shape, ending at a plain object (false) or at the prototype
  (true). A primitive receiver gets false in `__slow`, without the
  runtime, when `F.prototype` is an object. A walk ending elsewhere (a
  proxy, whose shape has a null prototype), proxies, bound functions,
  `Symbol.hasInstance` and a function of a third shape take the runtime;
  chain changes bump `proto_epoch`.
- **`in`, `delete`** (`test_in_m`, `delete_m`, `delete_global_m`): object
  keys exit; after a delete, the epoch is checked again.
- **`for (… in …)`** (`for_in_keys`): a proxy on the chain exits.
- **Predicted results** (`check_acc_*`): a runtime call's result checked
  against its predicted type, exiting after the call.
