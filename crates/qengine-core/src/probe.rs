//! What this machine can run: its CPU, memory and space, and for each guest
//! architecture and accelerator whether QEMU starts.
//!
//! Whether QEMU starts is asked of QEMU, with the binary, machine and CPU the
//! launcher would pick, its vCPUs never run. A list of accelerators or a
//! readable /dev/kvm does not answer it: a core without AArch32 advertises KVM
//! and refuses a 32-bit guest, and only creating the vCPU shows it. Whether
//! the guest's application then runs is a separate answer, since a guest boots
//! on a CPU whose missing instructions kill its application.

use crate::envelope::{API_VERSION, QENGINE_VERSION};
use crate::envfile::EnvFile;
use crate::host::{Host, RealHost, run_query};
use crate::instance::Repo;
use crate::launch::{self, LaunchRequest, QemuPlan};
use crate::registry::Registry;
use crate::store;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// How long one QEMU has to start and quit. It takes well under a second, and
/// longer on a Pi whose storage has the binary to read first.
pub const START_DEADLINE: Duration = Duration::from_secs(20);

const ARCHES: [&str; 2] = ["arm64", "armhf"];
const ACCELS: [&str; 3] = ["kvm", "hvf", "tcg"];

const NO_LSE: &str = "this CPU has no LSE atomics, which guests built for the RK3588 use throughout";

/// Whether QEMU started, and its version when it said one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Start {
    pub starts: bool,
    pub qemu_version: Option<String>,
    /// Why it did not.
    pub reason: Option<String>,
}

/// The whole process group is killed, since QEMU may be behind a wrapper.
struct Running {
    child: Child,
    reaped: bool,
}

impl Running {
    /// End what there is of the group, then reap the child. In that order: after
    /// it, its PID can be another's.
    fn end(&mut self) -> std::io::Result<std::process::ExitStatus> {
        if !self.reaped {
            // SAFETY: the group is the child's own, which is not reaped yet.
            unsafe { libc::kill(-(self.child.id() as i32), libc::SIGKILL) };
            self.reaped = true;
        }
        self.child.wait()
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.end();
    }
}

/// Whether the process has ended, without reaping it.
fn ended(child: &Child) -> bool {
    // SAFETY: waitid fills a caller-owned struct.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
        libc::waitid(libc::P_PID, child.id() as libc::id_t, &mut info, flags) == 0 && info.si_signo != 0
    }
}

/// QEMU's own words as one line for a reason.
fn one_line(text: &str) -> String {
    let words: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let line: String = words.join("; ").chars().filter(|c| !c.is_control()).collect();
    match line.char_indices().nth(400) {
        Some((at, _)) => format!("{}...", &line[..at]),
        None => line,
    }
}

/// Start a resolved launch's QEMU binary with its machine, accelerator and CPU
/// and nothing else, and have it quit. No guest code runs and no process is
/// left, whatever the answer.
pub fn guest_starts(qemu: &QemuPlan, host: &dyn Host, timeout: Duration) -> Start {
    let mut version = None;
    let refused = |version: Option<String>, reason: String| Start {
        starts: false,
        qemu_version: version,
        reason: Some(reason),
    };
    let Some(bin) = qemu.binary.as_ref().and_then(|b| host.find_executable(&b.value)) else {
        return refused(
            None,
            match &qemu.binary {
                Some(b) => format!("{} is not an executable file", b.value),
                None => "no QEMU binary found for this architecture".into(),
            },
        );
    };
    let mut command = Command::new(&bin);
    command
        .args(["-machine", &qemu.machine, "-accel", &qemu.accel.value])
        .args(["-cpu", &qemu.cpu.value])
        .args(["-S", "-nodefaults", "-display", "none", "-m", "128", "-qmp", "stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    #[cfg(target_os = "linux")]
    {
        let parent = std::process::id() as i32;
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            command.pre_exec(move || {
                // Being in a group of its own, it would miss the terminal's ^C.
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong);
                if libc::getppid() != parent {
                    return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
                }
                Ok(())
            });
        }
    }
    let mut child = match command.spawn() {
        Ok(child) => Running { child, reaped: false },
        Err(e) => return refused(None, format!("{} did not run: {e}", bin.display())),
    };
    let until = Instant::now() + timeout;
    let (Some(mut stdin), Some(stdout), Some(stderr)) = (
        child.child.stdin.take(),
        child.child.stdout.take(),
        child.child.stderr.take(),
    ) else {
        return refused(None, "QEMU has no pipes".into());
    };
    // Both at once, so it also quits by itself if this process is killed. One
    // that died already is told by its exit.
    let _ = stdin.write_all(b"{\"execute\":\"qmp_capabilities\"}\n{\"execute\":\"quit\"}\n");

    // Read on threads nobody joins: a stray child of a wrapper could hold the
    // pipes open.
    let (lines, heard) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout.take(1 << 20)).lines().map_while(Result::ok) {
            if lines.send(line).is_err() {
                break;
            }
        }
    });
    let (words, said) = mpsc::channel();
    std::thread::spawn(move || {
        let mut text = Vec::new();
        let _ = stderr.take(64 << 10).read_to_end(&mut text);
        let _ = words.send(String::from_utf8_lossy(&text).into_owned());
    });

    let mut answered = 0;
    let mut error = None;
    let mut listen = |wait: Duration| -> bool {
        let Ok(line) = heard.recv_timeout(wait) else {
            return false;
        };
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            return true;
        };
        let q = &v["QMP"]["version"]["qemu"];
        if let (Some(a), Some(b), Some(c)) = (q["major"].as_u64(), q["minor"].as_u64(), q["micro"].as_u64()) {
            version = Some(format!("{a}.{b}.{c}"));
        }
        if v.get("return").is_some() {
            answered += 1;
        }
        if let Some(e) = v.get("error") {
            error = Some(e["desc"].as_str().unwrap_or("a QMP error").to_string());
        }
        true
    };
    loop {
        if ended(&child.child) {
            // What it wrote before it went.
            while listen(Duration::from_millis(200)) {}
            break;
        }
        if Instant::now() >= until {
            return refused(
                version,
                format!("QEMU did not answer within {} s", timeout.as_secs_f32()),
            );
        }
        if !listen(Duration::from_millis(20)) {
            // A closed stdout returns at once.
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    let status = child.end();
    if status.as_ref().is_ok_and(|s| s.success()) && version.is_some() && answered == 2 && error.is_none() {
        return Start {
            starts: true,
            qemu_version: version,
            reason: None,
        };
    }
    let said = said.recv_timeout(Duration::from_millis(200)).unwrap_or_default();
    let said = one_line(&said);
    let reason = match (error, said.is_empty(), status) {
        (_, false, _) => said,
        (Some(e), true, _) => one_line(&e),
        (None, true, Ok(s)) => format!("QEMU ended with {s} and no message"),
        (None, true, Err(e)) => format!("QEMU's end could not be read: {e}"),
    };
    refused(version, reason)
}

/// Whether a family's application needs LSE atomics, None where it is not
/// known. Of the families in the registry, arm64 Engine 5.x, MPC and Force
/// Gen 2 on 3.x, and MPC Sample are compiled with them throughout, so without
/// them the guest boots and its application dies with SIGILL. Without a
/// release, the family's current firmware is meant. ARMv7 has no such
/// instructions.
pub fn needs_lse(device: &str, arch: &str, release: Option<&str>) -> Option<bool> {
    let major = release.map(|r| r.split('.').next().unwrap_or("").parse::<u32>().ok());
    match (device, arch) {
        (_, "armhf") => Some(false),
        ("engine", "arm64") => match major {
            None => Some(true),
            Some(m) => (m? >= 5).then_some(true),
        },
        ("mpc", "arm64") => match major {
            None => Some(true),
            Some(m) => (m? >= 3).then_some(true),
        },
        ("mpc-sample", "arm64") => Some(true),
        _ => None,
    }
}

/// Whether an application that needs what `needs` says runs once QEMU starts:
/// yes, no or unknown, and why when it is not yes.
fn application(
    starts: bool,
    accel: &str,
    needs: Option<bool>,
    lse: Option<bool>,
) -> (&'static str, Option<&'static str>) {
    match (starts, accel, needs, lse) {
        (false, ..) => ("no", Some("QEMU does not start")),
        // TCG's CPU models that run these guests have the instructions.
        (_, "tcg", ..) | (_, _, Some(false), _) | (_, _, Some(true), Some(true)) => ("yes", None),
        (_, _, Some(true), Some(false)) => ("no", Some(NO_LSE)),
        (_, _, Some(true), None) => ("unknown", Some("this CPU's features could not be read")),
        (_, _, None, Some(true)) => ("yes", None),
        (_, _, None, _) => (
            "unknown",
            Some("not known whether it needs LSE atomics, which this CPU lacks"),
        ),
    }
}

fn guest(arch: &str, accel: &str, registry: &Registry, root: PathBuf, host: &dyn Host, lse: Option<bool>) -> Value {
    // As run_instance.sh would from this shell, whose QEMU_BIN and BUILD_DIR
    // choose the binary, but for the accelerator, which is the question.
    let mut caller_env: BTreeMap<String, String> = ["QEMU_BIN", "BUILD_DIR"]
        .iter()
        .filter_map(|k| Some((k.to_string(), std::env::var(k).ok()?)))
        .collect();
    for (k, v) in [("ARCH", arch), ("ACCEL", accel), ("DISPLAY_MODE", "none")] {
        caller_env.insert(k.into(), v.into());
    }
    let req = LaunchRequest {
        repo_root: root,
        caller_env,
        ..Default::default()
    };
    let qemu = launch::resolve(&EnvFile::default(), &req, host).qemu;
    let start = guest_starts(&qemu, host, START_DEADLINE);
    // The entry's own answer is for the family's current firmware that is
    // built for the RK3588, which on arm64 is all but HeadRush.
    let (runs, why) = application(start.starts, accel, needs_lse("engine", arch, None), lse);
    let families: Vec<Value> = registry
        .families
        .iter()
        .filter(|f| f.arch == arch)
        .map(|f| {
            let (runs, why) = application(start.starts, accel, needs_lse(&f.family, arch, None), lse);
            json!({ "family": f.family, "application": runs, "application_reason": why })
        })
        .collect();
    json!({
        "arch": arch,
        "accel": accel,
        "qemu": qemu.binary.as_ref().map(|b| host.find_executable(&b.value).unwrap_or_else(|| b.value.clone().into())),
        "qemu_version": start.qemu_version,
        "machine": qemu.machine,
        "cpu": qemu.cpu.value,
        "starts": start.starts,
        "reason": start.reason,
        "application": runs,
        "application_reason": why,
        "families": families,
    })
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Cpu {
    model: Option<String>,
    count: usize,
    /// arm64 only, and only what every core has. An x86 host's list is long
    /// and decides nothing here.
    features: Option<Vec<String>>,
}

fn core_name(implementer: &str, part: &str) -> Option<&'static str> {
    if implementer != "0x41" {
        return None;
    }
    Some(match part {
        "0xd03" => "Cortex-A53",
        "0xd04" => "Cortex-A35",
        "0xd05" => "Cortex-A55",
        "0xd07" => "Cortex-A57",
        "0xd08" => "Cortex-A72",
        "0xd09" => "Cortex-A73",
        "0xd0a" => "Cortex-A75",
        "0xd0b" => "Cortex-A76",
        "0xd0c" => "Neoverse-N1",
        "0xd0d" => "Cortex-A77",
        "0xd40" => "Neoverse-V1",
        "0xd41" => "Cortex-A78",
        "0xd44" => "Cortex-X1",
        "0xd46" => "Cortex-A510",
        "0xd47" => "Cortex-A710",
        "0xd48" => "Cortex-X2",
        "0xd49" => "Neoverse-N2",
        "0xd4d" => "Cortex-A715",
        "0xd4e" => "Cortex-X3",
        "0xd4f" => "Neoverse-V2",
        "0xd80" => "Cortex-A520",
        "0xd81" => "Cortex-A720",
        "0xd82" => "Cortex-X4",
        _ => return None,
    })
}

fn parse_cpuinfo(text: &str) -> Cpu {
    let mut cpu = Cpu::default();
    let mut models: Vec<String> = Vec::new();
    let mut implementer = "";
    for (key, value) in text.lines().filter_map(|l| l.split_once(':')) {
        let value = value.trim();
        let model = match key.trim() {
            "processor" => {
                cpu.count += 1;
                continue;
            }
            "Features" => {
                let mine: Vec<String> = value.split_whitespace().map(str::to_string).collect();
                match &mut cpu.features {
                    Some(all) => all.retain(|f| mine.contains(f)),
                    None => cpu.features = Some(mine),
                }
                continue;
            }
            "CPU implementer" => {
                implementer = value;
                continue;
            }
            "CPU part" => core_name(implementer, value)
                .map_or_else(|| format!("implementer {implementer} part {value}"), str::to_string),
            "model name" => value.to_string(),
            _ => continue,
        };
        // One name per kind of core, for big.LITTLE.
        if !models.contains(&model) {
            models.push(model);
        }
    }
    cpu.model = (!models.is_empty()).then(|| models.join(" + "));
    cpu
}

fn sysctl(host: &dyn Host, key: &str) -> Option<String> {
    let bin = host
        .find_executable("sysctl")
        .or_else(|| host.find_executable("/usr/sbin/sysctl"))?;
    let out = run_query(&bin, &["-n", key], Duration::from_secs(5))?;
    Some(out.trim().to_string()).filter(|s| !s.is_empty())
}

fn read_cpu(host: &dyn Host) -> Cpu {
    if host.os() != "Darwin" {
        return parse_cpuinfo(&std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default());
    }
    Cpu {
        model: sysctl(host, "machdep.cpu.brand_string"),
        count: sysctl(host, "hw.ncpu").and_then(|n| n.parse().ok()).unwrap_or(0),
        // Named as Linux names it.
        features: sysctl(host, "hw.optional.arm.FEAT_LSE")
            .map(|v| if v == "1" { vec!["atomics".into()] } else { Vec::new() }),
    }
}

/// Whether every core has LSE atomics, None when the CPU does not say.
pub fn has_lse(host: &dyn Host) -> Option<bool> {
    let f = read_cpu(host).features?;
    Some(f.iter().any(|f| f == "atomics"))
}

pub fn memory_bytes(host: &dyn Host) -> Option<u64> {
    memory(host)["total_bytes"].as_u64()
}

fn memory(host: &dyn Host) -> Value {
    if host.os() == "Darwin" {
        let total = sysctl(host, "hw.memsize").and_then(|n| n.parse::<u64>().ok());
        return json!({ "total_bytes": total, "available_bytes": null, "swap_bytes": null });
    }
    let text = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let field = |name: &str| meminfo(&text, name);
    json!({
        "total_bytes": field("MemTotal"),
        "available_bytes": field("MemAvailable"),
        "swap_bytes": field("SwapTotal"),
    })
}

fn meminfo(text: &str, name: &str) -> Option<u64> {
    let value = text.lines().find_map(|l| l.strip_prefix(name)?.strip_prefix(':'))?;
    value
        .trim()
        .strip_suffix("kB")?
        .trim()
        .parse::<u64>()
        .ok()?
        .checked_mul(1024)
}

/// PRETTY_NAME, as os-release quotes it.
fn pretty_name(text: &str) -> Option<String> {
    let v = text.lines().find_map(|l| l.strip_prefix("PRETTY_NAME="))?.trim();
    let v = v.trim_matches(|c| c == '"' || c == '\'');
    (!v.is_empty()).then(|| v.to_string())
}

fn uname() -> (String, String) {
    // SAFETY: uname fills a caller-owned struct and the fields are NUL-terminated.
    unsafe {
        let mut u: libc::utsname = std::mem::zeroed();
        if libc::uname(&mut u) != 0 {
            return Default::default();
        }
        let field = |f: &[libc::c_char]| std::ffi::CStr::from_ptr(f.as_ptr()).to_string_lossy().into_owned();
        (field(&u.nodename), field(&u.release))
    }
}

/// Whether logind ends a user's processes with the last session, a detached
/// QEMU among them. None without a logind to ask.
fn kill_user_processes(host: &dyn Host) -> Option<bool> {
    let answer = run_query(
        &host.find_executable("busctl")?,
        &[
            "get-property",
            "org.freedesktop.login1",
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
            "KillUserProcesses",
        ],
        Duration::from_secs(3),
    )?;
    match answer.trim() {
        "b true" => Some(true),
        "b false" => Some(false),
        _ => None,
    }
}

/// What this machine is and which guests it can run. Reads, and starts each
/// QEMU for a moment.
pub fn probe(repo: Option<&Repo>, registry: &Registry) -> Value {
    let host = RealHost::new(true);
    let (hostname, release) = uname();
    let os_name = ["/etc/os-release", "/usr/lib/os-release"]
        .iter()
        .find_map(|p| pretty_name(&std::fs::read_to_string(p).ok()?));
    let cpu = read_cpu(&host);
    let lse = cpu.features.as_ref().map(|f| f.iter().any(|f| f == "atomics"));
    let disk = repo.map(|r| {
        let build = r.root.join("build");
        let path = if build.is_dir() { build } else { r.root.clone() };
        let space = store::space(&path).ok();
        json!({ "path": path, "free_bytes": space.map(|s| s.0), "total_bytes": space.map(|s| s.1) })
    });
    // Without a checkout there is no QEMU of its own to find.
    let root = repo.map_or_else(|| PathBuf::from("/nonexistent"), |r| r.root.clone());
    let mut guests = Vec::new();
    for arch in ARCHES {
        for accel in ACCELS {
            guests.push(guest(arch, accel, registry, root.clone(), &host, lse));
        }
    }
    json!({
        "qengine_version": QENGINE_VERSION,
        "api_version": API_VERSION,
        "hostname": hostname,
        "os": { "sysname": host.os(), "release": release, "name": os_name },
        "machine": host.machine(),
        "cpu": { "model": cpu.model, "count": cpu.count, "features": cpu.features },
        "memory": memory(&host),
        "disk": disk,
        "kvm": { "present": std::path::Path::new("/dev/kvm").exists(), "accessible": host.kvm_accessible() },
        "kill_user_processes": kill_user_processes(&host),
        "dumpe2fs": launch::e2fs_tool(&host, "dumpe2fs").is_some(),
        "qemu_img": host.find_executable("qemu-img").is_some(),
        "guests": guests,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::FixedHost;
    use crate::launch::{Source, Sourced};
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    /// A directory of its own, removed with it.
    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Dir {
            let d = std::env::temp_dir().join(format!("qengine-probe-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir(&d).unwrap();
            Dir(d)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn start(dir: &Path, script: &str, timeout: Duration) -> Start {
        let bin = dir.join("qemu-system-aarch64");
        // Written by a child, so that no other test's fork holds it open for
        // writing when it is run.
        let mut sh = Command::new("/bin/sh")
            .args(["-c", "cat > \"$1\"", "sh"])
            .arg(&bin)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let text = format!("#!/bin/sh\ncd '{}'\n{script}", dir.display());
        sh.stdin.take().unwrap().write_all(text.as_bytes()).unwrap();
        assert!(sh.wait().unwrap().success());
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let word = |v: &str| Sourced {
            value: v.to_string(),
            source: Source::Derived,
        };
        let plan = QemuPlan {
            binary: Some(word("qemu-system-aarch64")),
            binary_exists: true,
            machine: "virt,highmem=off".into(),
            accel: word("kvm"),
            cpu: word("host,aarch64=off"),
            mem: word("2048"),
            smp: word("4"),
        };
        let host = FixedHost {
            executables: [("qemu-system-aarch64".to_string(), bin)].into(),
            ..Default::default()
        };
        guest_starts(&plan, &host, timeout)
    }

    const GREETING: &str = r#"echo '{"QMP": {"version": {"qemu": {"micro": 2, "minor": 1, "major": 10}}}}'"#;

    #[test]
    fn a_qemu_that_answers_and_quits_starts() {
        let d = Dir::new("starts");
        let script = format!(
            "printf '%s\\n' \"$*\" > args\n{GREETING}\nread a; read b; echo \"$a$b\" > asked\n\
             echo '{{\"return\": {{}}}}'; echo '{{\"event\": \"SHUTDOWN\"}}'; echo '{{\"return\": {{}}}}'"
        );
        let s = start(&d.0, &script, Duration::from_secs(20));
        assert_eq!(s.reason, None);
        assert_eq!((s.starts, s.qemu_version.as_deref()), (true, Some("10.1.2")));
        assert_eq!(
            std::fs::read_to_string(d.0.join("args")).unwrap().trim(),
            "-machine virt,highmem=off -accel kvm -cpu host,aarch64=off -S -nodefaults -display none -m 128 -qmp stdio"
        );
        let asked = std::fs::read_to_string(d.0.join("asked")).unwrap();
        assert!(asked.contains("qmp_capabilities") && asked.contains("quit"), "{asked}");
    }

    #[test]
    fn a_refusal_is_told_in_qemus_words() {
        let d = Dir::new("refused");
        let s = start(
            &d.0,
            "echo 'qemu: -accel kvm: invalid accelerator kvm' >&2; exit 1",
            Duration::from_secs(20),
        );
        assert!(!s.starts);
        assert_eq!(s.reason.as_deref(), Some("qemu: -accel kvm: invalid accelerator kvm"));
        // An exit of 0 that never spoke QMP is not a start either.
        assert!(!start(&d.0, "exit 0", Duration::from_secs(20)).starts);
        let s = start(
            &d.0,
            &format!("{GREETING}\necho '{{\"error\": {{\"desc\": \"no\"}}}}'"),
            Duration::from_secs(20),
        );
        assert_eq!((s.starts, s.reason.as_deref()), (false, Some("no")));
    }

    #[test]
    fn one_that_hangs_is_killed_with_its_children() {
        let d = Dir::new("hangs");
        let script = format!("{GREETING}\nsleep 600 & echo $! > child\necho $$ > self\nwait");
        let s = start(&d.0, &script, Duration::from_secs(2));
        assert!(!s.starts);
        assert!(s.reason.unwrap().contains("did not answer"));
        for f in ["self", "child"] {
            let pid: i32 = std::fs::read_to_string(d.0.join(f)).unwrap().trim().parse().unwrap();
            let until = Instant::now() + Duration::from_secs(5);
            // Whoever adopts the grandchild reaps it when it gets to it.
            while crate::process::identify(pid).is_some_and(|p| crate::process::alive(&p)) {
                assert!(Instant::now() < until, "{f} {pid} is still running");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    #[test]
    fn families_that_need_lse() {
        assert_eq!(needs_lse("engine", "arm64", Some("5.3.0")), Some(true));
        assert_eq!(needs_lse("engine", "arm64", None), Some(true));
        assert_eq!(needs_lse("engine", "arm64", Some("4.6.0")), None);
        assert_eq!(needs_lse("engine", "arm64", Some("beta")), None);
        assert_eq!(needs_lse("engine", "armhf", Some("5.3.0")), Some(false));
        assert_eq!(needs_lse("mpc", "arm64", Some("3.11.0")), Some(true));
        assert_eq!(needs_lse("mpc-sample", "arm64", Some("1.4.0")), Some(true));
        assert_eq!(needs_lse("headrush", "arm64", None), None);
    }

    #[test]
    fn an_application_is_judged_apart_from_the_start() {
        let word = |starts, accel, needs, lse| application(starts, accel, needs, lse).0;
        assert_eq!(application(true, "kvm", Some(true), Some(false)), ("no", Some(NO_LSE)));
        assert_eq!(word(true, "kvm", Some(true), Some(true)), "yes");
        assert_eq!(word(true, "kvm", Some(true), None), "unknown");
        assert_eq!(word(true, "kvm", None, Some(false)), "unknown");
        assert_eq!(word(true, "kvm", Some(false), Some(false)), "yes");
        assert_eq!(word(true, "tcg", Some(true), Some(false)), "yes");
        assert_eq!(word(false, "tcg", Some(true), Some(true)), "no");
    }

    #[test]
    fn cpuinfo() {
        let core = |n: u32, features: &str, part: &str| {
            format!("processor\t: {n}\nFeatures\t: {features}\nCPU implementer\t: 0x41\nCPU part\t: {part}\n\n")
        };
        // A Pi 4, without atomics.
        let pi4 =
            parse_cpuinfo(&(core(0, "fp asimd crc32 cpuid", "0xd08") + &core(1, "fp asimd crc32 cpuid", "0xd08")));
        assert_eq!((pi4.model.as_deref(), pi4.count), (Some("Cortex-A72"), 2));
        assert!(!pi4.features.unwrap().contains(&"atomics".to_string()));
        // What only some cores have cannot be counted on.
        let mixed = parse_cpuinfo(&(core(0, "fp atomics sve", "0xd05") + &core(1, "fp atomics", "0xd0b")));
        assert_eq!(mixed.model.as_deref(), Some("Cortex-A55 + Cortex-A76"));
        assert_eq!(mixed.features.unwrap(), ["fp", "atomics"]);
        let x86 = parse_cpuinfo("processor\t: 0\nmodel name\t: Some CPU\nflags\t\t: fpu\n");
        assert_eq!((x86.model.as_deref(), x86.features), (Some("Some CPU"), None));
    }

    #[test]
    fn small_files() {
        assert_eq!(
            meminfo("MemTotal:  2048 kB\nMemTotalX: 1 kB\n", "MemTotal"),
            Some(2 << 20)
        );
        assert_eq!(meminfo("", "MemTotal"), None);
        assert_eq!(
            pretty_name("NAME=a\nPRETTY_NAME=\"Debian 13\"\n").as_deref(),
            Some("Debian 13")
        );
    }
}
