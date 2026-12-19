//! Process identity that survives PID reuse.
//!
//! A session record names its supervisor and QEMU by PID and start time. A PID on
//! its own can belong to an unrelated process by the time a stale record is read,
//! so nothing is signalled unless the start time still matches.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcId {
    pub pid: i32,
    /// Opaque and only compared for equality: seconds and microseconds since the
    /// epoch on macOS, boot ID and clock ticks since boot on Linux.
    pub start: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exe: Option<PathBuf>,
}

#[cfg(target_os = "macos")]
pub fn start_time(pid: i32) -> Option<String> {
    // SAFETY: proc_pidinfo fills a caller-owned proc_bsdinfo of the given size.
    unsafe {
        let mut info: libc::proc_bsdinfo = std::mem::zeroed();
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        let n = libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            &mut info as *mut _ as *mut libc::c_void,
            size,
        );
        (n == size).then(|| format!("{}.{:06}", info.pbi_start_tvsec, info.pbi_start_tvusec))
    }
}

#[cfg(target_os = "macos")]
pub fn exe(pid: i32) -> Option<PathBuf> {
    let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: proc_pidpath writes at most the buffer's size.
    let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr() as *mut libc::c_void, buf.len() as u32) };
    if n <= 0 {
        return None;
    }
    buf.truncate(n as usize);
    Some(PathBuf::from(String::from_utf8_lossy(&buf).into_owned()))
}

#[cfg(target_os = "linux")]
pub fn start_time(pid: i32) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // comm can hold spaces and parentheses; the fields after the last ')' cannot.
    let rest = &stat[stat.rfind(')')? + 1..];
    let ticks = rest.split_whitespace().nth(19)?;
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap_or_default();
    Some(format!("{}:{ticks}", boot.trim()))
}

#[cfg(target_os = "linux")]
pub fn exe(pid: i32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/exe")).ok()
}

/// The live process's own argv.
#[cfg(target_os = "macos")]
pub fn argv(pid: i32) -> Option<Vec<String>> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut size: libc::size_t = 0;
    // SAFETY: the first call only asks for the size; the second fills a buffer
    // of that size.
    unsafe {
        if libc::sysctl(
            mib.as_mut_ptr(),
            3,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        ) != 0
        {
            return None;
        }
        let mut buf = vec![0u8; size];
        if libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buf.as_mut_ptr() as *mut libc::c_void,
            &mut size,
            std::ptr::null_mut(),
            0,
        ) != 0
        {
            return None;
        }
        buf.truncate(size);
        // argc, then the executable path, NUL padding, then argc strings.
        let argc = i32::from_ne_bytes(buf.get(..4)?.try_into().ok()?) as usize;
        let mut rest = &buf[4..];
        let end = rest.iter().position(|&b| b == 0)?;
        rest = &rest[end..];
        let start = rest.iter().position(|&b| b != 0)?;
        rest = &rest[start..];
        Some(
            rest.split(|&b| b == 0)
                .take(argc)
                .map(|a| String::from_utf8_lossy(a).into_owned())
                .collect(),
        )
    }
}

#[cfg(target_os = "linux")]
pub fn argv(pid: i32) -> Option<Vec<String>> {
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    Some(
        raw.split(|&b| b == 0)
            .filter(|a| !a.is_empty())
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect(),
    )
}

pub fn identify(pid: i32) -> Option<ProcId> {
    Some(ProcId {
        pid,
        start: start_time(pid)?,
        exe: exe(pid),
    })
}

/// Whether the process this names is still the one running under its PID.
pub fn alive(p: &ProcId) -> bool {
    p.pid > 0 && start_time(p.pid).is_some_and(|s| s == p.start) && !is_zombie(p.pid)
}

#[cfg(target_os = "linux")]
fn is_zombie(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| s.rfind(')').map(|i| s[i + 1..].trim_start().starts_with('Z')))
        .unwrap_or(false)
}

#[cfg(target_os = "macos")]
fn is_zombie(pid: i32) -> bool {
    // SAFETY: as in start_time.
    unsafe {
        let mut info: libc::proc_bsdinfo = std::mem::zeroed();
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        let n = libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            &mut info as *mut _ as *mut libc::c_void,
            size,
        );
        n == size && info.pbi_status == libc::SZOMB
    }
}

/// Signal the process only if it is still the one recorded. False when it has
/// gone or its PID now belongs to something else.
pub fn signal(p: &ProcId, sig: i32) -> bool {
    if !alive(p) {
        return false;
    }
    // SAFETY: kill() with a PID just confirmed to be the recorded process. The
    // window between the check and the call is the same one every PID-based
    // tool has; the start time narrows it to an exact reuse within it.
    unsafe { libc::kill(p.pid, sig) == 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifies_itself_and_not_a_stranger() {
        let me = identify(std::process::id() as i32).unwrap();
        assert!(alive(&me));
        let forged = ProcId {
            start: "0.000000".into(),
            ..me.clone()
        };
        assert!(!alive(&forged));
        assert!(!signal(&forged, 0));
        assert!(signal(&me, 0));
        let args = argv(me.pid).unwrap();
        assert!(args[0].contains("qengine_core") || args[0].contains("deps"), "{args:?}");
    }
}
