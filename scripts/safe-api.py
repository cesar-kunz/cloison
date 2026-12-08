#!/usr/bin/env python3
"""List the safe functions code outside the crate can call that may be
unsound for some input, against a reviewed baseline.

    python3 -I scripts/safe-api.py              # fail on a new one, or a stale entry
    python3 -I scripts/safe-api.py --update     # rewrite the baseline (new entries: TODO)
    python3 -I scripts/safe-api.py --json FILE  # read rustdoc's JSON from FILE

A safe `pub fn` must be sound for any input safe code can give it (see
`brand::Scope::new`, `heap::card_mark`, `object::Slots::new`: each let
code without `unsafe` free or write memory it doesn't own). This lists
the safe functions reachable from outside the crate that:

- have an `unsafe` block (strings and comments left out);
- take a raw pointer, or a `value::Value` (a cell's is its address), or
  a type whose public fields hold one (`vm::Error`), `self` included;
- are made by a macro (other than a derive), whose body this can't read.

It lists the public constants and statics of a safe function pointer's
type too. "Reachable" is through the public modules and re-exports, and
through the public types that public fields, signatures and trait
bounds name, even those that can't be named (`layout::Racy`, through
`object::Object`'s fields); methods of those types included, and their
impls of the traits outside code can name (the standard library's, a
public module's). A crate-private type can't be used outside, even
inferred.

Each is in scripts/safe-api-baseline.txt with the reason it is sound
for any input; a new one fails until it is made `unsafe fn` (with a
`# Safety` section), crate-private, or listed with its reason. What it
reads is rustdoc's JSON (`cargo rustdoc`, the pinned nightly), which
knows the paths and the visibilities.

What it doesn't see, for a review to:

- a safe function that hands its input to a crate-private helper that
  trusts it, unless the input is a pointer or a value (as `Slots::new`
  did through `SlotTable::push`);
- a `Drop` (or other trait method) that forwards to such a helper, with
  no `unsafe` of its own;
- the code of other targets and features: rustdoc documents the host's
  (x86-64 in CI) with the default features.
"""
import json
import pathlib
import re
import subprocess
import sys

root = pathlib.Path(__file__).resolve().parent.parent
baseline = root / "scripts" / "safe-api-baseline.txt"
word = re.compile(r"\bunsafe\b")
TODO = "TODO: why it is sound for any input"
VALUE = ["cloison", "value", "Value"]


def rustdoc_json():
    cmd = ["cargo", "rustdoc", "--quiet", "--lib", "--",
           "-Z", "unstable-options", "--output-format", "json",
           "--document-private-items", "--document-hidden-items",
           "-A", "warnings"]
    subprocess.run(cmd, cwd=root, check=True)
    meta = json.loads(subprocess.run(["cargo", "metadata", "--format-version", "1", "--no-deps"],
                                     cwd=root, check=True, capture_output=True).stdout)
    return pathlib.Path(meta["target_directory"]) / "doc" / "cloison.json"


def code_only(text):
    """`text` without its comments, strings and character literals (each
    left as a space), so that only code is searched."""
    out, i, n = [], 0, len(text)
    while i < n:
        c = text[i]
        if text.startswith("//", i):
            j = text.find("\n", i)
            i = n if j < 0 else j
        elif text.startswith("/*", i):
            depth, i = 1, i + 2
            while i < n and depth:
                if text.startswith("/*", i):
                    depth, i = depth + 1, i + 2
                elif text.startswith("*/", i):
                    depth, i = depth - 1, i + 2
                else:
                    i += 1
            out.append(" ")
        elif (m := re.compile(r'b?r(#*)"').match(text, i)) and (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_")):
            end = text.find('"' + m.group(1), m.end())
            i = n if end < 0 else end + 1 + len(m.group(1))
            out.append(" ")
        elif c == '"':
            i += 1
            while i < n and text[i] != '"':
                i += 2 if text[i] == "\\" else 1
            i += 1
            out.append(" ")
        elif c == "'":
            # A character literal ('x', '\n', '\u{..}'), not a lifetime.
            if i + 1 < n and text[i + 1] == "\\":
                j = text.find("'", i + 2)
                i = n if j < 0 else j + 1
                out.append(" ")
            elif i + 2 < n and text[i + 2] == "'":
                i += 3
                out.append(" ")
            else:
                out.append(c)
                i += 1
        else:
            out.append(c)
            i += 1
    return "".join(out)


def types_in(t, out):
    """The crate's items a type names: its generic arguments, and the
    traits of its bounds (`dyn`, `impl`, `where`) too."""
    if isinstance(t, dict):
        if "id" in t and "path" in t and isinstance(t.get("id"), int):
            out.add(str(t["id"]))
        for v in t.values():
            types_in(v, out)
    elif isinstance(t, list):
        for v in t:
            types_in(v, out)


def struct_fields(inner):
    """A struct's or a union's fields (their ids)."""
    if "fields" in inner:  # (a union)
        return list(inner["fields"])
    k = inner["kind"]
    if not isinstance(k, dict):
        return []
    return list((k.get("plain") or {}).get("fields", [])) + [f for f in (k.get("tuple") or []) if f is not None]


def nameable(doc):
    """Ids of the items a path from outside the crate names: through the
    public modules and re-exports."""
    idx = doc["index"]
    seen, todo = set(), [str(doc["root"])]
    while todo:
        inner = idx[todo.pop()]["inner"]
        kids = []
        if "module" in inner:
            kids = [str(c) for c in inner["module"]["items"]]
        elif "use" in inner and inner["use"]["id"] is not None:
            kids = [str(inner["use"]["id"])]
        for c in kids:
            if c in idx and c not in seen and (idx[c]["visibility"] == "public" or "use" in inner):
                seen.add(c)
                todo.append(c)
    return seen


def reachable(doc):
    """Ids of the items code outside the crate can reach: through the
    public modules and re-exports, and through the types their public
    fields and signatures name."""
    idx = doc["index"]
    seen, todo = set(), [str(doc["root"])]
    names = nameable(doc)

    def add(i):
        i = str(i)
        if i in idx and i not in seen and idx[i]["crate_id"] == 0:
            seen.add(i)
            todo.append(i)

    def public(i):
        return str(i) in idx and idx[str(i)]["visibility"] == "public"

    while todo:
        i = todo.pop()
        item = idx[i]
        kind, inner = next(iter(item["inner"].items()))
        named = set()
        if kind == "module":
            for c in inner["items"]:
                if public(c):
                    add(c)
        elif kind == "use":
            if inner["id"] is not None:
                add(inner["id"])
        elif kind in ("struct", "union", "enum"):
            if kind == "enum":
                for c in inner["variants"]:
                    add(c)
            else:
                for c in struct_fields(inner):
                    if public(c):
                        add(c)
            for c in inner["impls"]:
                add(c)
            types_in(inner.get("generics"), named)
        elif kind == "variant":
            k = inner["kind"]
            if isinstance(k, dict):
                for c in (k.get("tuple") or []) + (k.get("struct") or {}).get("fields", []):
                    if c is not None:
                        add(c)
        elif kind == "struct_field":
            types_in(inner, named)
        elif kind == "impl":
            if inner.get("is_synthetic") or inner.get("blanket_impl"):
                continue
            trait = inner["trait"]
            if trait is not None and str(trait["id"]) in idx and str(trait["id"]) not in names:
                continue  # (a trait outside code can't bring in scope)
            for c in inner["items"]:
                if trait is not None or public(c):
                    add(c)
        elif kind == "trait":
            for c in inner["items"]:
                add(c)
            for c in inner.get("implementations", []):
                add(c)
        elif kind == "function":
            types_in(inner["sig"], named)
            types_in(inner["generics"], named)
        elif kind in ("type_alias", "constant", "static"):
            types_in(inner.get("type"), named)
        for t in named:
            # (A crate-private type can't be used outside, even inferred:
            # rustc's privacy check covers every expression's type.)
            if public(t):
                add(t)
    return seen


def owner(doc):
    """Each item's impl, trait or module."""
    up = {}
    for k, v in doc["index"].items():
        kind, inner = next(iter(v["inner"].items()))
        if kind in ("module", "impl", "trait"):
            for c in inner["items"]:
                up.setdefault(str(c), k)
    return up


def path_name(doc, p):
    """A path (a type's, a trait's) as the source would write it from
    the crate's root, with its generic arguments."""
    known = doc["paths"].get(str(p.get("id")))
    base = "::".join(known["path"][1:]) if known and known["crate_id"] == 0 else (
        known["path"][-1] if known else p["path"])
    args = p.get("args") or {}
    if "angle_bracketed" in args:
        shown = []
        for a in args["angle_bracketed"]["args"]:
            if "type" in a:
                shown.append(type_name(doc, a["type"]))
            elif "lifetime" in a:
                shown.append(a["lifetime"])
            elif "const" in a:
                shown.append(str(a["const"].get("expr", "_")))
        if shown:
            base += "<" + ", ".join(shown) + ">"
    elif "parenthesized" in args:
        par = args["parenthesized"]
        base += "(" + ", ".join(type_name(doc, x) for x in par["inputs"]) + ")"
        if par.get("output") is not None:
            base += " -> " + type_name(doc, par["output"])
    return base


def type_name(doc, t):
    """A type as the source would write it (for stable baseline keys)."""
    if t is None:
        return "()"
    if "resolved_path" in t:
        return path_name(doc, t["resolved_path"])
    if "primitive" in t:
        return t["primitive"]
    if "generic" in t:
        return t["generic"]
    if "raw_pointer" in t:
        r = t["raw_pointer"]
        return ("*mut " if r["is_mutable"] else "*const ") + type_name(doc, r["type"])
    if "borrowed_ref" in t:
        r = t["borrowed_ref"]
        life = r["lifetime"] + " " if r.get("lifetime") else ""
        return "&" + life + ("mut " if r["is_mutable"] else "") + type_name(doc, r["type"])
    if "slice" in t:
        return "[" + type_name(doc, t["slice"]) + "]"
    if "array" in t:
        return f"[{type_name(doc, t['array']['type'])}; {t['array']['len']}]"
    if "tuple" in t:
        return "(" + ", ".join(type_name(doc, x) for x in t["tuple"]) + ")"
    if "dyn_trait" in t:
        return "dyn " + " + ".join(path_name(doc, x["trait"]) for x in t["dyn_trait"]["traits"])
    if "impl_trait" in t:
        return "impl " + " + ".join(path_name(doc, b["trait_bound"]["trait"])
                                    for b in t["impl_trait"] if "trait_bound" in b)
    if "function_pointer" in t:
        sig = t["function_pointer"]["sig"]
        unsafe = "unsafe " if t["function_pointer"]["header"]["is_unsafe"] else ""
        out = "" if sig["output"] is None else " -> " + type_name(doc, sig["output"])
        return f"{unsafe}fn(" + ", ".join(type_name(doc, x) for _, x in sig["inputs"]) + ")" + out
    if "qualified_path" in t:
        q = t["qualified_path"]
        return f"<{type_name(doc, q['self_type'])} as {path_name(doc, q['trait'])}>::{q['name']}"
    if t == "infer" or "infer" in t:
        return "_"
    return "?"


def name(doc, up, i):
    item = doc["index"][i]
    o = up.get(i)
    kind, inner = next(iter(doc["index"][o]["inner"].items())) if o else (None, None)
    p = doc["paths"].get(i)
    if kind != "impl" and p and p["crate_id"] == 0:
        return "::".join(p["path"][1:])
    if o is None:
        return item["name"]
    if kind == "impl":
        ty = type_name(doc, inner["for"])
        if inner["trait"] is not None:
            return f"<{ty} as {path_name(doc, inner['trait'])}>::{item['name']}"
        return f"{ty}::{item['name']}"
    return f"{name(doc, up, o)}::{item['name']}"


def holders(doc):
    """Ids of the crate's types safe code can put a `Value` in: `Value`,
    and the types with a public field of a type that names one."""
    idx = doc["index"]
    out = {k for k, p in doc["paths"].items() if p["path"] == VALUE}
    while True:
        more = set()
        for k, v in idx.items():
            if k in out or v["crate_id"] != 0:
                continue
            kind, inner = next(iter(v["inner"].items()))
            fields = []
            if kind in ("struct", "union"):
                fields = struct_fields(inner)
            elif kind == "enum":
                for var in inner["variants"]:
                    vk = idx[str(var)]["inner"]["variant"]["kind"]
                    if isinstance(vk, dict):
                        fields += [f for f in (vk.get("tuple") or []) + (vk.get("struct") or {}).get("fields", [])
                                   if f is not None]
            for f in fields:
                fi = idx.get(str(f))
                if fi is None or (kind != "enum" and fi["visibility"] != "public"):
                    continue
                named = set()
                types_in(fi["inner"]["struct_field"], named)
                if named & out:
                    more.add(k)
                    break
        if not more:
            return out
        out |= more


def resolve_self(t, self_ty):
    """`t` with `Self` replaced by the impl's type."""
    if t == {"generic": "Self"}:
        return self_ty
    if isinstance(t, dict):
        return {k: resolve_self(v, self_ty) for k, v in t.items()}
    if isinstance(t, list):
        return [resolve_self(v, self_ty) for v in t]
    return t


def found(doc):
    up, hits = owner(doc), []
    held = holders(doc)
    texts = {}

    def text_of(span):
        path = root / span["filename"]
        if span["filename"].startswith("/") or not path.is_file():
            return None
        if path not in texts:
            texts[path] = path.read_text().splitlines()
        return "\n".join(texts[path][span["begin"][0] - 1:span["end"][0]])

    for i in reachable(doc):
        item = doc["index"][i]
        span = item["span"]
        kind, inner = next(iter(item["inner"].items()))
        if kind in ("constant", "static") and span is not None:
            if "function_pointer" in json.dumps(inner["type"]) and \
                    '"is_unsafe": false' in json.dumps(inner["type"]):
                hits.append((name(doc, up, i), span, "a safe function pointer's type"))
            continue
        if kind != "function" or span is None:
            continue
        f = inner
        if f["header"]["is_unsafe"] or not f["has_body"]:
            continue
        o = up.get(i)
        impl = doc["index"][o]["inner"].get("impl") if o else None
        if impl is not None and "automatically_derived" in json.dumps(doc["index"][o]["attrs"]):
            continue  # (a derive's: the standard library's code)
        text = text_of(span)
        if text is None:
            continue
        code = code_only(text)
        why = []
        if not re.search(r"\bfn\s+(r#)?" + re.escape(item["name"]) + r"\b", code):
            why.append("a body made by a macro, which this can't check")
        if word.search(code):
            why.append("an `unsafe` block")
        inputs = [t for _, t in f["sig"]["inputs"]]
        if impl is not None:
            inputs = [resolve_self(t, impl["for"]) for t in inputs]
        if any("raw_pointer" in json.dumps(t) for t in inputs):
            why.append("a raw pointer argument")
        named = set()
        types_in(inputs, named)
        if named & held:
            why.append("a `Value` argument")
        if why:
            hits.append((name(doc, up, i), span, ", ".join(why)))
    # (Generic impls of one type may give one name twice: numbered in
    # the order of the source.)
    hits.sort(key=lambda h: (h[0], h[1]["filename"], h[1]["begin"]))
    out = {}
    for key, span, why in hits:
        k, n = key, 2
        while k in out:
            k, n = f"{key}#{n}", n + 1
        out[k] = (f"{span['filename']}:{span['begin'][0]}", why)
    return out


def read_baseline():
    old = {}
    for line in baseline.read_text().splitlines():
        if not line.strip() or line.startswith("#"):
            continue
        key, reason = line.split(" -- ", 1)
        old[key.strip()] = reason.strip()
    return old


def main():
    args = sys.argv[1:]
    update = "--update" in args
    if "--json" in args:
        path = pathlib.Path(args[args.index("--json") + 1])
    else:
        path = rustdoc_json()
    doc = json.loads(path.read_text())
    now = found(doc)
    old = read_baseline() if baseline.exists() else {}
    if update:
        head = [line for line in baseline.read_text().splitlines() if line.startswith("#")] if baseline.exists() else []
        lines = [f"{k} -- {old.get(k, TODO)}" for k in sorted(now)]
        baseline.write_text("\n".join(head + lines) + "\n")
        todo = sum(1 for k in now if k not in old)
        print(f"{len(now)} safe public functions listed, {todo} new (reason TODO)")
        return 0
    status = 0
    for k in sorted(now):
        at, why = now[k]
        if k not in old:
            print(f"{k} ({at}): safe, public, with {why}: make it `unsafe fn`"
                  " or crate-private, or list it with why it is sound for any input")
            status = 1
        elif old[k].startswith("TODO"):
            print(f"{k} ({at}, {why}): no reason given in the baseline")
            status = 1
    for k in sorted(set(old) - set(now)):
        print(f"{k}: in the baseline, no longer found")
        status = 1
    if status:
        print("then run scripts/safe-api.py --update, and give each new entry its reason")
    return status


sys.exit(main())
