//! `qengine host`: this machine as an execution host.

use crate::{Ctx, Outcome};
use clap::Subcommand;
use qengine_core::remote::serve;
use qengine_core::{identity, probe};

#[derive(Subcommand)]
pub enum HostCmd {
    /// Report a machine's CPU, memory and space, and which guests start there,
    /// by starting each QEMU for a moment without running a guest.
    Probe {
        /// The host to ask over ssh, as with --host. Without one, this machine.
        #[arg(value_name = "HOST")]
        on_host: Option<String>,
    },
}

pub fn host(ctx: &Ctx, command: HostCmd) -> Outcome {
    match command {
        HostCmd::Probe { .. } => Outcome {
            operation: "host.probe",
            id: None,
            result: ctx.registry().map(|registry| {
                let repo = ctx.repo().ok();
                let mut v = probe::probe(repo.as_ref(), &registry);
                v["runtime"] = identity::runtime_build();
                v["install"] = repo.and_then(|r| serve::install_record(&r.root)).into();
                v
            }),
        },
    }
}
