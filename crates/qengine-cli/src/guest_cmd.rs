//! access, exec, health, screenshot and collect: the CLI over the guest side of
//! a session.

use crate::{Ctx, Outcome};
use clap::{Args, Subcommand, ValueEnum};
use qengine_core::collect::{self, CollectRequest};
use qengine_core::error::Status;
use qengine_core::guest::{self, PrepareRequest, SshTarget};
use qengine_core::health::{self, HealthRequest};
use qengine_core::screenshot::{self, Method};
use qengine_core::session;
use qengine_core::{Error, Result};
use serde_json::Value;
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[derive(Subcommand)]
pub enum AccessCmd {
    /// Wait for the serial console, then make SSH into the guest work for this
    /// boot. Skipped when the guest already lets the session in.
    Prepare {
        session: String,
        /// Seconds to allow, serial readiness included.
        #[arg(long, default_value_t = 180)]
        timeout: u64,
        /// Use a key the guest already accepts and start nothing.
        #[arg(long, value_name = "KEY")]
        identity: Option<PathBuf>,
        /// Set the clock of a guest resumed from a snapshot to the host's.
        #[arg(long)]
        set_clock: bool,
    },
    /// Report what access the guest gives now, starting nothing.
    Probe {
        session: String,
        /// Try this key instead of the session's.
        #[arg(long, value_name = "KEY")]
        identity: Option<PathBuf>,
        #[arg(long, default_value_t = 10)]
        timeout: u64,
    },
}

#[derive(Args)]
pub struct ExecArgs {
    pub session: String,
    /// Seconds before the command is abandoned; 0 waits for ever.
    #[arg(long, default_value_t = 0)]
    pub timeout: u64,
    /// Pass this command's stdin to the guest command.
    #[arg(long)]
    pub stdin: bool,
    /// The command and its arguments, after `--`.
    #[arg(last = true, required = true)]
    pub argv: Vec<String>,
}

#[derive(Args)]
pub struct HealthArgs {
    pub session: String,
    /// Seconds to watch the unit for.
    #[arg(long, default_value_t = 10)]
    pub observe: u64,
    /// Milliseconds between samples.
    #[arg(long, default_value_t = 1000)]
    pub interval_ms: u64,
    /// Fail unless the same process of the family's application ran, active
    /// with no restarts, for the whole window.
    #[arg(long)]
    pub require_stable_app: bool,
    /// The same on Engine alone; other families are refused.
    #[arg(long)]
    pub require_stable_engine: bool,
    /// The unit to watch; by default whichever runs the family's application,
    /// such as engine.service, or jp07.service on early SC5000.
    #[arg(long)]
    pub unit: Option<String>,
    /// Seconds the health probe's last sample may be old before the UI counts
    /// as stale, at least 1.
    #[arg(long, default_value_t = 3.0)]
    pub stale_after: f64,
    /// Fail unless this observation is ok; repeat for more, e.g.
    /// --require ui_responsiveness --require build_identity.
    #[arg(long, value_name = "OBSERVATION")]
    pub require: Vec<String>,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum MethodArg {
    /// Engine VNC on Legacy, RFB under egl-vnc, QMP otherwise.
    Auto,
    /// QMP screendump.
    Qmp,
    /// The QEMU VNC server's framebuffer.
    Rfb,
    /// Legacy Engine's own VNC server.
    EngineVnc,
}

#[derive(Args)]
pub struct ScreenshotArgs {
    pub session: String,
    /// Where to write the PNG.
    pub path: PathBuf,
    #[arg(long, value_enum, default_value = "auto")]
    pub method: MethodArg,
    /// The display head, for QMP.
    #[arg(long)]
    pub head: Option<u32>,
    #[arg(long, default_value_t = 30)]
    pub timeout: u64,
}

#[derive(Args)]
pub struct CollectArgs {
    pub session: String,
    /// The directory to write into; created if needed.
    #[arg(long, value_name = "DIR")]
    pub out: PathBuf,
    /// Seconds to allow in all.
    #[arg(long, default_value_t = 60)]
    pub timeout: u64,
    /// The unit whose quit history to collect; by default whichever runs
    /// the family's application.
    #[arg(long)]
    pub unit: Option<String>,
}

pub fn access(ctx: &Ctx, c: AccessCmd) -> Outcome {
    match c {
        AccessCmd::Prepare {
            session: id,
            timeout,
            identity,
            set_clock,
        } => Outcome {
            operation: "access.prepare",
            result: ctx.repo().and_then(|repo| {
                let req = PrepareRequest {
                    timeout: Duration::from_secs(timeout),
                    identity: identity.as_deref(),
                    set_clock,
                    attempt: None,
                };
                guest::prepare(&repo, &id, req).map(|p| serde_json::to_value(p).expect("serializes"))
            }),
            id: Some(id),
        },
        AccessCmd::Probe {
            session: id,
            identity,
            timeout,
        } => Outcome {
            operation: "access.probe",
            result: ctx.repo().and_then(|repo| {
                let r = session::find(&repo, &id)?;
                guest::probe(&r, identity.as_deref(), Duration::from_secs(timeout))
                    .map(|p| serde_json::to_value(p).expect("serializes"))
            }),
            id: Some(id),
        },
    }
}

fn exec_inner(ctx: &Ctx, a: &ExecArgs, json_mode: bool) -> Result<Value> {
    let repo = ctx.repo()?;
    let r = session::find(&repo, &a.session)?;
    guest::running(&r)?;
    let target = SshTarget::from_record(&r)?;
    let cmd = guest::argv_command(&a.argv);
    let deadline = (a.timeout > 0).then(|| Instant::now() + Duration::from_secs(a.timeout));
    let out = if json_mode {
        if a.stdin {
            return Err(Error::invalid(
                "invalid_arguments",
                "--stdin cannot be used with --json",
            ));
        }
        guest::run(
            &r,
            &target,
            &cmd,
            deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs(86400)),
            64 << 20,
        )?
    } else {
        guest::run_streaming(&r, &target, &cmd, deadline, a.stdin)?
    };
    let v = serde_json::to_value(&out).expect("serializes");
    if out.exit_code != 0 {
        return Err(Error::new(
            Status::GuestFailure,
            "guest_exit_nonzero",
            format!("the guest command exited {}", out.exit_code),
        )
        .with_details(v));
    }
    Ok(v)
}

pub fn exec(ctx: &Ctx, a: ExecArgs, json_mode: bool) -> Outcome {
    Outcome {
        operation: "guest.exec",
        result: exec_inner(ctx, &a, json_mode),
        id: Some(a.session),
    }
}

pub fn health(ctx: &Ctx, a: HealthArgs) -> Outcome {
    Outcome {
        operation: "session.health",
        result: ctx.repo().and_then(|repo| {
            if !a.stale_after.is_finite() || !(1.0..=3600.0).contains(&a.stale_after) {
                return Err(qengine_core::Error::invalid(
                    "invalid_arguments",
                    format!("--stale-after takes 1 to 3600 seconds (got {})", a.stale_after),
                ));
            }
            health::health(
                &repo,
                &a.session,
                HealthRequest {
                    unit: a.unit.as_deref(),
                    observe: Duration::from_secs(a.observe),
                    interval: Duration::from_millis(a.interval_ms.max(100)),
                    require_stable_app: a.require_stable_app,
                    require_stable_engine: a.require_stable_engine,
                    stale_after: Duration::from_secs_f64(a.stale_after),
                    require: a.require.clone(),
                    attempt: None,
                },
            )
        }),
        id: Some(a.session),
    }
}

pub fn screenshot(ctx: &Ctx, a: ScreenshotArgs) -> Outcome {
    let method = match a.method {
        MethodArg::Auto => Method::Auto,
        MethodArg::Qmp => Method::Qmp,
        MethodArg::Rfb => Method::Rfb,
        MethodArg::EngineVnc => Method::EngineVnc,
    };
    Outcome {
        operation: "session.screenshot",
        result: ctx.repo().and_then(|repo| {
            let r = session::find(&repo, &a.session)?;
            screenshot::take(&r, &a.path, method, a.head, Duration::from_secs(a.timeout))
                .map(|s| serde_json::to_value(s).expect("serializes"))
        }),
        id: Some(a.session),
    }
}

pub fn collect(ctx: &Ctx, a: CollectArgs) -> Outcome {
    Outcome {
        operation: "session.collect",
        result: ctx.repo().and_then(|repo| {
            if let Some(u) = &a.unit {
                guest::check_unit(u)?;
            }
            collect::collect(
                &repo,
                &a.session,
                CollectRequest {
                    out: &a.out,
                    timeout: Duration::from_secs(a.timeout.max(2)),
                    unit: a.unit.as_deref(),
                },
            )
        }),
        id: Some(a.session),
    }
}
