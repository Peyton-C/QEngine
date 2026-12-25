//! qengine: inspect QEngine's products, firmware and instances, and run sessions.
//!
//! With --json every request writes exactly one versioned JSON document to
//! stdout, success or failure, and diagnostics go to stderr. Without it the same
//! result is printed for people. The exit code follows the result's status.

#[macro_use]
mod out;

mod build_cmd;
mod guest_cmd;
mod host_cmd;
mod human;
mod input_cmd;
mod layer_cmd;
mod remote_cmd;
mod session_cmd;

use clap::{Args, Parser, Subcommand};
use host_cmd::HostCmd;
use qengine_core::envelope::{API_VERSION, Envelope, QENGINE_VERSION};
use qengine_core::host::RealHost;
use qengine_core::instance::{self, Repo};
use qengine_core::launch::{LaunchRequest, Virgl};
use qengine_core::registry::Registry;
use qengine_core::remote::serve;
use qengine_core::{Error, Result, firmware, uninstrumented};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "qengine", version, about = "Inspect and run QEngine instances")]
struct Cli {
    /// Write one JSON result to stdout instead of text.
    #[arg(long, global = true)]
    json: bool,
    /// The QEngine checkout to use. Defaults to $QENGINE_ROOT, then the checkout
    /// containing the current directory, then the one containing this binary.
    #[arg(long, global = true, value_name = "DIR")]
    root: Option<PathBuf>,
    /// Do it on this host over ssh, an alias or [user@]name. A session there is
    /// HOST:ID, with which later commands need no --host.
    #[arg(long = "host", global = true, value_name = "HOST")]
    on: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Print the CLI and API versions.
    Version,
    /// Products QEngine can build an instance as.
    #[command(subcommand)]
    Product(ProductCmd),
    /// Firmware images, without extracting them.
    #[command(subcommand)]
    Firmware(FirmwareCmd),
    /// Instances under build/instances.
    #[command(subcommand)]
    Instance(InstanceCmd),
    /// Same as `instance inspect`.
    Inspect(InspectArgs),
    /// Reserve a session ID for an instance before starting it.
    Reserve(session_cmd::ReserveArgs),
    /// Start a detached session for an instance.
    Start(session_cmd::StartArgs),
    /// Stop a session. Safe to repeat.
    Stop(session_cmd::StopArgs),
    /// Wait for a session to reach a state.
    Wait(session_cmd::WaitArgs),
    /// Sessions on this host.
    #[command(subcommand)]
    Session(session_cmd::SessionCmd),
    /// Layers: named, kept overlays a session writes to in place of its
    /// instance's images.
    #[command(subcommand)]
    Layer(layer_cmd::LayerCmd),
    /// Snapshots: a session's disks and memory, for `start --from`.
    #[command(subcommand)]
    Snapshot(layer_cmd::SnapshotCmd),
    /// Guest access: SSH through the session's private forward.
    #[command(subcommand)]
    Access(guest_cmd::AccessCmd),
    /// Run a command in the guest.
    Exec(guest_cmd::ExecArgs),
    /// Observe a session's VM, guest and Engine.
    Health(guest_cmd::HealthArgs),
    /// Save the session's display as a PNG.
    Screenshot(guest_cmd::ScreenshotArgs),
    /// Touch a session's screen or work its panel's controls.
    Input(input_cmd::InputArgs),
    /// Copy a session's diagnostics into a directory.
    Collect(guest_cmd::CollectArgs),
    /// This machine or another, and the guests it can run.
    #[command(subcommand)]
    Host(HostCmd),
    /// Copy an instance to --host, sending what that host does not have.
    Push(remote_cmd::PushArgs),
    /// Reach a remote session's VNC, SSH or forward at a port of 127.0.0.1
    /// here, for as long as this runs.
    Tunnel(remote_cmd::TunnelArgs),
    /// Build an instance with new_instance.sh as a detached job, or list,
    /// inspect, wait for, cancel and prune builds.
    Build(build_cmd::BuildArgs),
    #[command(name = "__supervise", hide = true)]
    Supervise(session_cmd::SuperviseArgs),
    #[command(name = "__build-supervise", hide = true)]
    BuildSupervise(build_cmd::SuperviseArgs),
}

#[derive(Subcommand)]
enum ProductCmd {
    /// List every product code.
    List,
    /// Show one product's family, architecture, defaults and support.
    Inspect { code: String },
}

#[derive(Subcommand)]
enum FirmwareCmd {
    /// Read a firmware image's container header and name.
    Inspect {
        path: PathBuf,
        /// Also hash the whole image with SHA-256.
        #[arg(long)]
        digest: bool,
    },
}

#[derive(Subcommand)]
enum InstanceCmd {
    /// List instances with their state and ports.
    List(EnvArgs),
    /// Show an instance's configuration and resolved launch settings.
    Inspect(InspectArgs),
    /// Remove an instance and its disks, unless a session, a build or
    /// run_instance.sh is using it.
    Remove {
        /// The instance under build/instances.
        name: String,
        /// Delete its layers and snapshots with it. Without it an instance that
        /// has any is refused.
        #[arg(long)]
        remove_dependents: bool,
    },
}

#[derive(Args, Clone, Default)]
pub struct EnvArgs {
    /// Resolve as if from an environment without launcher overrides (MEM, ACCEL,
    /// QEMU_BIN and the rest), instead of this shell's.
    #[arg(long)]
    pub ignore_env: bool,
    /// Do not run QEMU's help queries; GL and audio support are then reported
    /// as unprobed.
    #[arg(long)]
    pub no_host_probe: bool,
}

#[derive(Args, Clone)]
pub struct LaunchArgs {
    /// Display mode for this run, as run_instance.sh --display.
    #[arg(long, value_name = "MODE")]
    pub display: Option<String>,
    /// Render on the host GPU, as run_instance.sh --gl.
    #[arg(long, conflicts_with = "no_gl")]
    pub gl: bool,
    /// Render on the guest CPU, as run_instance.sh --no-gl.
    #[arg(long)]
    pub no_gl: bool,
}

#[derive(Args)]
struct InspectArgs {
    name: String,
    #[command(flatten)]
    launch: LaunchArgs,
    #[command(flatten)]
    env: EnvArgs,
    /// Fail unless the instance is ready to launch here.
    #[arg(long)]
    require_ready: bool,
    /// Fail unless the instance's build and its images, read again now, hold
    /// no MONTERO, mods, health collector or foreign preload.
    #[arg(long)]
    require_uninstrumented: bool,
}

pub struct Ctx {
    pub root_flag: Option<PathBuf>,
}

impl Ctx {
    pub fn repo(&self) -> Result<Repo> {
        let explicit = self
            .root_flag
            .clone()
            .map(|r| (r, "--root"))
            .or_else(|| std::env::var_os("QENGINE_ROOT").map(|r| (PathBuf::from(r), "QENGINE_ROOT")));
        if let Some((r, from)) = explicit {
            if r.join("scripts/qemu/run_instance.sh").is_file() {
                return Ok(Repo {
                    root: std::path::absolute(&r).unwrap_or(r),
                });
            }
            return Err(Error::invalid(
                "repo_not_found",
                format!(
                    "{from} {} is not a QEngine checkout (no scripts/qemu/run_instance.sh)",
                    r.display()
                ),
            ));
        }
        let found = std::env::current_dir().ok().and_then(|d| Repo::find(&d)).or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|e| e.canonicalize().ok())
                .and_then(|e| Repo::find(&e))
        });
        found.ok_or_else(|| {
            Error::invalid(
                "repo_not_found",
                "no QEngine checkout here; pass --root or set QENGINE_ROOT",
            )
        })
    }

    /// A checkout's registry when there is one, the built-in copy otherwise.
    pub fn registry(&self) -> Result<Registry> {
        let repo = self.repo().ok();
        Registry::load(repo.as_ref().map(|r| r.root.as_path()))
    }
}

pub fn caller_env(ignore: bool) -> BTreeMap<String, String> {
    if ignore {
        return BTreeMap::new();
    }
    std::env::vars().collect()
}

pub fn launch_request(repo: &Repo, launch: &LaunchArgs, env: &EnvArgs) -> LaunchRequest {
    LaunchRequest {
        repo_root: repo.root.clone(),
        caller_env: caller_env(env.ignore_env),
        display: launch.display.clone(),
        virgl: if launch.gl {
            Some(Virgl::On)
        } else if launch.no_gl {
            Some(Virgl::Off)
        } else {
            None
        },
        ask_instance_qemu: false,
        session_env: BTreeMap::new(),
        ports: Default::default(),
    }
}

/// What a command produced: the envelope's operation and ID, and its result.
pub struct Outcome {
    pub operation: &'static str,
    pub id: Option<String>,
    pub result: Result<Value>,
}

fn to_value<T: serde::Serialize>(v: &T) -> Value {
    serde_json::to_value(v).expect("results serialize")
}

fn instance_inspect(ctx: &Ctx, a: &InspectArgs) -> Result<Value> {
    let repo = ctx.repo()?;
    let registry = Registry::load(Some(&repo.root))?;
    let host = RealHost::new(!a.env.no_host_probe);
    let req = launch_request(&repo, &a.launch, &a.env);
    let held = match a.require_uninstrumented {
        true => Some(uninstrumented::hold_first(&repo.instance_dir(&a.name)?)),
        false => None,
    };
    let report = instance::inspect(&repo, &registry, &a.name, &req, &host)?;
    if a.require_ready && !report.launchable_here {
        let reasons: Vec<String> = report
            .problems
            .iter()
            .chain(report.launch.problems.iter())
            .map(|n| n.message.clone())
            .collect();
        return Err(Error::invalid(
            "instance_not_ready",
            format!("{} cannot launch here: {}", a.name, reasons.join("; ")),
        )
        .with_details(json!({ "state": report.state, "problems": reasons })));
    }
    let mut result = to_value(&report);
    if let Some(held) = &held {
        result["uninstrumented"] = uninstrumented::require(&report, &host, held)?;
    }
    Ok(result)
}

fn run(ctx: &Ctx, command: Command, json: bool) -> Outcome {
    match command {
        Command::Version => Outcome {
            operation: "version",
            id: None,
            result: Ok(json!({
                "qengine_version": QENGINE_VERSION,
                "api_version": API_VERSION,
                "repo_root": ctx.repo().ok().map(|r| r.root),
            })),
        },
        Command::Product(ProductCmd::List) => Outcome {
            operation: "product.list",
            id: None,
            result: ctx.registry().map(|r| {
                let products: Vec<Value> = r.products.iter().map(|p| product_value(&r, p)).collect();
                json!({ "products": products, "registry": r.source })
            }),
        },
        Command::Product(ProductCmd::Inspect { code }) => Outcome {
            operation: "product.inspect",
            id: Some(code.clone()),
            result: ctx.registry().and_then(|r| match r.product(&code) {
                Some(p) => Ok(json!({ "product": product_value(&r, p), "family": r.family(&p.family, &p.arch), "registry": r.source })),
                None => Err(Error::invalid("unknown_product", format!("{code} is not in the product registry"))
                    .with_details(json!({ "known": r.products.iter().map(|p| &p.code).collect::<Vec<_>>() }))),
            }),
        },
        Command::Firmware(FirmwareCmd::Inspect { path, digest }) => Outcome {
            operation: "firmware.inspect",
            id: Some(path.display().to_string()),
            result: ctx.registry().and_then(|r| firmware::inspect(&path, &r, digest)).map(|f| to_value(&f)),
        },
        Command::Instance(InstanceCmd::List(env)) => Outcome {
            operation: "instance.list",
            id: None,
            result: ctx.repo().and_then(|repo| {
                let registry = Registry::load(Some(&repo.root))?;
                let host = RealHost::new(!env.no_host_probe);
                let req = launch_request(&repo, &LaunchArgs { display: None, gl: false, no_gl: false }, &env);
                let (entries, notes) = instance::list(&repo, &registry, &req, &host)?;
                Ok(json!({ "instances_dir": repo.instances_dir(), "instances": entries, "warnings": notes }))
            }),
        },
        Command::Instance(InstanceCmd::Remove {
            name,
            remove_dependents,
        }) => Outcome {
            operation: "instance.remove",
            id: Some(name.clone()),
            result: ctx.repo().and_then(|repo| instance::remove(&repo, &name, remove_dependents)),
        },
        Command::Instance(InstanceCmd::Inspect(a)) | Command::Inspect(a) => Outcome {
            operation: "instance.inspect",
            id: Some(a.name.clone()),
            result: instance_inspect(ctx, &a),
        },
        Command::Reserve(a) => session_cmd::reserve(ctx, a),
        Command::Start(a) => session_cmd::start(ctx, a),
        Command::Stop(a) => session_cmd::stop(ctx, a),
        Command::Wait(a) => session_cmd::wait(ctx, a),
        Command::Session(c) => session_cmd::session(ctx, c),
        Command::Layer(c) => layer_cmd::layer(ctx, c),
        Command::Snapshot(c) => layer_cmd::snapshot(ctx, c),
        Command::Supervise(a) => session_cmd::supervise(ctx, a),
        Command::Access(c) => guest_cmd::access(ctx, c),
        Command::Exec(a) => guest_cmd::exec(ctx, a, json),
        Command::Health(a) => guest_cmd::health(ctx, a),
        Command::Screenshot(a) => guest_cmd::screenshot(ctx, a),
        Command::Input(a) => input_cmd::input(ctx, a),
        Command::Collect(a) => guest_cmd::collect(ctx, a),
        Command::Host(c) => host_cmd::host(ctx, c),
        // With a host, both are done before this.
        Command::Push(a) => Outcome {
            operation: "instance.push",
            id: Some(a.instance),
            result: Err(remote_cmd::push_needs_host()),
        },
        Command::Tunnel(a) => Outcome {
            operation: "tunnel",
            result: remote_cmd::local_tunnel(ctx.repo(), &a),
            id: Some(a.session),
        },
        Command::Build(a) => build_cmd::run(ctx, a),
        Command::BuildSupervise(a) => build_cmd::supervise(ctx, a),
    }
}

/// A product with the three levels of support kept apart: known to the
/// registry, mapped to a builder row, and booted.
fn product_value(r: &Registry, p: &qengine_core::registry::Product) -> Value {
    let family = r.family(&p.family, &p.arch);
    json!({
        "code": p.code,
        "name": p.name,
        "family": p.family,
        "arch": p.arch,
        "soc": p.soc,
        "signed": p.signed,
        "displays": p.displays,
        "image_prefixes": p.image_prefixes,
        "support": {
            "known": true,
            "mapped": family.is_some(),
            "builder": family.map(|f| &f.builder),
            "builder_default": family.is_some_and(|f| f.default_product == p.code),
            "verified": !p.booted.is_empty(),
            "booted": p.booted,
            // Null where the CLI cannot say whether the application runs.
            "application": family.and_then(|f| f.application.as_ref()),
        },
    })
}

/// Where the one result goes.
struct Delivery {
    json: bool,
    /// Set by `__remote`, which passes the envelope on and leaves stdout and
    /// stderr to the guest.
    fd: Option<std::fs::File>,
}

impl Delivery {
    /// Take the descriptor from the environment, so that nothing this process
    /// starts, a supervisor or QEMU, holds the pipe open or is told of it.
    fn new() -> Delivery {
        use std::os::fd::FromRawFd;
        let fd = std::env::var(serve::ENVELOPE_FD)
            .ok()
            .and_then(|v| v.parse::<i32>().ok())
            .filter(|fd| *fd > 2);
        // SAFETY: no thread runs yet, and the descriptor is this process's
        // alone, made for it by the one that started it.
        let fd = unsafe {
            std::env::remove_var(serve::ENVELOPE_FD);
            fd.filter(|fd| libc::fcntl(*fd, libc::F_SETFD, libc::FD_CLOEXEC) == 0)
                .map(|fd| std::fs::File::from_raw_fd(fd))
        };
        Delivery { json: false, fd }
    }

    fn give(&self, envelope: &Envelope) {
        use std::io::Write;
        if let Some(mut f) = self.fd.as_ref() {
            let _ = f.write_all(&serde_json::to_vec(envelope).unwrap());
        } else if self.json {
            println!("{}", serde_json::to_string(envelope).unwrap());
        } else if envelope.host.is_some() {
            human::print(&remote_cmd::for_people(envelope));
        } else {
            human::print(envelope);
        }
    }
}

fn main() {
    // A host service's helper writes to the guest whatever it prints, so it is
    // off before anything here can.
    let raw: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if raw.get(1).is_some_and(|a| a == qengine_core::network::HELPER_COMMAND) {
        std::process::exit(qengine_core::hostservice::main(&raw));
    }
    if raw.len() == 2 && raw[1] == serve::COMMAND {
        remote_cmd::serve_remote();
    }
    let args: Vec<String> = std::env::args().collect();
    let mut delivery = Delivery::new();
    let json_requested = args.iter().skip(1).take_while(|a| *a != "--").any(|a| a == "--json");
    delivery.json = json_requested;
    let cli = match Cli::try_parse_from(&args) {
        Ok(cli) => cli,
        Err(e) => {
            use clap::error::ErrorKind;
            let structured = json_requested || delivery.fd.is_some();
            if matches!(
                e.kind(),
                ErrorKind::DisplayHelp
                    | ErrorKind::DisplayVersion
                    | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
            ) && !structured
            {
                e.exit();
            }
            if structured {
                let message = e.render().to_string();
                eprintln!("{}", message.trim_end_matches('\n'));
                let first = message
                    .lines()
                    .next()
                    .unwrap_or("invalid arguments")
                    .trim_start_matches("error: ")
                    .to_string();
                let env = Envelope::err("cli", None, Error::invalid("invalid_arguments", first));
                delivery.give(&env);
                std::process::exit(env.exit_code());
            }
            e.exit();
        }
    };
    let ctx = Ctx {
        root_flag: cli.root.clone(),
    };
    let json = cli.json;
    delivery.json = json;
    let probed = match &cli.command {
        Command::Host(HostCmd::Probe { on_host: Some(h) }) => Some(h.clone()),
        _ => None,
    };
    let target = match (&cli.on, probed) {
        (Some(a), Some(b)) if *a != b => Err(Error::invalid(
            "host_mismatch",
            format!("this names both {a} and {b}; one command is for one host"),
        )),
        (a, b) => remote_cmd::target(&args[1..], a.as_deref().or(b.as_deref())),
    };
    let envelope = match target {
        Err(e) => Envelope::err("cli", None, e),
        Ok(Some(remote)) => match &cli.command {
            Command::Push(a) => remote.push(ctx.repo(), a),
            Command::Tunnel(a) => std::process::exit(remote.tunnel(a, &|e| delivery.give(e))),
            _ => remote.run(json),
        },
        Ok(None) => {
            let outcome = run(&ctx, cli.command, json);
            match outcome.result {
                Ok(v) => Envelope::ok(outcome.operation, outcome.id, v),
                Err(e) => Envelope::err(outcome.operation, outcome.id, e),
            }
        }
    };
    delivery.give(&envelope);
    if let Some(why) = out::undelivered() {
        eprintln!("error[output_failed]: the result could not be written to stdout: {why}");
        // What the command did stands, but whoever kept its output has none.
        std::process::exit(match envelope.exit_code() {
            0 => qengine_core::Status::InternalError.exit_code(),
            code => code,
        });
    }
    std::process::exit(envelope.exit_code());
}
