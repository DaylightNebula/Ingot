use std::{ffi::OsString, path::Path};

use anyhow::Context;
use clap::{Args, Parser, Subcommand};

pub mod builder;
pub mod commands;
pub mod manifest;
pub mod progress;
pub mod resolver;
pub mod storage;

pub use builder::*;
pub use commands::*;
pub use manifest::*;
pub use progress::*;
pub use resolver::*;
pub use storage::*;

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
/// * Add: Add dependencies to the manifest of a package, `args` has the crates.
/// * Update: Select the newest versions of the locked `crates`, or of all if there are none.  Only shows
///   them if `dry_run` is set.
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
    #[command(about = "Add dependencies to the Cargo.toml of a package")]
    Add {
        #[command(flatten)]
        args: AddArgs
    },
    #[command(about = "Update the locked versions of dependencies")]
    Update {
        #[arg(value_name = "CRATE", help = "Crates to update as name or name@version, the default is all")]
        crates: Vec<String>,
        #[arg(long, help = "Show the new versions without saving them")]
        dry_run: bool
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
            Self::Add { .. } | Self::Update { .. } | Self::Clean | Self::CleanAll => {}
        }
        request
    }

    /// Gets the name of the profile to compile with.
    fn profile(&self) -> &str {
        let (args, default) = match self {
            Self::Bench { profile, .. } => return profile.as_deref().unwrap_or("bench"),
            Self::Build { profile, .. } | Self::Run { profile, .. } | Self::Check { profile, .. } => (profile, "dev"),
            Self::Test { profile, .. } => (profile, "test"),
            Self::Add { .. } | Self::Update { .. } | Self::Clean | Self::CleanAll => return "dev"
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

    // these only change the manifest or the lock file, nothing is compiled
    match &args.command {
        Command::Add { args: add } => {
            return add_dependencies(&workspace, &args.packages, &args.features, add, &layout, lock).await
        },
        Command::Update { crates, dry_run } => {
            // like in cargo, crates can be named with --package too
            let crates = [crates.as_slice(), &args.packages.package].concat();
            let mut unlocked = lock.clone();
            unlocked.unlock(&crates)?;
            return update_lock(&workspace, &layout, &lock, unlocked, *dry_run).await
        },
        _ => {}
    }

    // resolve the chosen packages
    let mut resolver = create_resolver(&workspace, &layout, lock)?;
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
        Command::Add { .. } | Command::Update { .. } | Command::Clean | Command::CleanAll => {}
    }

    Ok(())
}

/// Creates the resolver of a workspace.  Like cargo this uses the config of the current folder.
fn create_resolver(workspace: &Workspace, layout: &Layout, lock: LockFile) -> anyhow::Result<PackageResolver> {
    let registries = Registries::load(&layout.registries(), &std::env::current_dir()?)?;
    let resolver = PackageResolver::new(layout, lock)
        .with_registries(registries)
        .with_patches(load_patches(workspace)?);
    Ok(resolver)
}

/// Adds dependencies to the only chosen package.  Its manifest is restored if they cannot be used.
async fn add_dependencies(
    workspace: &Workspace,
    packages: &PackageArgs,
    features: &FeatureArgs,
    add: &AddArgs,
    layout: &Layout,
    lock: LockFile
) -> anyhow::Result<()> {
    let chosen = workspace.select(packages)?;
    let [(folder, _)] = chosen[..] else {
        anyhow::bail!(
            "Dependencies can only be added to one package, choose one of {:?} with --package",
            chosen.iter().map(|(_, member)| member.config.package().name()).collect::<Vec<_>>()
        )
    };

    // locked versions would hide newer ones
    let mut resolver = create_resolver(workspace, layout, LockFile::default())?;
    let (before, after) = add.edit(workspace, folder, features, &mut resolver).await?;
    if add.dry_run {
        eprintln!("This is a dry run, nothing was changed");
        return Ok(())
    }

    // check the new manifest by selecting the versions
    let manifest = folder.join("Cargo.toml");
    std::fs::write(&manifest, &after).with_context(|| format!("Failed to write {manifest:?}"))?;
    let result = match Workspace::load(&manifest) {
        Ok(workspace) => update_lock(&workspace, layout, &lock, lock.clone(), false).await,
        Err(error) => Err(error)
    };

    // do not overwrite what someone else changed in the meantime
    if result.is_err() && std::fs::read_to_string(&manifest).is_ok_and(|content| content == after) {
        std::fs::write(&manifest, before).with_context(|| format!("Failed to restore {manifest:?}"))?;
        eprintln!("Restored {manifest:?}, the new dependencies cannot be used");
    }
    result
}

/// Selects the versions of a workspace, and saves them unless this is a dry run.  Prefers those in `lock`,
/// and shows what is different from `before`.
async fn update_lock(
    workspace: &Workspace,
    layout: &Layout,
    before: &LockFile,
    lock: LockFile,
    is_dry_run: bool
) -> anyhow::Result<()> {
    // optional dependencies are updated too
    let packages = PackageArgs { workspace: true, ..Default::default() };
    let features = FeatureArgs { all_features: true, ..Default::default() };
    let mut resolver = create_resolver(workspace, layout, lock)?;
    Project::from_workspace(workspace, &packages, &features, &TargetRequest::default(), &mut resolver).await?;
    if !is_dry_run { resolver.save_lock(layout.lock_file())?; }

    let changes = before.changes_to(resolver.to_lock());
    for change in &changes { eprintln!("{change}"); }
    if changes.is_empty() { eprintln!("Every locked version stays the same"); }
    if is_dry_run { eprintln!("This is a dry run, nothing was changed"); }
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
