//! build: new_instance.sh as a detached job, over qengine_core::build.

use crate::{Ctx, Outcome};
use clap::{Args, Subcommand};
use qengine_core::build::{self, BuildRequest, StartRequest};
use qengine_core::{Error, Result};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::Duration;

#[derive(Args)]
#[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
pub struct BuildArgs {
    #[command(subcommand)]
    pub command: Option<BuildCmd>,
    #[command(flatten)]
    pub start: StartArgs,
}

/// new_instance.sh's options, passed on as they are.
#[derive(Args)]
pub struct StartArgs {
    /// The instance to create or rebuild under build/instances.
    #[arg(required = true)]
    pub instance: Option<String>,
    /// The update image, zipped image or desktop updater to build from.
    #[arg(long, required = true, value_name = "PATH")]
    pub firmware: Option<PathBuf>,
    /// The device family, checked against the rootfs.
    #[arg(long, value_name = "FAMILY")]
    pub device: Option<String>,
    /// Rootfs image size in bytes.
    #[arg(long, value_name = "BYTES")]
    pub size: Option<u64>,
    /// The product identity, recorded for later rebuilds.
    #[arg(long, value_name = "CODE")]
    pub product_code: Option<String>,
    /// The sound card name Engine is shown; armv7 Engine only.
    #[arg(long, value_name = "NAME")]
    pub audio_card_name: Option<String>,
    /// What QEngine adds to the guest: minimal, desktop, ci or ci-minimal.
    /// Recorded for later rebuilds; without one the build is unprofiled.
    #[arg(long, value_name = "PROFILE")]
    pub profile: Option<String>,
    /// Build MONTERO into a Qt 6 Engine whatever the profile says, and record
    /// the override.
    #[arg(long, conflicts_with_all = ["no_montero", "montero_auto"])]
    pub montero: bool,
    /// Leave MONTERO out whatever the profile says, and record the override.
    #[arg(long, conflicts_with = "montero_auto")]
    pub no_montero: bool,
    /// Drop a recorded MONTERO override and take the profile's default.
    #[arg(long)]
    pub montero_auto: bool,
    /// A ci build's mods beside its health probe, comma separated; empty for
    /// the probe alone.
    #[arg(long, value_name = "NAMES")]
    pub mods: Option<String>,
    /// A directory copied into the rootfs; recorded for later rebuilds.
    #[arg(long, value_name = "DIR", conflicts_with = "no_overlay")]
    pub overlay: Option<PathBuf>,
    /// Drop a recorded overlay.
    #[arg(long)]
    pub no_overlay: bool,
    /// Who sets Engine's LD_PRELOAD: qengine, or launcher for a firmware whose
    /// own launcher does, as EngineX's does. Recorded for later rebuilds
    #[arg(long, value_name = "OWNER", value_parser = ["qengine", "launcher"])]
    pub preload_owner: Option<String>,
    /// Give an MPC the internal drive its model has fitted: MPC XL, Live III,
    /// One, One+ and Key 37. Recorded for later rebuilds
    #[arg(long, conflicts_with = "no_internal_drive")]
    pub internal_drive: bool,
    /// Take the internal drive away again, leaving its image in the instance.
    #[arg(long)]
    pub no_internal_drive: bool,
    /// Extract with binwalk, unverified.
    #[arg(long)]
    pub binwalk: bool,
    /// Rebuild the rootfs of an instance that has one; its data disk is kept.
    #[arg(long)]
    pub force: bool,
    /// Delete the instance's layers and snapshots when the build replaces an
    /// image under them. Without it such a build is refused.
    #[arg(long)]
    pub remove_dependents: bool,
    /// Print the resolved build plan and build nothing.
    #[arg(long, conflicts_with = "wait")]
    pub dry_run: bool,
    /// Wait for the build to end and report its outcome, rather than return
    /// once it is running.
    #[arg(long)]
    pub wait: bool,
    /// With --wait, seconds to wait; the build continues past them.
    #[arg(long, default_value_t = 3600)]
    pub timeout: u64,
}

#[derive(Subcommand)]
pub enum BuildCmd {
    /// List builds on this host with their observed state.
    List,
    /// Show one build: its record, phase, containers, loop devices and log.
    Inspect { build: String },
    /// Wait for a build to end; the exit status follows its outcome.
    Wait {
        build: String,
        #[arg(long, default_value_t = 3600)]
        timeout: u64,
    },
    /// Cancel a build: stop its own containers and loop devices and leave the
    /// instance as it was. Safe to repeat.
    Cancel {
        build: String,
        /// Seconds to wait for the build to end.
        #[arg(long, default_value_t = 180)]
        timeout: u64,
    },
    /// Settle builds whose processes are gone and, with --remove, delete
    /// finished builds that left nothing attached.
    Prune {
        #[arg(long)]
        remove: bool,
    },
}

#[derive(Args)]
pub struct SuperviseArgs {
    pub build: String,
}

fn record_value(r: &build::Record, detail: bool) -> Value {
    let mut v = serde_json::to_value(r).expect("records serialize");
    v["observed"] = build::observe(r, detail);
    v
}

fn start(ctx: &Ctx, a: StartArgs) -> Result<Value> {
    let repo = ctx.repo()?;
    let instance = a.instance.unwrap_or_default();
    let request = BuildRequest {
        firmware: a.firmware.unwrap_or_default(),
        device: a.device,
        size: a.size,
        product_code: a.product_code,
        audio_card_name: a.audio_card_name,
        montero: if a.montero {
            Some(true)
        } else if a.no_montero {
            Some(false)
        } else {
            None
        },
        montero_auto: a.montero_auto,
        profile: a.profile,
        mods: a.mods,
        overlay: a.overlay,
        no_overlay: a.no_overlay,
        preload_owner: a.preload_owner,
        internal_drive: if a.internal_drive {
            Some(true)
        } else if a.no_internal_drive {
            Some(false)
        } else {
            None
        },
        binwalk: a.binwalk,
        force: a.force,
        remove_dependents: a.remove_dependents,
    };
    if a.dry_run {
        return build::plan(&repo, &instance, request);
    }
    let program = std::env::current_exe().map_err(|e| Error::internal("no_executable", e.to_string()))?;
    let r = build::start(StartRequest {
        repo: &repo,
        instance: &instance,
        request,
        program,
        wait: Duration::from_secs(10),
    })?;
    if a.wait {
        return build::wait(&repo, &r.id, Duration::from_secs(a.timeout)).map(|r| record_value(&r, false));
    }
    Ok(record_value(&r, false))
}

pub fn run(ctx: &Ctx, a: BuildArgs) -> Outcome {
    match a.command {
        None => {
            let wait = a.start.wait;
            let dry_run = a.start.dry_run;
            let instance = a.start.instance.clone();
            let result = start(ctx, a.start);
            if dry_run {
                return Outcome {
                    operation: "build.plan",
                    id: instance,
                    result,
                };
            }
            let id = match &result {
                Ok(v) => v["id"].as_str().map(str::to_string),
                Err(e) => e
                    .details
                    .as_ref()
                    .and_then(|d| d["record"]["id"].as_str().or(d["build"].as_str()))
                    .map(str::to_string),
            };
            Outcome {
                operation: if wait { "build.wait" } else { "build.start" },
                id,
                result,
            }
        }
        Some(BuildCmd::List) => Outcome {
            operation: "build.list",
            id: None,
            result: ctx.repo().map(|repo| {
                let builds: Vec<Value> = build::list_records(&repo)
                    .iter()
                    .map(|r| record_value(r, false))
                    .collect();
                json!({ "builds_dir": build::builds_root(&repo), "builds": builds })
            }),
        },
        Some(BuildCmd::Inspect { build: id }) => Outcome {
            operation: "build.inspect",
            result: ctx
                .repo()
                .and_then(|repo| build::find(&repo, &id))
                .map(|r| record_value(&r, true)),
            id: Some(id),
        },
        Some(BuildCmd::Wait { build: id, timeout }) => Outcome {
            operation: "build.wait",
            result: ctx
                .repo()
                .and_then(|repo| build::wait(&repo, &id, Duration::from_secs(timeout)))
                .map(|r| record_value(&r, false)),
            id: Some(id),
        },
        Some(BuildCmd::Cancel { build: id, timeout }) => Outcome {
            operation: "build.cancel",
            result: ctx.repo().and_then(|repo| {
                let (r, report) = build::cancel(&repo, &id, Duration::from_secs(timeout))?;
                let mut v = record_value(&r, true);
                v["cancel"] = serde_json::to_value(report).expect("reports serialize");
                // The cancel is only done if nothing of the build is left.
                if r.cleanup.as_ref().is_some_and(|c| c["ok"] == false) {
                    return Err(Error::internal(
                        "cleanup_incomplete",
                        format!("build {id} ended but something of it is still there; see cleanup"),
                    )
                    .with_details(v));
                }
                Ok(v)
            }),
            id: Some(id),
        },
        Some(BuildCmd::Prune { remove }) => Outcome {
            operation: "build.prune",
            id: None,
            result: ctx.repo().and_then(|repo| build::prune(&repo, remove)),
        },
    }
}

pub fn supervise(ctx: &Ctx, a: SuperviseArgs) -> Outcome {
    // Detached, with stdout on /dev/null; the record and its logs are its output.
    let result = ctx
        .repo()
        .and_then(|repo| build::supervise(&repo, &a.build))
        .map(|_| Value::Null);
    Outcome {
        operation: "build.supervise",
        id: Some(a.build),
        result,
    }
}
