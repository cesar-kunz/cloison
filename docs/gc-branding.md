# Branded cells: letting the compiler check GC safety

Status: 2026-11-25, merged to master on 2026-11-26. Every module's calls that
may collect are branded, and every raw value taken out of a branded
result either is checked by the compiler or states why it is safe.
Natives take their arguments as `Args<'s>`, which only rooted values can
become, and allocate through `vm.mu()`, which gives each new cell as a
`Gc` the compiler tracks.

## The problem

Cloison's collector frees objects nothing refers to, and moves some of
the rest. It runs at *safepoints*: inside any call that may run
JavaScript (a getter, a callback, a proxy trap, `toString`).

Rust code in the engine — a *native*, such as `Array.prototype.map` —
holds objects in ordinary local variables. The collector doesn't treat
those locals as references that keep an object alive (it only *pins*
what they point at, so it doesn't move; see [gc.md](gc.md)). So this
is a bug:

```rust
let raw = vm.get(o, "raw")?;   // a new object, referred to only by `raw`
let n = vm.length_of(o)?;      // runs a getter, which collects: `raw` is freed
vm.get_keyed(raw, 0)?;         // reads freed memory
```

Nothing in the types says that `length_of` can collect, or that `raw`
needs protecting. Before branding, only testing found these bugs: CI
runs every script with a collection at every safepoint, and with the
locals neither pinning nor keeping alive, so a missed root makes the
script crash or differ (`CLOISON_GC_STRESS=1`,
`CLOISON_GC_NO_NATIVE_ROOTS=drop`). It finds them only on the paths the
scripts happen to run.

## The idea: a result that can't outlive the next call

A call that may collect returns a **`Fresh`** value instead of a plain
`Value`. A `Fresh` keeps the `&mut Vm` borrow of the call that made it.
Rust allows one mutable borrow at a time, so while a `Fresh` is alive,
no other call on `vm` compiles:

```rust
let raw = vm.get_b(o, "raw")?;     // Fresh<'_>: still borrows `vm`
let n = vm.length_of(o)?;          // error[E0499]: `vm` borrowed twice
vm.get_keyed_b(raw.peek(), 0)?;
```

The bug above is now a compile error. The compiler doesn't know about
garbage collection; it just knows `raw` still borrows `vm`, and
`length_of` wants it too.

To fix it, root the value:

```rust
let s = Scope::new(vm);
let raw = vm.get_b(o, "raw")?.root(&s);   // a Handle: the collector sees it
let n = vm.length_of(o)?;                 // fine: `raw` no longer borrows `vm`
vm.get_keyed_b(raw.v(), 0)?;              // fine: still alive, and moved if it moved
```

A `Scope` doesn't borrow the VM, so nothing stops it outliving it:
all of this is the crate's own, out of reach of code outside it (see
[Only the crate's](#only-the-crates)). The host roots its values in
`vm.with_handles(|s| …)` scopes instead (`src/handles.rs`).

This is the same trick as [gc-arena]'s `Gc<'gc>`, used differently.
gc-arena collects only *between* calls into the heap, so its brand
lasts a whole callback. Cloison collects *inside* natives, so the brand
has to end at the next call that may collect, and what must survive
that call is rooted.

## The pieces

All of them live in `src/brand.rs`.

| Type | What it is | How long it's good for |
|---|---|---|
| `Fresh<'a, T>` | the result of a call that may collect | until the next call on `vm` (the borrow checker enforces it) |
| `Scope` | a guard; values rooted in it stay alive until it's dropped | the Rust block it's in |
| `Handle<'s>` | a value rooted in a `Scope` (a slot the collector updates) | as long as its `Scope` |
| `Mu<'a>` / `Gc<'a>` | `vm.mu()`: a context in which nothing can collect, and the values made in it | while the `Mu` lives |
| `Args<'s>` | a native's arguments, rooted by the caller's frame | while the native runs |

There are three ways to use a `Fresh`:

- **`.peek()`**: read it now. The `Fresh` is still alive, so the compiler
  still forbids any call on `vm` until its last use.
- **`.root(&scope)`**: keep it. You get a `Handle`, safe across any
  number of calls.
- **`.take()`**: get the plain `Value` out. The compiler stops tracking
  it. See below.

`Fresh` is generic. A descriptor, an `Option`, a `Vec` of values or a
tuple roots to the same shape with handles inside (the `Rootable`
trait). Natives never write handles by hand.

## How the types are built

Each type is a plain value with a lifetime parameter. A
`PhantomData` field ties it to a borrow: of the VM, or of a `Scope`.
Nothing is checked at run time; the borrow checker does all the work.
These are the definitions in `src/brand.rs`, trimmed.

**`Fresh`: a result that holds the call's `&mut Vm` borrow.**

```rust
#[must_use = "a fresh value is to be rooted, or given on at once"]
pub struct Fresh<'a, T = Value> {
    v: T,
    _vm: PhantomData<&'a mut Vm>,
}

impl Vm {
    pub(crate) fn get_b(&mut self, o: Value, name: &str) -> Result<Fresh<'_>> { … }
    pub(crate) fn call_b(&mut self, f: Value, this: Value, args: &[Value]) -> Result<Fresh<'_>> { … }
}
```

The `'_` in the return type is lifetime elision: the result borrows
`self` for as long as it lives, exactly as if it held the `&mut Vm`
itself. Non-lexical lifetimes end that borrow at the `Fresh`'s last
use, not at the end of the block. So `peek()` (it takes `&self`) keeps
the borrow going while the value is read, and `root` or `take` (they
take `self`) end it there. `#[must_use]` warns about a result that is
neither used nor rooted.

**`Scope` and `Handle`: roots that don't borrow the VM.**

```rust
#[must_use]
pub struct Scope {
    vm: *mut Vm,
    depth: usize,          // `vm.handles`' length when it began
}

impl Drop for Scope {
    fn drop(&mut self) {
        unsafe { &mut *self.vm }.handles.truncate(self.depth);
    }
}

#[derive(Clone, Copy)]
pub struct Handle<'s> {
    vm: *const Vm,
    slot: usize,           // its index in `vm.handles`
    _s: PhantomData<&'s Scope>,
}
```

Rooting pushes the value onto `vm.handles`, a stack the collector
scans and updates when it moves a cell. A `Handle` is that slot's
index, and `h.v()` reads the slot. So it gives the cell's current
address, after any number of collections. The `Handle` borrows its
`Scope` (`Fresh::root<'s>(self, s: &'s Scope) -> Handle<'s>`), so one
used after its scope ends is a compile error (E0597, or E0505 for a
`drop(s)`). `Drop` pops a scope's roots in LIFO order, as Rust drops
locals.

A `Scope` holds a raw pointer, not `&mut Vm`. If it borrowed the VM,
no call could be made while it lives, which is the whole point of
rooting. The cost is that the compiler doesn't stop a `Scope`
outliving its VM, nor an outer scope rooting a value while an inner
one is open (the inner one's drop then cuts that root, and its slot
goes to the next value rooted), nor the VM being replaced under it (its
handles then read the other VM's slots). The crate's code keeps from
all three by its discipline (a scope is a local of the block that roots
in it, the VM a native's `&mut Vm` left in place); code outside the
crate can't reach `Scope` at all.

**`Rootable`: rooting a whole record.** A generic associated type maps
each shape of result to its rooted form:

```rust
pub trait Rootable {
    type Rooted<'s>;
    fn root_in(self, s: &Scope) -> Self::Rooted<'_>;
}
impl Rootable for Value { type Rooted<'s> = Handle<'s>; … }
```

The same goes for `Option<T>`, `Vec<T>`, a few pairs and property
descriptors (a `RootedDesc<'s>`, its value, getter and setter as
handles). `Fresh<'a, T>` is generic over it, so
`vm.own_property_b(o, k)?.root(&s)` is an `Option<RootedDesc<'_>>`
without any code written for that case.

**`Mu` and `Gc`: a context where nothing collects.**

```rust
pub struct Mu<'a> {
    vm: *mut Vm,
    _vm: PhantomData<&'a mut Vm>,
}

#[derive(Clone, Copy)]
pub struct Gc<'a> {
    v: Value,
    _vm: PhantomData<&'a Vm>,
}

impl Vm {
    pub(crate) fn mu(&mut self) -> Mu<'_> { … }
}
impl<'a> Mu<'a> {
    pub fn new_array(&self) -> Gc<'a> { … }
    pub(crate) fn new_plain(&self, proto: Value) -> Gc<'a> { … }
}
```

`vm.mu()` takes the VM's exclusive borrow for `'a`. `Mu`'s methods take
`&self`, so several allocations can be live at once. Each returns a
`Gc<'a>` carrying that same `'a`. While a `Mu` or any `Gc` made from it
is still used, `'a` is alive, and so is the exclusive borrow: a call on
`vm` there is E0499. `Mu` only offers operations that never collect
(allocating, interning, adding a property to its own new cells). So
inside that borrow, holding a raw cell is safe by construction. A `Gc`
is `Copy`, being a shared borrow; `gc.root(&s)` keeps one past the
block.

**`Args`: a slice only the dispatch can make.**

```rust
#[repr(transparent)]
#[derive(Clone, Copy)]
pub struct Args<'s>(&'s [Value]);

impl<'s> Args<'s> {
    /// # Safety: every value stays rooted for `'s`.
    pub unsafe fn rooted(a: &'s [Value]) -> Args<'s> { Args(a) }
}
impl std::ops::Deref for Args<'_> { type Target = [Value]; … }

pub type NativeFn = fn(&mut Vm, Value, Args<'_>) -> Result<Value>;
```

The field is private, so outside `brand.rs` an `Args` comes only from
the `unsafe` constructor (the interpreter's and JIT's dispatch, over a
frame's registers) or from `vm.with_args`, which copies to the VM stack
first. A native called with `&[key, v]` is a type mismatch (E0308).
`repr(transparent)` and `Deref` keep it the same as a slice in memory
and in use: `a.len()`, `a[0]`, `for v in a.iter()`.

**`Raw`: where the borrow checker can't see.** `fresh.raw()` takes the
value out like `take()`, as a `Raw<T>` that is read with `.v()`. In a
normal build it is the bare value. With the `gc-check` feature it also
stores the VM's count of points that may collect, and `#[track_caller]`
records where it was taken. Each `.v()` then compares the count and
panics if it changed. That is a run-time check, for the places where
the calls in between are the VM's own and not `Mu`'s.

**What the borrow checker proves, then:**

- a `Fresh` or `Gc` isn't held across a call on the VM, because two
  live borrows of `vm` don't compile (E0499);
- a `Handle` isn't used after its `Scope`'s roots are popped (E0521:
  it can't leave the call that opened its scope);
- a native's arguments are rooted (E0308 otherwise; `Args::rooted` is
  `unsafe`, with its contract);
- code outside the crate reaches none of it (E0603, E0624: see below).

It can't see why a `take()` or `.raw()` is safe, nor values that never
came out of a branded call. Those are what the rest of this page, the
`// take:` lint, `gc-check` and the hazard analysis are for.

## `take()`: the escape hatch

Often a value goes straight into the next call:

```rust
let f = vm.get_atom_b(o, a_join)?.take();
vm.call_b(f, o, &[])
```

You can't pass the `Fresh` itself: it still borrows `vm`, and
`vm.call_b(…)` borrows `vm` again. That's the borrow rule doing its job
too well. Rooting `f` is always safe, but it costs a few instructions
each time, and on a path like `forEach` or a promise reaction that's
per element or per reaction.

So `take()` means: *give me the raw value; I'm responsible for it being
safe*. Here it is safe. Nothing collects between the `get` and the
call, and inside the call `f` is the function running, so its frame
keeps it alive.

The danger is later edits. If someone adds a collecting call between
those two lines, the code still compiles. So every `take()` bound to a
name must say why it is safe, on the line above:

```rust
// take: given at once to the next call.
let f = vm.get_atom_b(o, a_join)?.take();
```

`scripts/brand-takes.py` runs in CI's lint job and fails on a taken
binding without its `// take:` line. A value used inline needs none (as
an argument, or in a test like `to_boolean(x?.take())`), and neither
does a number or a boolean made from it: no object is held.

The reasons fall into a few kinds:

- *given at once to the next call*: the callee keeps its arguments alive;
- *the call's argument, alive in its frame*: the VM keeps a call's
  arguments in the callee's frame until it returns, even if the JS code
  overwrites the parameter, and nothing collects after;
- *pushed to `vm.handles`*: rooted by hand on the next line;
- *nothing between collects*: only allocation or plain stores follow
  (allocation doesn't collect in cloison).

A `take()` is a reviewed exception, not a proof.

## Why not make every call take a `Fresh` directly?

The first plan was for calls to accept "a `Handle`, a native's argument,
or a `Fresh` given at once" and to remove `take()` altogether. Rust
can't express the last of these:

- a `Fresh` holds the `&mut Vm` borrow of its call, so passing it to
  the next call on `vm` is two mutable borrows of `vm`;
- a method that borrows `&mut self` can't hand back something that holds
  only a *shared* borrow, so the "two-phase borrow" that makes
  `v.push(v.len())` compile doesn't help either.

There's no zero-cost "valid until the next call" brand. The choices were
to root whatever is passed on (chosen), to pass values on inside
closures (`fresh.with(|vm, v| …)`, sound only if each closure makes a
single call), or to stop. Rooting where it's cheap, and a reasoned
`take()` where it isn't, kept the cost unmeasurable on Octane.

## How the modules were migrated

The method is the same for each module:

1. Switch its calls to the branded forms (`get_b`, `get_atom_b`,
   `call_b`, `to_string_b`, `to_obj_b`, …).
2. Keep each result as a `Fresh` and read it with `.peek()`. Every value
   held across a call is now a compile error naming its line.
3. For each error, root the value (if a collection can happen) or take
   it (if it is used at once).
4. Measure instructions against the previous build on microbenchmarks
   of the module's hot paths. Where a root shows up, take the value with
   a reason instead.

The borrow checker found real bugs this way, values held unrooted across
a call that runs JavaScript:

- `String.raw`'s `raw` object, across `length`'s getter (the pilot);
- `Intl.Collator`'s compare, its first argument's new string across the
  second argument's conversion;
- `Intl.Segmenter`'s `segment()`, its string across the lazy creation of
  a prototype;
- `Intl`'s locale lists, a primitive's wrapper across the elements'
  `toString` calls. It segfaulted under the stress settings, and
  `tests/cli.rs` keeps the case.

## Cost

Branding itself is free: `Fresh`, `Gc` and `Mu` are plain values, and
their methods are `#[inline(always)]`. Rooting costs one push to
`vm.handles`, popped when the `Scope` ends.

Across the whole branch:

- Octane's instruction counts are within ±0.05% (geomean), with the JIT
  and without;
- the module microbenchmarks are within +0.4%, except a few accepted
  ones up to +1.8% (`join`, `defineProperties`) from step 2.

## A native's arguments: `Args<'s>`

A native is a Rust function the VM calls with `(vm, this, args)`. Its
arguments are safe to hold across any call it makes, but only because
the caller put them somewhere the collector sees: the interpreter passes
a slice of its own frame, and `call_function` copies a Rust caller's
values to the VM stack first.

Nothing in a `&[Value]` says that. Rust code could call a native
directly with a slice of its own locals, `map_set(vm, m, &[key, v])`,
and if the native then ran JavaScript, `key` was unrooted. So natives
now take `Args<'s>`, a wrapper over the slice with the same layout and
no run-time cost, which reads like a slice (`a.len()`, `a[0]`, `for v in
a`). There are only two ways to make one:

- **the dispatch**, from a frame's registers or `call_function`'s copy,
  through an `unsafe` constructor whose safety rule is exactly that the
  values are rooted;
- **`vm.with_args(&[key, v], |vm, a| native(vm, this, a))`**, which
  copies them to the VM stack.

A Rust caller's own slice no longer compiles (`expected Args, found
&[Value; 2]`). Converting the 670 natives turned up 11 helpers that only
looked like natives, which went back to `&[Value]`, and a dozen direct
calls. Most of those now call a plain helper instead; `Map.groupBy`, for
one, reads and writes its map through `map_get_of` and `map_set_of`, not
through the `get` and `set` natives. The rest use `with_args`.

The interpreter's and the JIT's calls build `Args` from their frames
directly, so the check costs nothing at run time: Octane is unchanged.

## New cells: allocation through `Mu`

`vm.new_array()` used to return a plain `Value`: a native could hold a
new array across a call that runs JavaScript, and nothing would notice.
Allocation goes through `vm.mu()` now:

```rust
let out = vm.mu().new_array();        // Gc<'_>: borrows the VM, like a Fresh
vm.call_b(f, this, &[out.v()])?;      // fine: given at once
let n = vm.length_of(o)?;             // error[E0499] if `out` is used after
```

A `Gc` is to a new cell what `Fresh` is to a call's result. Keeping one
means rooting it, `vm.mu().new_array().root(&scope)`. Taking its raw
value into a name, with `.v()` or `.obj()`, is the same escape hatch as
`take()`, and `scripts/brand-takes.py` asks for its reason too.

clippy enforces the routing. `clippy.toml` forbids the VM's allocators
(`new_array`, `new_string`, `new_plain`, `new_object_with`, `array_of`,
`new_string_with`, `new_wrapper`, …) everywhere except `brand.rs`,
where `Mu` calls them, the interpreter, and the VM's own core
functions. Those say `#[allow(clippy::disallowed_methods)]`, one by
one. A native calling `vm.new_array()` directly is a lint error in CI.
Two allocators that look like they need this don't: `key_string` and
`atom_string` give the VM's string constants, which are always rooted.

Allocation never collects in cloison: it only *requests* a collection,
which happens at the interpreter's next safepoint. So a `Gc` held while
the code fills its object (stores, `array_push` onto it,
`create_data_property` on it, more allocation) is safe. It's the next
call that may run JavaScript that needs a root. The migration used
that rule:

- 157 allocation results bound to a name became `Gc` bindings;
- the borrow checker flagged those used across another VM call;
- where every call in between was one that never collects (a fixed
  list: the VM's fields, its store and allocation methods, filling a
  fresh object, realm setup's helpers), the value stays raw with that
  reason;
- the rest were rooted, and the hot ones measured. A root on a path
  where nothing collects went back to a reasoned raw value. That left
  34 roots: values really held across a call that may collect
  (a regexp's match pieces across `construct`, a key across
  `ToPropertyKey`, a module's source across JSON parsing).

The cost is within 1% on the microbenchmarks and nothing on Octane.

## Modules' own helpers

A module's helpers that may collect return a `Fresh` too, not only the
VM's calls: an iterator's step (`step_value`), a proxy's trap, a
promise's capability, a RegExp's `exec`, and so on, 142 of them. Each
is a branded wrapper with the old name over a private `name_raw` body,
so callers in other modules only see the branded form:

```rust
#[inline(always)]
fn next_method(vm: &mut Vm, it: Value) -> Result<Fresh<'_>> { … }
```

A pattern binding stays checked with `transpose()` (a fresh `Option`
as an `Option` of fresh values) or `split()` (a fresh pair). Helpers
that only read the engine's own slots, or return their argument, stay
plain.

One trap the compiler doesn't catch: a `Scope` ends by truncating
`vm.handles` to where it started, so a value pushed to `vm.handles`
after it, for a later loop or a caller's handle scope, is dropped with
it. Such code takes the value and pushes it, with its reason
(`// take: pushed to vm.handles on the next line.`), rather than
rooting it in a `Scope` of its own.

The `gc-check` cargo feature (see below) checks this at run time: each
`Scope`, as it ends, panics if anything but its own roots is above
where it began. It is off by default because it deepens recursive
frames: a 10,000-deep proxy chain then overflows a test thread's stack
in a debug-assertions build.

## "Nothing collects here": `Raw`, and `Mu` blocks

The weakest `take()`s were those whose reason was "nothing collects
before its last use": a new object filled in, a value checked and
returned. The claim is about every call in between, and an edit can
make it false without anything noticing. Two ways now check it.

**Statically, a `Mu` block.** When everything between is allocation and
filling in the new object, the code runs on `vm.mu()` alone:

```rust
let mu = vm.mu();
let r = mu.new_plain(op);
let (a_value, a_done) = (mu.intern_name("value"), mu.intern_name("done"));
mu.add_property(r, a_value, value);
mu.add_property(r, a_done, Value::from_bool(done));
r.v()
```

While `mu` and `r` live, the VM is borrowed: a call that may collect
there doesn't compile. `Mu` offers only what never collects (allocation,
`intern_name`, adding a property to a cell it made).

**At run time, a `Raw` value.** Where the calls between are the VM's own
(defining natives, `array_push` onto a new array, a realm's setup), the
value is taken as a `Raw` (`.raw()`, `.raw_obj()`, with a `// raw:`
reason), read with `.v()`. With the `gc-check` feature, the VM counts
the points where a collection may happen: every safepoint, every entry
into JS (interpreted or compiled) and every forced collection. A `Raw`
remembers the count when taken, and each `.v()` panics if it changed.
The same feature makes every point that may collect panic while a `Mu`
does its own work, which checks `Mu`'s methods themselves, and runs the
`Scope` check above. CI runs the tests and the drop+stress scripts with
it.

What it found at once: `find`, `findLast`, `Iterator.prototype.filter`
and `Iterator.prototype.find` returned their element after the callback
ran, a collection in between, on the reasoning that the callback's frame
kept it alive as its argument. It was alive, but through another copy:
`call_b` copies a Rust caller's arguments to the VM stack, and the
callee's frame (whose parameter it may overwrite) is built past them.
The element is rooted across the callback now, not counting on that.

A value taken and then rooted later ("rooted below") stays a `take()`:
after its root, its raw uses are safe for another reason, which `Raw`
can't see.

## Only the crate's

The module is private, and the VM's branded entries (`vm.mu()`,
`get_b`, `get_keyed_b`, `to_object_b`, `to_string_b`, `length_of_b`,
`call_b`, …) are `pub(crate)`. They take raw `Value`s, and only the
crate's code can vouch for one: that it is a cell of this VM, still
alive. Until 2026-12-08 the module was public, as was a
`Scope::with(vm, |vm, s| …)` for code outside the crate, and safe code
there could:

- give back a value kept past a collection that freed its cell
  (`vm.get_b(local.value(), "k")` read freed memory), or root another
  VM's cell in a scope (that VM's collector then marked it in the
  other's metadata): what the host API's stamped `Local`s refuse
  (`Vm::host_value`, `Vm::check_own`);
- root in an outer scope while an inner one was open: the inner one's
  drop cut that root, and the next value rooted took its slot, the
  first handle then reading the second's value, or past the end of
  `vm.handles`;
- replace `*vm` in the closure, the scope's handles then reading the new
  VM's slots;
- run `vm.to_string_b(object)` between runs, where `ToPrimitive` went
  through `interp::current_vm`, null there.

The host's API is `Local` (checked at each entry) and `vm.with_handles`
(`src/handles.rs`), whose scopes carry an invariant lifetime each, so a
value of one scope isn't of another's type, and give no `&mut Vm`. The
doctests of `src/brand.rs` check that each of the entries above is out
of reach.

The borrow errors this page shows (E0499, E0308, a handle leaving its
scope) are doctests of `src/brand.rs`, which are code outside the
crate: they are compiled with the `__unsound-brand-doctests` cargo
feature, which makes the module and those entries public again (with a
`Scope::with(vm, |vm, s| …)` for a scope), for the tests only. The
feature is unsound for any other use, and since any crate in the graph
could enable it (cargo unifies features), the build also wants
`CLOISON_BRAND_DOCTESTS=1` in its environment, and fails without it
(build.rs). CI runs them with both
(`CLOISON_BRAND_DOCTESTS=1 cargo test --release --doc --features
__unsound-brand-doctests`). Without them, the doctests check that the
module is out of reach instead.

## What the compiler doesn't check

- **The `take()`s**: each one reviewed and given a reason, checked by
  CI to be there. (The "nothing collects" ones are `Raw` values or `Mu`
  blocks now, see above; `Raw` is checked at run time only on the paths
  the tests run.)
- **Raw values that never came from a `Fresh` or a `Gc`**:
  - a value read from an object's slot;
  - what a module's allocating helper returns (`str_value`,
    `closure`, …), which allocates through `vm.mu()` itself but
    returns a plain `Value`;
  - a native's `this`.

  These are plain `Value`s and can still be held across a call.
- **The interpreter and the JIT**: their values live in the VM stack,
  which the collector scans precisely. Branding doesn't apply there.

The GC hazard analysis (`scripts/gc-hazards.sh`, a CI job; see
[gc-hazards.md](gc-hazards.md)) checks the first two statically, on every path: it
follows what a `take()` or a `Raw` gives, a slot's value, a helper's
result and `this` like any other local, and knows the branded forms
(a `Scope`'s handles root, a `Fresh` is a call's result, `vm.mu()`'s
allocations are new ordinary objects). What it finds and was reviewed
safe is in `tools/gc-hazards/safe.txt`, each with its reason. CI's
stress run stays the safety net for the paths the tests reach.

Branding is about when cells are freed. Which thread may touch them is
typed apart: a `Vm` and its values are neither `Send` nor `Sync` (see
`Vm`'s "Threads"), and what the concurrent marker reads is written
atomically by type ([gc.md](gc.md#what-the-compiler-checks-of-the-concurrent-marking)).

[gc-arena]: https://github.com/kyren/gc-arena
