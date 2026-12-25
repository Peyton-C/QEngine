//! A throwaway QEngine root for the CLI's tests: the real scripts/qemu and
//! registry, fixture instances from tests/fixtures, and stub QEMU and dumpe2fs
//! binaries first on PATH, so the launcher runs for real and boots nothing.

#![allow(dead_code)]

use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

pub const DEFAULT_UUID: &str = "7c54c072-43bb-4669-b51d-01df187ce540";

pub fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

pub fn qengine() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_qengine"))
}

pub fn fake_superblock(uuid: &str) -> Vec<u8> {
    qengine_core::ext4::fake_superblock(uuid)
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for e in fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        if e.file_type().unwrap().is_file() {
            fs::copy(e.path(), to.join(e.file_name())).unwrap();
        }
    }
}

pub struct Root {
    pub dir: tempfile::TempDir,
    pub marker: PathBuf,
}

impl Root {
    pub fn new() -> Root {
        // Short, so unix socket paths under it stay within sun_path on macOS.
        let dir = tempfile::Builder::new().prefix("qe").tempdir_in("/tmp").unwrap();
        let root = dir.path().canonicalize().unwrap();
        let repo = repo();
        copy_dir(&repo.join("scripts/qemu"), &root.join("scripts/qemu"));
        copy_dir(
            &repo.join("scripts/build_scripts/registry"),
            &root.join("scripts/build_scripts/registry"),
        );
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let support = repo.join("crates/qengine-cli/tests/support");
        fs::copy(support.join("fake-qemu"), bin.join("qemu-system-aarch64")).unwrap();
        fs::copy(support.join("dumpe2fs"), bin.join("dumpe2fs")).unwrap();
        for f in [
            "fake_qmp.py",
            "fake_input.py",
            "fake_qcow.py",
            "fake_guest.py",
            "qemu-img",
        ] {
            fs::copy(support.join(f), bin.join(f)).unwrap();
        }
        fs::copy(support.join("ssh"), bin.join("ssh")).unwrap();
        let build = root.join("build");
        fs::create_dir_all(build.join("instances")).unwrap();
        for f in [
            "vmlinuz-generic-arm64",
            "initrd-generic-arm64",
            "vmlinuz-generic-armhf",
            "initrd-generic-armhf",
            "vmlinuz-debian-armhf",
        ] {
            fs::write(build.join(f), b"kernel").unwrap();
        }
        fs::write(
            build.join("vmlinuz-generic-armhf.info"),
            "KERNEL_DISTRO=ubuntu\nKERNEL_HDA=1\n",
        )
        .unwrap();
        let marker = root.join("PWNED");
        Root { dir, marker }
    }

    pub fn path(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap()
    }

    pub fn instance_dir(&self, name: &str) -> PathBuf {
        self.path().join("build/instances").join(name)
    }

    /// Lay out a fixture as an instance. Returns its directives.
    pub fn add_fixture(&self, fixture: &str, name: &str) -> BTreeMap<String, String> {
        let src = repo().join("crates/qengine-cli/tests/fixtures").join(fixture);
        let dir = self.instance_dir(name);
        fs::create_dir_all(&dir).unwrap();
        let mut directives = BTreeMap::new();
        let env = src.join("instance.env");
        if !env.exists() {
            return directives;
        }
        let text = fs::read_to_string(env)
            .unwrap()
            .replace("@DIR@", &dir.display().to_string())
            .replace("@BUILD@", &self.path().join("build").display().to_string())
            .replace("@MARKER@", &self.marker.display().to_string());
        for line in text.lines() {
            if let Some(d) = line.strip_prefix("#! ") {
                let (k, v) = d.split_once(':').unwrap_or((d, ""));
                directives.insert(k.trim().to_string(), v.trim().to_string());
            }
        }
        let uuid = directives.get("uuid").cloned().unwrap_or(DEFAULT_UUID.into());
        for f in directives
            .get("files")
            .map(|s| s.split_whitespace().collect::<Vec<_>>())
            .unwrap_or_default()
        {
            match f {
                "rootfs.img" => fs::write(dir.join(f), fake_superblock(&uuid)).unwrap(),
                ".rootfs.complete" => fs::write(dir.join(f), b"").unwrap(),
                other => fs::write(dir.join(other), b"disk").unwrap(),
            }
        }
        fs::write(dir.join("instance.env"), text).unwrap();
        directives
    }

    pub fn base_env(&self) -> BTreeMap<String, String> {
        let mut env = BTreeMap::new();
        env.insert(
            "PATH".into(),
            format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", self.path().join("bin").display()),
        );
        env.insert("HOME".into(), self.path().display().to_string());
        env
    }

    fn command(&self, program: &Path, env: &BTreeMap<String, String>) -> Command {
        let mut c = Command::new(program);
        c.env_clear().envs(self.base_env()).envs(env);
        c
    }

    /// run_instance.sh with the stub QEMU: Ok(argv) when it reached exec.
    pub fn run_launcher(
        &self,
        name: &str,
        args: &[&str],
        env: &BTreeMap<String, String>,
    ) -> Result<Vec<String>, String> {
        let argv_file = self.path().join(format!("argv-{name}"));
        let _ = fs::remove_file(&argv_file);
        let mut env = env.clone();
        env.insert("FAKE_QEMU_ARGV".into(), argv_file.display().to_string());
        let out = self
            .command(Path::new("/bin/bash"), &env)
            .arg(self.path().join("scripts/qemu/run_instance.sh"))
            .args(["--name", name])
            .args(args)
            .output()
            .unwrap();
        if !out.status.success() || !argv_file.exists() {
            return Err(format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ));
        }
        let raw = fs::read(&argv_file).unwrap();
        Ok(raw
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect())
    }

    pub fn qengine(&self, args: &[&str], env: &BTreeMap<String, String>) -> Output {
        let mut c = self.command(&qengine(), env);
        c.arg("--root").arg(self.path()).args(args);
        c.output().unwrap()
    }

    /// One JSON document from stdout, or a panic naming what came instead.
    pub fn qengine_json(&self, args: &[&str], env: &BTreeMap<String, String>) -> (i32, Value) {
        // First, so it stays a qengine flag in front of an exec's `--`.
        let mut all = vec!["--json"];
        all.extend_from_slice(args);
        let out = self.qengine(&all, env);
        let stdout = String::from_utf8(out.stdout).unwrap();
        assert_eq!(
            stdout.lines().count(),
            1,
            "expected one line of JSON, got: {stdout}\nstderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let v: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("not JSON ({e}): {stdout}"));
        (out.status.code().unwrap_or(-1), v)
    }
}

/// Every file under a directory with its size, mode and modification time, and
/// the contents of small ones, to show a command changed nothing.
pub fn snapshot(dir: &Path) -> BTreeMap<PathBuf, (u64, u32, i64, i64, Vec<u8>)> {
    use std::os::unix::fs::MetadataExt;
    let mut out = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            let m = fs::symlink_metadata(&p).unwrap();
            if m.is_dir() {
                stack.push(p.clone());
            }
            let content = if m.is_file() && m.len() < 65536 {
                fs::read(&p).unwrap()
            } else {
                Vec::new()
            };
            out.insert(p, (m.len(), m.mode(), m.mtime(), m.mtime_nsec(), content));
        }
    }
    out
}

/// A scratch root whose QEMU is the stand-in, with session state and sockets
/// kept inside it.
pub struct S {
    pub root: Root,
    pub env: BTreeMap<String, String>,
}

impl S {
    pub fn new() -> S {
        let root = Root::new();
        let mut env = BTreeMap::new();
        env.insert("FAKE_QEMU_SERVE".to_string(), "1".to_string());
        env.insert(
            "QENGINE_STATE_DIR".into(),
            root.path().join("state").display().to_string(),
        );
        env.insert("XDG_RUNTIME_DIR".into(), root.path().join("run").display().to_string());
        S { root, env }
    }

    pub fn with(&self, extra: &[(&str, &str)]) -> BTreeMap<String, String> {
        let mut e = self.env.clone();
        for (k, v) in extra {
            e.insert(k.to_string(), v.to_string());
        }
        e
    }

    /// A fixture on ports free right now, so tests, and other runs of them,
    /// never share host ports. Returns the SSH and VNC ports.
    pub fn instance(&self, name: &str) -> (u16, u16) {
        self.root.add_fixture("modern-arm64", name);
        let (ssh, vnc) = (free_port(), free_port());
        let p = self.root.instance_dir(name).join("instance.env");
        let text = std::fs::read_to_string(&p)
            .unwrap()
            .replace("SSH_PORT=2250", &format!("SSH_PORT={ssh}"))
            .replace("VNC_DISPLAY=50", &format!("VNC_DISPLAY={}", vnc - 5900))
            .replace("DISPLAY_MODE=egl-vnc", "DISPLAY_MODE=vnc");
        std::fs::write(p, text).unwrap();
        (ssh, vnc)
    }

    pub fn q(&self, args: &[&str]) -> (i32, Value) {
        self.root.qengine_json(args, &self.env)
    }

    pub fn q_env(&self, args: &[&str], env: &BTreeMap<String, String>) -> (i32, Value) {
        self.root.qengine_json(args, env)
    }

    pub fn lock(&self, name: &str) -> PathBuf {
        self.root.instance_dir(name).join(".run.lock")
    }
}

impl Drop for S {
    fn drop(&mut self) {
        // Never leave a stand-in running.
        let (_, list) = self.q(&["session", "list"]);
        for s in list["result"]["sessions"].as_array().into_iter().flatten() {
            if let Some(id) = s["id"].as_str() {
                self.root
                    .qengine_json(&["stop", id, "--force", "--timeout", "5"], &self.env);
            }
        }
    }
}

/// A stream nobody reads, as stdout is after `| head` has gone.
#[allow(dead_code)]
pub fn unread() -> std::process::Stdio {
    let (ours, _) = std::os::unix::net::UnixStream::pair().unwrap();
    std::os::fd::OwnedFd::from(ours).into()
}

/// A port below every OS's ephemeral range, so nothing hands it out meanwhile,
/// starting from a block chosen by PID so concurrent test runs stay apart.
pub fn free_port() -> u16 {
    use std::sync::atomic::{AtomicU16, Ordering};
    static NEXT: AtomicU16 = AtomicU16::new(0);
    let base = (std::process::id() % 200) as u16 * 50;
    loop {
        let port = 20000 + (base + NEXT.fetch_add(1, Ordering::SeqCst)) % 10000;
        // Asked by connecting: a listener made to find out can outlive this
        // call in a child another test is forking, and the port is then taken
        // when the caller binds it.
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
            return port;
        }
    }
}

pub fn locked(path: &std::path::Path) -> bool {
    use std::os::fd::AsRawFd;
    let Ok(f) = std::fs::File::open(path) else { return false };
    // SAFETY: flock on an open descriptor.
    let got = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
    if got {
        unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_UN) };
    }
    !got
}
