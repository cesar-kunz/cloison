//! The `cloison` binary, run as a process.

use std::io::Read;
use std::process::{Command, Stdio};

/// `cloison` running `src` (a script written to a file of its own).
fn cloison(test: &str, src: &str) -> Command {
    let path = std::env::temp_dir().join(format!("cloison-cli-{test}-{}.js", std::process::id()));
    std::fs::write(&path, src).unwrap();
    let mut c = Command::new(env!("CARGO_BIN_EXE_cloison"));
    c.arg(path);
    c
}

/// Standard output failing doesn't abort the process (issue #68:
/// `print`'s `println!` panicked, and `panic = "abort"`): full, `print`
/// and the completion value are dropped and it exits 0; closed by its
/// reader (`| head`), it ends of SIGPIPE, as SpiderMonkey's and
/// QuickJS's shells. (Full: Linux's `/dev/full`, which macOS hasn't.)
#[test]
fn stdout_failing_does_not_abort() {
    use std::os::unix::process::ExitStatusExt;
    if cfg!(target_os = "linux") {
        let full = std::fs::OpenOptions::new().write(true).open("/dev/full").unwrap();
        let s = cloison("full", "print(1); 2").stdout(full).status().unwrap();
        assert_eq!(s.code(), Some(0), "{s}");
    }

    let mut child = cloison("pipe", "for (var i = 0; ; i++) print(i);").stdout(Stdio::piped()).spawn().unwrap();
    let mut out = child.stdout.take().unwrap();
    let mut first = [0; 2];
    out.read_exact(&mut first).unwrap();
    assert_eq!(&first, b"0\n");
    drop(out);
    let s = child.wait().unwrap();
    assert_eq!(s.signal(), Some(libc::SIGPIPE), "{s}");
}

/// `CLOISON_GC_SLOTS` checks after each evacuation that no address the
/// JIT holds (its lowerings' words, its code's immediates) nor one kept
/// for a Rust structure is in a cell moved (it once looked at roots and
/// cells only, and missed a lowering's prototype slot address, the
/// cloison-fm audit's M1, which this script showed). Every collection
/// moving what it can, at each tier: the check passes, and the values
/// are right.
#[test]
fn the_slots_check_passes_over_compiled_code() {
    let src = "var A = { m: 7 }, o = {};\n\
               Object.setPrototypeOf(o, A);\n\
               function f(n) { var s = 0; if (n < 0) s = this.m; for (var i = 0; i < n; i++) s++; return s; }\n\
               f.call(o, -1); f.call(o, 100000);\n\
               $262.gc(); $262.gc();\n\
               var g = 3, up = 0;\n\
               function h(x) { up += x; return x.k + g + A.m; }\n\
               var t = 0; for (var i = 0; i < 20000; i++) t += h({ k: i & 7 });\n\
               [new Array(5000).fill(-1).map(f, o)[4999], t, up.k === undefined].join()";
    for tier in ["", "1", "2"] {
        let mut c = cloison("slots-jit", src);
        c.env("CLOISON_GC_SLOTS", "1").env("CLOISON_GC_EVACUATE", "all").env("CLOISON_GC_VERIFY", "1");
        if !tier.is_empty() {
            c.env("CLOISON_TIER", tier);
        }
        let out = c.output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(
            stdout.lines().next(),
            Some("7,270000,true"),
            "tier {tier:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.status.code(), Some(0), "tier {tier:?}: {}", String::from_utf8_lossy(&out.stderr));
    }
}

/// `CLOISON_PERF_MAP=fn` names compiled code after its function, written
/// by the script: a line break in the name doesn't make lines of the map
/// (as it did: `0 1 injected:words_jne`, a symbol at 0, for perf). A directory
/// where the map goes doesn't abort the run either.
#[test]
fn perf_map_lines_are_the_jits_own() {
    let src = "var o = { \"x\\n0 1 injected\"(n) { var s = 0; for (var i = 0; i < n; i++) s += i; return s; } };\n\
               var t = 0; for (var k = 0; k < 2000; k++) t += o[\"x\\n0 1 injected\"](100);\n\
               t";
    let out = cloison("perf-map", src).env("CLOISON_PERF_MAP", "fn").stdout(Stdio::piped()).spawn().unwrap();
    let map = format!("/tmp/perf-{}.map", out.id());
    let out = out.wait_with_output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "9900000\n");
    let text = std::fs::read_to_string(&map).unwrap_or_default();
    let _ = std::fs::remove_file(&map);
    assert!(text.contains("jit:x?0 1 injected:"), "{text}");
    for line in text.lines() {
        let mut words = line.splitn(3, ' ');
        let ok = [words.next(), words.next()].iter().all(|w| w.is_some_and(|w| u64::from_str_radix(w, 16).is_ok()))
            && words.next().is_some_and(|s| s.starts_with("jit:"));
        assert!(ok, "{line:?}");
    }
    // (The shell's pid is the process's, past its `exec`.)
    let out = Command::new("sh")
        .args(["-c", "echo $$; mkdir /tmp/perf-$$.map && exec \"$0\" \"$1\""])
        .arg(env!("CARGO_BIN_EXE_cloison"))
        .arg(std::env::temp_dir().join(format!("cloison-cli-perf-map-{}.js", std::process::id())))
        .env("CLOISON_PERF_MAP", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    if let Some(pid) = stdout.lines().next() {
        let _ = std::fs::remove_dir(format!("/tmp/perf-{pid}.map"));
    }
    assert_eq!(stdout.lines().nth(1), Some("9900000"), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(out.status.code(), Some(0), "{}", out.status);
}

/// Standard error failing doesn't abort the process either (#68: an
/// uncaught exception's message and an agent's went out by `eprintln!`,
/// which panics): the message is dropped and the status stays that of
/// the exception, 1, or of the script, 0, for an agent's. (Linux's
/// `/dev/full`.)
#[test]
#[cfg(target_os = "linux")]
fn stderr_failing_does_not_abort() {
    let full = || std::fs::OpenOptions::new().write(true).open("/dev/full").unwrap();
    let s = cloison("err-full", "throw new Error('x')").stderr(full()).status().unwrap();
    assert_eq!(s.code(), Some(1), "{s}");

    let src = "$262.agent.start('throw new Error(1)');\n\
               while ($262.agent.getReport() == null && Date.now() < start + 500) $262.agent.sleep(10);\n\
               print('done')";
    let out = cloison("agent-err-full", &format!("var start = Date.now();\n{src}")).stderr(full()).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", out.status);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "done\nundefined\n");
}

/// An agent whose thread can't be spawned gives its heap back (#66: the
/// start reserves it first): with threads refused (`RLIMIT_NPROC`), 600
/// starts, more than the process has heaps, all fail to spawn, none
/// finds the heaps gone. (Linux's `RLIMIT_NPROC`, and its `EAGAIN`.)
#[test]
#[cfg(target_os = "linux")]
fn agents_not_spawned_free_their_heaps() {
    use std::os::unix::process::CommandExt;
    if unsafe { libc::geteuid() } == 0 {
        return; // (Root isn't held to RLIMIT_NPROC.)
    }
    let src = "var errors = new Set;\n\
               for (var i = 0; i < 600; i++) try { $262.agent.start(''); errors.add('started'); } catch (e) { errors.add(e.message); }\n\
               print([...errors].join('|'))";
    let mut c = cloison("no-threads", src);
    c.env("CLOISON_GC_STW", "1");
    unsafe {
        c.pre_exec(|| {
            let mut l = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
            libc::getrlimit(libc::RLIMIT_NPROC, &mut l);
            l.rlim_cur = 1;
            if libc::setrlimit(libc::RLIMIT_NPROC, &l) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let out = c.output().unwrap();
    assert!(out.status.success(), "{}", out.status);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "$262.agent.start: Resource temporarily unavailable (os error 11)\nundefined\n"
    );
}

/// A local time a zone skips (spring forward) takes the offset from before
/// the transition, and one it repeats (fall back) is its earlier instant
/// (UTC(t), ES2025 21.4.1.26; #105), by the constructor and by `setHours`:
/// a gap and an overlap in four zones, `TZ` set for each run. (The values
/// are SpiderMonkey's and JSC's; named zones need the system's database.)
#[test]
fn local_times_in_zone_transitions() {
    let cases = [
        ("America/New_York", "2020, 2, 8, 2, 30", "2020, 10, 1, 1, 30", "1583652600000 3 1604208600000 1"),
        ("Europe/Berlin", "2021, 2, 28, 2, 30", "2021, 9, 31, 2, 30", "1616895000000 3 1635640200000 2"),
        ("Australia/Lord_Howe", "2020, 9, 4, 2, 15", "2020, 3, 5, 1, 45", "1601739900000 2 1586011500000 1"),
        ("America/Santiago", "2020, 8, 6, 0, 30", "2020, 3, 4, 23, 30", "1599366600000 1 1586053800000 23"),
    ];
    for (zone, gap, overlap, expected) in cases {
        if !std::path::Path::new("/usr/share/zoneinfo").join(zone).exists() {
            continue;
        }
        let src = format!(
            "var g = new Date({gap}), o = new Date({overlap});\n\
             var h = new Date(o.getTime() - 864e5); h.setHours(o.getHours(), o.getMinutes() + 1440);\n\
             if (h.getTime() !== o.getTime()) throw new Error('setHours: ' + h.getTime());\n\
             print([g.getTime(), g.getHours(), o.getTime(), o.getHours()].join(' '))"
        );
        let out = cloison(&format!("tz-{}", zone.replace('/', "-")), &src).env("TZ", zone).output().unwrap();
        assert!(out.status.success(), "{zone}: {}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(String::from_utf8_lossy(&out.stdout), format!("{expected}\nundefined\n"), "{zone}");
    }
}

/// TimeZoneString (ES2025 21.4.4.41.3) shows the hours and minutes of
/// abs(offset), its seconds dropped: St John's local mean time,
/// -3:30:52, is GMT-0330, not rounded to -0331. (The zone's name
/// in parentheses is implementation-defined.)
#[test]
fn date_strings_truncate_a_sub_minute_offset() {
    let zone = "America/St_Johns";
    if !std::path::Path::new("/usr/share/zoneinfo").join(zone).exists() {
        return;
    }
    let src = "var s = new Date(-3e12).toString(); print(s.slice(0, s.indexOf(' (')), new Date(-3e12).toTimeString().slice(0, 17))";
    let out = cloison("tz-sub-minute", src).env("TZ", zone).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "Mon Dec 07 1874 15:09:08 GMT-0330 15:09:08 GMT-0330\nundefined\n"
    );
}

/// A grow of buffer `i` by one agent, seen through its length by a second
/// (`byteLength`), which then stores `i + 1` to a flag a third (the main
/// agent) loads: the grow happens before what follows the load there,
/// whose view of the buffer has the grown length, though the grow's
/// bookkeeping may not be done yet (#155: it skipped its catch-up, the
/// grow counted only after its length was written). The grows sleep in
/// that window (`CLOISON_TEST_GROW_DELAY`) for most runs to hit it. (An
/// element past the old length: bounded by the cached length, which the
/// catch-up brings up to date, where `length` reads the block, #156.)
#[test]
fn a_grow_seen_through_a_third_agent_reaches_its_views() {
    let src = r#"
        var N = 30;
        $262.agent.start(`var bufs = []; $262.agent.receiveBroadcast(function (sab) {
            bufs.push(sab);
            if (bufs.length <= ${N}) return;
            for (var i = 0; i < ${N}; i++) bufs[i].grow(64);
            $262.agent.leaving();
        });`);
        $262.agent.start(`var bufs = []; $262.agent.receiveBroadcast(function (sab) {
            bufs.push(sab);
            if (bufs.length <= ${N}) return;
            var flag = new Int32Array(sab);
            for (var i = 0; i < ${N}; i++) {
                while (bufs[i].byteLength === 16);
                Atomics.store(flag, 0, i + 1);
            }
            $262.agent.leaving();
        });`);
        var views = [];
        for (var i = 0; i < N; i++) {
            var sab = new SharedArrayBuffer(16, { maxByteLength: 64 });
            views.push(new Int32Array(sab));
            $262.agent.broadcast(sab);
        }
        var flag = new Int32Array(new SharedArrayBuffer(4));
        $262.agent.broadcast(flag.buffer);
        var stale = 0;
        for (var i = 0; i < N; i++) {
            while (Atomics.load(flag, 0) <= i);
            if (views[i][15] === undefined) stale++;
        }
        print("stale " + stale);
    "#;
    for (delay, no_jit) in [("2000", false), ("2000", true), ("0", false)] {
        let mut c = cloison("grow-hb", src);
        c.env("CLOISON_TEST_GROW_DELAY", delay);
        if no_jit {
            c.env("CLOISON_NO_JIT", "1");
        }
        let out = c.output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "stale 0\nundefined\n", "delay {delay}, no JIT {no_jit}");
    }
}

/// `src` run under the JIT and by the interpreter alone, with environment
/// `env`: it prints `expected`.
fn prints_in_both_modes(test: &str, src: &str, env: &[(&str, &str)], expected: &str) {
    for no_jit in [false, true] {
        let mut c = cloison(test, src);
        c.envs(env.iter().copied());
        if no_jit {
            c.env("CLOISON_NO_JIT", "1");
        }
        let out = c.output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!("{expected}\nundefined\n"),
            "{env:?}, no JIT {no_jit}"
        );
    }
}

/// `--strict-global-check`: strict code's store to a global that didn't
/// exist before the value stored made it is a ReferenceError (ECMA-262
/// 13.15.2, PutValue of a reference unresolvable when made; test262's
/// `identifier-resolution/assign-to-global-undefined.js`), compiled or
/// not; without it the store succeeds, as in V8, SpiderMonkey and JSC.
/// A script's `var` over a configurable property that existed before is
/// checked too (deleted, it's gone), and so are a destructuring's targets,
/// resolved before the getter, step or default that makes them (13.15.5.5,
/// 13.15.5.6, 14.3.3.3: the reference first).
#[test]
fn the_strict_global_check_resolves_before_the_value() {
    let plain = r#"
        var out = [];
        for (var i = 0; i < 3; i++) {
          try {
            (0, eval)('"use strict"; undeclared' + i + ' = (this.undeclared' + i + ' = 5);');
            out.push("no error");
          } catch (e) {
            out.push(e.name + " " + typeof globalThis["undeclared" + i]);
          }
        }
        globalThis.declared = 0;
        (0, eval)('"use strict"; function f(v) { declared = v + 0; } f(1); f(2);');
        print(out.join("|") + " " + declared);
    "#;
    // (Each script run in the realm of the one before; `name: error value`.)
    let scripts = r#"
        var out = [];
        function t(name, g, src) {
          try {
            $262.evalScript('"use strict"; ' + src);
            out.push(name + ": none " + globalThis[g]);
          } catch (e) {
            out.push(name + ": " + e.name + " " + globalThis[g]);
          }
        }
        var it = "{ [Symbol.iterator]() { return { next() { globalThis.NAME = 1; return { value: 2, done: false }; }, return() { return {}; } }; } }";
        globalThis.v0 = 0;
        globalThis.v1 = 0;
        globalThis.v2 = 0;
        globalThis.v3 = 0;
        t("var", "v0", 'var v0; delete globalThis.v0; v0 = (globalThis.v0 = 1);');
        t("var init", "v1", 'delete globalThis.v1; var v1 = (globalThis.v1 = 1);');
        t("var pattern", "v2", 'delete globalThis.v2; var { p: v2 } = { get p() { globalThis.v2 = 1; return 2; } };');
        t("for var pattern", "v3", 'delete globalThis.v3; for (var [v3] of [' + it.replace("NAME", "v3") + ']) {}');
        t("object", "m1", '({ p: m1 } = { get p() { globalThis.m1 = 1; return 2; } });');
        t("default", "m2", '({ p: m2 = (globalThis.m2 = 1, 2) } = {});');
        t("shorthand", "m3", '({ m3 = (globalThis.m3 = 1, 2) } = {});');
        t("object rest", "m4", '({ ...m4 } = new Proxy({}, { ownKeys() { globalThis.m4 = 1; return []; } }));');
        t("array", "m5", '[m5] = ' + it.replace("NAME", "m5") + ';');
        t("array default", "m6", '[m6 = (globalThis.m6 = 1, 2)] = [];');
        t("array rest", "m7", '[...m7] = { [Symbol.iterator]() { return { next() { globalThis.m7 = 1; return { done: true }; } }; } };');
        t("nested", "m8", '({ a: [{ b: m8 }] } = { a: [{ get b() { globalThis.m8 = 1; return 2; } }] });');
        t("for of", "m9", 'for ({ p: m9 } of [{ get p() { globalThis.m9 = 1; return 2; } }]) {}');
        t("for in", "m10", 'Object.defineProperty(String.prototype, "p", { get() { globalThis.m10 = 1; return 2; }, configurable: true }); try { for ({ p: m10 } in { a: 0 }) {} } finally { delete String.prototype.p; }');
        $262.evalScript('"use strict"; let l = 0; var w; ({ p: w } = { p: 4 }); [w, l] = [5, 6];');
        print(out.join("|") + "|declared " + w);
    "#;
    let on = |n: &str| format!("{n}: ReferenceError 1");
    let off = |n: &str, v: &str| format!("{n}: none {v}");
    let names = [
        "var",
        "var init",
        "var pattern",
        "for var pattern",
        "object",
        "default",
        "shorthand",
        "object rest",
        "array",
        "array default",
        "array rest",
        "nested",
        "for of",
        "for in",
    ];
    let checked = names.iter().map(|n| on(n)).collect::<Vec<_>>().join("|") + "|declared 5";
    let unchecked = names
        .iter()
        .map(|&n| match n {
            "var" | "var init" => off(n, "1"),
            "object rest" => off(n, "[object Object]"),
            "array rest" => off(n, ""),
            _ => off(n, "2"),
        })
        .collect::<Vec<_>>()
        .join("|")
        + "|declared 5";
    for (src, flag, expected) in [
        (plain, true, "ReferenceError number|ReferenceError number|ReferenceError number 2".to_string()),
        (plain, false, "no error|no error|no error 2".to_string()),
        (scripts, true, checked),
        (scripts, false, unchecked),
    ] {
        for no_jit in [false, true] {
            let path = std::env::temp_dir().join(format!("cloison-cli-strict-global-{}.js", std::process::id()));
            std::fs::write(&path, src).unwrap();
            let mut c = Command::new(env!("CARGO_BIN_EXE_cloison"));
            if flag {
                c.arg("--strict-global-check");
            }
            c.arg(&path);
            if no_jit {
                c.env("CLOISON_NO_JIT", "1");
            }
            let out = c.output().unwrap();
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                format!("{expected}\nundefined\n"),
                "flag {flag}, no JIT {no_jit}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
}

/// `--is-html-dda`: `$262.IsHTMLDDA` is an object with the [[IsHTMLDDA]]
/// internal slot (ECMA-262 B.3.6): `typeof` gives "undefined" (B.3.6.3),
/// ToBoolean false (B.3.6.1), `==` finds it equal to `null` and
/// `undefined` (B.3.6.2), a literal one or one in a variable; `===`, `??`,
/// `?.` and a default parameter take it as the object it is; called, it
/// gives `null`. Compiled or not, from a call site typed by its shape or
/// not. Without the flag `$262` has no `IsHTMLDDA`.
#[test]
fn an_is_html_dda_object_emulates_undefined() {
    let src = r#"
        var D = $262.IsHTMLDDA;
        function t(x) {
          var u, n = null;
          var r = [typeof x, !x, x ? 1 : 0, x == null, null == x, x == undefined, x != null,
                   x == u, n == x, x != n, x === undefined, x === null, x ?? "nullish",
                   x?.length, (function (a = 5) { return a; })(x) === x, typeof x == "undefined"];
          if (x) r.push("if"); else r.push("else");
          return r.join();
        }
        var a, b, c;
        for (var i = 0; i < 3000; i++) { a = t(D); b = t(Math.max); c = t(function () {}); }
        var o = { f: D };
        function mono(o) { var x = o.f; return [typeof x, !x, x == null].join(); }
        var m;
        for (var i = 0; i < 3000; i++) m = mono(o);
        print([a, b, c, m, D(), D(""), D === D, Object.is(D, undefined)].join("|"));
    "#;
    let fn_ = |f: &str| format!("function,false,1,false,false,false,true,false,false,true,false,false,{f},");
    let expected = format!(
        "undefined,true,0,true,true,true,false,true,true,false,false,false,function IsHTMLDDA() {{ [native code] }},0,true,true,else|\
         {}2,true,false,if|{}0,true,false,if|undefined,true,true|||true|false",
        fn_("function max() { [native code] }"),
        fn_("function () {}"),
    );
    for no_jit in [false, true] {
        let path = std::env::temp_dir().join(format!("cloison-cli-html-dda-{}.js", std::process::id()));
        std::fs::write(&path, src).unwrap();
        let mut c = Command::new(env!("CARGO_BIN_EXE_cloison"));
        c.arg("--is-html-dda").arg(&path);
        if no_jit {
            c.env("CLOISON_NO_JIT", "1");
        }
        let out = c.output().unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!("{expected}\nundefined\n"),
            "no JIT {no_jit}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let path = std::env::temp_dir().join(format!("cloison-cli-no-html-dda-{}.js", std::process::id()));
    std::fs::write(&path, r#"print("IsHTMLDDA" in $262);"#).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_cloison")).arg(&path).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "false\nundefined\n");
}

/// `--tail-calls`: a strict function's call in tail position (ECMA-262
/// 15.10.1 IsInTailPosition, 15.10.2 HasCallInTailPosition: a `return`'s
/// call, through `?:`, `&&`, `||`, `,`, a tagged template, an optional
/// chain, in a block, a loop, a `switch`, a label, a `catch` with no
/// `finally`, a `finally`) runs in its caller's frame (PrepareForTailCall),
/// compiled or not: recursion a million deep returns. A callee that makes
/// `arguments` or a rest parameter finds its arguments in the frame, and a
/// call of an `eval` that isn't the builtin is a tail call too; a call in a
/// `try` block, in a `catch` before a `finally` or in sloppy code isn't one,
/// and overflows interpreted (how deep a call that isn't one may go is the
/// implementation's: compiled, a function's call to itself in tail
/// position is a jump to its start, sloppy or not). A compiled callee's `arguments` holds every argument of a
/// reused frame across collections, even one for a parameter it never
/// names (CreateUnmappedArgumentsObject, 10.4.4.6: compiled code dropped
/// it as dead, and it read as a hole). A tail call of an `eval` under a
/// `with` gets that object as `this`, and a direct `eval` there still
/// sees the scope (the tail call's operands misplaced the direct eval's).
/// The same under stress collections, moving cells or with only precise
/// roots, less deep. Without the flag, a call in tail position is a call.
#[test]
fn calls_in_tail_position_reuse_the_frame() {
    let src = r#"
        function deep(f) { try { return f(N); } catch (e) { return e.name; } }
        var out = [];
        out.push(deep(function self(n) { "use strict"; return n === 0 ? "self" : self(n - 1); }));
        (function () {
          "use strict";
          function even(n) { return n === 0 || odd(n - 1); }
          function odd(n) { return n !== 0 && even(n - 1); }
          var o = { m(n) { if (n === 0) return "method"; { return this.m(n - 1); } } };
          function tag(s, n) { return n === 0 ? "tag" : tag`${n - 1}`; }
          function opt(n) { return n === 0 ? "chain" : o?.opt(n - 1); }
          o.opt = opt;
          function args(n, k) { return n === 0 ? arguments.length + k : args(n - 1, "args"); }
          function rest(n, ...r) { return n === 0 ? "rest" + r.length : rest(n - 1); }
          function loops(n) {
            for (;;) { switch (n) { case 0: return "loops"; default: l: while (true) { return loops(n - 1); } } }
          }
          function caught(n) { try { throw n; } catch (e) { return n === 0 ? "catch" : caught(n - 1); } }
          function fin(n) { try { } finally { return n === 0 ? "finally" : fin(n - 1); } }
          function viaEval(n) { return n === 0 ? "eval" : eval(n - 1); }
          function inTry(n) { try { return n === 0 ? "try" : inTry(n - 1); } finally { } }
          function beforeFinally(n) {
            try { throw n; } catch (e) { return n === 0 ? "catch2" : beforeFinally(n - 1); } finally { }
          }
          out.push(deep(even), deep(o.m.bind(o)), deep(function (n) { return tag(null, n); }), deep(opt));
          out.push(deep(args), deep(rest), deep(loops), deep(caught), deep(fin));
          var builtin = globalThis.eval;
          globalThis.eval = viaEval;
          out.push(deep(viaEval));
          globalThis.eval = builtin;
          out.push(deep(inTry), deep(beforeFinally));
          function sum(a, b) { var s = 0; for (var i = 0; i < arguments.length; i++) s += arguments[i]; return s; }
          function viaSum(x) { return sum(x); }
          var bad = 0;
          for (var i = 0; i < 3000; i++) {
            if (i % 100 === 0) $262.gc();
            if (viaSum(i) !== i) bad++;
          }
          out.push("hot" + bad);
        })();
        out.push(deep(function sloppy(n) { return n === 0 ? "sloppy" : sloppy(n - 1); }));
        with ({ r: 5 }) {
          out.push((function () { "use strict"; var x = 2; function g(y) { return eval("r + x + y"); } return "with" + g(1); })());
        }
        with ({ k: "W", eval(s) { return s + this.k; } }) {
          out.push((function () { "use strict"; function h() { return eval("own"); } return h(); })());
        }
        print(out.join(" "));
    "#;
    let on = "self true method tag chain 2args rest0 loops catch finally eval RangeError RangeError hot0 RangeError with8 ownW";
    // (Compiled, `sloppy`'s self call in tail position is a jump to its
    // start: no `RangeError`.)
    let on_jit = on.replace("hot0 RangeError", "hot0 sloppy");
    let shallow = "self true method tag chain 2args rest0 loops catch finally eval try catch2 hot0 sloppy with8 ownW";
    let moving = [("CLOISON_GC_STRESS", "1"), ("CLOISON_GC_FULL", "1"), ("CLOISON_GC_EVACUATE", "all")];
    let precise = [("CLOISON_GC_STRESS", "1"), ("CLOISON_GC_NO_NATIVE_ROOTS", "drop")];
    let path = std::env::temp_dir().join(format!("cloison-cli-tail-calls-{}.js", std::process::id()));
    for (flag, n, env, expected) in [
        (true, "1e6", &[][..], on),
        (false, "1e6", &[][..], ""),
        (true, "1000", &moving[..], shallow),
        (true, "1000", &precise[..], shallow),
    ] {
        for no_jit in [false, true] {
            std::fs::write(&path, format!("var N = {n};\n{src}")).unwrap();
            let mut c = Command::new(env!("CARGO_BIN_EXE_cloison"));
            if flag {
                c.arg("--tail-calls");
            }
            c.arg(&path);
            c.envs(env.iter().copied());
            if no_jit {
                c.env("CLOISON_NO_JIT", "1");
            }
            let out = c.output().unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            let what =
                format!("flag {flag}, {env:?}, no JIT {no_jit}: {stdout} {}", String::from_utf8_lossy(&out.stderr));
            if flag {
                let expected = if expected == on && !no_jit { &on_jit } else { expected };
                assert_eq!(stdout, format!("{expected}\nundefined\n"), "{what}");
            } else {
                // (The JIT compiles some self tail calls as jumps: `self`'s.)
                let jumps = !no_jit && stdout.starts_with("self RangeError ");
                assert!(stdout.starts_with("RangeError ") || jumps, "{what}");
            }
        }
    }
}

/// `--tail-calls`: a call in tail position of another realm's function
/// runs it in its realm, as an ordinary call does: its globals, its
/// intrinsics, a sloppy one's `this` are its realm's, warmed up or not,
/// either way across realms.
#[test]
fn tail_calls_run_another_realms_function_in_its_realm() {
    let src = r#"
        var marker = "local";
        var other = $262.createRealm();
        other.evalScript(`
          var marker = "foreign";
          function get() { return marker; }
          function self() { return this.marker; }
          var arrays = Array.prototype;
          function made() { "use strict"; return Object.getPrototypeOf([]) === arrays; }
          function invoke(f) { "use strict"; return f(); }
        `);
        var g = other.global;
        function local() { return marker; }
        function invoke(f) { "use strict"; return f(); }
        var seen = {};
        for (var i = 0; i < 3000; i++) {
          if (i % 500 === 0) $262.gc();
          seen[[invoke(g.get), invoke(g.self), invoke(g.made), g.invoke(local)].join()] = true;
        }
        print(Object.keys(seen).join(" "));
    "#;
    let path = std::env::temp_dir().join(format!("cloison-cli-tail-realms-{}.js", std::process::id()));
    std::fs::write(&path, src).unwrap();
    for no_jit in [false, true] {
        let mut c = Command::new(env!("CARGO_BIN_EXE_cloison"));
        c.arg("--tail-calls").arg(&path);
        if no_jit {
            c.env("CLOISON_NO_JIT", "1");
        }
        let out = c.output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let what = format!("no JIT {no_jit}: {stdout} {}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(stdout, "foreign,foreign,true,local\nundefined\n", "{what}");
    }
    let _ = std::fs::remove_file(&path);
}

/// A view's constructor reads its buffer's length seq-cst: once it has
/// seen another agent's grow of `sab2`, that agent's grow of `sab1` before
/// reaches `sab1`'s views too, an element past the old length included
/// (#219: the constructors read the block without a catch-up).
#[test]
fn a_view_constructor_seeing_a_grow_catches_up() {
    for read in ["new Int8Array(sab2).length", "new DataView(sab2).byteLength", "new Int8Array(sab2, 0).length"] {
        let src = format!(
            "$262.agent.start(`
               var first, calls = 0;
               $262.agent.receiveBroadcast(function (sab) {{
                 if (++calls === 1) {{ first = sab; return; }}
                 $262.agent.sleep(50);
                 first.grow(64); sab.grow(64); $262.agent.leaving();
               }});`);
             var sab1 = new SharedArrayBuffer(16, {{ maxByteLength: 64 }});
             var sab2 = new SharedArrayBuffer(16, {{ maxByteLength: 64 }});
             var ta1 = new Int32Array(sab1);
             $262.agent.broadcast(sab1, 1);
             $262.agent.broadcast(sab2, 2);
             var t0 = $262.agent.monotonicNow(), seen = 0;
             while ((seen = {read}) !== 64 && $262.agent.monotonicNow() - t0 < 5000) ;
             var e = ta1[15];
             print(seen, e === 0 ? 'OK' : 'STALE', ta1.length);"
        );
        prints_in_both_modes("ctor-catch-up", &src, &[], "64 OK 16");
    }
}

/// An agent sent one buffer twice has two buffer objects on its block: a
/// view made on one after another agent's grow, the other's views see the
/// grow too (#219).
#[test]
fn a_view_constructor_catches_up_a_blocks_aliases() {
    let src = r#"
        $262.agent.start(`
          var s = [];
          $262.agent.receiveBroadcast(function (sab) {
            s.push(sab);
            if (s.length < 2) return;
            var tb = new Int8Array(s[1]);
            $262.agent.report("ready");
            var t0 = $262.agent.monotonicNow(), n = 0;
            while ((n = new Int8Array(s[0]).length) !== 64 && $262.agent.monotonicNow() - t0 < 5000) ;
            var e = tb[63];
            $262.agent.report(n + " " + (e === 0 ? "OK" : "INCOHERENT") + " " + tb.length);
            $262.agent.leaving();
          });`);
        var sab = new SharedArrayBuffer(16, { maxByteLength: 64 });
        $262.agent.broadcast(sab); $262.agent.broadcast(sab);
        function report() {
            var r, t0 = Date.now();
            while ((r = $262.agent.getReport()) === null) if (Date.now() - t0 > 10000) throw new Error("no report");
            return r;
        }
        report();
        sab.grow(64);
        print(report());
    "#;
    prints_in_both_modes("ctor-aliases", src, &[], "64 OK 64");
}

/// A loop polling a growable shared buffer's view's length (or another
/// read the spec makes seq-cst: the getters, 23.2.3 and 25.3.4, the array
/// iterator's, ValidateTypedArray's, OwnPropertyKeys') sees another
/// agent's grow (#156: the cached length, never read again), at the top
/// level and in a function compiled on a plain typed array first. (The
/// grow waits for `broadcast`, which catches up, to have returned.)
/// Fixed-length views keep their lengths.
#[test]
fn polling_a_shared_views_length_sees_a_grow() {
    let reads = [
        "ia.length === 4",
        "len(ia) === 4",
        "ia.byteLength === 16",
        "dv.byteLength === 16",
        "[...ia].length === 4",
        "ia.slice().length === 4",
        "Object.keys(ia).length === 4",
        "u8.toHex().length === 32",
        "u8.toBase64().length === 24",
        "u8.setFromHex('00'.repeat(64)).written === 16",
        "u8.setFromBase64('A'.repeat(88)).written === 15",
    ];
    for read in reads {
        let src = format!(
            "function len(ta) {{ return ta.length; }}
             var plain = new Int32Array(4);
             for (var i = 0; i < 20000; i++) len(plain);
             $262.agent.start(`$262.agent.receiveBroadcast(function (sab) {{ $262.agent.sleep(20); sab.grow(64); $262.agent.leaving(); }});`);
             var sab = new SharedArrayBuffer(16, {{ maxByteLength: 64 }});
             var ia = new Int32Array(sab), dv = new DataView(sab), u8 = new Uint8Array(sab);
             var fixed = new Int32Array(sab, 4, 2), fixed_dv = new DataView(sab, 0, 8);
             $262.agent.broadcast(sab);
             var t0 = Date.now();
             while ({read} && Date.now() - t0 < 5000) ;
             print(ia.length, dv.byteLength, u8.length, fixed.length, fixed.byteOffset, fixed_dv.byteLength);"
        );
        prints_in_both_modes("poll-length", &src, &[], "16 64 64 2 4 8");
    }
}

/// #155's and #219's sequences under stress, three agents: one grows each
/// buffer in turn; a second sees each grow through its view's `length`,
/// checks that it and the grows before reached its views (an element past
/// the old length, bounded by the cached length), and stores `i + 1` to a
/// flag; the main agent, once it loads that, checks its view. The grows
/// sleep in their windows (`CLOISON_TEST_GROW_DELAY`).
#[test]
fn three_agents_see_grows_coherently() {
    let src = r#"
        var N = 30;
        $262.agent.start(`var bufs = []; $262.agent.receiveBroadcast(function (sab) {
            bufs.push(sab);
            if (bufs.length <= ${N}) return;
            for (var i = 0; i < ${N}; i++) bufs[i].grow(64);
            $262.agent.leaving();
        });`);
        $262.agent.start(`var views = []; $262.agent.receiveBroadcast(function (sab) {
            views.push(new Int32Array(sab));
            if (views.length <= ${N}) return;
            var flag = views[${N}], bad = 0, t0 = Date.now();
            for (var i = 0; i < ${N}; i++) {
                while (views[i].length === 4 && Date.now() - t0 < 5000);
                for (var j = 0; j <= i; j++) if (views[j][15] === undefined) bad++;
                Atomics.store(flag, 0, i + 1);
            }
            Atomics.store(flag, 1, bad + 1);
            $262.agent.leaving();
        });`);
        var views = [];
        for (var i = 0; i < N; i++) {
            var sab = new SharedArrayBuffer(16, { maxByteLength: 64 });
            views.push(new Int32Array(sab));
            $262.agent.broadcast(sab);
        }
        var flag = new Int32Array(new SharedArrayBuffer(8));
        $262.agent.broadcast(flag.buffer);
        // (Bounded: an agent that died fails the test, not hangs it.)
        var t0 = Date.now();
        function wait(until) {
            while (!until()) if (Date.now() - t0 > 10000) throw new Error("timed out at flag " + Atomics.load(flag, 0));
        }
        var stale = 0;
        for (var i = 0; i < N; i++) {
            wait(function () { return Atomics.load(flag, 0) > i; });
            if (views[i][15] === undefined) stale++;
        }
        wait(function () { return Atomics.load(flag, 1) !== 0; });
        print("stale " + stale + ", poller " + (Atomics.load(flag, 1) - 1));
    "#;
    for delay in ["2000", "0"] {
        prints_in_both_modes("grow-three", src, &[("CLOISON_TEST_GROW_DELAY", delay)], "stale 0, poller 0");
    }
}

/// Collecting at every safepoint (`CLOISON_GC_STRESS`) promotes what is
/// live at each, and a loop of async iteration left the old space to grow
/// with that garbage until `FULL_MIN`, every minor collection scanning
/// its cards: time grew with the square of the loop's length (#127; 3
/// MiB of blocks at 2,500 rounds). Full collections now keep it small.
#[test]
fn stress_collections_keep_an_async_loop_small() {
    let src = "var n = 0;
        async function* ag() { yield 1; }
        async function main() { for (var k = 0; k < 2500; k++) { for await (var z of ag()) n++; } print(n); }
        main();";
    for no_jit in [false, true] {
        let mut c = cloison("stress-async", src);
        c.env("CLOISON_GC_STRESS", "1").env("CLOISON_GC_STATS", "1");
        if no_jit {
            c.env("CLOISON_NO_JIT", "1");
        }
        let out = c.output().unwrap();
        assert!(out.status.success(), "{}", out.status);
        assert!(String::from_utf8_lossy(&out.stdout).starts_with("2500\n"));
        let most = String::from_utf8_lossy(&out.stderr)
            .lines()
            .filter_map(|l| l.split_once(" MiB of blocks")?.0.rsplit(' ').next()?.parse::<usize>().ok())
            .max();
        assert!(most.is_some_and(|m| m <= 1), "{most:?} MiB of blocks, no JIT {no_jit}");
    }
}

/// The output of `cloison` running `src` (JIT off if `no_jit`), killed if
/// it hasn't ended within 10 seconds (then `None`).
fn output_within(test: &str, src: &str, no_jit: bool) -> Option<std::process::Output> {
    let mut c = cloison(test, src);
    if no_jit {
        c.env("CLOISON_NO_JIT", "1");
    }
    let mut child = c.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while child.try_wait().unwrap().is_none() {
        if std::time::Instant::now() > deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    Some(child.wait_with_output().unwrap())
}

/// An async waiter no agent can notify doesn't keep the process alive
/// (#152, as SpiderMonkey's and V8's shells): one on a buffer no other
/// agent has, or one an agent had and left, the event loop stops waiting
/// for; one an agent notifies, it waits for, and one with a time too.
#[test]
fn a_waiter_no_one_can_notify_ends_the_event_loop() {
    let cases = [
        ("Atomics.waitAsync(new Int32Array(new SharedArrayBuffer(64)), 0, 0); print(1)", "1"),
        (
            "var ia = new Int32Array(new SharedArrayBuffer(64));
             $262.agent.start('$262.agent.receiveBroadcast(function (sab) { $262.agent.sleep(200); $262.agent.leaving(); });');
             $262.agent.broadcast(ia.buffer);
             Atomics.waitAsync(ia, 0, 0).value.then(function (v) { print('left', v); });
             print('end')",
            "end",
        ),
        (
            "var ia = new Int32Array(new SharedArrayBuffer(64));
             $262.agent.start('$262.agent.receiveBroadcast(function (sab) { $262.agent.sleep(200); Atomics.notify(new Int32Array(sab), 0); $262.agent.leaving(); });');
             $262.agent.broadcast(ia.buffer);
             Atomics.waitAsync(ia, 0, 0).value.then(function (v) { print('notified', v); });
             Atomics.waitAsync(ia, 4, 0, 100).value.then(function (v) { print('timed', v); });
             Atomics.waitAsync(new Int32Array(new SharedArrayBuffer(8)), 0, 0).value.then(function (v) { print('alone', v); });
             void 0",
            "timed timed-out\nnotified ok",
        ),
    ];
    for (i, (src, expected)) in cases.into_iter().enumerate() {
        for no_jit in [false, true] {
            let out = output_within(&format!("wait-async-{i}"), src, no_jit).expect("didn't end");
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            let want = format!("{expected}\nundefined\n");
            assert_eq!(String::from_utf8_lossy(&out.stdout), want, "case {i}, no JIT {no_jit}");
        }
    }
}

/// An `Intl` locale list given as a primitive (CanonicalizeLocaleList's
/// ToObject, a new wrapper) is read through getters whose values'
/// `toString` collects, the wrapper held only by the native meanwhile:
/// rooted, it's still there at the next element's read (it crashed under
/// `CLOISON_GC_NO_NATIVE_ROOTS=drop` and a collection at each safepoint).
#[cfg(feature = "intl")]
#[test]
fn an_intl_locale_list_wrapper_lives_across_its_getters() {
    let src = r#"
function churn() { var junk = []; for (var j = 0; j < 20000; j++) junk.push({ j: j, s: "s" + j }); return junk.length; }
Object.defineProperty(Number.prototype, "length", { get() { return 2; } });
Object.defineProperty(Number.prototype, "0", { get() { return { toString() { churn(); return "en-US"; } }; } });
Object.defineProperty(Number.prototype, "1", { get() { if (!(this instanceof Number)) throw new Error("receiver"); return "en-GB"; } });
var out = [];
for (var i = 0; i < 5; i++) out.push(Intl.Collator.supportedLocalesOf(5 + i).join("+"));
print(out.join(" "));
"#;
    let out = cloison("intl-locales", src)
        .env("CLOISON_GC_NO_NATIVE_ROOTS", "drop")
        .env("CLOISON_GC_STRESS", "1")
        .env("CLOISON_GC_STW", "1")
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?} {}", out.status, String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).lines().next(),
        Some("en-US+en-GB en-US+en-GB en-US+en-GB en-US+en-GB en-US+en-GB")
    );
}

/// A script's value is held while the jobs it queued run, and those may
/// collect and move it: the run returns it from its handle, not the copy
/// in its own frame, which is above the native stack's base and so pins
/// nothing. (It gave whatever the collection had moved into the old
/// copy's place: here an object.) Every collection full and moving cells
/// (`CLOISON_GC_EVACUATE=all`), one every 64 bytes: a process of its own,
/// as the frame's layout is the CLI's.
#[test]
fn a_scripts_value_moved_by_its_jobs_collections_is_returned() {
    let src = "Promise.resolve().then(() => {\n\
               \x20 var junk = [];\n\
               \x20 for (var i = 0; i < 3000; i++) junk.push({ i });\n\
               });\n\
               \"ran\";";
    let out = cloison("value-moved", src)
        .env("CLOISON_GC_FULL", "1")
        .env("CLOISON_GC_EVACUATE", "all")
        .env("CLOISON_GC_VERIFY", "64")
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "ran\n", "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(out.status.code(), Some(0));
}

/// An inlined function's upvalue cell, which a lowering takes the address
/// of (`Prop::Upvalue`), doesn't move while a version compiled later from
/// that lowering may embed it: `f`'s loop entry is compiled first (its
/// version doesn't reach the call of `g`, so nothing pins the cell), the
/// cell moves, then `f` is compiled at its call entry from the same
/// lowering. It read the cell's old copy, poisoned: `undefined`, then a
/// crash. Every collection moving cells (`CLOISON_GC_EVACUATE=all`), one
/// every KiB allocated: a process of its own.
#[test]
fn an_inlined_functions_upvalue_cell_stays_where_compiled_code_reads_it() {
    let src = "function mk() { var up = 7; return function g() { return up; }; }\n\
               var g = mk();\n\
               function f(n) {\n\
               \x20 var s = 0;\n\
               \x20 if (n < 0) s = g();\n\
               \x20 for (var i = 0; i < n; i++) s++;\n\
               \x20 return s;\n\
               }\n\
               f(-1);\n\
               f(100000);\n\
               $262.gc(); $262.gc();\n\
               new Array(5000).fill(-1).map(f)[4999];";
    let out =
        cloison("upvalue-moved", src).env("CLOISON_GC_EVACUATE", "all").env("CLOISON_GC_VERIFY", "1").output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "7\n", "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(out.status.code(), Some(0));
}

/// A self tail call compiles as a guard that the callee is the closure
/// its cache saw, then a jump to the function's start. Lowered at a
/// loop's entry, whose version has no tail call (it is before the loop),
/// that closure was kept by nothing: it died, and the start's version,
/// compiled later from that lowering, jumped to `g`'s start for a function
/// of other code made at its address (10 for one of the arrows,
/// `g`'s result for `n` 0). The arrows `mk(1)` makes fill the holes the
/// dead closures left, four of the same size each, from their start, so
/// one lands where `g1` was. Out of compilations (`CLOISON_JIT_COMPILES`),
/// the version stays after a call whose callee fails the guard, so each
/// arrow is tried. A process of its own, as the layout is the CLI's.
#[test]
fn a_self_tail_call_to_a_dead_closure_calls_its_successor() {
    let src = "function mk(k) {\n\
               \x20 if (k) return (n, h, m) => -1;\n\
               \x20 return (n, h, m) => {\n\
               \x20   if (n > 0) return h(n - 1, h, m);\n\
               \x20   let s = 0;\n\
               \x20   for (let i = 0; i < m; i++) s += i;\n\
               \x20   return s;\n\
               \x20 };\n\
               }\n\
               const live = new Array(2000).fill(0);\n\
               function fill(from, to) {\n\
               \x20 for (let i = from; i < to; i++) {\n\
               \x20   live[i] = mk(1);\n\
               \x20   mk(1); mk(1); mk(1); mk(1);\n\
               \x20 }\n\
               }\n\
               function setup() {\n\
               \x20 fill(0, 1000);\n\
               \x20 live[1000] = mk(1);\n\
               \x20 mk(1); mk(1); mk(1);\n\
               \x20 const g1 = mk(0);\n\
               \x20 fill(1001, 2000);\n\
               \x20 for (let i = 0; i < 3; i++) g1(1, g1, 0);\n\
               \x20 g1(0, g1, 60000);\n\
               }\n\
               function scrub(n) {\n\
               \x20 let a = n, b = n + 1, c = n + 2, d = n + 3, e = n + 4, f = n + 5;\n\
               \x20 if (n > 0) return scrub(n - 1) + a + b + c + d + e + f;\n\
               \x20 return 0;\n\
               }\n\
               const g2 = mk(0);\n\
               setup();\n\
               scrub(30);\n\
               $262.gc();\n\
               $262.gc();\n\
               const others = new Array(20000).fill(0);\n\
               for (let i = 0; i < others.length; i++) others[i] = mk(1);\n\
               for (let i = 0; i < 3000; i++) g2(0, null, 1);\n\
               let bad = 0;\n\
               for (const o of others) {\n\
               \x20 for (let i = 0; i < 8; i++) g2(0, null, 1);\n\
               \x20 if (g2(1, o, 5) !== -1) bad++;\n\
               }\n\
               print('bad ' + bad);";
    prints_in_both_modes("tail-guard", src, &[("CLOISON_JIT_COMPILES", "2")], "bad 0");
}

/// An `await using` block's resources, taken out of its state for the
/// async disposal, are rooted while the helper that disposes of them is
/// made and called: the list was only the native's then, and a full
/// collection meanwhile freed it (`dispose::dispose_resources_async`; a
/// crash). Every collection full, one every KiB allocated: a process of
/// its own, as the `Vm` API collects no more often than every 64 bytes,
/// never at the point it takes.
#[test]
fn resources_disposed_asynchronously_survive_full_collections() {
    let src = "var log = [];\n\
               (async function () {\n\
               \x20 for (var i = 0; i < 3; i++) {\n\
               \x20   await using a = { async [Symbol.asyncDispose]() { log.push('a' + i); } };\n\
               \x20   await using b = { [Symbol.asyncDispose]() { log.push('b' + i); } };\n\
               \x20 }\n\
               })().then(() => print(log.join()));\n\
               0";
    let out = cloison("dispose-async", src).env("CLOISON_GC_FULL", "1").env("CLOISON_GC_VERIFY", "1").output().unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "b0,a0,b1,a1,b2,a2\n0\n",
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(0));
}

/// An async generator settles a long queue of requests in order, in time
/// linear in its length: each request settled copied the rest of
/// the queue, so 20,000 took 210G instructions (0.24G now). One queued
/// while a request settles goes last, and prints once it has settled, so
/// what it returns is asserted too; the values are SpiderMonkey's and
/// JavaScriptCore's.
#[test]
fn an_async_generator_settles_a_long_queue_in_linear_time() {
    let src = "async function* g() { var x = yield 1; yield x; yield 3; }\n\
               var it = g(), log = [], extra = false;\n\
               function report() {\n\
               \x20 print(log.slice(0, 4).join() + ' ' + log.slice(-3).join() + ' ' + log.length + ' '\n\
               \x20   + log.filter(function (v) { return v === 'd'; }).length);\n\
               }\n\
               for (var i = 0; i < 20000; i++)\n\
               \x20 it.next(i).then(function (r) {\n\
               \x20   log.push(r.done ? 'd' : r.value);\n\
               \x20   if (!extra) { extra = true; it.next().then(function (r) { log.push('x' + r.done); report(); }); }\n\
               \x20 });\n\
               it.return(7).then(function (r) { log.push('r' + r.value); });\n\
               it.throw(8).then(null, function (e) { log.push('t' + e); });\n\
               it.next().then(function () {});\n\
               0";
    let start = std::time::Instant::now();
    let out = cloison("async-queue", src).output().unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "1,1,3,d r7,t8,xtrue 20003 19997\n0\n",
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // (0.04 s in a release build on a 96-core host; 11 s before: a bound
    // of 2 s leaves fifty times the measured time and still fails the
    // copying this replaced.)
    if !cfg!(debug_assertions) {
        assert!(start.elapsed() < std::time::Duration::from_secs(2), "{:?}", start.elapsed());
    }
}

/// Reaching the heap's limit ends the shell with a message and exit code
/// 5 (SpiderMonkey's shell's), what it printed before written out: not a
/// panic's SIGABRT and core. And a heap whose live cells take most
/// of the limit, its garbage the rest, collects fully before reaching it:
/// with 38 MiB live, the next full collection was due at 64 MiB of
/// blocks, and a 48 MiB limit ended the run first.
#[test]
fn the_heap_limit_ends_the_shell_cleanly() {
    let src = "print('before'); var a = []; for (;;) a.push({});";
    let out = cloison("heap-limit", src).env("CLOISON_HEAP_LIMIT", "32").output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(5), "{err}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "before\n");
    assert!(err.starts_with("cloison: fatal: out of memory: the heap is limited to 32 MiB"), "{err}");

    let src = "var live = [];\n\
               for (var i = 0; i < 300000; i++) live.push({a: i, b: i + 1, c: [i]});\n\
               var ring = new Array(20000);\n\
               for (var k = 0; k < 3000000; k++) ring[k % 20000] = {x: k, y: [k, k]};\n\
               live.length";
    let out = cloison("heap-limit-garbage", src).env("CLOISON_HEAP_LIMIT", "48").output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "300000\n", "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(out.status.code(), Some(0));
}

/// `CLOISON_GC_NURSERY` past what a heap holds, or not a number, is
/// refused as an unknown GC setting is (as it was: its MiB saturated to a
/// nursery no heap reaches, and a word fixed the default size); a size
/// it takes runs.
#[test]
fn huge_nursery_settings_are_refused() {
    for v in ["99999999999999999999", "17592186044416", "100000", "big"] {
        let out = cloison("nursery-huge", "print(1)").env("CLOISON_GC_NURSERY", v).output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{v}: ran");
        assert!(err.contains("CLOISON_GC_NURSERY") && err.contains("unknown value"), "{v}: {err}");
    }
    let out = cloison("nursery-ok", "print(1)").env("CLOISON_GC_NURSERY", "16").output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).lines().next(), Some("1"));
    assert!(out.status.success());
}

/// Each change to a prototype first asks whether compiled code relied on
/// one of its slots (`Vm::prototype_relied`), which looked up each of
/// them once compiled code relied on any prototype's slot: a prototype
/// built property by property took quadratic time (150,000 properties,
/// 25 s). The relied slots are looked through instead when fewer: well
/// within the 10 s `output_within` allows.
#[test]
fn a_prototype_built_property_by_property_takes_linear_time() {
    let src = "function A() {}\n\
               A.prototype.k = 3;\n\
               var a = new A();\n\
               function rd() { var s = 0; for (var i = 0; i < 5000; i++) s += a.k; return s; }\n\
               rd();\n\
               rd();\n\
               var P = {};\n\
               var kid = Object.create(P);\n\
               for (var i = 0; i < 150000; i++) P['p' + i] = i;\n\
               print(Object.keys(P).length, kid.p5);";
    let out = output_within("proto-built", src, false).expect("past 10 s");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "150000 5\nundefined\n");
}

/// An async function's variables no nested function names live in
/// registers, kept across each `await` (its jobs run after the script's
/// value: their output is what shows them). Those a closure names stay
/// shared with it, each loop iteration's binding its own; one awaiting
/// in a hot loop runs it as before, compiled or not; a rejection still
/// rejects its promise, after its `finally`.
#[test]
fn async_function_variables_live_across_awaits() {
    let src = r#"
        async function awaiting(n) {
          let s = 0, late = 0;
          const later = () => late, fs = [];
          for (let i = 0; i < n; i++) {
            s += await i;
            late = s;
            fs.push(() => i);
          }
          return s + "/" + later() + "/" + fs.map((f) => f()).join("");
        }
        async function failing(log) {
          let step = "start";
          try {
            step = "awaited";
            await null;
            throw new RangeError(step);
          } finally {
            log.push(step);
          }
        }
        async function hot(a) {
          let x = 0;
          for (let i = 0; i < 20000; i++) x = (x + a[i & 7]) | 0;
          await x;
          for (let i = 0; i < 20000; i++) x = (x ^ i) | 0;
          return x;
        }
        (async () => {
          const out = [];
          for (let r = 0; r < 300; r++) out[0] = await awaiting(5);
          const log = [];
          await failing(log).catch((e) => out.push(e.name + ":" + e.message + ":" + log));
          for (let r = 0; r < 50; r++) out[2] = await hot([1, 2, 3, 4, 5, 6, 7, 8]);
          print(out.join(" "));
        })();
        undefined;
    "#;
    prints_in_both_modes("async-registers", src, &[], "10/10/01234 RangeError:awaited:awaited 90000");
}

/// A native compiled inline (`Math.abs`) or called directly (`Math.floor`)
/// leaves on a cell argument, whose conversion may run code. With its
/// callee proven (no guard before it), such exits were counted to the
/// argument's load before the call, as a check: the site was never given
/// up, and left again at each lowering, then at each entry once the
/// function was out of compilations (every call here). Counted to the
/// native, a few exits give it up.
#[test]
fn an_inlined_native_leaving_on_a_cell_is_given_up() {
    for native in ["floor", "abs"] {
        let src = format!(
            "var src = [];\n\
             for (var i = 0; i < 1000; i++) src.push(i % 100 == 0 ? '3.5' : i * 0.5);\n\
             function f(src) {{\n\
             \x20 var s = 0;\n\
             \x20 for (var i = 0; i < src.length; i++) {{\n\
             \x20   var y = Math.{native}(src[i]);\n\
             \x20   s += y * 3 + (y & 7) - (i % 5) + (s > 1e9 ? 1 : 0);\n\
             \x20 }}\n\
             \x20 return s;\n\
             }}\n\
             var t = 0;\n\
             for (var r = 0; r < 2000; r++) t += f(src);\n\
             print(t);"
        );
        let out = cloison(&format!("native-cell-{native}"), &src).env("CLOISON_EXITS", "1").output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        let calls: u64 = err
            .lines()
            .filter(|l| l.contains(" Call ["))
            .map(|l| l.split_whitespace().next().unwrap().parse::<u64>().unwrap())
            .sum();
        assert!(calls < 50, "Math.{native}: {calls} exits at the call\n{err}");
        assert_eq!(out.status.code(), Some(0), "{err}");
    }
}

/// A constructor storing the object itself into a field it adds
/// (GopherJS's `this.$val = this`, in each of its structs): the field's
/// type is the object's shape from before the store, which the compiled
/// transition's check, made before the shape changes, sees. With the
/// shape after, the check failed at every store and compiled code left
/// there (2.0 M exits in the SiYuan app; here one per ~1,000 objects).
#[test]
fn storing_an_object_into_its_own_new_field_stays_compiled() {
    let src = "function Self(a) { this.a = a; this.$val = this; }\n\
               var t = 0;\n\
               for (var i = 0; i < 300000; i++) { var y = new Self(i); t += y.$val.a; }\n\
               t;";
    let out = cloison("self-field", src).env("CLOISON_EXITS", "1").output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    let stores: u64 = err
        .lines()
        .filter(|l| l.contains(" SetNamed ["))
        .map(|l| l.split_whitespace().next().unwrap().parse::<u64>().unwrap())
        .sum();
    assert!(stores < 20, "{stores} exits at the stores\n{err}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "44999850000\n");
    assert_eq!(out.status.code(), Some(0), "{err}");
}

/// A huge straight-line function compiles in time linear in its length:
/// two passes of tier 1's walked, per instruction, back over all
/// the instructions before it (for a `Star` a compare could fuse with),
/// and scanned every instruction's types once for each register given a
/// machine register, so that 40,000 statements took 198G instructions and
/// 60,000 took 62 s. Here 60,000, compiled at once at either tier, give
/// what the interpreter does.
#[test]
fn a_huge_straight_line_function_compiles_in_linear_time() {
    let mut src = String::from("function f(a) {\n  var x = 0, y = 1;\n");
    for i in 0..60_000 {
        src += &format!("  x = (x + a * {}) | 0; y = y ^ x;\n", i % 13);
    }
    src += "  return x + y;\n}\nvar s = 0;\nfor (var i = 0; i < 3; i++) s += f(i);\ns";
    // The interpreter needs only `CLOISON_NO_JIT`, which wins over a tier
    // (see `Vm::new`). A tier needs that variable gone: this test inherits
    // the environment it is run in, and the stress recipes set it, which
    // would leave these runs interpreting too. `CLOISON_JIT_LOG` is then
    // what says the function was compiled at all (see `JitCode::log`).
    let run = |tier: Option<&str>| {
        let mut c = cloison("straight-line", &src);
        match tier {
            None => _ = c.env("CLOISON_NO_JIT", "1"),
            Some(t) => _ = c.env("CLOISON_TIER", t).env("CLOISON_JIT_LOG", "1").env_remove("CLOISON_NO_JIT"),
        }
        let start = std::time::Instant::now();
        let out = c.output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(out.status.code(), Some(0), "{err}");
        (String::from_utf8_lossy(&out.stdout).into_owned(), err, start.elapsed())
    };
    let (want, _, _) = run(None);
    for tier in ["1", "2"] {
        let (got, err, took) = run(Some(tier));
        assert_eq!(got, want, "tier {tier}");
        // Compiled, not interpreted: the result doesn't tell, and neither
        // does the time, since refusing a function this long and
        // interpreting it is the quickest way of all to pass (0.2 s).
        assert!(err.lines().any(|l| l.starts_with("jit f:")), "tier {tier}: f not compiled");
        // Compiling it takes 1.2 s in a release build where the quadratic
        // passes took 62 s: ten seconds leaves it eight times what it costs
        // and still fails anything near what it cost.
        if !cfg!(debug_assertions) {
            assert!(took < std::time::Duration::from_secs(10), "tier {tier}: {took:?}");
        }
    }
}
