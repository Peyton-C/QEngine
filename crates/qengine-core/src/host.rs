//! What the launcher asks of the host: its OS and CPU, which executables PATH
//! finds, what the QEMU binary offers and whether KVM is usable.
//!
//! Behind a trait so launch resolution can be tested against fixed answers. The
//! real host runs `qemu-system-* -device help` and friends, the same read-only
//! queries display_modes.sh and arch_devices.sh make, and nothing else.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub trait Host {
    /// As `uname -s`: Darwin, Linux.
    fn os(&self) -> &str;
    /// As `uname -m`: arm64, aarch64, x86_64.
    fn machine(&self) -> &str;
    /// As Bash's `command -v`.
    fn find_executable(&self, name: &str) -> Option<PathBuf>;
    /// stdout of `<bin> <args>`, None when not probed or when it failed to run.
    fn qemu_help(&self, bin: &Path, args: &[&str]) -> Option<String>;
    /// Whether QEMU help was queried at all, so a missing answer can be told
    /// from a negative one.
    fn probes_qemu(&self) -> bool;
    fn kvm_accessible(&self) -> bool;
}

/// A QEMU binary and the arguments of one help query.
type QueryKey = (PathBuf, Vec<String>);

pub struct RealHost {
    os: String,
    machine: String,
    path: Option<OsString>,
    probe_qemu: bool,
    cache: RefCell<HashMap<QueryKey, Option<String>>>,
}

fn uname() -> (String, String) {
    // SAFETY: uname fills a caller-owned struct and the fields are NUL-terminated.
    unsafe {
        let mut u: libc::utsname = std::mem::zeroed();
        if libc::uname(&mut u) != 0 {
            return (String::new(), String::new());
        }
        let field = |f: &[libc::c_char]| std::ffi::CStr::from_ptr(f.as_ptr()).to_string_lossy().into_owned();
        (field(&u.sysname), field(&u.machine))
    }
}

impl RealHost {
    pub fn new(probe_qemu: bool) -> Self {
        let (os, machine) = uname();
        RealHost {
            os,
            machine,
            path: std::env::var_os("PATH"),
            probe_qemu,
            cache: RefCell::new(HashMap::new()),
        }
    }
}

pub fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        Ok(m) => m.is_file() && m.permissions().mode() & 0o111 != 0,
        Err(_) => false,
    }
}

/// `command -v` over an explicit PATH value.
pub fn which(name: &str, path: Option<&OsString>) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    if name.contains('/') {
        let p = PathBuf::from(name);
        return is_executable(&p).then_some(p);
    }
    for dir in std::env::split_paths(path?) {
        let dir = if dir.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            dir
        };
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Run a short query with a deadline, stdout only, as `$(cmd 2>/dev/null)`.
pub fn run_query(bin: &Path, args: &[&str], timeout: Duration) -> Option<String> {
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        std::io::Read::read_to_end(&mut stdout, &mut buf).ok();
        buf
    });
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if start.elapsed() < timeout => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let out = reader.join().ok()?;
    Some(String::from_utf8_lossy(&out).into_owned())
}

impl Host for RealHost {
    fn os(&self) -> &str {
        &self.os
    }

    fn machine(&self) -> &str {
        &self.machine
    }

    fn find_executable(&self, name: &str) -> Option<PathBuf> {
        which(name, self.path.as_ref())
    }

    fn qemu_help(&self, bin: &Path, args: &[&str]) -> Option<String> {
        if !self.probe_qemu {
            return None;
        }
        let key = (bin.to_path_buf(), args.iter().map(|s| s.to_string()).collect());
        if let Some(v) = self.cache.borrow().get(&key) {
            return v.clone();
        }
        let v = run_query(bin, args, Duration::from_secs(10));
        self.cache.borrow_mut().insert(key, v.clone());
        v
    }

    fn probes_qemu(&self) -> bool {
        self.probe_qemu
    }

    fn kvm_accessible(&self) -> bool {
        let path = c"/dev/kvm";
        // SAFETY: access() reads a NUL-terminated path and nothing else.
        unsafe { libc::access(path.as_ptr(), libc::R_OK | libc::W_OK) == 0 }
    }
}

/// Fixed answers, for tests and for describing another host.
#[derive(Debug, Clone, Default)]
pub struct FixedHost {
    pub os: String,
    pub machine: String,
    pub executables: HashMap<String, PathBuf>,
    /// Keyed by the args joined with spaces, "-device help".
    pub qemu_help: Option<HashMap<String, String>>,
    pub kvm: bool,
}

impl Host for FixedHost {
    fn os(&self) -> &str {
        &self.os
    }

    fn machine(&self) -> &str {
        &self.machine
    }

    fn find_executable(&self, name: &str) -> Option<PathBuf> {
        self.executables.get(name).cloned()
    }

    fn qemu_help(&self, _bin: &Path, args: &[&str]) -> Option<String> {
        self.qemu_help.as_ref()?.get(&args.join(" ")).cloned()
    }

    fn probes_qemu(&self) -> bool {
        self.qemu_help.is_some()
    }

    fn kvm_accessible(&self) -> bool {
        self.kvm
    }
}
