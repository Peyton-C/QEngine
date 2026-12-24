//! Compiles in the Git revision this qengine is built from, and whether the
//! checkout had changes then, as the runtime's half of a session's identity
//! (identity::runtime_build). A build's own revision is in its manifest and is
//! never read from here. Without Git, or outside a checkout, both are left
//! unset and reported as unknown.

use std::path::Path;
use std::process::Command;

fn git(root: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn main() {
    // A build in a container has no repository to ask, so whoever starts it says
    // (scripts/remote/setup_host.sh).
    let told = |key: &str| {
        println!("cargo:rerun-if-env-changed={key}");
        std::env::var(key).ok()
    };
    let (said_rev, said_dirty) = (told("QENGINE_BUILD_REVISION"), told("QENGINE_BUILD_DIRTY"));
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let rev = git(&root, &["rev-parse", "--verify", "HEAD"]).map(|s| s.trim().to_string());
    let dirty = rev
        .as_ref()
        .and_then(|_| git(&root, &["status", "--porcelain", "--untracked-files=normal"]))
        .map(|s| if s.trim().is_empty() { "0" } else { "1" });
    let (rev, dirty) = match said_rev {
        Some(rev) => (Some(rev), said_dirty),
        None => (rev, dirty.map(str::to_string)),
    };
    println!("cargo:rustc-env=QENGINE_GIT_REVISION={}", rev.unwrap_or_default());
    println!("cargo:rustc-env=QENGINE_GIT_DIRTY={}", dirty.unwrap_or_default());
    // Again when the commit, the index or anything the CLI is made of or runs
    // changes. Git names its own files, since in a worktree .git is a file.
    // build/ is never watched: it is not part of the checkout.
    let git_paths = ["HEAD", "index", "refs"]
        .iter()
        .filter_map(|p| git(&root, &["rev-parse", "--path-format=absolute", "--git-path", p]))
        .map(|p| std::path::PathBuf::from(p.trim()));
    let tree = ["crates", "scripts", "shims", "Cargo.toml", "Cargo.lock"].map(|p| root.join(p));
    for path in git_paths.chain(tree) {
        if path.exists() {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
}
