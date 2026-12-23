//! start, stop, wait and session: the CLI over qengine_core::session.

use crate::{Ctx, LaunchArgs, Outcome};
use clap::{Args, Subcommand, ValueEnum};
use qengine_core::health::{self, GuestUntil};
use qengine_core::host::RealHost;
use qengine_core::registry::Registry;
use qengine_core::session::{self, StartOptions, StartRequest, Until};
use qengine_core::{Error, Result};
use serde_json::{Value, json};
use std::time::Duration;

#[derive(Args)]
pub struct ReserveArgs {
    /// The instance under build/instances.
    pub instance: String,
    /// How long the reservation lasts unused, as 90s, 15m or 1h.
    #[arg(long, default_value = "10m", value_name = "DURATION")]
    pub ttl: String,
}

#[derive(Args)]
pub struct StartArgs {
    /// The instance under build/instances. Optional with --session.
    #[arg(required_unless_present = "session")]
    pub instance: Option<String>,
    /// Start under a reservation from `qengine reserve`, keeping its ID.
    #[arg(long, value_name = "ID")]
    pub session: Option<String>,
    /// Stop the VM this long after start, as 15m, whether or not any client is
    /// still there.
    #[arg(long, value_name = "DURATION")]
    pub lease: Option<String>,
    #[command(flatten)]
    pub launch: LaunchArgs,
    /// Write nothing back to any disk (QEMU -snapshot); changes stay in the
    /// session's own directory and go with it.
    #[arg(long, conflicts_with_all = ["layer", "from", "write_base"])]
    pub ephemeral: bool,
    /// Write to this layer of the instance and keep it, making it if there is
    /// none. With --from, a new layer that starts as the snapshot.
    #[arg(long, value_name = "LAYER")]
    pub layer: Option<String>,
    /// Resume a copy of this snapshot of the instance rather than boot. The
    /// copy goes with the session unless --layer names one.
    #[arg(long, value_name = "SNAPSHOT")]
    pub from: Option<String>,
    /// Before the session counts as running, prepare access and see the
    /// snapshot's application last this many seconds.
    #[arg(long, value_name = "SECONDS", requires = "from")]
    pub observe: Option<u64>,
    /// How often to try the restore when the application does not last
    /// --observe, each time from a new copy. Every attempt is recorded.
    #[arg(long, value_name = "N", requires = "from")]
    pub attempts: Option<u32>,
    /// Set the restored guest's clock from this host's once access is prepared.
    #[arg(long, requires = "from")]
    pub set_clock: bool,
    /// Write the instance's own images although it has layers or snapshots,
    /// which makes those unusable.
    #[arg(long, conflicts_with_all = ["layer", "from"])]
    pub write_base: bool,
    /// Launch settings for this run: default, or boot, which keeps the guest's
    /// sound card with no host audio device. Never changes what is in the guest.
    #[arg(long, value_name = "PROFILE")]
    pub profile: Option<String>,
    /// Host audio backend for this run, as AUDIODEV_BACKEND; `none` keeps the
    /// guest's sound card without a host device.
    #[arg(long, value_name = "BACKEND")]
    pub audio_backend: Option<String>,
    /// Forward a port, proto:[address:]host-port:guest-port. The host side is
    /// 127.0.0.1 unless given; an empty host port takes a free one: tcp::80.
    #[arg(long, value_name = "SPEC")]
    pub forward: Vec<String>,
    /// Fail unless QEMU runs with this accelerator: kvm, hvf or tcg.
    #[arg(long, value_name = "ACCEL")]
    pub require_accel: Option<String>,
    /// Seconds this command waits for the session to run, 90 by default and
    /// for a restore what its copy, attempts and window may take. The session
    /// continues past it.
    #[arg(long)]
    pub timeout: Option<u64>,
    /// Seconds the supervisor allows before giving up on QEMU.
    #[arg(long, default_value_t = 120)]
    pub start_timeout: u64,
}

#[derive(Args)]
pub struct StopArgs {
    pub session: String,
    /// Seconds to allow in all: the guest gets most of it to power off.
    #[arg(long, default_value_t = 30)]
    pub timeout: u64,
    /// Skip the guest power-off and quit QEMU at once.
    #[arg(long)]
    pub force: bool,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum UntilArg {
    /// The supervisor saw QMP answer.
    Running,
    /// QMP answers now, to this client.
    Qmp,
    /// QEMU has exited, or the session is otherwise over.
    Exited,
    /// A guest command runs over the access `access prepare` set up.
    GuestAccess,
    /// The unit given with --unit is active and running.
    ServiceActive,
    /// The family's application runs in its unit's cgroup.
    AppRunning,
    /// The same on Engine alone; other families are refused.
    EngineRunning,
}

#[derive(Args)]
pub struct WaitArgs {
    pub session: String,
    #[arg(long, value_enum)]
    pub until: UntilArg,
    /// The systemd unit for service-active, app-running and engine-running.
    /// The last two take the family's own by default.
    #[arg(long, value_name = "UNIT")]
    pub unit: Option<String>,
    #[arg(long, default_value_t = 60)]
    pub timeout: u64,
}

#[derive(Subcommand)]
pub enum SessionCmd {
    /// List this host's sessions with their observed state.
    List,
    /// Show one session's record, checked against the live processes and QMP.
    Inspect { session: String },
    /// Mark sessions whose processes are gone as lost and remove their sockets
    /// and the copies of snapshots they left.
    Prune {
        /// Also delete finished sessions' records and logs.
        #[arg(long)]
        remove: bool,
        /// With --remove, only these sessions. Refused unless all of them have
        /// finished.
        #[arg(value_name = "ID", requires = "remove")]
        sessions: Vec<String>,
    },
}

#[derive(Args)]
pub struct SuperviseArgs {
    pub session: String,
}

fn record_value(r: &session::Record, query_qmp: bool) -> Value {
    let mut v = serde_json::to_value(r).expect("records serialize");
    v["observed"] = session::observe(r, query_qmp);
    v
}

pub fn reserve(ctx: &Ctx, a: ReserveArgs) -> Outcome {
    let result = ctx.repo().and_then(|repo| {
        let ttl = session::parse_duration(&a.ttl)?;
        session::reserve(&repo, &a.instance, ttl).map(|r| record_value(&r, false))
    });
    Outcome {
        operation: "session.reserve",
        id: result.as_ref().ok().and_then(|v| v["id"].as_str().map(str::to_string)),
        result,
    }
}

fn start_inner(ctx: &Ctx, a: &StartArgs) -> Result<Value> {
    let repo = ctx.repo()?;
    let lease = a
        .lease
        .as_deref()
        .map(session::parse_duration)
        .transpose()?
        .map(|d| d.as_secs().max(1));
    let registry = Registry::load(Some(&repo.root))?;
    let host = RealHost::new(true);
    let program = std::env::current_exe().map_err(|e| Error::internal("no_executable", e.to_string()))?;
    let r = session::start(StartRequest {
        repo: &repo,
        registry: &registry,
        host: &host,
        instance: a.instance.as_deref(),
        session: a.session.clone(),
        options: StartOptions {
            display: a.launch.display.clone(),
            gl: if a.launch.gl {
                Some(true)
            } else if a.launch.no_gl {
                Some(false)
            } else {
                None
            },
            ephemeral: a.ephemeral,
            audio_backend: a.audio_backend.clone(),
            forwards: a.forward.clone(),
            require_accel: a.require_accel.clone(),
            start_timeout: a.start_timeout,
            lease,
            profile: a.profile.clone(),
            layer: a.layer.clone(),
            from: a.from.clone(),
            observe: a.observe,
            attempts: a.attempts,
            set_clock: a.set_clock,
            write_base: a.write_base,
        },
        program,
        wait: a.timeout.map(Duration::from_secs),
    })?;
    Ok(record_value(&r, false))
}

pub fn start(ctx: &Ctx, a: StartArgs) -> Outcome {
    let result = start_inner(ctx, &a);
    // The session ID is the useful handle even when the start failed after
    // creating it.
    let id = match &result {
        Ok(v) => v["id"].as_str().map(str::to_string),
        Err(e) => e
            .details
            .as_ref()
            .and_then(|d| d["session"].as_str())
            .map(str::to_string)
            .or(a.session.clone()),
    };
    Outcome {
        operation: "session.start",
        id,
        result,
    }
}

pub fn stop(ctx: &Ctx, a: StopArgs) -> Outcome {
    let result = ctx.repo().and_then(|repo| {
        let (r, report) = session::stop(&repo, &a.session, Duration::from_secs(a.timeout), a.force)?;
        let mut v = record_value(&r, false);
        v["stop"] = serde_json::to_value(report).expect("reports serialize");
        Ok(v)
    });
    Outcome {
        operation: "session.stop",
        id: Some(a.session),
        result,
    }
}

pub fn wait(ctx: &Ctx, a: WaitArgs) -> Outcome {
    let timeout = Duration::from_secs(a.timeout);
    let unit = a.unit.clone().unwrap_or_default();
    let guest = match a.until {
        UntilArg::Running => Err(Until::Running),
        UntilArg::Qmp => Err(Until::Qmp),
        UntilArg::Exited => Err(Until::Exited),
        UntilArg::GuestAccess => Ok(GuestUntil::Access),
        UntilArg::ServiceActive => Ok(GuestUntil::ServiceActive(unit)),
        UntilArg::AppRunning => Ok(GuestUntil::AppRunning(a.unit.clone())),
        UntilArg::EngineRunning => Ok(GuestUntil::EngineRunning(a.unit.clone())),
    };
    let result = ctx.repo().and_then(|repo| match guest {
        Err(until) => session::wait(&repo, &a.session, until, timeout).map(|r| record_value(&r, false)),
        Ok(g) => {
            if matches!(a.until, UntilArg::ServiceActive) && a.unit.is_none() {
                return Err(Error::invalid("invalid_arguments", "service-active needs --unit"));
            }
            health::wait(&repo, &a.session, &g, timeout)
        }
    });
    Outcome {
        operation: "session.wait",
        id: Some(a.session),
        result,
    }
}

pub fn session(ctx: &Ctx, c: SessionCmd) -> Outcome {
    match c {
        SessionCmd::List => Outcome {
            operation: "session.list",
            id: None,
            result: ctx.repo().map(|repo| {
                let state = session::state_root(&repo);
                session::sweep_reservations(&state);
                session::sweep_copies(&state);
                let sessions: Vec<Value> = session::list_records(&state)
                    .iter()
                    .map(|r| record_value(r, false))
                    .collect();
                json!({ "state_dir": state, "sessions": sessions })
            }),
        },
        SessionCmd::Inspect { session: id } => Outcome {
            operation: "session.inspect",
            result: ctx
                .repo()
                .and_then(|repo| session::find(&repo, &id))
                .map(|r| record_value(&r, true)),
            id: Some(id),
        },
        SessionCmd::Prune { remove, sessions } => Outcome {
            operation: "session.prune",
            id: None,
            result: ctx.repo().and_then(|repo| session::prune(&repo, remove, &sessions)),
        },
    }
}

pub fn supervise(ctx: &Ctx, a: SuperviseArgs) -> Outcome {
    // Detached, with stdout on /dev/null; the record and supervisor.log are its output.
    let result = ctx
        .repo()
        .and_then(|repo| session::supervise(&repo, &a.session))
        .map(|_| Value::Null);
    Outcome {
        operation: "session.supervise",
        id: Some(a.session),
        result,
    }
}
