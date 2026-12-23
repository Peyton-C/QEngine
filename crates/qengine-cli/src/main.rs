//! qengine: inspect QEngine's products, firmware and instances, and run sessions.
//!
//! With --json every request writes exactly one versioned JSON document to
//! stdout, success or failure, and diagnostics go to stderr. Without it the same
//! result is printed for people. The exit code follows the result's status.

mod build_cmd;
mod guest_cmd;
mod human;
mod input_cmd;
mod layer_cmd;
mod session_cmd;

use clap::{Args, Parser, Subcommand};
use qengine_core::envelope::{API_VERSION, Envelope, QENGINE_VERSION};
use qengine_core::host::RealHost;
use qengine_core::instance::{self, Repo};
use qengine_core::launch::{LaunchRequest, Virgl};
use qengine_core::registry::Registry;
use qengine_core::{Error, Result, firmware};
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
    Ok(to_value(&report))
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

fn main() {
    // A host service's helper writes to the guest whatever it prints, so it is
    // off before anything here can.
    let raw: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if raw.get(1).is_some_and(|a| a == qengine_core::network::HELPER_COMMAND) {
        std::process::exit(qengine_core::hostservice::main(&raw));
    }
    let args: Vec<String> = std::env::args().collect();
    let json_requested = args.iter().skip(1).take_while(|a| *a != "--").any(|a| a == "--json");
    let cli = match Cli::try_parse_from(&args) {
        Ok(cli) => cli,
        Err(e) => {
            use clap::error::ErrorKind;
            if matches!(
                e.kind(),
                ErrorKind::DisplayHelp
                    | ErrorKind::DisplayVersion
                    | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
            ) && !json_requested
            {
                e.exit();
            }
            if json_requested {
                let message = e.render().to_string();
                eprint!("{message}");
                let first = message
                    .lines()
                    .next()
                    .unwrap_or("invalid arguments")
                    .trim_start_matches("error: ")
                    .to_string();
                let env = Envelope::err("cli", None, Error::invalid("invalid_arguments", first));
                println!("{}", serde_json::to_string(&env).unwrap());
                std::process::exit(env.exit_code());
            }
            e.exit();
        }
    };
    let ctx = Ctx {
        root_flag: cli.root.clone(),
    };
    let json = cli.json;
    let outcome = run(&ctx, cli.command, json);
    let envelope = match outcome.result {
        Ok(v) => Envelope::ok(outcome.operation, outcome.id, v),
        Err(e) => Envelope::err(outcome.operation, outcome.id, e),
    };
    if json {
        println!("{}", serde_json::to_string(&envelope).unwrap());
    } else {
        human::print(&envelope);
    }
    std::process::exit(envelope.exit_code());
}
