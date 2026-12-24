//! Running requests on another host over ssh.
//!
//! The execution host's own qengine does everything a session needs: it owns
//! the locks, records, leases and processes. This side carries a request
//! there as data, passes the result back, and copies instances and collected
//! files. `client` is this side, `serve` the hidden `__remote` command there,
//! `wire` what they say to each other, `push` the copying of instances and
//! `tunnel` a loopback port here for one of a session's there.

pub mod client;
pub mod push;
pub mod serve;
pub mod tunnel;
pub mod wire;

use crate::error::{Error, Result};
use crate::session;
use std::fmt;

/// Where setup_host.sh puts the runtime unless told otherwise. Not ~/qengine,
/// which is the Pi chroot's and scripts/test's.
pub const DEFAULT_ROOT: &str = "~/qengine-host";

/// An ssh destination that cannot be anything else: `[user@]name`, each part
/// starting with a letter or digit, so it is never an option, a path, a percent
/// token of ssh_config or a word a shell would split. An IPv6 address needs an
/// alias in ssh_config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Host(String);

impl Host {
    pub fn parse(s: &str) -> Result<Host> {
        let part = |p: &str| {
            p.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
                && p.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        };
        let ok = s.len() <= 255
            && match s.split_once('@') {
                Some((user, name)) => part(user) && part(name),
                None => part(s),
            };
        if ok {
            return Ok(Host(s.to_string()));
        }
        Err(Error::invalid(
            "invalid_host",
            format!("{s:?} is not a host; use an ssh alias or [user@]name of letters, digits, '.', '_' and '-'"),
        ))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// A session of this host, as later commands take it.
    pub fn reference(&self, id: &str) -> String {
        format!("{}:{id}", self.0)
    }
}

impl fmt::Display for Host {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// `HOST:ID` taken apart, or None for anything without a colon, which is a
/// session of this host. No session ID ever had one.
pub fn parse_reference(s: &str) -> Result<Option<(Host, String)>> {
    let Some((host, id)) = s.rsplit_once(':') else {
        return Ok(None);
    };
    session::check_id(id).map_err(|_| {
        Error::invalid(
            "invalid_session_id",
            format!("{s:?} is neither a session ID nor HOST:ID"),
        )
    })?;
    Ok(Some((Host::parse(host)?, id.to_string())))
}

/// The root on the host, `$QENGINE_REMOTE_ROOT` or the default. It is the one
/// part of the remote command that varies, and goes to a login shell of any
/// kind unquoted so that `~` works, so it holds nothing a shell would act on.
pub fn root() -> Result<String> {
    let root = match std::env::var("QENGINE_REMOTE_ROOT") {
        Ok(r) if !r.is_empty() => r,
        _ => return Ok(DEFAULT_ROOT.to_string()),
    };
    check_root(&root)?;
    Ok(root)
}

pub fn check_root(root: &str) -> Result<()> {
    let rest = root.strip_prefix("~/").or_else(|| root.strip_prefix('/'));
    let ok = rest.is_some_and(|r| {
        r.split('/')
            .all(|c| !c.is_empty() && c != "." && c != ".." && !c.starts_with('-'))
            && r.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b))
    });
    if ok {
        return Ok(());
    }
    Err(Error::invalid(
        "invalid_remote_root",
        format!(
            "{root:?} is not a directory qengine takes on a host; use ~/NAME or /PATH of letters, digits, '.', '_' and '-'"
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts() {
        for ok in ["qengine-1", "pi@10.0.0.2", "a", "user.name@host_1.local", "10.0.0.2"] {
            assert_eq!(Host::parse(ok).unwrap().as_str(), ok);
        }
        for bad in [
            "",
            "-oProxyCommand=id",
            "a b",
            "a;b",
            "$(id)",
            "`id`",
            "a@-b",
            "-a@b",
            "@b",
            "a@",
            "a@b@c",
            "::1",
            "[::1]",
            "a/b",
            "%h",
            "a\nb",
            "a'b",
            "ssh://a",
            ".a",
            "é",
        ] {
            assert_eq!(Host::parse(bad).unwrap_err().code, "invalid_host", "{bad:?}");
        }
        assert!(Host::parse(&"a".repeat(256)).is_err());
    }

    #[test]
    fn references() {
        assert_eq!(parse_reference("abcdefgh23").unwrap(), None);
        let (h, id) = parse_reference("pi@qengine-1:abcdefgh23").unwrap().unwrap();
        assert_eq!((h.as_str(), id.as_str()), ("pi@qengine-1", "abcdefgh23"));
        assert_eq!(h.reference(&id), "pi@qengine-1:abcdefgh23");
        for (bad, code) in [
            ("qengine-1:", "invalid_session_id"),
            ("qengine-1:ABCDEFGH23", "invalid_session_id"),
            ("qengine-1:abcdefgh23 ", "invalid_session_id"),
            ("qengine-1:../../../x", "invalid_session_id"),
            (":abcdefgh23", "invalid_host"),
            ("-oX=y:abcdefgh23", "invalid_host"),
            ("a:b:abcdefgh23", "invalid_host"),
        ] {
            assert_eq!(parse_reference(bad).unwrap_err().code, code, "{bad}");
        }
    }

    #[test]
    fn roots() {
        for ok in ["~/qengine-host", "/srv/q.e_1/x", "~/.local/qengine"] {
            check_root(ok).unwrap();
        }
        for bad in [
            "", "~", "/", "~/", "~/a b", "~/a;id", "~/$(id)", "a", "~/../x", "/a/../b", "/a//b", "~bob/x", "~/-x",
            "/a\nb", "~/a'b",
        ] {
            assert!(check_root(bad).is_err(), "{bad:?}");
        }
    }
}
