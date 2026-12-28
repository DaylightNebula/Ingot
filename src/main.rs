use std::{ffi::OsString, path::Path};

use anyhow::Context;
use clap::{Args, Parser, Subcommand};

pub mod build_script;
pub mod build_unit;
pub mod builder;
pub mod cargo_config;
pub mod clean;
pub mod compiler;
pub mod config;
pub mod file_lock;
pub mod jobs;
pub mod layout;
pub mod lock;
pub mod package;
pub mod plan;
pub mod privacy;
pub mod profile;
pub mod progress;
pub mod project;
pub mod resolver;
pub mod store;
pub mod target;
pub mod test_runner;
pub mod workspace;

pub use build_script::*;
pub use build_unit::*;
pub use builder::*;
pub use cargo_config::*;
pub use clean::*;
pub use compiler::*;
pub use config::*;
pub use file_lock::*;
pub use jobs::*;
pub use layout::*;
pub use lock::*;
pub use package::*;
pub use plan::*;
pub use privacy::*;
pub use profile::*;
pub use progress::*;
pub use project::*;
pub use resolver::*;
pub use store::*;
pub use target::*;
pub use test_runner::*;
pub use workspace::*;

/// Arguments of the ingot command line.
///
/// Fields:
/// * manifest_path: Manifest of the package or workspace to build.
/// * shared_folder: Location of the shared folder, replaces `INGOT_HOME`.
/// * jobs: How many compilers and build scripts run at the same time.
/// * packages: Members of the workspace to use.
/// * features: Features of these packages to enable.
/// * command: What to do with the packages.
#[derive(Debug, Parser)]
#[command(name = "ingot", version, about, long_about = None)]
pub struct Cli {
    #[arg(long, short, global = true, default_value = "Cargo.toml")]
    manifest_path: String,
    #[arg(long, short, global = true, value_name = "LOCATION", help = "Local folder for shared builds, replaces INGOT_HOME")]
    shared_folder: Option<OsString>,
    #[arg(
        long, short, global = true, value_name = "N", allow_hyphen_values = true,
        help = "Number of programs that run at the same time while compiling, the default is one for each core"
    )]
    jobs: Option<String>,
    #[command(flatten)]
    packages: PackageArgs,
    #[command(flatten)]
    features: FeatureArgs,
    #[command(subcommand)]
    command: Command
}

/// Selects members of the workspace.
///
/// Fields:
/// * package: Packages to use, as `name`, `name@version` or a pattern like `name*`.
/// * workspace: Whether to use every member.
#[derive(Debug, Default, Args)]
#[command(about = None, long_about = None)]
pub struct PackageArgs {
    #[arg(long, short, global = true, value_name = "PACKAGE")]
    package: Vec<String>,
    #[arg(long, global = true)]
    workspace: bool
}

/// Selects the features of the chosen packages.
///
/// Fields:
/// * features: Features to enable, separated by commas.
/// * all_features: Whether to enable every feature.
/// * no_default_features: Whether to leave out the default features.
#[derive(Debug, Default, Args)]
#[command(about = None, long_about = None)]
pub struct FeatureArgs {
    #[arg(long, short = 'F', global = true, value_delimiter = ',')]
    features: Vec<String>,
    #[arg(long, global = true)]
    all_features: bool,
    #[arg(long, global = true)]
    no_default_features: bool
}

/// What to do with the packages.
///
/// Every variant that compiles something has the `profile` to use.
///
/// Variants:
/// * Build: Compile the packages, `targets` has the crates to compile.
/// * Run: Compile a program and start it.  This is the program named `bin`, the example named `example`,
///   or else the only one.  `args` are passed to the program.
/// * Test: Run the tests of the packages.  `test` has integration tests to run, and `doc` is set to only run
///   the examples in the documentation.
/// * Bench: Run the benchmarks of the packages, `bench` has the ones to run.
/// * Check: Look for errors in the packages without creating their final files.
/// * Clean: Delete the `target` folder of the project.
/// * CleanAll: Delete everything in the shared folder, `target` folders are kept.
#[derive(Debug, Subcommand)]
pub enum Command {
    Build {
        #[command(flatten)]
        targets: TargetArgs,
        #[command(flatten)]
        profile: ProfileArgs
    },
    Run {
        #[arg(long, value_name = "NAME", help = "Start this program", conflicts_with = "example")]
        bin: Option<String>,
        #[arg(long, value_name = "NAME", help = "Start this example")]
        example: Option<String>,
        #[command(flatten)]
        profile: ProfileArgs,
        #[arg(last = true)]
        args: Vec<OsString>
    },
    Test {
        #[command(flatten)]
        targets: TargetArgs,
        #[arg(long, value_name = "NAME", help = "Run this integration test")]
        test: Vec<String>,
        #[arg(
            long,
            help = "Only run the examples in the documentation",
            conflicts_with_all = ["lib", "bins", "bin", "examples", "example", "test", "no_run"]
        )]
        doc: bool,
        #[command(flatten)]
        profile: ProfileArgs,
        #[command(flatten)]
        run: TestArgs
    },
    #[command(about = "Run the benchmarks of the packages")]
    Bench {
        #[command(flatten)]
        targets: TargetArgs,
        #[arg(long, value_name = "NAME", help = "Run this benchmark")]
        bench: Vec<String>,
        #[arg(long, value_name = "NAME", help = "Use this profile of the manifest instead of bench")]
        profile: Option<String>,
        #[command(flatten)]
        run: TestArgs
    },
    Check {
        #[command(flatten)]
        targets: TargetArgs,
        #[command(flatten)]
        profile: ProfileArgs
    },
    #[command(about = "Delete the target folder of this project")]
    Clean,
    #[command(about = "Delete the shared folder of all projects")]
    CleanAll
}

impl Command {
    /// Gets which crates of the packages the command needs.
    fn targets(&self) -> TargetRequest {
        let mut request = TargetRequest::default();
        match self {
            Self::Build { targets, .. } | Self::Check { targets, .. } => request.args = targets.clone(),
            Self::Run { bin, example, .. } => {
                request.mode = BuildMode::Run;
                request.args.bin = bin.iter().cloned().collect();
                request.args.example = example.iter().cloned().collect();
            },
            Self::Test { targets, test, doc, run, .. } => request = TargetRequest {
                mode: BuildMode::Test,
                args: targets.clone(),
                tests: test.clone(),
                doc: *doc,
                has_filter: run.filter.is_some(),
                no_run: run.no_run,
                ..request
            },
            Self::Bench { targets, bench, run, .. } => request = TargetRequest {
                mode: BuildMode::Bench,
                args: targets.clone(),
                benches: bench.clone(),
                has_filter: run.filter.is_some(),
                no_run: run.no_run,
                ..request
            },
            Self::Clean | Self::CleanAll => {}
        }
        request
    }

    /// Gets the name of the profile to compile with.
    fn profile(&self) -> &str {
        let (args, default) = match self {
            Self::Bench { profile, .. } => return profile.as_deref().unwrap_or("bench"),
            Self::Build { profile, .. } | Self::Run { profile, .. } | Self::Check { profile, .. } => (profile, "dev"),
            Self::Test { profile, .. } => (profile, "test"),
            Self::Clean | Self::CleanAll => return "dev"
        };
        if args.release { "release" } else { args.profile.as_deref().unwrap_or(default) }
    }
}

fn main() -> anyhow::Result<()> {
    // start the time that is shown at the end
    elapsed();
    let args = Cli::try_parse()?;

    // variables of cargo's config are for everything that ingot starts
    let mut config = CargoSettings::default();
    if !matches!(args.command, Command::Clean | Command::CleanAll) {
        config = CargoSettings::load(&std::env::current_dir()?)?;
        for (name, value) in config.environment()? {
            // SAFETY: There are no other threads yet, the runtime is created afterwards.
            unsafe { std::env::set_var(name, value); }
        }
    }
    tokio::runtime::Runtime::new()?.block_on(run(args, config))
}

/// Does what the user asked for, `config` has the settings of cargo.
async fn run(args: Cli, config: CargoSettings) -> anyhow::Result<()> {
    // the shared folder does not belong to a project, so this works everywhere
    if let Command::CleanAll = args.command {
        let shared = shared_location(args.shared_folder.as_deref())?;
        let is_deleted = clean_shared(&Layout::new(Path::new("target"), "debug", &shared))?;
        eprintln!("{} {shared:?}", if is_deleted { "Cleaned" } else { "Nothing to clean in" });
        return Ok(())
    }

    // load the workspace, a package without one is its own
    let workspace = Workspace::load(Path::new(&args.manifest_path))?;
    let target_folder = workspace.folder().join("target");

    // members share one folder, so a part of it cannot be cleaned
    if let Command::Clean = args.command {
        anyhow::ensure!(args.packages.package.is_empty(), "Cleaning single packages is not supported yet");
        let shared = shared_location(args.shared_folder.as_deref())?;
        let is_deleted = clean_project(&target_folder, &Layout::new(&target_folder, "debug", &shared))?;
        eprintln!("{} {target_folder:?}", if is_deleted { "Cleaned" } else { "Nothing to clean in" });
        return Ok(())
    }

    // choose the output folders and load the locked versions
    let shared = shared_folder(args.shared_folder.as_deref())?;
    let profile = Profile::load(&workspace, args.command.profile())?.with_incremental(config.incremental());
    let jobs = config.jobs(args.jobs.as_deref())?;
    let layout = Layout::new(&target_folder, profile.folder(), &shared);
    let lock = LockFile::load(layout.lock_file(), &workspace.folder().join("Cargo.lock"))?;

    let unused = unused_folders(&target_folder);
    if !unused.is_empty() { eprintln!("note: Downloads are shared now, you can delete {unused:?}"); }

    // keep the shared folder from being cleaned during downloads, the builder does this on its own
    let in_use = FileLock::shared(&layout.shared_store().join("in-use")).ok();

    // resolve the chosen packages, like cargo this uses the config of the current folder
    let registries = Registries::load(&layout.registries(), &std::env::current_dir()?)?;
    let mut resolver = PackageResolver::new(&layout, lock)
        .with_registries(registries)
        .with_patches(load_patches(&workspace)?);
    let mut project = Project::from_workspace(
        &workspace,
        &args.packages,
        &args.features,
        &args.command.targets(),
        &mut resolver
    ).await?;
    resolver.save_lock(layout.lock_file())?;
    project.resolve_project(&mut resolver).await?;

    let packages = project.packages().values().chain(project.roots()).collect::<Vec<_>>();
    for spec in profile.unused_overrides(&packages) {
        eprintln!("warning: The profile {:?} changes the package {spec:?}, but that is not used", profile.name());
    }

    drop(in_use);

    // use the flags and linker of the user
    let target = BuildTarget::host().await?;
    let flags = config.flags(&target)?;
    let target = target.with_flags(flags).await?;

    // dispatch command
    let is_bench = matches!(args.command, Command::Bench { .. });
    match args.command {
        Command::Build { .. } => {
            let built = Builder::new(profile, target, layout).with_jobs(jobs)
                .build(&project)
                .await?;
            for file in built.iter().flat_map(|package| &package.outputs) { eprintln!("Build complete and saved to {file:?}"); }
        },
        Command::Run { args, .. } => {
            let mut builder = Builder::new(profile, target, layout).with_jobs(jobs);
            let built = builder.build(&project).await?;
            let (Some((package, _)), Some(built)) = (project.goals().next(), built.first())
                else { anyhow::bail!("There is no program to run") };
            let mut program = builder.program(package, built)?;
            program.args(args);

            // on Windows ingot keeps running, the program must not keep other builds waiting
            drop(builder);
            eprintln!("Running {:?}", built.file);
            start(program)?;
        },
        Command::Test { run, .. } | Command::Bench { run, .. } => {
            let mut builder = Builder::new(profile, target, layout).with_jobs(jobs);
            run_tests(&mut builder, &project, &run, is_bench).await?;
        },
        Command::Check { .. } => {
            Builder::new(profile, target, layout).with_jobs(jobs)
                .check(&project)
                .await?;
        },
        // these do not need a project and are already done
        Command::Clean | Command::CleanAll => {}
    }

    Ok(())
}

/// Replaces ingot with a program, so its exit code and any signal reach the caller unchanged.
#[cfg(unix)]
fn start(mut program: std::process::Command) -> anyhow::Result<()> {
    use std::os::unix::process::CommandExt;

    // only returns if the program could not be started
    let error = program.exec();
    Err(error).with_context(|| format!("Failed to start {:?}", program.get_program()))
}

/// Runs a program and exits with its exit code.
#[cfg(not(unix))]
fn start(mut program: std::process::Command) -> anyhow::Result<()> {
    let status = program
        .status()
        .with_context(|| format!("Failed to start {:?}", program.get_program()))?;
    std::process::exit(status.code().unwrap_or(1))
}
