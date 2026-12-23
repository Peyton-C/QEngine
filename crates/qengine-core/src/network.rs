//! What a session's guest can reach: QEMU's user network as it has always been,
//! or an isolated one, and the host services either may be given.

use crate::error::{Error, Result};
use crate::session::StartOptions;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;
use std::path::Path;

/// Where a guest finds its host services: an address of QEMU's user network
/// that nothing else in it has. QEMU refuses 10.0.2.2, its own.
pub const GUEST_ADDRESS: &str = "10.0.2.100";

/// What isolation adds to QEMU's netdev; run_qemu.sh says why IPv6 goes too.
pub const RESTRICT: &str = ",restrict=on,ipv6=off";

/// The hidden command a host service's helper is, qengine's own.
pub const HELPER_COMMAND: &str = "__host-service";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// QEMU user networking: the guest reaches whatever the host does.
    #[default]
    Default,
    /// Nothing but the forwards into the guest and the host services.
    Isolated,
}

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Mode::Default => "default",
            Mode::Isolated => "isolated",
        }
    }
}

/// One service on the host the guest may connect to, through a helper process
/// a connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostService {
    pub guest_port: u16,
    /// GUEST_ADDRESS and the port, for whoever types it into the guest.
    pub guest: String,
    pub host_address: String,
    pub host_port: u16,
    pub loopback: bool,
    /// Whether something accepted a connection there when the session started.
    /// None where nobody looked, as in a plan.
    #[serde(default)]
    pub listening_at_start: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Network {
    pub mode: Mode,
    pub guest_address: String,
    pub host_services: Vec<HostService>,
    /// The mode came from the snapshot or the layer, not from this start.
    pub inherited: bool,
}

impl Default for Network {
    fn default() -> Network {
        Network {
            mode: Mode::Default,
            guest_address: GUEST_ADDRESS.into(),
            host_services: Vec::new(),
            inherited: false,
        }
    }
}

impl HostService {
    fn new(guest_port: u16, address: Ipv4Addr, host_port: u16) -> HostService {
        HostService {
            guest_port,
            guest: format!("{GUEST_ADDRESS}:{guest_port}"),
            host_address: address.to_string(),
            host_port,
            loopback: address.is_loopback(),
            listening_at_start: None,
        }
    }
}

/// A port as both the launcher and `--host-service` take it: plain digits, no
/// sign and no leading zero, not 0.
fn port(s: &str) -> Option<u16> {
    let plain = s.bytes().all(|b| b.is_ascii_digit()) && !s.starts_with('0');
    s.parse().ok().filter(|_| plain)
}

/// `--host-service tcp:GUEST_PORT:HOST_ADDR:HOST_PORT`. Everything that comes
/// out of it is a number written back by this, so nothing of the caller's text
/// reaches QEMU's option or the helper's command line.
pub fn parse_host_service(spec: &str, allow_remote: bool) -> Result<HostService> {
    let bad = |why: &str| {
        Error::invalid(
            "invalid_host_service",
            format!(
                "host service '{spec}' {why}; it is tcp:GUEST_PORT:HOST_ADDR:HOST_PORT, as tcp:8080:127.0.0.1:8080"
            ),
        )
    };
    let parts: Vec<&str> = spec.split(':').collect();
    if parts[0] == "udp" {
        return Err(Error::unsupported(
            "udp_host_service",
            format!("host service '{spec}' is udp; QEMU forwards only tcp connections from a guest"),
        ));
    }
    let ["tcp", guest_port, address, host_port] = parts[..] else {
        return Err(bad("does not have its four parts"));
    };
    let guest_port = port(guest_port).ok_or_else(|| bad("has no guest port from 1 to 65535"))?;
    let host_port = port(host_port).ok_or_else(|| bad("has no host port from 1 to 65535"))?;
    // A name would be looked up again by each connection, by then as something
    // else, and IPv6 is not what the helper's command line carries.
    let address: Ipv4Addr = address.parse().map_err(|_| bad("does not name an IPv4 address"))?;
    if address.is_unspecified() || address.is_multicast() || address.is_broadcast() {
        return Err(bad("names no single host"));
    }
    if !address.is_loopback() && !allow_remote {
        return Err(Error::invalid(
            "host_service_not_loopback",
            format!(
                "host service '{spec}' is on another machine or a public address of this one; pass --allow-remote-host-service to let the guest reach it"
            ),
        ));
    }
    Ok(HostService::new(guest_port, address, host_port))
}

/// HOST_SERVICES as run_qemu.sh takes it, with the same refusals. The message
/// says what is wrong.
pub fn parse_env_services(text: &str) -> std::result::Result<Vec<HostService>, String> {
    if !text.bytes().all(|b| b.is_ascii_digit() || b".: ".contains(&b)) {
        return Err(format!(
            "HOST_SERVICES must be GUEST_PORT:IPV4:PORT entries, got '{text}'"
        ));
    }
    let mut out: Vec<HostService> = Vec::new();
    for entry in text.split(' ').filter(|e| !e.is_empty()) {
        let parts: Vec<&str> = entry.split(':').collect();
        let service = match parts[..] {
            [guest, address, host] => port(guest)
                .zip(address.parse().ok())
                .zip(port(host))
                .map(|((g, a), h)| HostService::new(g, a, h)),
            _ => None,
        }
        .ok_or_else(|| format!("HOST_SERVICES entry '{entry}' is not GUEST_PORT:IPV4:PORT"))?;
        if out.iter().any(|s| s.guest_port == service.guest_port) {
            return Err(format!("HOST_SERVICES gives guest port {} twice", service.guest_port));
        }
        out.push(service);
    }
    Ok(out)
}

/// A HOST_SERVICE_HELPER that QEMU's option, libslirp's splitting of the command
/// and run_qemu.sh all leave as it is.
pub fn helper_path_ok(path: &str) -> bool {
    path.len() > 1 && path.starts_with('/') && path.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b))
}

/// The launcher's keys for a session's network. All three every time, empty when
/// unused, so ones exported in the caller's shell never reach a session.
pub fn env(n: &Network, helper: Option<&Path>) -> BTreeMap<String, String> {
    let services: Vec<String> = n
        .host_services
        .iter()
        .map(|s| format!("{}:{}:{}", s.guest_port, s.host_address, s.host_port))
        .collect();
    let mode = match n.mode {
        Mode::Default => "",
        Mode::Isolated => "isolated",
    };
    let helper = helper.filter(|_| !services.is_empty());
    BTreeMap::from([
        ("GUEST_NETWORK".into(), mode.into()),
        ("HOST_SERVICES".into(), services.join(" ")),
        (
            "HOST_SERVICE_HELPER".into(),
            helper.map(|h| h.display().to_string()).unwrap_or_default(),
        ),
    ])
}

/// A host service as a snapshot keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedService {
    pub guest_port: u16,
    pub host_address: String,
    pub host_port: u16,
}

/// A session's network as its snapshot keeps it. Reading one that is not whole,
/// or of a mode this version does not know, is an error: it would otherwise be
/// restored with more network than it had.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Unchecked")]
pub struct Recorded {
    pub mode: Mode,
    pub host_services: Vec<RecordedService>,
}

#[derive(Deserialize)]
struct Unchecked {
    mode: Mode,
    host_services: Vec<RecordedService>,
}

impl TryFrom<Unchecked> for Recorded {
    type Error = String;

    fn try_from(r: Unchecked) -> std::result::Result<Recorded, String> {
        let mut seen = BTreeSet::new();
        for s in &r.host_services {
            if s.guest_port == 0 || s.host_port == 0 || s.host_address.parse::<Ipv4Addr>().is_err() {
                return Err(format!("the host service of guest port {} is malformed", s.guest_port));
            }
            if !seen.insert(s.guest_port) {
                return Err(format!("guest port {} has two host services", s.guest_port));
            }
        }
        Ok(Recorded {
            mode: r.mode,
            host_services: r.host_services,
        })
    }
}

impl From<&Network> for Recorded {
    fn from(n: &Network) -> Recorded {
        Recorded {
            mode: n.mode,
            host_services: n
                .host_services
                .iter()
                .map(|s| RecordedService {
                    guest_port: s.guest_port,
                    host_address: s.host_address.clone(),
                    host_port: s.host_port,
                })
                .collect(),
        }
    }
}

impl Recorded {
    /// The network of every session before there was a choice. Anything else
    /// must not be restored by a qengine that does not know of it.
    pub fn is_plain(&self) -> bool {
        self.mode == Mode::Default && self.host_services.is_empty()
    }
}

/// What a start goes on from.
#[derive(Debug, Clone, Copy)]
pub enum Before<'a> {
    /// The instance's own images, or a new layer.
    None,
    /// A snapshot and the network it recorded, None in one from before that was
    /// kept, whose session had the default.
    Snapshot(Option<&'a Recorded>),
    /// A layer opened again and the mode of its last session, None as above.
    Layer(Option<Mode>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub network: Network,
    /// The mode of the snapshot or layer, when this start has another.
    pub changed_from: Option<Mode>,
}

/// The network a start gets: what it asks for, over what the snapshot or layer
/// had. Isolation is kept unless the caller says otherwise. Host services are
/// never opened from a file, since the host's port may be somebody else's by
/// now, so a snapshot that had some needs them named or dropped.
pub fn resolve(asked: &StartOptions, before: Before) -> Result<Resolved> {
    let origin = match before {
        Before::None => None,
        Before::Snapshot(r) => Some(r.map_or(Mode::Default, |r| r.mode)),
        Before::Layer(m) => Some(m.unwrap_or_default()),
    };
    let mode = asked.network.or(origin).unwrap_or_default();

    let mut services: Vec<HostService> = Vec::new();
    for spec in &asked.host_services {
        let s = parse_host_service(spec, asked.allow_remote_host_service)?;
        if services.iter().any(|t| t.guest_port == s.guest_port) {
            return Err(Error::invalid(
                "duplicate_host_service",
                format!("guest port {} is given two host services", s.guest_port),
            ));
        }
        services.push(s);
    }
    if asked.no_host_services && !services.is_empty() {
        return Err(Error::invalid(
            "invalid_arguments",
            "--host-service and --no-host-service exclude each other",
        ));
    }
    if let (Before::Snapshot(Some(r)), false) = (before, asked.no_host_services) {
        let missing: Vec<u16> = r
            .host_services
            .iter()
            .map(|s| s.guest_port)
            .filter(|p| services.iter().all(|s| s.guest_port != *p))
            .collect();
        if !missing.is_empty() {
            let ports: Vec<String> = missing.iter().map(u16::to_string).collect();
            return Err(Error::conflict(
                "host_service_required",
                format!(
                    "the snapshot's guest had host services on guest ports {}; name each with --host-service or pass --no-host-service to go without",
                    ports.join(", ")
                ),
            )
            .with_details(json!({ "guest_ports": missing, "host_services": r.host_services })));
        }
    }
    if mode == Mode::Isolated
        && let Some(f) = asked.forwards.iter().find(|f| f.starts_with("udp:"))
    {
        return Err(Error::invalid(
            "udp_forward_isolated",
            format!(
                "forward '{f}' is udp, which an isolated guest cannot answer: QEMU drops every UDP packet it sends"
            ),
        ));
    }
    Ok(Resolved {
        network: Network {
            mode,
            host_services: services,
            inherited: asked.network.is_none() && mode == Mode::Isolated,
            ..Default::default()
        },
        changed_from: origin.filter(|o| *o != mode),
    })
}

/// The values of `flag` in a QEMU command line, which takes either dash count.
fn values<'a>(argv: &'a [String], flag: &str) -> Vec<Option<&'a str>> {
    let is = |a: &str| a.strip_prefix("--").or(a.strip_prefix('-')) == Some(flag);
    (0..argv.len())
        .filter(|&i| is(&argv[i]))
        .map(|i| argv.get(i + 1).map(String::as_str))
        .collect()
}

/// Whether the live QEMU has an isolated session's planned network and no other:
/// a launcher that does not know GUEST_NETWORK ignores it, and a QEMU_BIN
/// wrapper can do anything. Everything past the program has to be as planned,
/// since -set and others change a netdev from elsewhere on the line. The plan is
/// held to the rest as well, so a caller can ask about it alone.
pub fn confirm(planned: &[String], live: &[String]) -> std::result::Result<(), String> {
    let netdev = |argv: &[String], whose: &str| match values(argv, "netdev")[..] {
        [Some(one)] => Ok(one.to_string()),
        ref found => Err(format!(
            "{whose} has {} -netdev options where one is planned",
            found.len()
        )),
    };
    let want = netdev(planned, "the planned command line")?;
    if !want.contains(RESTRICT) {
        return Err(format!("the planned -netdev is not isolated: {want}"));
    }
    for (argv, whose) in [(planned, "the planned command line"), (live, "QEMU")] {
        // -readconfig reads options, a netdev among them, from a file.
        for flag in ["nic", "net", "readconfig"] {
            if !values(argv, flag).is_empty() {
                return Err(format!("{whose} has a -{flag} option, which isolation does not allow"));
            }
        }
    }
    let have = netdev(live, "QEMU")?;
    if have != want {
        return Err(format!("QEMU runs with -netdev {have} and not the planned {want}"));
    }
    if live.get(1..) != planned.get(1..) {
        return Err("QEMU runs with other arguments than planned, so its isolation is not known".into());
    }
    Ok(())
}

/// Whether the live QEMU has the planned -netdev, for a session on the default
/// network whose host services a launcher may not know.
pub fn confirm_services(planned: &[String], live: &[String]) -> std::result::Result<(), String> {
    let (want, have) = (values(planned, "netdev"), values(live, "netdev"));
    if want.is_empty() || want != have {
        return Err(format!("QEMU runs with -netdev {have:?} and not the planned {want:?}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    fn asked(network: Option<Mode>, services: &[&str]) -> StartOptions {
        StartOptions {
            network,
            host_services: strings(services),
            ..Default::default()
        }
    }

    #[test]
    fn host_services_are_parsed() {
        let s = parse_host_service("tcp:8080:127.0.0.1:65535", false).unwrap();
        assert_eq!(
            (
                s.guest_port,
                s.guest.as_str(),
                s.host_address.as_str(),
                s.host_port,
                s.loopback,
                s.listening_at_start
            ),
            (8080, "10.0.2.100:8080", "127.0.0.1", 65535, true, None)
        );
        assert!(parse_host_service("tcp:1:127.9.8.7:1", false).unwrap().loopback);
        for (spec, remote, code) in [
            ("", false, "invalid_host_service"),
            ("tcp:80:127.0.0.1", false, "invalid_host_service"),
            ("tcp:80:127.0.0.1:80:", false, "invalid_host_service"),
            ("80:127.0.0.1:80", false, "invalid_host_service"),
            ("TCP:80:127.0.0.1:80", false, "invalid_host_service"),
            ("udp:53:127.0.0.1:53", false, "udp_host_service"),
            ("tcp:0:127.0.0.1:80", false, "invalid_host_service"),
            ("tcp:80:127.0.0.1:0", false, "invalid_host_service"),
            ("tcp:080:127.0.0.1:80", false, "invalid_host_service"),
            ("tcp:+80:127.0.0.1:80", false, "invalid_host_service"),
            ("tcp:65536:127.0.0.1:80", false, "invalid_host_service"),
            ("tcp:80:127.0.0.1:65536", false, "invalid_host_service"),
            ("tcp:80::80", false, "invalid_host_service"),
            ("tcp:80:localhost:80", false, "invalid_host_service"),
            ("tcp:80:[::1]:80", false, "invalid_host_service"),
            ("tcp:80:127.1:80", false, "invalid_host_service"),
            ("tcp:80:127.0.0.01:80", false, "invalid_host_service"),
            ("tcp:80:127.0.0.1 :80", false, "invalid_host_service"),
            ("tcp:80:127.0.0.1:80\n", false, "invalid_host_service"),
            ("tcp:80:127.0.0.1:80,restrict=off", false, "invalid_host_service"),
            ("tcp:\u{663}:127.0.0.1:80", false, "invalid_host_service"),
            ("tcp:80:0.0.0.0:80", true, "invalid_host_service"),
            ("tcp:80:224.0.0.1:80", true, "invalid_host_service"),
            ("tcp:80:255.255.255.255:80", true, "invalid_host_service"),
            ("tcp:80:192.168.1.2:80", false, "host_service_not_loopback"),
        ] {
            let e = parse_host_service(spec, remote).unwrap_err();
            assert_eq!(e.code, code, "{spec:?}");
        }
        let s = parse_host_service("tcp:80:192.168.1.2:80", true).unwrap();
        assert!(!s.loopback);
    }

    #[test]
    fn the_keys_are_always_all_there() {
        let mut n = Network::default();
        let helper = Path::new("/run/q/host-service");
        let e = env(&n, Some(helper));
        assert_eq!(e.len(), 3);
        assert!(e.values().all(String::is_empty), "{e:?}");
        n.mode = Mode::Isolated;
        n.host_services = parse_env_services("80:127.0.0.1:8080 81:10.0.0.1:81").unwrap();
        let e = env(&n, Some(helper));
        assert_eq!(e["GUEST_NETWORK"], "isolated");
        assert_eq!(e["HOST_SERVICES"], "80:127.0.0.1:8080 81:10.0.0.1:81");
        assert_eq!(e["HOST_SERVICE_HELPER"], "/run/q/host-service");
    }

    /// The whole of the design's table.
    #[test]
    fn what_a_start_gets() {
        let recorded = |mode, ports: &[u16]| Recorded {
            mode,
            host_services: ports
                .iter()
                .map(|p| RecordedService {
                    guest_port: *p,
                    host_address: "127.0.0.1".into(),
                    host_port: 9,
                })
                .collect(),
        };
        let (plain, iso) = (recorded(Mode::Default, &[]), recorded(Mode::Isolated, &[]));
        let (d, i) = (Mode::Default, Mode::Isolated);
        // Before, --network, then the mode, whether inherited, changed from.
        for (before, network, mode, inherited, changed) in [
            (Before::None, None, d, false, None),
            (Before::None, Some(d), d, false, None),
            (Before::None, Some(i), i, false, None),
            (Before::Snapshot(None), None, d, false, None),
            (Before::Snapshot(None), Some(i), i, false, Some(d)),
            (Before::Snapshot(Some(&plain)), None, d, false, None),
            (Before::Snapshot(Some(&plain)), Some(i), i, false, Some(d)),
            (Before::Snapshot(Some(&iso)), None, i, true, None),
            (Before::Snapshot(Some(&iso)), Some(i), i, false, None),
            (Before::Snapshot(Some(&iso)), Some(d), d, false, Some(i)),
            (Before::Layer(None), None, d, false, None),
            (Before::Layer(None), Some(i), i, false, Some(d)),
            (Before::Layer(Some(d)), None, d, false, None),
            (Before::Layer(Some(i)), None, i, true, None),
            (Before::Layer(Some(i)), Some(d), d, false, Some(i)),
        ] {
            let r = resolve(&asked(network, &[]), before).unwrap();
            assert_eq!(
                (r.network.mode, r.network.inherited, r.changed_from),
                (mode, inherited, changed),
                "{before:?} {network:?}"
            );
        }

        let two = recorded(i, &[80, 81]);
        let from = Before::Snapshot(Some(&two));
        let e = resolve(&asked(None, &["tcp:81:127.0.0.1:1"]), from).unwrap_err();
        assert_eq!(
            (e.code.as_str(), e.status),
            ("host_service_required", crate::Status::Conflict)
        );
        assert_eq!(e.details.unwrap()["guest_ports"], json!([80]));
        let given = ["tcp:81:127.0.0.1:1", "tcp:80:127.0.0.1:2", "tcp:82:127.0.0.1:3"];
        let r = resolve(&asked(None, &given), from).unwrap();
        assert_eq!(r.network.host_services.len(), 3);
        assert!(r.network.inherited);
        let mut none = asked(None, &[]);
        none.no_host_services = true;
        assert!(resolve(&none, from).unwrap().network.host_services.is_empty());
        none.host_services = strings(&given);
        assert_eq!(resolve(&none, from).unwrap_err().code, "invalid_arguments");
        // Services go with either network.
        assert_eq!(resolve(&asked(None, &given), Before::None).unwrap().network.mode, d);

        let twice = asked(None, &["tcp:80:127.0.0.1:1", "tcp:80:127.0.0.1:2"]);
        assert_eq!(
            resolve(&twice, Before::None).unwrap_err().code,
            "duplicate_host_service"
        );
        let remote = asked(None, &["tcp:80:192.168.1.2:1"]);
        assert_eq!(
            resolve(&remote, Before::None).unwrap_err().code,
            "host_service_not_loopback"
        );

        // Isolated by inheritance counts as well.
        let mut udp = asked(None, &[]);
        udp.forwards = strings(&["tcp::80", "udp::5000"]);
        assert!(resolve(&udp, Before::None).is_ok());
        assert_eq!(
            resolve(&udp, Before::Layer(Some(i))).unwrap_err().code,
            "udp_forward_isolated"
        );
    }

    #[test]
    fn a_snapshots_network_is_read_whole_or_not_at_all() {
        let text =
            r#"{"mode":"isolated","host_services":[{"guest_port":80,"host_address":"127.0.0.1","host_port":81}]}"#;
        let r: Recorded = serde_json::from_str(text).unwrap();
        assert_eq!(serde_json::to_string(&r).unwrap(), text);
        assert!(!r.is_plain());
        let n = resolve(&asked(None, &["tcp:80:127.0.0.1:81"]), Before::Snapshot(Some(&r))).unwrap();
        assert_eq!(Recorded::from(&n.network), r);
        assert!(Recorded::from(&Network::default()).is_plain());
        for bad in [
            text.replace("isolated", "quarantined"),
            text.replace(r#""mode":"isolated","#, ""),
            text.replace(r#""guest_port":80"#, r#""guest_port":0"#),
            text.replace("127.0.0.1", "a,b"),
            r#"{"mode":"isolated"}"#.into(),
            "{}".into(),
        ] {
            assert!(serde_json::from_str::<Recorded>(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_live_network_is_held_to_the_plan() {
        let net = "user,id=net0,restrict=on,ipv6=off,hostfwd=tcp:127.0.0.1:2225-:22";
        let plan = strings(&["qemu", "-m", "1", "-netdev", net, "-append", "x"]);
        assert_eq!(confirm(&plan, &plan), Ok(()));
        let with = |more: &[&str]| [&plan[..], &strings(more)[..]].concat();
        assert_eq!(confirm(&plan, &[&strings(&["w"])[..], &plan[1..]].concat()), Ok(()));
        assert!(confirm(&plan, &with(&["-set", "netdev.net0.restrict=off"])).is_err());
        assert!(confirm(&plan, &[&strings(&["bash"])[..], &plan[..]].concat()).is_err());
        assert_eq!(confirm_services(&plan, &with(&["-x"])), Ok(()));
        assert!(confirm_services(&plan, &strings(&["qemu"])).is_err());
        let open = "user,id=net0,hostfwd=tcp:127.0.0.1:2225-:22";
        for live in [
            &[][..],
            &["qemu", "-m", "1"],
            &["qemu", "-netdev"],
            &["qemu", "-netdev", open],
            &["qemu", "-netdev", net, "-netdev", "user,id=net1"],
            &["qemu", "-netdev", net, "--netdev", net],
            &["qemu", "-netdev", net, "-nic", "user"],
            &["qemu", "-netdev", net, "--nic", "user"],
            &["qemu", "-net", "user", "-netdev", net],
            &["qemu", "-netdev", net, "-readconfig", "/x"],
        ] {
            assert!(confirm(&plan, &strings(live)).is_err(), "{live:?}");
        }
        let open = strings(&["qemu", "-netdev", open]);
        assert!(confirm(&open, &open).is_err());
    }
}
