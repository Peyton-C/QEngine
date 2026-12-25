//! The health probe of MPC, Force and MPC Sample: the preloaded library in a
//! stand-in with JUCE's message loop, and the collector's rules for it.

mod common;

use common::repo;
use serde_json::Value;
use std::path::Path;
use std::process::{Command, Stdio};

fn cc(args: &[&str], out: &Path, src: &Path) -> bool {
    let done = Command::new("cc")
        .args(["-O2", "-Wall", "-o"])
        .arg(out)
        .arg(src)
        .args(args)
        .output();
    match done {
        Ok(o) => {
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
            true
        }
        Err(_) => {
            eprintln!("skipped: no C compiler");
            false
        }
    }
}

fn collector(dir: &Path) -> Option<std::path::PathBuf> {
    let out = dir.join("healthcollector");
    cc(&[], &out, &repo().join("shims/healthcollector/healthcollector.c")).then_some(out)
}

fn replay(bin: &Path, args: &[&str], lines: &[String]) -> String {
    use std::io::Write;
    let mut c = Command::new(bin)
        .arg("replay")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    c.stdin.take().unwrap().write_all(lines.join("\n").as_bytes()).unwrap();
    let out = c.wait_with_output().unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap()
}

/// A datagram as --app's replay reads it, from a live process of the unit.
fn line(ms: u64, cred: &str, exe: &str, unit: u8, start: u64, held_lives: u8, payload: &str) -> String {
    format!("{ms}\t{cred}\t{exe}\t{unit}\t{start}\t{held_lives}\t{payload}")
}

fn qea(seq: u64, pid: u32, start: u64, gen_: &str, sent: u64) -> String {
    format!("QEA 1 pid={pid} start={start} gen={gen_} build=b1 seq={seq} sent={sent} slices=0")
}

#[test]
fn each_family_by_its_whole_executable() {
    let t = tempfile::tempdir().unwrap();
    let Some(bin) = collector(t.path()) else { return };
    let run = |exe: &str, from: &str| -> Value {
        let l = line(1000, "100", from, 1, 500, 0, &qea(3, 100, 500, "aa", 990));
        serde_json::from_str(&replay(&bin, &["--app", "--unit", "x.service", "--exe", exe], &[l])).unwrap()
    };
    for exe in ["/usr/bin/MPC", "/usr/bin/MPC Sample"] {
        let v = run(exe, exe);
        assert_eq!(v["generation"]["last_seq"], 3, "{exe}");
        assert_eq!(v["generation"]["last_sent_mono_ns"], 990_000_000u64);
        assert_eq!(v["generation"]["last_rx_mono_ns"], 1_000_000_000u64);
        assert_eq!(v["generation"]["build"], "b1");
        assert_eq!(v["collector"]["unit"], "x.service");
        assert!(v["generation"].get("init").is_none());
    }
    // One is the start of the other's path, and neither stands for the other.
    for (exe, from) in [
        ("/usr/bin/MPC", "/usr/bin/MPC Sample"),
        ("/usr/bin/MPC Sample", "/usr/bin/MPC"),
        ("/usr/bin/MPC", "/usr/bin/MPC (deleted)"),
        ("/usr/bin/MPC", "/usr/Engine/Engine"),
    ] {
        let v = run(exe, from);
        assert_eq!(v["generation"], Value::Null, "{from} for {exe}");
        assert_eq!(v["rejected"]["not_application"], 1);
    }
}

#[test]
fn the_collectors_rules_for_the_application() {
    let t = tempfile::tempdir().unwrap();
    let Some(bin) = collector(t.path()) else { return };
    let m = "/usr/bin/MPC";
    let run = |lines: &[String]| -> Value {
        serde_json::from_str(&replay(&bin, &["--app", "--unit", "acvs.service", "--exe", m], lines)).unwrap()
    };
    let ok = |ms, seq| line(ms, "100", m, 1, 500, 1, &qea(seq, 100, 500, "aa", ms - 10));
    let v = run(&[
        ok(1000, 3),
        ok(1500, 4),
        // A repeat, a step back, and a gap of two.
        ok(1600, 4),
        ok(1700, 2),
        ok(2600, 7),
        // The kernel's sender, not the payload's.
        line(2700, "-", m, 1, 500, 1, &qea(8, 100, 500, "aa", 2690)),
        line(2700, "101", "/bin/sh", 1, 500, 1, &qea(8, 101, 500, "aa", 2690)),
        line(2700, "100", m, 0, 500, 1, &qea(8, 100, 500, "aa", 2690)),
        line(2700, "100", m, 1, 500, 1, &qea(8, 999, 500, "aa", 2690)),
        line(2700, "100", m, 1, 500, 1, &qea(8, 100, 501, "aa", 2690)),
        // Malformed: Engine's message, another version, a key missing, a time that
        // has not come yet, and a build ID that would not do in the state's JSON.
        line(
            2700,
            "100",
            m,
            1,
            500,
            1,
            "QEH 1 seq=8 pid=100 start=500 gen=aa root=1 window=1 visible=1 planck=1 decks=4",
        ),
        line(2700, "100", m, 1, 500, 1, "QEA 2 seq=8"),
        line(
            2700,
            "100",
            m,
            1,
            500,
            1,
            "QEA 1 pid=100 start=500 gen=aa build=b1 seq=8 sent=2690",
        ),
        line(2700, "100", m, 1, 500, 1, &qea(8, 100, 500, "aa", 2701)),
        line(
            2700,
            "100",
            m,
            1,
            500,
            1,
            &qea(8, 100, 500, "aa", 2690).replace("b1", "b\"1"),
        ),
        // A key a later library adds is skipped.
        line(
            2800,
            "100",
            m,
            1,
            500,
            1,
            &format!("{} mode=x", qea(8, 100, 500, "aa", 2790)),
        ),
    ]);
    let g = &v["generation"];
    assert_eq!((g["first_seq"].as_u64(), g["last_seq"].as_u64()), (Some(3), Some(8)));
    assert_eq!((g["gaps"].as_u64(), g["missed"].as_u64()), (Some(1), Some(2)));
    let r = &v["rejected"];
    for (k, n) in [
        ("out_of_order", 2),
        ("no_credentials", 1),
        ("not_application", 1),
        ("outside_unit", 1),
        ("identity_mismatch", 2),
        ("malformed", 5),
        ("other_process", 0),
    ] {
        assert_eq!(r[k], n, "{k}: {r}");
    }

    // A second MPC beside a live first is counted and never takes its place, by
    // starting later or by anything else.
    let second = |ms, held| line(ms, "200", m, 1, 900, held, &qea(1, 200, 900, "bb", ms - 10));
    let v = run(&[ok(1000, 3), second(1100, 1), second(1200, 1), ok(1500, 4)]);
    assert_eq!(v["rejected"]["other_process"], 2);
    assert_eq!(
        (&v["generation"]["pid"], &v["generation"]["last_seq"]),
        (&100.into(), &4.into())
    );
    assert_eq!(v["generations"], 1);
    // Once the first has gone it is a restart: a new generation, nothing of the old
    // one's in it, and what the old process still had queued is refused.
    let v = run(&[
        ok(1000, 3),
        second(1100, 0),
        line(1200, "100", m, 1, 500, 0, &qea(4, 100, 500, "aa", 1000)),
    ]);
    let g = &v["generation"];
    assert_eq!(
        (&g["pid"], &g["first_seq"], &g["accepted"]),
        (&200.into(), &1.into(), &1.into())
    );
    assert_eq!(v["rejected"]["old_generation"], 1);
}

/// Engine's state is read by CLIs from before the application's probe, so without
/// --app it stays as it was to the byte.
#[test]
fn engines_state_is_as_it_was() {
    let t = tempfile::tempdir().unwrap();
    let Some(bin) = collector(t.path()) else { return };
    let qeh = "QEH 1 seq=3 pid=100 start=500 gen=aa root=1 window=1 visible=1 planck=1 decks=4";
    let said = replay(
        &bin,
        &[],
        &[
            format!("1000 100 /usr/Engine/Engine 1 500 {qeh}"),
            // The application's message is nothing to it, nor is a second Engine
            // beside the first, which it takes for the newer.
            format!("1100 100 /usr/Engine/Engine 1 500 {}", qea(4, 100, 500, "aa", 1000)),
            format!(
                "1200 200 /usr/Engine/Engine 1 900 {}",
                qeh.replace("100", "200").replace("500", "900")
            ),
        ],
    );
    assert_eq!(
        said,
        "{\"v\":1,\"collector\":{\"pid\":1,\"start_ticks\":0,\"boot_id\":\"\",\"channel\":\"@montero/qengine/health\",\
         \"unit\":\"engine.service\",\"started_mono_ns\":0,\"written_mono_ns\":1200000000},\"received\":3,\
         \"generations\":2,\"rejected\":{\"no_credentials\":0,\"not_engine\":0,\"outside_unit\":0,\
         \"identity_mismatch\":0,\"malformed\":1,\"old_generation\":0,\"out_of_order\":0},\"generation\":\
         {\"pid\":200,\"start_ticks\":900,\"gen\":\"aa\",\"first_seq\":3,\"last_seq\":3,\
         \"first_rx_mono_ns\":1200000000,\"last_rx_mono_ns\":1200000000,\"accepted\":1,\"gaps\":0,\"missed\":0,\
         \"init\":{\"root\":1,\"window\":1,\"visible\":1,\"planck\":1,\"decks\":4}}}\n"
    );
}

#[cfg(target_os = "linux")]
mod library {
    use super::*;
    use std::collections::BTreeMap;
    use std::io::{BufRead, BufReader, Write};
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr, UnixDatagram};
    use std::path::PathBuf;
    use std::process::{Child, ChildStdin, ChildStdout};
    use std::time::{Duration, Instant};

    /// The library built for a stand-in whose path has a space, as MPC Sample's has.
    struct L {
        dir: tempfile::TempDir,
    }

    struct App {
        child: Child,
        stdin: ChildStdin,
        out: BufReader<ChildStdout>,
    }

    impl Drop for App {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    impl App {
        fn read(&mut self) -> String {
            let mut s = String::new();
            self.out.read_line(&mut s).unwrap();
            s.trim_end().to_string()
        }

        fn send(&mut self, line: &str) {
            writeln!(self.stdin, "{line}").unwrap();
        }

        fn ask(&mut self, line: &str) -> String {
            self.send(line);
            self.read()
        }
    }

    impl L {
        fn new() -> Option<L> {
            let l = L {
                dir: tempfile::tempdir().unwrap(),
            };
            let support = repo().join("crates/qengine-cli/tests/support");
            let exe = format!("-DAPP_EXE=\"{}\"", l.exe().display());
            cc(&["-pthread"], &l.exe(), &support.join("juce_app.c")).then_some(())?;
            cc(
                &[
                    "-shared",
                    "-fPIC",
                    "-fvisibility=hidden",
                    "-Wextra",
                    "-Werror",
                    "-Wl,-z,now",
                    &exe,
                    "-DBUILD_ID=\"b1\"",
                    "-ldl",
                ],
                &l.lib(),
                &repo().join("shims/qengine-health/qengine-health.c"),
            );
            cc(
                &["-shared", "-fPIC", "-ldl"],
                &l.addin(),
                &support.join("addin_hooks.c"),
            );
            Some(l)
        }

        fn exe(&self) -> PathBuf {
            self.dir.path().join("My App")
        }

        fn lib(&self) -> PathBuf {
            self.dir.path().join("qengine-health.so")
        }

        fn addin(&self) -> PathBuf {
            self.dir.path().join("addin.so")
        }

        /// The session is the temporary directory's name, so tests stay apart.
        fn session(&self) -> String {
            let name = self.dir.path().file_name().unwrap().to_string_lossy().into_owned();
            name.trim_start_matches('.').to_string()
        }

        fn listen(&self) -> UnixDatagram {
            let name = format!("montero/{}/qengine/health", self.session());
            UnixDatagram::bind_addr(&SocketAddr::from_abstract_name(name).unwrap()).unwrap()
        }

        fn start(&self, exe: &Path, preload: &[PathBuf]) -> App {
            let preload: Vec<String> = preload.iter().map(|p| p.display().to_string()).collect();
            let mut child = Command::new(exe)
                .env("MONTERO_SESSION", self.session())
                .env("LD_PRELOAD", preload.join(":"))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
                .unwrap();
            let mut app = App {
                stdin: child.stdin.take().unwrap(),
                out: BufReader::new(child.stdout.take().unwrap()),
                child,
            };
            assert_eq!(app.read(), format!("ready {}", app.child.id()));
            app
        }
    }

    type Beat = BTreeMap<String, String>;

    fn n(b: &Beat, k: &str) -> i64 {
        b[k].parse().unwrap()
    }

    /// What arrives in this long.
    fn beats(s: &UnixDatagram, ms: u64) -> Vec<Beat> {
        let end = Instant::now() + Duration::from_millis(ms);
        let mut got = Vec::new();
        while let Some(left) = end.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()) {
            s.set_read_timeout(Some(left)).unwrap();
            let mut buf = [0; 512];
            let Ok(len) = s.recv(&mut buf) else { continue };
            let text = std::str::from_utf8(&buf[..len]).unwrap();
            let mut words = text.split(' ');
            assert_eq!((words.next(), words.next()), (Some("QEA"), Some("1")), "{text}");
            let pairs = words.map(|w| w.split_once('=').unwrap());
            got.push(pairs.map(|(k, v)| (k.to_string(), v.to_string())).collect());
        }
        got
    }

    #[test]
    fn a_heartbeat_from_an_idle_and_a_busy_loop() {
        let Some(l) = L::new() else { return };
        let s = l.listen();
        let mut app = l.start(&l.exe(), &[l.lib()]);
        let idle = beats(&s, 3_000);
        assert!((3..=8).contains(&idle.len()), "{idle:?}");
        let keys: Vec<&str> = idle[0].keys().map(String::as_str).collect();
        assert_eq!(keys, ["build", "gen", "pid", "sent", "seq", "slices", "start"]);
        let stat = std::fs::read_to_string(format!("/proc/{}/stat", app.child.id())).unwrap();
        let start = stat.rsplit(')').next().unwrap().split(' ').nth(20).unwrap().to_string();
        for (i, b) in idle.iter().enumerate() {
            assert_eq!(n(b, "seq"), i as i64 + 1);
            assert_eq!((n(b, "pid"), &b["start"]), (i64::from(app.child.id()), &start));
            assert_eq!((&b["build"], &b["gen"]), (&"b1".to_string(), &idle[0]["gen"]));
        }
        // It slept in pieces, and the loop saw none of them: one poll, one return.
        assert!(n(idle.last().unwrap(), "slices") >= 3, "{idle:?}");
        assert_eq!(app.ask("returns"), "1");
        let fds = app.ask("fds");

        // With JUCE's timers running it has no sleep to cut, and is held to its rate.
        assert_eq!(app.ask("tick 5"), "ok");
        beats(&s, 300);
        let busy = beats(&s, 2_000);
        assert!((4..=9).contains(&busy.len()), "{busy:?}");
        assert_eq!(busy[0]["slices"], busy.last().unwrap()["slices"]);
        assert!(app.ask("returns").parse::<i64>().unwrap() > 100);
        assert_eq!(app.ask("fds"), fds, "a descriptor was left open");
    }

    #[test]
    fn no_heartbeat_while_the_ui_thread_is_elsewhere() {
        let Some(l) = L::new() else { return };
        let s = l.listen();
        let mut app = l.start(&l.exe(), &[l.lib()]);
        // Another thread waits on the queue throughout and posts to it.
        assert_eq!((app.ask("watch"), app.ask("tick 50")), ("ok".into(), "ok".into()));
        assert!(beats(&s, 1_000).len() >= 2);
        for held in ["hold 2000", "other 2000", "fork 2000"] {
            app.send(held);
            beats(&s, 200);
            let during = beats(&s, 1_400);
            assert!(during.is_empty(), "{held}: {during:?}");
            let said = app.read();
            assert!(!held.starts_with("fork") || said == "1", "{held}: {said}");
            let after = beats(&s, 1_000);
            assert!(after.len() >= 2, "{held}: {after:?}");
            assert!(after.iter().all(|b| n(b, "pid") == i64::from(app.child.id())));
        }
        // The queue's number given to something else is not the queue, and a wait on
        // it is the caller's alone again.
        assert_eq!(app.ask("reuse"), "1");
        beats(&s, 300);
        assert!(beats(&s, 1_000).is_empty());
        assert_eq!(app.ask("wait 1200").split(' ').next(), Some("0"));
        // One given away in the middle of a wait ends the pieces there: two waits in
        // all, not nine.
        drop(app);
        let mut app = l.start(&l.exe(), &[l.lib()]);
        let r: Vec<i64> = app.ask("swap 4500").split(' ').map(|w| w.parse().unwrap()).collect();
        assert_eq!(r[0], 0, "{r:?}");
        assert!((4_500..5_400).contains(&r[1]) && r[2] < 6, "{r:?}");
    }

    #[test]
    fn only_the_application_itself() {
        let Some(l) = L::new() else { return };
        let s = l.listen();
        // The same program by another path, and one whose path starts with it.
        for name in ["other", "My App Too"] {
            let other = l.dir.path().join(name);
            std::fs::copy(l.exe(), &other).unwrap();
            let _app = l.start(&other, &[l.lib()]);
            assert!(beats(&s, 900).is_empty(), "{name}");
        }
        // Another of itself that the application started.
        let mut app = l.start(&l.exe(), &[l.lib()]);
        beats(&s, 300);
        // And one it started through a shell.
        let sh = l.dir.path().join("restart");
        std::fs::write(&sh, format!("#!/bin/sh\n'{}' child 900\nexit 0\n", l.exe().display())).unwrap();
        std::fs::set_permissions(&sh, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        for by in [l.exe(), sh] {
            app.send(&format!("spawn {}", by.display()));
            let during = beats(&s, 1_300);
            assert_eq!(app.read(), "1");
            assert!(
                during.iter().all(|b| n(b, "pid") == i64::from(app.child.id())),
                "{during:?}"
            );
        }
    }

    #[test]
    fn a_missing_and_a_full_collector() {
        let Some(l) = L::new() else { return };
        let mut app = l.start(&l.exe(), &[l.lib()]);
        assert_eq!(app.ask("tick 5"), "ok");
        std::thread::sleep(Duration::from_millis(1_200));
        // Nobody listened; what was tried shows in the first that arrives.
        let s = l.listen();
        let first = beats(&s, 700);
        assert!(n(&first[0], "seq") > 2, "{first:?}");
        // Never read, and filled to where the kernel refuses more: the loop goes on at
        // its own pace.
        let name = format!("montero/{}/qengine/health", l.session());
        let to = SocketAddr::from_abstract_name(name).unwrap();
        let fillers: Vec<UnixDatagram> = (0..8).map(|_| UnixDatagram::unbound().unwrap()).collect();
        for f in &fillers {
            f.set_nonblocking(true).unwrap();
            while f.send_to_addr(b"filler", &to).is_ok() {}
        }
        app.ask("returns");
        std::thread::sleep(Duration::from_millis(2_000));
        assert!(app.ask("returns").parse::<i64>().unwrap() > 80);
        s.set_nonblocking(true).unwrap();
        let mut buf = [0; 512];
        let mut last = String::new();
        while let Ok(len) = s.recv(&mut buf) {
            if buf[..len] != *b"filler" {
                last = String::from_utf8_lossy(&buf[..len]).into_owned();
            }
        }
        s.set_nonblocking(false).unwrap();
        // What was not taken shows as a gap.
        let seen = last
            .split(' ')
            .find_map(|w| w.strip_prefix("seq="))
            .map_or(0, |v| v.parse().unwrap());
        let next = beats(&s, 700);
        assert!(n(&next[0], "seq") > seen + 4, "{last} then {next:?}");
        // Gone, and back.
        drop(s);
        assert_eq!(app.ask("tick 5"), "ok");
        std::thread::sleep(Duration::from_millis(600));
        assert!(!beats(&l.listen(), 700).is_empty());
    }

    #[test]
    fn a_wait_is_the_callers_own() {
        let Some(l) = L::new() else { return };
        let _s = l.listen();
        let mut app = l.start(&l.exe(), &[l.lib()]);
        let mut wait = |line: &str| -> Vec<i64> { app.ask(line).split(' ').map(|w| w.parse().unwrap()).collect() };
        // Nothing comes: 0 after the caller's time, errno and the results as poll
        // leaves them, on a set it cuts into pieces and one it does not.
        for (line, least) in [
            ("wait 1300", 1_300),
            ("many 1300", 1_300),
            ("wait 100", 100),
            ("wait 0", 0),
        ] {
            let r = wait(line);
            assert_eq!((r[0], r[2], r[3], r[4]), (0, 1, 0, 0), "{line}: {r:?}");
            assert!((least..least + 900).contains(&r[1]), "{line}: {r:?}");
        }
        // A signal in a later piece.
        let r: Vec<i64> = app.ask("signal 700").split(' ').map(|w| w.parse().unwrap()).collect();
        assert_eq!((r[0], r[1]), (-1, 1), "{r:?}");
        assert!((690..1_600).contains(&r[2]), "{r:?}");
        // Something does, in a later piece.
        app.ask("tick 700");
        let r: Vec<i64> = app.ask("wait 5000").split(' ').map(|w| w.parse().unwrap()).collect();
        assert_eq!((r[0], r[2], r[3]), (1, 1, 1), "{r:?}");
        assert!(r[1] < 2_000, "{r:?}");
    }

    #[test]
    fn beside_another_hook_in_either_order() {
        let Some(l) = L::new() else { return };
        for order in [[l.lib(), l.addin()], [l.addin(), l.lib()]] {
            let s = l.listen();
            let mut app = l.start(&l.exe(), &order);
            assert!(beats(&s, 1_800).len() >= 2, "{order:?}");
            assert_eq!(app.ask("returns"), "1");
            assert_eq!(app.ask("wait 700").split(' ').next(), Some("0"));
            app.send("hold 1500");
            beats(&s, 100);
            assert!(beats(&s, 1_000).is_empty(), "{order:?}");
            app.read();
        }
    }

    #[test]
    fn exports_its_hooks_and_nothing_else() {
        let Some(l) = L::new() else { return };
        let Ok(out) = Command::new("nm").args(["-D", "--defined-only"]).arg(l.lib()).output() else {
            return;
        };
        let text = String::from_utf8(out.stdout).unwrap();
        let mut names: Vec<&str> = text.lines().filter_map(|l| l.split(' ').next_back()).collect();
        names.sort_unstable();
        assert_eq!(names, ["eventfd", "poll"]);
    }

    /// A collector that ends with its test, passed or not.
    struct Serve(Child);

    impl Drop for Serve {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// The collector itself, told of the stand-in by the kernel.
    #[test]
    fn the_collector_takes_the_kernels_word() {
        let Some(l) = L::new() else { return };
        let bin = collector(l.dir.path()).unwrap();
        let own = std::fs::read_to_string("/proc/self/cgroup").unwrap();
        let unit = own.trim().rsplit('/').next().unwrap_or_default().to_string();
        if unit.is_empty() {
            eprintln!("skipped: not in a named cgroup");
            return;
        }
        let state = l.dir.path().join("health.json");
        let serve = Serve(
            Command::new(&bin)
                .args(["serve", "--app", "--unit", &unit, "--exe"])
                .arg(l.exe())
                .arg("--state")
                .arg(&state)
                .env("MONTERO_SESSION", l.session())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let look = |ms: u64| -> Value {
            std::thread::sleep(Duration::from_millis(ms));
            serde_json::from_slice(&std::fs::read(&state).unwrap()).unwrap()
        };
        let app = l.start(&l.exe(), &[l.lib()]);
        let v = look(1_500);
        assert_eq!(v["generation"]["pid"], app.child.id(), "{v}");
        // A second beside it, a stranger on its socket, and then the first gone.
        let again = l.start(&l.exe(), &[l.lib()]);
        let name = format!("montero/{}/qengine/health", l.session());
        let me = UnixDatagram::unbound().unwrap();
        me.connect_addr(&SocketAddr::from_abstract_name(name).unwrap()).unwrap();
        me.send(qea(9, app.child.id(), 1, "aa", 1).as_bytes()).unwrap();
        let v = look(1_500);
        assert_eq!(v["generation"]["pid"], app.child.id(), "{v}");
        assert!(v["rejected"]["other_process"].as_u64() >= Some(1), "{v}");
        assert_eq!(v["rejected"]["not_application"], 1);
        drop(app);
        let v = look(1_500);
        assert_eq!(
            (&v["generation"]["pid"], &v["generations"]),
            (&again.child.id().into(), &2.into()),
            "{v}"
        );
        // Stopped for longer than a heartbeat may take, with a queue of them waiting:
        // whatever it writes afterwards has the latest, and says it was away.
        let signal = |s: &str| {
            let pid = serve.0.id().to_string();
            assert!(Command::new("kill").args([s, &pid]).status().unwrap().success());
        };
        signal("-STOP");
        let before = look(4_000);
        assert_eq!(
            before["collector"]["resumed_mono_ns"],
            v["collector"]["resumed_mono_ns"]
        );
        signal("-CONT");
        let (mut seen, end) = (0, Instant::now() + Duration::from_millis(1_500));
        while Instant::now() < end {
            let v = look(0);
            let written = v["collector"]["written_mono_ns"].as_i64().unwrap();
            if v["collector"]["written_mono_ns"] == before["collector"]["written_mono_ns"] {
                continue;
            }
            // The first may have been under way when it was stopped.
            seen += 1;
            if seen == 1 {
                continue;
            }
            let sent = v["generation"]["last_sent_mono_ns"].as_i64().unwrap();
            assert!(written - sent < 2_000_000_000, "{v}");
            let resumed = v["collector"]["resumed_mono_ns"].as_i64().unwrap();
            assert!(
                resumed > before["collector"]["written_mono_ns"].as_i64().unwrap(),
                "{v}"
            );
        }
        assert!(seen > 1);
    }
}
