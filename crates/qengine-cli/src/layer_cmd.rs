//! layer and snapshot: the CLI over qengine_core::store and ::snapshot.

use crate::session_cmd::NetworkArgs;
use crate::{Ctx, LaunchArgs, Outcome, caller_env};
use clap::{Args, Subcommand};
use qengine_core::host::RealHost;
use qengine_core::registry::Registry;
use qengine_core::session::{self, StartOptions};
use qengine_core::snapshot::{self, CreateRequest};
use qengine_core::store::{self, What};
use qengine_core::{Error, Result};
use serde_json::{Value, json};
use std::time::Duration;

#[derive(Subcommand)]
pub enum LayerCmd {
    /// List layers with their size, the session on each and whether it can start.
    List {
        /// Only this instance's.
        instance: Option<String>,
    },
    /// Show one layer.
    Inspect {
        /// The instance it is over.
        instance: String,
        /// Its name, as given to `start --layer`.
        layer: String,
    },
    /// Forget a drive that guests on the layer wrote to, with what they wrote.
    /// The image itself stays as it is.
    DropDrive {
        /// The instance the layer is over.
        instance: String,
        /// The layer's name.
        layer: String,
        /// The drive's serial, as `layer inspect` lists it.
        serial: String,
    },
    /// Delete a layer that no session is on.
    Remove {
        /// The instance it is over, which may be gone.
        instance: String,
        /// Its name, as given to `start --layer`.
        layer: String,
    },
}

#[derive(Subcommand)]
pub enum SnapshotCmd {
    /// Save the disks and memory of a running session that is on a layer. The
    /// guest is paused meanwhile and runs on afterwards.
    Create {
        /// The session's ID.
        session: String,
        /// A name for it, not yet used by this instance's snapshots.
        snapshot: String,
        /// Seconds to allow in all. The guest is resumed when they run out.
        #[arg(long, default_value_t = 300)]
        timeout: u64,
    },
    /// List snapshots with their size, checked against the instance's images.
    List {
        /// Only this instance's.
        instance: Option<String>,
    },
    /// Show one snapshot and whether it would resume with the launch given.
    Inspect(SnapshotInspectArgs),
    /// Delete a snapshot. Sessions restored from it have copies of their own.
    Remove {
        /// The instance it is of, which may be gone.
        instance: String,
        /// Its name.
        snapshot: String,
    },
}

#[derive(Args)]
pub struct SnapshotInspectArgs {
    /// The instance it is of.
    pub instance: String,
    /// Its name.
    pub snapshot: String,
    #[command(flatten)]
    pub launch: LaunchArgs,
    #[command(flatten)]
    pub network: NetworkArgs,
    /// Resolve as if from an environment without launcher overrides (MEM, ACCEL,
    /// QEMU_BIN and the rest), instead of this shell's.
    #[arg(long)]
    pub ignore_env: bool,
    /// Fail unless it would resume here.
    #[arg(long)]
    pub require_usable: bool,
}

fn entry(operation: &'static str, instance: &str, name: &str, result: Result<Value>) -> Outcome {
    Outcome {
        operation,
        id: Some(format!("{instance}/{name}")),
        result,
    }
}

pub fn layer(ctx: &Ctx, c: LayerCmd) -> Outcome {
    let repo = ctx.repo().inspect(|repo| {
        store::sweep_partials(repo);
        session::sweep_copies(&session::state_root(repo));
    });
    match c {
        LayerCmd::List { instance } => Outcome {
            operation: "layer.list",
            id: None,
            result: repo
                .and_then(|repo| store::layer_reports(&repo, instance.as_deref()))
                .map(|l| json!({ "layers": l })),
        },
        LayerCmd::Inspect { instance, layer } => entry(
            "layer.inspect",
            &instance,
            &layer,
            repo.and_then(|repo| store::layer_report(&repo, &instance, &layer)),
        ),
        LayerCmd::DropDrive {
            instance,
            layer,
            serial,
        } => entry(
            "layer.drop_drive",
            &instance,
            &layer,
            repo.and_then(|repo| store::drop_drive(&repo, &instance, &layer, &serial)),
        ),
        LayerCmd::Remove { instance, layer } => entry(
            "layer.remove",
            &instance,
            &layer,
            repo.and_then(|repo| store::remove(&repo, What::Layer, &instance, &layer)),
        ),
    }
}

fn inspect(repo: &qengine_core::instance::Repo, a: &SnapshotInspectArgs) -> Result<Value> {
    let registry = Registry::load(Some(&repo.root))?;
    let mut options = StartOptions {
        display: a.launch.display.clone(),
        gl: match (a.launch.gl, a.launch.no_gl) {
            (true, _) => Some(true),
            (_, true) => Some(false),
            _ => None,
        },
        ..Default::default()
    };
    a.network.apply(&mut options);
    let env = caller_env(a.ignore_env);
    let v = session::snapshot_against(
        repo,
        &registry,
        &RealHost::new(true),
        &a.instance,
        &a.snapshot,
        &env,
        options,
    )?;
    if a.require_usable && v["usable"] != true {
        let why: Vec<&str> = v["problems"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| p["message"].as_str())
            .collect();
        return Err(Error::conflict(
            "snapshot_unusable",
            format!("snapshot {} would not resume here: {}", a.snapshot, why.join("; ")),
        )
        .with_details(v));
    }
    Ok(v)
}

pub fn snapshot(ctx: &Ctx, c: SnapshotCmd) -> Outcome {
    let repo = ctx.repo().inspect(|repo| {
        store::sweep_partials(repo);
        session::sweep_copies(&session::state_root(repo));
    });
    match c {
        SnapshotCmd::Create {
            session: id,
            snapshot: name,
            timeout,
        } => {
            // The entry belongs to an instance the caller did not name.
            let instance = repo
                .as_ref()
                .ok()
                .and_then(|r| session::find(r, &id).ok())
                .map(|r| r.instance)
                .unwrap_or_default();
            let result = repo.and_then(|repo| {
                snapshot::create(CreateRequest {
                    repo: &repo,
                    session: &id,
                    name: &name,
                    timeout: Duration::from_secs(timeout.max(1)),
                })
            });
            entry("snapshot.create", &instance, &name, result)
        }
        SnapshotCmd::List { instance } => Outcome {
            operation: "snapshot.list",
            id: None,
            result: repo
                .and_then(|repo| store::snapshot_reports(&repo, instance.as_deref()))
                .map(|l| json!({ "snapshots": l })),
        },
        SnapshotCmd::Inspect(a) => entry(
            "snapshot.inspect",
            &a.instance,
            &a.snapshot,
            repo.and_then(|repo| inspect(&repo, &a)),
        ),
        SnapshotCmd::Remove {
            instance,
            snapshot: name,
        } => entry(
            "snapshot.remove",
            &instance,
            &name,
            repo.and_then(|repo| store::remove(&repo, What::Snapshot, &instance, &name)),
        ),
    }
}
