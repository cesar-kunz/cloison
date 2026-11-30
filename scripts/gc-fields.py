#!/usr/bin/env python3
"""Check that every field of the `Vm` (and of the structures it holds)
that keeps an address the collector may free or move says how it stays
valid, and that the functions it names handle it.

Every field carries a `// gc:` line just above it (after its doc
comment), but those whose type is made only of plain types ([`PLAIN`]:
numbers that can't be an address, `bool`, `String`, and std's
containers of them): a type of the crate's, an alias, a `usize` or
`u64` (a raw address, or a table's key), a pointer, may hold a cell
(`Value`, `Obj`, `*mut Object`, …), a shape, a `Code`, an inline cache,
an atom, and is asked about rather than waved through. The line holds
one or more clauses, `;`-separated, each a kind and the functions that
handle the field, or a reason in parentheses:

  root F, G      a root: marked by F and updated by G when cells move
                 (F one of the marking functions, G one of the moving ones)
  realm          an intrinsic of the current realm: `realm_fields!` marks
                 and updates it
  moved F        a copy of a value rooted elsewhere: F updates it when
                 cells move
  pinned F       what it names doesn't move: F pins it during evacuation
  kept F         F keeps what it names alive (a shape, a code)
  cleared F      F forgets it, when cells move or what it names dies
  pruned F       F drops its entries whose target died
  compared (why) only compared with live addresses, never followed: why a
                 reused address can't give a wrong answer (or only a slower one)
  rust (why)     no cell's or code's address: Rust memory that lives as
                 long as the field (the VM stack, a slab), or a number
  transient (why) set and read with nothing collecting in between
  fixed (why)    what it names never dies, nor moves
  none (why)     no address at all: a count, a flag, plain options
  via A, B       A and B read the field for the functions the other
                 clauses name, which may name them instead

Each function named must exist (in the structure's file first, then
anywhere in src/) and mention the field (`.field`, or `field` in a
pattern or literal of the structure, `Vm { field, .. }`), so that a
table added, or a function changed, can't leave it out unseen: the bugs
this catches are a table marked but not updated when cells move (the
typed `length` holders, `typeof`'s names), one updated but not marked
(the key cache), and one never pruned (`Vm::megamorphic`).

Usage: scripts/gc-fields.py [--list]
"""
import pathlib, re, sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
SRC = ROOT / 'src'

# The structures checked: (file, name).
STRUCTS = [
    ('vm.rs', 'Vm'),
    ('vm.rs', 'Code'),
    ('jit.rs', 'Caches'),
    ('module.rs', 'Modules'),
    ('shared.rs', 'State'),
    ('agent.rs', 'State'),
    ('temporal/mod.rs', 'State'),
    ('intl/mod.rs', 'State'),
    ('gc.rs', 'Gc'),
    ('heap.rs', 'Heap'),
]

# The words a type made only of which holds no address: numbers too small
# for one (or floats), flags, text, and std's containers and paths. Any
# other (a type of the crate's, an alias, `usize`, `u64`, a pointer, a
# `dyn` closure) needs a `// gc:` line.
PLAIN = {
    'bool', 'u8', 'u16', 'u32', 'i8', 'i16', 'i32', 'i64', 'f32', 'f64', 'char', 'str', 'String',
    'AtomicBool', 'AtomicU8', 'AtomicU16', 'AtomicU32', 'AtomicI32', 'Instant', 'Duration',
    'Vec', 'VecDeque', 'Option', 'Box', 'Rc', 'Arc', 'Cell', 'RefCell', 'Mutex', 'RwLock',
    'HashMap', 'HashSet', 'BTreeMap', 'BTreeSet', 'FxHashMap', 'FxHashSet',
    'std', 'core', 'alloc', 'collections', 'sync', 'atomic', 'cell', 'rc', 'time',
}
MARK = {'named_roots', 'mark_roots', 'mark_structures', 'registered_symbols', 'mark_code_refs', 'mark_ic_holders', 'roots', 'trace'}
MOVE = {'named_root_slots', 'each_root_slot', 'evacuate_from', 'string_constant_slots', 'root_slots', 'slots'}
KINDS = {'via', 'root', 'realm', 'moved', 'pinned', 'kept', 'cleared', 'pruned', 'compared', 'rust', 'transient', 'fixed', 'none'}
REASONED = {'compared', 'rust', 'transient', 'fixed', 'none'}


def strip(text):
    """`text` with comments, strings and chars blanked (lengths kept)."""
    out, i, n = [], 0, len(text)
    while i < n:
        c = text[i]
        if text.startswith('//', i):
            j = text.find('\n', i)
            j = n if j < 0 else j
            out.append(' ' * (j - i))
            i = j
        elif text.startswith('/*', i):
            j = text.find('*/', i + 2)
            j = n if j < 0 else j + 2
            out.append(re.sub(r'[^\n]', ' ', text[i:j]))
            i = j
        elif c == '"':
            j = i + 1
            while j < n and text[j] != '"':
                j += 2 if text[j] == '\\' else 1
            out.append('"' + ' ' * (j - i - 1) + '"')
            i = j + 1
        elif c == "'" and re.match(r"'(\\.|[^\\'])'", text[i:i + 4]):
            m = re.match(r"'(\\.[^']*|[^\\'])'", text[i:])
            out.append(' ' * len(m.group(0)))
            i += len(m.group(0))
        else:
            out.append(c)
            i += 1
    return ''.join(out)


class Sources:
    def __init__(self):
        self.files = {p.relative_to(SRC).as_posix(): p.read_text() for p in SRC.rglob('*.rs')}
        self.stripped = {k: strip(v) for k, v in self.files.items()}

    def bodies(self, name, first):
        """The bodies of the functions (and macros) called `name`, those of
        file `first` if it has any, else all."""
        pat = re.compile(r'\bfn\s+' + re.escape(name) + r'\b|\bmacro_rules!\s*' + re.escape(name) + r'\b')
        found = {}
        for f, text in self.stripped.items():
            for m in pat.finditer(text):
                # (The body: the first `{` out of the signature's brackets;
                # a `;` first, a declaration's end.)
                i, depth = m.end(), 0
                while i < len(text) and not (depth == 0 and text[i] in '{;'):
                    depth += {'(': 1, '[': 1, ')': -1, ']': -1}.get(text[i], 0)
                    i += 1
                if i == len(text) or text[i] == ';':
                    continue
                start = i = i + 1
                depth = 1
                while depth and i < len(text):
                    depth += {'{': 1, '}': -1}.get(text[i], 0)
                    i += 1
                found.setdefault(f, []).append(text[start:i])
        if first in found:
            return found[first]
        return [b for bs in found.values() for b in bs]


def plain(ty):
    """Whether type `ty` is made of [`PLAIN`]'s words only (lifetimes
    and array lengths aside), and no pointer or reference."""
    ty = re.sub(r"'\w+|;[^\]]*\]", '', ty)
    return not re.search(r'[*&]', ty) and all(w in PLAIN for w in re.findall(r'[A-Za-z_]\w*', ty))


def fields(text, struct, file, bad):
    """`(line, name, type, gc lines)` of each field of `struct` in `text`;
    a line it can't read, or a `// gc:` line not followed by a field, into
    `bad`."""
    lines = text.split('\n')
    head = re.compile(r'\s*(pub(\([^)]*\))?\s+)?struct\s+' + struct + r'\b[^;]*\{')
    start = next(i for i, l in enumerate(lines) if head.match(l))
    indent = len(lines[start]) - len(lines[start].lstrip())
    out, gc, i = [], [], start + 1
    while not lines[i].startswith(' ' * indent + '}'):
        line = lines[i].strip()
        m = re.match(r'(pub(\([^)]*\))?\s+)?(r#)?(\w+)\s*:\s*(.*?),?$', line)
        if line.startswith('// gc:'):
            gc.append(line[len('// gc:'):].strip())
        elif gc and re.match(r'//\s{2,}\S', line) and lines[i - 1].strip().startswith('//'):
            # (A clause continued on the next line, indented.)
            gc[-1] += ' ' + line[2:].strip()
        elif line.startswith('//') and not gc:
            pass
        elif line.startswith('#['):
            # (An attribute, maybe over several lines.)
            while line.count('[') > line.count(']'):
                i += 1
                line += lines[i].strip()
        elif m:
            ty = m.group(5)
            # (A type over several lines.)
            while ty.count('<') > ty.count('>') or ty.count('(') > ty.count(')'):
                i += 1
                ty += ' ' + lines[i].strip().rstrip(',')
            out.append((i + 1, m.group(4), ty, gc))
            gc = []
        elif gc:
            bad.append(f'src/{file}:{i + 1}: {struct}: a `// gc:` line not followed by a field')
            gc = []
        elif line:
            bad.append(f'src/{file}:{i + 1}: {struct}: a line read as no field: `{line}`')
        i += 1
    if gc:
        bad.append(f'src/{file}:{i + 1}: {struct}: a `// gc:` line not followed by a field')
    return out


def clauses(text):
    """The clauses of a `// gc:` text: `(kind, functions, reason)`."""
    out = []
    for c in filter(None, (c.strip() for c in re.split(r';(?![^(]*\))', text))):
        m = re.match(r'(\w+)\s*(.*)$', c)
        kind, rest = m.group(1), m.group(2).strip()
        if rest.startswith('('):
            out.append((kind, [], rest.strip('()').strip()))
        else:
            out.append((kind, [f.strip() for f in rest.split(',') if f.strip()], ''))
    return out


def main():
    src = Sources()
    realm = src.files.get('realm.rs', '')
    bad, listed = [], []
    for file, struct in STRUCTS:
        for line, name, ty, gc in fields(src.files[file], struct, file, bad):
            where = f'src/{file}:{line}: {struct}::{name}'
            # (A field annotated is checked whatever its type.)
            if plain(ty) and not gc:
                continue
            if not gc:
                bad.append(f'{where} ({ty}): no `// gc:` line')
                continue
            text = ' '.join(gc)
            listed.append(f'{where}: {text}')
            cs = clauses(text)
            # (`via A, B`: the functions that read it for the others, which
            # may name them instead.)
            via = [f for kind, fns, _ in cs if kind == 'via' for f in fns]
            # (The field as a field: `.name`, or in a pattern or literal of
            # the structure, `Vm { a, name, .. }`, `name: x`; a `via`
            # function by its name.)
            field = (r'\.' + re.escape(name) + r'\b|\b' + re.escape(struct) + r'\s*\{[^}]*\b' + re.escape(name) + r'\b')
            mentions = re.compile(field + ''.join(r'|\b' + re.escape(f) + r'\b' for f in via))
            for f in via:
                if not any(mentions.search(b) for b in src.bodies(f, file)):
                    bad.append(f'{where}: `{f}` doesn\'t mention it')
            for kind, fns, reason in cs:
                if kind == 'via':
                    continue
                if kind not in KINDS:
                    bad.append(f'{where}: unknown kind `{kind}`')
                    continue
                if kind in REASONED:
                    if not reason:
                        bad.append(f'{where}: `{kind}` needs a reason, in parentheses')
                    continue
                if kind == 'realm':
                    if not re.search(r'=>\s*(\w+\.)*' + re.escape(name) + r'\s*;', realm):
                        bad.append(f'{where}: `realm`, but not in `realm_fields!`')
                    continue
                if not fns:
                    bad.append(f'{where}: `{kind}` names no function')
                for f in fns:
                    bodies = src.bodies(f, file)
                    if not bodies:
                        bad.append(f'{where}: no function `{f}`')
                    elif not any(mentions.search(b) for b in bodies):
                        bad.append(f'{where}: `{f}` doesn\'t mention it')
                if kind == 'root':
                    if not MARK & set(fns):
                        bad.append(f'{where}: `root` names no marking function ({", ".join(sorted(MARK))})')
                    if not MOVE & set(fns):
                        bad.append(f'{where}: `root` names no moving function ({", ".join(sorted(MOVE))})')
    if '--list' in sys.argv:
        print('\n'.join(listed))
    for b in bad:
        print(b)
    if bad:
        print(f'{len(bad)} address-holding fields without a checked `// gc:` line (see scripts/gc-fields.py)', file=sys.stderr)
        sys.exit(1)


main()
