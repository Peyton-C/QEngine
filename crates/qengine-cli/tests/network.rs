//! What a guest may reach: that run_qemu.sh and inspection say the same of
//! GUEST_NETWORK and HOST_SERVICES, and the helper that relays a guest's
//! connection to a service of the host.

mod common;

use common::{Root, qengine};
use qengine_core::envfile::EnvFile;
use qengine_core::host::RealHost;
use qengine_core::launch::{self, LaunchRequest};
use qengine_core::network;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

type Env = BTreeMap<String, String>;

fn env(pairs: &[(&str, &str)]) -> Env {
    pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

fn inspect(root: &Root, name: &str, e: &Env) -> Value {
    let (code, v) = root.qengine_json(&["inspect", name], e);
    assert_eq!(code, 0, "{v}");
    v["result"].clone()
}

fn argv_of(report: &Value) -> Vec<String> {
    let list = report["launch"]["qemu_argv"].as_array().unwrap();
    list.iter().map(|a| a.as_str().unwrap().to_string()).collect()
}

fn netdev(argv: &[String]) -> &str {
    &argv[argv.iter().position(|a| a == "-netdev").unwrap() + 1]
}

const HELPER: &str = "/run/user/1000/qengine/abc/host-service";

#[test]
fn the_launcher_and_inspection_give_the_same_network() {
    let root = Root::new();
    root.add_fixture("legacy-engine-armhf", "legacy");
    root.add_fixture("modern-arm64", "a");
    let listen = ("LISTEN_ADDR", "127.0.0.1");
    let plain = root.run_launcher("legacy", &[], &env(&[listen])).unwrap();
    let e = env(&[
        listen,
        ("HOSTFWD", "tcp:127.0.0.1:8086-:80"),
        ("GUEST_NETWORK", "isolated"),
        ("HOST_SERVICES", "8080:127.0.0.1:9000 1:10.255.0.1:65535"),
        ("HOST_SERVICE_HELPER", HELPER),
    ]);
    let argv = root.run_launcher("legacy", &[], &e).unwrap();
    let report = inspect(&root, "legacy", &e);
    assert_eq!(argv[1..], argv_of(&report)[1..]);
    let ports = |guest: &str| {
        let l = report["launch"]["forwards"].as_array().unwrap();
        l.iter().find(|f| f["id"] == guest).unwrap()["host_port"].clone()
    };
    assert_eq!(
        netdev(&argv),
        format!(
            "user,id=net0,restrict=on,ipv6=off,hostfwd=tcp:127.0.0.1:{}-:22,hostfwd=tcp:127.0.0.1:{}-:5900,\
             hostfwd=tcp:127.0.0.1:8086-:80,\
             guestfwd=tcp:10.0.2.100:8080-cmd:{HELPER} __host-service 127.0.0.1 9000,\
             guestfwd=tcp:10.0.2.100:1-cmd:{HELPER} __host-service 10.255.0.1 65535",
            ports("ssh"),
            ports("engine-vnc")
        )
    );
    // Only the netdev differs.
    let mut undone = argv.clone();
    let at = undone.iter().position(|a| a == "-netdev").unwrap() + 1;
    undone[at] = netdev(&plain).to_string();
    assert_eq!(undone, plain);
    assert_eq!(network::confirm(&argv_of(&report), &argv), Ok(()));
    assert!(network::confirm(&argv_of(&report), &plain).is_err());

    assert_eq!(
        report["launch"]["network"],
        json!({
            "mode": "isolated", "guest_address": "10.0.2.100", "inherited": false,
            "host_services": [
                { "guest_port": 8080, "guest": "10.0.2.100:8080", "host_address": "127.0.0.1", "host_port": 9000,
                  "loopback": true, "listening_at_start": null },
                { "guest_port": 1, "guest": "10.0.2.100:1", "host_address": "10.255.0.1", "host_port": 65535,
                  "loopback": false, "listening_at_start": null },
            ],
        })
    );
    let text = String::from_utf8(root.qengine(&["inspect", "legacy"], &e).stdout).unwrap();
    assert!(
        text.contains("network   isolated\nservice   10.0.2.100:8080 in the guest is 127.0.0.1:9000\n"),
        "{text}"
    );

    // Each by itself, and nothing at all when they are empty.
    for (pairs, want) in [
        (
            &[("GUEST_NETWORK", "isolated")][..],
            "user,id=net0,restrict=on,ipv6=off,hostfwd=",
        ),
        (
            &[("HOST_SERVICES", "80:127.0.0.1:81"), ("HOST_SERVICE_HELPER", "/h")][..],
            "user,id=net0,hostfwd=",
        ),
        (
            &[
                ("GUEST_NETWORK", ""),
                ("HOST_SERVICES", ""),
                ("HOST_SERVICE_HELPER", ""),
            ][..],
            "user,id=net0,hostfwd=",
        ),
        // A helper alone is nothing, whatever it is.
        (&[("HOST_SERVICE_HELPER", "a b,c")][..], "user,id=net0,hostfwd="),
    ] {
        let e = env(pairs);
        let argv = root.run_launcher("a", &[], &e).unwrap();
        assert_eq!(argv[1..], argv_of(&inspect(&root, "a", &e))[1..], "{e:?}");
        assert!(netdev(&argv).starts_with(want), "{}", netdev(&argv));
        assert_eq!(netdev(&argv).contains("guestfwd="), e.len() == 2, "{e:?}");
    }
}

/// The settings, and the problem's code or None where both take them.
type Case = (Vec<(String, String)>, Option<&'static str>);

/// Both refuse the same values and take the same ones, in a locale where [0-9]
/// is more than ten characters to Bash as well.
#[test]
fn both_refuse_the_same_network_settings() {
    let root = Root::new();
    root.add_fixture("modern-arm64", "a");
    let service = |s: &str| {
        vec![
            ("HOST_SERVICES".to_string(), s.to_string()),
            ("HOST_SERVICE_HELPER".into(), HELPER.into()),
        ]
    };
    let mut cases: Vec<Case> = Vec::new();
    for good in [
        "80:127.0.0.1:81",
        "1:0.0.0.0:65535",
        "65535:255.255.255.255:1",
        "  80:127.0.0.1:81   81:127.0.0.1:81 ",
        " ",
        "8:127.0.0.1:1 80:127.0.0.1:1 800:127.0.0.1:1",
    ] {
        cases.push((service(good), None));
    }
    for bad in [
        "080:127.0.0.1:81",
        "80:127.0.0.1:081",
        "80:127.0.0.01:81",
        "80:127.0.0.00:81",
        "65536:127.0.0.1:81",
        "80:127.0.0.1:65536",
        "99999:127.0.0.1:1",
        "18446744073709551696:127.0.0.1:81",
        "0:127.0.0.1:81",
        "80:127.0.0.1:0",
        "80:256.0.0.1:81",
        "80:127.0.0:81",
        "80:127.0.0.1.1:81",
        "80:127.0.0.1",
        "80::81",
        ":127.0.0.1:81",
        "80:127.0.0.1:",
        "80:127.0.0.1:81:82",
        "+80:127.0.0.1:81",
        "-80:127.0.0.1:81",
        "80:localhost:81",
        "tcp:80:127.0.0.1:81",
        "80:127.0.0.1:81,restrict=off",
        "80:127.0.0.1:81,81:127.0.0.1:81",
        "80:127.0.0.1:81\n",
        "80:127.0.0.1:81\n81:127.0.0.1:81",
        "80:127.0.0.1:81\t81:127.0.0.1:81",
        "80:127.0.0.1:81\r",
        "80 127.0.0.1 81",
        "\"80:127.0.0.1:81\"",
        "'80:127.0.0.1:81'",
        "$(id):127.0.0.1:81",
        "`id`",
        "80:127.0.0.1:$((80+1))",
        "80:127.0.0.1:81;id",
        "*",
        "[0-9]*:127.0.0.1:81",
        "\u{668}\u{660}:127.0.0.1:81",
        "80:127.0.0.1:8\u{b2}",
        "\u{ff18}0:127.0.0.1:81",
        "80:127.0.0.1:81 80:127.0.0.1:82",
        "80:127.0.0.1:81 81:127.0.0.1:81 80:127.0.0.1:81",
        "80:127.0.0.1:81 x",
    ] {
        cases.push((service(bad), Some("invalid_host_service")));
    }
    for (helper, code) in [
        ("/a", None),
        ("/a.b/c_d-e/9", None),
        ("", Some("invalid_host_service")),
        ("/", Some("invalid_host_service")),
        ("a/b", Some("invalid_host_service")),
        ("/a b", Some("invalid_host_service")),
        ("/a,b", Some("invalid_host_service")),
        ("/a\n", Some("invalid_host_service")),
        ("/a'b", Some("invalid_host_service")),
        ("/a\"b\"", Some("invalid_host_service")),
        ("/a\\b", Some("invalid_host_service")),
        ("/$(id)", Some("invalid_host_service")),
        ("/$HOME", Some("invalid_host_service")),
        ("/\u{e9}", Some("invalid_host_service")),
        ("/#a", Some("invalid_host_service")),
    ] {
        let mut c = service("80:127.0.0.1:81");
        c[1].1 = helper.into();
        cases.push((c, code));
    }
    for (mode, code) in [
        ("isolated", None),
        ("default", Some("invalid_guest_network")),
        ("Isolated", Some("invalid_guest_network")),
        ("isolated ", Some("invalid_guest_network")),
        (" ", Some("invalid_guest_network")),
        ("isolated\n", Some("invalid_guest_network")),
        ("isolated,x", Some("invalid_guest_network")),
        ("0", Some("invalid_guest_network")),
        ("*", Some("invalid_guest_network")),
    ] {
        cases.push((vec![("GUEST_NETWORK".into(), mode.into())], code));
    }
    for (forwards, code) in [
        ("tcp:127.0.0.1:8086-:80", None),
        ("udp:127.0.0.1:8086-:80", Some("udp_forward_isolated")),
        ("tcp:127.0.0.1:8086-:80 udp::1-:1", Some("udp_forward_isolated")),
        ("udp:x", Some("invalid_hostfwd")),
    ] {
        let isolated = ("GUEST_NETWORK".to_string(), "isolated".to_string());
        cases.push((vec![("HOSTFWD".into(), forwards.into()), isolated], code));
    }
    cases.push((vec![("HOSTFWD".into(), "udp:127.0.0.1:8086-:80".into())], None));
    for (pairs, code) in cases {
        for locale in ["C", "en_US.UTF-8"] {
            let mut e: Env = pairs.iter().cloned().collect();
            e.insert("LC_ALL".into(), locale.into());
            let ran = root.run_launcher("a", &[], &e);
            let l = inspect(&root, "a", &e);
            let problems: Vec<&str> = l["launch"]["problems"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| p["code"].as_str().unwrap())
                .collect();
            match (code, ran) {
                (None, Ok(argv)) => {
                    assert!(problems.is_empty(), "{e:?}: {problems:?}");
                    assert_eq!(argv[1..], argv_of(&l)[1..], "{e:?}");
                }
                (Some(code), Err(said)) => {
                    assert_eq!(problems, [code], "{e:?}");
                    assert!(said.contains("ERROR: "), "{e:?}: {said}");
                    assert_eq!(l["launch"]["qemu_argv"], json!([]), "{e:?}");
                }
                (_, ran) => panic!("{e:?}: wanted {code:?}, the launcher gave {ran:?}"),
            }
        }
    }
}

/// These ports go into the same option as the isolation, and instance.env is
/// a file anybody may have written.
#[test]
fn both_refuse_the_same_ports() {
    let root = Root::new();
    root.add_fixture("legacy-engine-armhf", "a");
    let p = root.instance_dir("a").join("instance.env");
    let original = fs::read_to_string(&p).unwrap();
    for key in ["SSH_PORT", "ENGINE_VNC_PORT"] {
        both_refuse(&root, &p, &original, key);
    }
}

fn both_refuse(root: &Root, p: &std::path::Path, original: &str, key: &str) {
    let set = format!("{key}=");
    assert!(original.lines().any(|l| l.starts_with(&set)));
    let rest: String = original
        .lines()
        .filter(|l| !l.starts_with(&set))
        .map(|l| format!("{l}\n"))
        .collect();
    for (port, good) in [
        ("2225", true),
        ("02225", true),
        ("65535", true),
        ("0", false),
        ("65536", false),
        ("99999999999999999999", false),
        ("-1", false),
        ("+22", false),
        ("22 ", false),
        ("2225-:22,restrict=off,hostfwd=tcp:127.0.0.1:2226", false),
        ("\u{662}\u{662}", false),
    ] {
        fs::write(p, format!("{rest}{key}='{port}'\n")).unwrap();
        for locale in ["C", "en_US.UTF-8"] {
            let e: Env = [("LC_ALL".to_string(), locale.to_string())].into();
            let ran = root.run_launcher("a", &[], &e);
            let l = inspect(root, "a", &e);
            assert_eq!(ran.is_ok(), good, "{key} {port} {locale}: {ran:?}");
            match ran {
                Ok(argv) => assert_eq!(argv[1..], argv_of(&l)[1..], "{key} {port}"),
                Err(said) => {
                    assert!(said.contains(&format!("ERROR: {key}")), "{key} {port}: {said}");
                    assert_eq!(l["launch"]["problems"][0]["code"], "invalid_port", "{key} {port}");
                }
            }
        }
    }
}

/// instance.env may set none of the three for a session, which gives each a
/// value of its own every time.
#[test]
fn the_network_keys_belong_to_a_session() {
    let root = Root::new();
    root.add_fixture("modern-arm64", "a");
    let p = root.instance_dir("a").join("instance.env");
    let original = fs::read_to_string(&p).unwrap();
    for (key, value) in [
        ("GUEST_NETWORK", "isolated"),
        ("HOST_SERVICES", "80:127.0.0.1:81"),
        ("HOST_SERVICE_HELPER", "/h"),
    ] {
        let text = format!("{original}{key}={value}\n");
        let req = LaunchRequest {
            repo_root: root.path(),
            session_env: network::env(&Default::default(), None),
            ..Default::default()
        };
        let file = EnvFile::parse(&text).unwrap();
        let plan = launch::resolve(&file, &req, &RealHost::new(false));
        let refused: Vec<&str> = plan.problems.iter().map(|p| p.code).collect();
        assert!(refused.contains(&"session_key_in_instance"), "{key}: {refused:?}");

        // By hand it does not leave the launcher's shell unless exported.
        fs::write(&p, &text).unwrap();
        let r = inspect(&root, "a", &env(&[]));
        let kind = r["config"]
            .as_array()
            .unwrap()
            .iter()
            .find(|k| k["key"] == key)
            .unwrap();
        assert_eq!(kind["kind"], "session");
        let ignored = json!({ "key": key, "reason": "not_exported" });
        assert!(r["launch"]["ignored"].as_array().unwrap().contains(&ignored), "{key}");
    }
    fs::write(&p, format!("{original}export GUEST_NETWORK=isolated\n")).unwrap();
    let r = inspect(&root, "a", &env(&[]));
    assert_eq!(r["launch"]["network"]["mode"], "isolated");
    let argv = root.run_launcher("a", &[], &env(&[])).unwrap();
    assert_eq!(argv[1..], argv_of(&r)[1..]);
}

#[test]
fn flags_that_do_not_go_together() {
    let root = Root::new();
    for args in [
        &["start", "a", "--network", "none"][..],
        &[
            "start",
            "a",
            "--host-service",
            "tcp:80:127.0.0.1:80",
            "--no-host-service",
        ],
        &["start", "a", "--allow-remote-host-service"],
    ] {
        let (code, v) = root.qengine_json(args, &env(&[]));
        assert_eq!(
            (code, v["error"]["code"].as_str()),
            (2, Some("invalid_arguments")),
            "{args:?}: {v}"
        );
    }
}

/// A process that stands for QEMU, by its PID alone.
struct FakeQemu(Child);

impl FakeQemu {
    fn new() -> FakeQemu {
        FakeQemu(Command::new("sleep").arg("300").spawn().unwrap())
    }

    fn die(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for FakeQemu {
    fn drop(&mut self) {
        self.die();
    }
}

/// The helper with the guest's end of its socket.
struct Helper {
    guest: TcpStream,
    child: Child,
}

impl Helper {
    /// As libslirp starts it: one TCP loopback socket for fds 0, 1 and 2.
    fn start(program: &Path, args: &[&str], qemu: &FakeQemu) -> Helper {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let guest = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let theirs = l.accept().unwrap().0;
        let fd = || Stdio::from(OwnedFd::from(theirs.try_clone().unwrap()));
        let child = Command::new(program)
            .args(args)
            .env("QENGINE_QEMU_PID", qemu.0.id().to_string())
            // Would be said on stderr, which is the guest.
            .env("RUST_BACKTRACE", "1")
            .stdin(fd())
            .stdout(fd())
            .stderr(fd())
            .spawn()
            .unwrap();
        guest.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        guest.set_write_timeout(Some(Duration::from_secs(20))).unwrap();
        Helper { guest, child }
    }

    fn to(port: u16, qemu: &FakeQemu) -> Helper {
        let port = port.to_string();
        Helper::start(&qengine(), &["__host-service", "127.0.0.1", &port], qemu)
    }

    fn ended(&mut self, within: Duration) -> bool {
        let until = Instant::now() + within;
        loop {
            if self.child.try_wait().unwrap().is_some() {
                return true;
            }
            if Instant::now() >= until {
                return false;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Everything the guest was sent. A reset is an end as well.
    fn rest(&mut self) -> Vec<u8> {
        let mut got = Vec::new();
        match self.guest.read_to_end(&mut got) {
            Err(e) if e.kind() != ErrorKind::ConnectionReset => panic!("{e}"),
            _ => got,
        }
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

const SOON: Duration = Duration::from_secs(5);

fn service() -> (TcpListener, u16) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    (l, port)
}

/// Bytes whose place shows, so one lost or doubled does too.
fn pattern(n: usize, seed: u32) -> Vec<u8> {
    let mut x = seed;
    (0..n)
        .map(|_| {
            x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            (x >> 24) as u8
        })
        .collect()
}

fn read_slowly(mut s: &TcpStream) -> Vec<u8> {
    let (mut got, mut b) = (Vec::new(), vec![0; 50_000]);
    loop {
        match s.read(&mut b).unwrap() {
            0 => return got,
            n => got.extend_from_slice(&b[..n]),
        }
        if got.len() < 2_000_000 {
            thread::sleep(Duration::from_millis(5));
        }
    }
}

/// Several megabytes each way at once, with slow readers.
#[test]
fn both_directions_at_once() {
    let q = FakeQemu::new();
    let (l, port) = service();
    let (up, down) = (pattern(6_000_000, 1), pattern(5_000_000, 2));
    let mut h = Helper::to(port, &q);
    thread::scope(|s| {
        let got = s.spawn(|| {
            let (c, _) = l.accept().unwrap();
            thread::scope(|t| {
                let got = t.spawn(|| read_slowly(&c));
                (&c).write_all(&down).unwrap();
                got.join().unwrap()
            })
        });
        s.spawn(|| {
            (&h.guest).write_all(&up).unwrap();
            h.guest.shutdown(Shutdown::Write).unwrap();
        });
        assert!(read_slowly(&h.guest) == down);
        assert!(got.join().unwrap() == up);
    });
    assert!(h.ended(SOON));
}

/// The guest ends its half and still gets an answer made after that.
#[test]
fn a_half_close_is_passed_on() {
    let q = FakeQemu::new();
    let (l, port) = service();
    let mut h = Helper::to(port, &q);
    h.guest.write_all(b"question").unwrap();
    h.guest.shutdown(Shutdown::Write).unwrap();
    let (mut c, _) = l.accept().unwrap();
    let mut got = String::new();
    c.read_to_string(&mut got).unwrap();
    assert_eq!(got, "question");
    thread::sleep(Duration::from_millis(700));
    c.write_all(b"answer").unwrap();
    drop(c);
    assert_eq!(h.rest(), b"answer");
    assert!(h.ended(SOON));
}

/// A service that answers and closes while the guest goes on sending.
#[test]
fn the_service_closes_first() {
    let q = FakeQemu::new();
    let (l, port) = service();
    let answer = pattern(400_000, 3);
    let mut h = Helper::to(port, &q);
    let sender = h.guest.try_clone().unwrap();
    let stop = std::sync::atomic::AtomicBool::new(false);
    thread::scope(|s| {
        s.spawn(|| {
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                if (&sender).write(&[9; 4096]).is_err() {
                    return;
                }
            }
            let _ = sender.shutdown(Shutdown::Write);
        });
        s.spawn(|| {
            let (mut c, _) = l.accept().unwrap();
            c.read_exact(&mut [0; 100]).unwrap();
            c.write_all(&answer).unwrap();
            c.shutdown(Shutdown::Write).unwrap();
            // Its own close with data unread would drop an answer not yet sent.
            let _ = std::io::copy(&mut c, &mut std::io::sink());
        });
        let got = h.rest();
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(got == answer, "{} bytes", got.len());
    });
    assert!(h.ended(SOON));
}

/// Whatever keeps the helper from relaying, the guest sees its connection close
/// and not a byte, a panic's or an error's.
#[test]
fn a_failing_helper_says_nothing() {
    let mut q = FakeQemu::new();
    let (l, port) = service();
    drop(l);
    let port = port.to_string();
    for args in [
        &["__host-service", "127.0.0.1", &port][..],
        &["__host-service"],
        &["__host-service", "127.0.0.1"],
        &["__host-service", "127.0.0.1", &port, "more"],
        &["__host-service", "localhost", &port],
        &["__host-service", "127.0.0.1", "0"],
        &["__host-service", "127.0.0.1", "65536"],
        &["__host-service", "--help", "--json"],
    ] {
        let mut h = Helper::start(&qengine(), args, &q);
        assert_eq!(h.rest(), b"", "{args:?}");
        assert!(h.ended(SOON), "{args:?}");
    }
    // QEMU gone before the helper looked: it does not even connect.
    let (l, port) = service();
    q.die();
    let mut h = Helper::to(port, &q);
    assert_eq!(h.rest(), b"");
    assert!(h.ended(SOON));
    l.set_nonblocking(true).unwrap();
    assert_eq!(l.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
}

/// A guest that closes ends an idle connection as soon as the service sees it.
#[test]
fn the_guest_closes_on_an_idle_service() {
    let q = FakeQemu::new();
    let (l, port) = service();
    let mut h = Helper::to(port, &q);
    let (mut c, _) = l.accept().unwrap();
    h.guest.shutdown(Shutdown::Both).unwrap();
    assert_eq!(c.read(&mut [0; 1]).unwrap(), 0);
    drop(c);
    assert!(h.ended(SOON));
}

#[test]
fn qemus_death_ends_every_helper() {
    let mut q = FakeQemu::new();
    let (l, port) = service();
    let mut open = Vec::new();
    // Idle.
    let h = Helper::to(port, &q);
    open.push(("idle", h, l.accept().unwrap().0));
    // Half closed: nothing on the socket says that QEMU has gone.
    let h = Helper::to(port, &q);
    let mut c = l.accept().unwrap().0;
    h.guest.shutdown(Shutdown::Write).unwrap();
    assert_eq!(c.read(&mut [0; 1]).unwrap(), 0);
    open.push(("half closed", h, c));
    // Blocked on a service that reads nothing.
    let h = Helper::to(port, &q);
    let c = l.accept().unwrap().0;
    h.guest.set_write_timeout(Some(Duration::from_millis(300))).unwrap();
    while (&h.guest).write(&[0; 65536]).is_ok() {}
    open.push(("blocked", h, c));

    thread::sleep(Duration::from_millis(1200));
    for (what, h, _) in &mut open {
        assert!(!h.ended(Duration::ZERO), "{what} ended before QEMU did");
    }
    q.die();
    let since = Instant::now();
    for (what, h, _) in &mut open {
        assert!(h.ended(Duration::from_secs(3)), "{what} outlived QEMU");
    }
    assert!(since.elapsed() < Duration::from_secs(3));
}

/// Processes whose first argument is this path.
fn running(helper: &Path) -> Vec<String> {
    let mut found = Vec::new();
    for e in fs::read_dir("/proc").into_iter().flatten().flatten() {
        let argv = fs::read(e.path().join("cmdline")).unwrap_or_default();
        if argv.split(|b| *b == 0).next() == Some(helper.to_str().unwrap().as_bytes()) {
            found.push(e.file_name().into_string().unwrap());
        }
    }
    found
}

/// The launcher with the stand-in for QEMU, whose guest can connect.
struct Served {
    _root: Root,
    qemu: Child,
    helper: PathBuf,
    forwards: PathBuf,
}

impl Served {
    fn new(services: &str) -> Served {
        let root = Root::new();
        root.add_fixture("modern-arm64", "a");
        // Ports of its own, for the stand-in binds them.
        let p = root.instance_dir("a").join("instance.env");
        let text = fs::read_to_string(&p)
            .unwrap()
            .replace("SSH_PORT=2250", &format!("SSH_PORT={}", common::free_port()));
        fs::write(&p, text).unwrap();
        let (run, forwards) = (root.path().join("run"), root.path().join("fwd"));
        for d in [&run, &forwards, &run.join("host-service.slots")] {
            fs::create_dir(d).unwrap();
        }
        let helper = run.join("host-service");
        std::os::unix::fs::symlink(qengine(), &helper).unwrap();
        let qemu = Command::new("/bin/bash")
            .env_clear()
            .envs(root.base_env())
            .env("FAKE_QEMU_SERVE", "1")
            .env("FAKE_QEMU_GUESTFWD", &forwards)
            .env("GUEST_NETWORK", "isolated")
            .env("HOST_SERVICES", services)
            .env("HOST_SERVICE_HELPER", &helper)
            .arg(root.path().join("scripts/qemu/run_instance.sh"))
            .args(["--name", "a", "--display", "none"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        Served {
            _root: root,
            qemu,
            helper,
            forwards,
        }
    }

    fn connect(&self, guest_port: u16) -> TcpStream {
        let until = Instant::now() + Duration::from_secs(20);
        let port = loop {
            if let Ok(p) = fs::read_to_string(self.forwards.join(guest_port.to_string())) {
                break p.parse::<u16>().unwrap();
            }
            assert!(Instant::now() < until, "the stand-in serves no guestfwd");
            thread::sleep(Duration::from_millis(20));
        };
        let c = TcpStream::connect(("127.0.0.1", port)).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        c
    }
}

impl Drop for Served {
    fn drop(&mut self) {
        let _ = self.qemu.kill();
        let _ = self.qemu.wait();
    }
}

/// Through the launcher: more connections at once than there are slots, each to
/// its own service, then none of them left, not even as a zombie, and those
/// open when QEMU is killed gone with it.
#[test]
fn many_guests_connections_and_qemus_kill() {
    let (a, pa) = service();
    let (b, pb) = service();
    let mut s = Served::new(&format!("80:127.0.0.1:{pa} 81:127.0.0.1:{pb}"));
    let mut open = Vec::new();
    for i in 0..64u8 {
        let (guest_port, l) = if i % 2 == 0 { (80, &a) } else { (81, &b) };
        let mut g = s.connect(guest_port);
        let mut c = l.accept().unwrap().0;
        g.write_all(&[i]).unwrap();
        let mut got = [0; 1];
        c.read_exact(&mut got).unwrap();
        assert_eq!(got, [i]);
        open.push((g, c));
    }
    // One too many: closed without a word.
    let mut over = s.connect(80);
    let mut got = Vec::new();
    over.read_to_end(&mut got).unwrap();
    assert_eq!(got, b"");
    for (i, (g, c)) in open.iter_mut().enumerate() {
        c.write_all(&[i as u8, 1]).unwrap();
        let mut got = [0; 2];
        g.read_exact(&mut got).unwrap();
        assert_eq!(got, [i as u8, 1]);
    }
    if cfg!(target_os = "linux") {
        assert_eq!(running(&s.helper).len(), 64);
    }
    open.truncate(2);
    let settle = |s: &Served, n: usize| {
        let until = Instant::now() + SOON;
        while running(&s.helper).len() != n && cfg!(target_os = "linux") {
            assert!(Instant::now() < until, "{:?}", running(&s.helper));
            thread::sleep(Duration::from_millis(20));
        }
    };
    settle(&s, 2);
    if cfg!(target_os = "linux") {
        let children = fs::read_to_string(format!("/proc/{0}/task/{0}/children", s.qemu.id()));
        if let Ok(c) = children {
            for pid in c.split_whitespace() {
                let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
                assert!(!stat.contains(") Z "), "{stat}");
            }
        }
    }
    // Their slots came back.
    let mut again = s.connect(80);
    let mut c = a.accept().unwrap().0;
    again.write_all(b"x").unwrap();
    c.read_exact(&mut [0; 1]).unwrap();

    s.qemu.kill().unwrap();
    s.qemu.wait().unwrap();
    settle(&s, 0);
}
