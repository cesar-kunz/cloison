# JIT fast paths and the guards they check

Every property access and inlined builtin that compiled code runs inline,
with what it checks and what makes the cases it doesn't check safe. A
missing guard was 13 of the 86 critical bugs of the bug survey of
2026-11-30; this list is where to look first when adding a fast path, and
what to keep true when changing the object model. It describes the code
of 2026-11-30: stencils by name (`stencils/stencils.rs`), their selection
by function (`src/jit.rs`: `select_types`, `select_cached`, `stencil_for`
and the `Lowering` methods).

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
  `far_elements`).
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
| `get_named_rt*`, `get_named_rt_cold` (megamorphic, soft) | `mega_load`: shape and name, prototype entries also `proto_epoch` | `mega_note` leaves out accessors, dictionaries, typed arrays, `length`, proxies, realms; the runtime exits where a bytecode getter would run. |
| folded loads (`Prop::Const`: `lda_constant` and `guard_word`) | a global's slot word; a prototype's slot or a constant field: nothing (relied on); another object's field: its slot word, and the object's shape relied on | `hoist_guards` hoists the checks only out of loops without calls, deletes, runtime or keyed stores, stores to that shape. A delete moves later properties' values down a slot: the fold relies on the shape so that drops the code (fixed 2026-11-30). |
| inlined getters and setters (`Lowering::accessor`) | a check-only load on each receiver shape seen; the accessor's slot relied on | Redefining an accessor makes a new pair. A sloppy getter reading `this` isn't inlined on a primitive. |

## Named stores

| Stencils | Checks | Why the rest is safe |
|---|---|---|
| `set_own*`, `set_oop*` (`_n`, `_d`) | shape; the value against the field's type (`check_acc_int`, `_dbl`, `_shape`) unless its type proves it | Read-only properties aren't cached; prototypes' and functions' constant fields go to `set_named_rt`; freezing changes the shape. Code that stored to an object by an `Ext` type, taking it for no prototype, is dropped when the object becomes one (`Shape::ext_store_relied`, fixed 2026-12-01). |
| `set_tr*`, `set_tro*` (transitions) | the old shape; `set_tro` the out-of-line room (`rt_props_room`) | A non-extensible object has a fixed shape, no transitions. A setter or read-only property added to a prototype bumps both epochs. `exact_transition` checks the chain and `proxies_exist` when compiling. After it, `Obj` facts become `Ext`. |
| `_nc` forms | nothing | The exact type `Obj(s)`. |
| `set_named_rt*` (megamorphic) | `mega_store`: shape, name, field type; for a transition the epoch and room | `mega_store_note` records plain objects only, no prototypes, globals or constant fields; the runtime refuses accessors and exits when an epoch moved. |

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
| `set_keyed_rt*` | `own_element_store`: cell, int32 key, fits, in bounds; else the runtime | `Obj` becomes `Ext` after it. |
| `key_m`, `key_g*`, `key_u*` | the key an int32 (zero-extended: a negative one fails the bounds check) | |
| `tget_*`, `tset_*` (typed arrays) | bounds; `_chk` class and kind; `_fk` a double key (`f64_index`); `_d`, `_dchk` the buffer, after any detach; `tset` also `view_unwritable` | The kind from the shape's prototype (`typed_kind`), dropped when kinds' prototypes cross (`note_proto`). BigInt and Float16 kinds aren't compiled. |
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

| Builtin | Stencils | Checks | Why the rest is safe |
|---|---|---|---|
| `push` (1) | `array_push_*`, `_i`, `_knc` | `is_array` (not `_nc`, `_knc`); the value fits `elems_code`; `len < cap`; else `push_transition` (none for a value that fits) or `rt_array_push`, after exiting on any flag but `EXTERNAL`, `PROTOTYPE`, and for `_knc` on a value that doesn't fit | Not inlined under `indices_protected`. Flagged arrays have `NO_ELEMENTS`. **The push may change the array's shape**: onto a receiver whose elements are numbers (`Int`, `Num`), `_knc` exits instead, and the push is compiled as widening once it did (`widened`); otherwise an array's `Obj` type becomes `Ext` after it (fixed 2026-11-30), but where its elements take the value (`push_keeps_shape`), and only the receiver's shape where that is exact (2026-12-01). |
| array literals, inlined `arguments` (`own_push`) | as `push`, no callee | define semantics are right for a new array | |
| `pop` (2) | `array_pop_*` | class and `POP_EXIT_FLAGS` (sparse, sealed, frozen, length read-only, far); a hole at the end exits | `undefined` for an empty array; a non-extensible array may pop. |
| `charCodeAt` (4) | `char_code_at_*` | a string, flat, index in bounds (int32 for the boxed form) | Else `rt_char_code_at` (ropes), exiting on what it can't do. |
| `fromCharCode` (5) | `from_char_code*` | an int32 below 256 takes the table | Else the runtime (ToUint16); a non-number exits. |
| `Math.sqrt` (6), `max`/`min` of two (8, 9) | `math_sqrt*`, `math_max*`, `math_min*` | numbers; a non-number exits (its conversion may run code) | NaN and ±0 handled. |
| `Math.pow` (7) | `math_pow*` | | Always `math::pow`, the builtin's and `**`'s. |

## Calls and `this`

- **`this` of a sloppy callee that reads it** (`Lowering::boxes_this`):
  `guard_this` (`guard_object_*`, exits to the call on a primitive) before
  a direct or inlined call, unless the receiver is known to be an object
  (`receiver_is_object`: the frame's own `this`, or the callee loaded from
  it under object shapes). Self tail calls too (fixed 2026-11-30). A
  direct site's dispatch table enters such a callee only if the site's
  receiver is an object (`CallSite::this_object`, fixed 2026-12-02); a
  polymorphic inlined call with such a case on a primitive keeps the
  callee's load (fixed 2026-12-02).
- **`undefined` or `null` `this`** (`f.call(null, …)`, `nullable_this`):
  such a call to a callee reading `this` isn't inlined, called directly or
  tail-called; the runtime converts it. A call without a receiver passes
  the global object or `undefined` (`global_this`); polymorphic inlined
  cases don't mix strict and sloppy callees that read `this`.
- **`f.call(that, …)`**: a guard on `Function.prototype.call` (unless
  proven), the window shifted.
- **Inlining** (`inline_target`, `inlinable`): bytecode functions not run
  interpreted (no handlers, `LdaCallee`, rest, `new.target`, mapped
  `arguments`, generators, async), no captures; guarded on the function or,
  by code, any closure of it.
- **Polymorphic inlined calls** (`inline_poly`, `receiver_shapes`): cases
  dispatch on the callee, or on the receiver's shape when the callee's
  load is dropped. A case assumes the receiver's shape (`assume`) the
  callee was found under only when nothing but moves and constants run
  between the callee's load and the call (fixed 2026-11-30: a store in the
  arguments changed it).
- **`new`**: `inline_ctor`, `inline_construct` (`guard_word` on the
  constructor's `prototype` slot, then `create_object`); `direct_target`
  refuses non-constructors; `new Array()` a guard on `Array`. Scalar
  replacement rechecks the `prototype` slot (`ctor_check`); setters on the
  chain bump `proto_epoch`.
- **Self tail calls** (`tail_call`, `emit_tail_call`): `check_tail_callee`
  (the callee and not a `new` frame), `guard_this`, no more arguments than
  parameters, no overlap of window and parameters, no upvalues, captures
  or frame arguments, no handler covering the call (a `try` around it
  needs the frame).
- **Dropped setup** (`drop_setup`, `drop_callee_load`): only registers
  dead after the call; exits restore them (`Restore`, `exit_const`).
- **`g.apply(x, arguments)`** in an inlined frame: `apply` and `g` loaded
  from prototype slots, `x` through `guard_this`; in the function's own
  frame through the runtime.
- **`arguments`**: the function's own from the runtime; an inlined frame's
  an array (`own_push`), made an arguments object by `arguments_of`, or
  kept an array where only `length` and elements are read (exits make the
  object).
- **`instanceof`** (`test_instanceof_m`): a two-entry cache of (receiver
  shape, `F.prototype`), only for plain functions; proxies, bound
  functions and `Symbol.hasInstance` take the runtime; chain changes bump
  `proto_epoch`.
- **`in`, `delete`** (`test_in_m`, `delete_m`, `delete_global_m`): object
  keys exit; after a delete, the epoch is checked again.
- **`for (… in …)`** (`for_in_keys`): a proxy on the chain exits.
- **Predicted results** (`check_acc_*`): a runtime call's result checked
  against its predicted type, exiting after the call.

## Gaps found on 2026-11-30, and their fixes

Each with its test in `tests/scripts/`:

- A polymorphic inlined call assumed the receiver's shape from the
  callee's load though its arguments changed it (`o.m(o.x = v)`, `o[0] =
  v`): wrong values, lost properties, a pointer's bits read as an int32.
  "Assume a receiver's shape only if nothing changed it";
  `a_polymorphic_inlined_call_sees_the_shape_its_arguments_left.js`.
- A self tail call passed a primitive receiver unboxed to a sloppy
  method. "Box a primitive this in compiled self tail calls";
  `a_self_tail_call_boxes_a_primitive_this.js`.
- An inlined `push` left the array's exact shape in its register though
  it widened the elements: wrong reads, a segfault, an array whose shape
  said int32 elements holding an object. "Widen an array's type after an
  inlined push"; `an_inlined_push_leaves_its_array_any_shape_it_widened_to.js`.
- A folded field of a known object, checked by its slot's word only, was
  still read after a delete moved an equal value into the slot. "Drop
  folded fields' code when the object leaves";
  `a_folded_field_is_not_read_from_a_slot_a_delete_moved.js`.
- A far array with an accessor or read-only element, made dense, took the
  fast stores, which skipped the setter (every mode, the interpreter
  too). "Keep an attributed element's array off fast stores";
  `a_far_array_made_dense_keeps_its_accessor_element.js`.
- Found on 2026-12-04: a self call returned from inside a `try` was
  compiled as a self tail call, reusing the frame its handler needed. A
  recursion catching the stack overflow ran on in constant space without
  end, and an exception thrown at the bottom skipped every handler of the
  compiled frames. "Keep calls in a try out of self tail calls";
  `a_call_in_a_try_is_not_a_tail_call_in_compiled_code.js`.

- Fragile, not wrong: for `X.push.call(a, v)`, `drop_callee_load` (and
  `drop_setup`, `inline_poly`'s fused load) checked that the `call`
  method's register was dead after the call, not the dropped callee's.
  It held only because the drop requires only moves after the `Star`,
  which the `.call` load never follows. They check the callee's own
  register now. "Check the dropped callee's register";
  `a_dropped_callee_load_through_call_is_restored.js`.
