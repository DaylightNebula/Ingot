use std::{ffi::OsString, path::Path};

use anyhow::Context;
use clap::{Args, Parser, Subcommand};
use nebfs::{File, PathElement, VirtualFile};

pub mod build_script;
pub mod build_unit;
pub mod builder;
pub mod compiler;
pub mod config;
pub mod layout;
pub mod lock;
pub mod package;
pub mod project;
pub mod resolver;
pub mod workspace;

pub use build_script::*;
pub use build_unit::*;
pub use builder::*;
pub use compiler::*;
pub use config::*;
pub use layout::*;
pub use lock::*;
pub use package::*;
pub use project::*;
pub use resolver::*;
pub use workspace::*;

/// Arguments of the ingot command line.
///
/// Fields:
/// * manifest_path: Manifest of the package or workspace to build.
/// * packages: Members of the workspace to use.
/// * features: Features of these packages to enable.
/// * command: What to do with the packages.
#[derive(Debug, Parser)]
#[command(name = "ingot", version, about, long_about = None)]
pub struct Cli {
    #[arg(long, short, global = true, default_value = "Cargo.toml")]
    manifest_path: String,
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
/// Variants:
/// * Build: Compile the packages.
/// * Run: Compile the only program and start it, `args` are passed to the program.
/// * Test: Run the tests of the packages.
/// * Check: Look for errors in the packages without creating their final files.
#[derive(Debug, Subcommand)]
pub enum Command {
    Build,
    Run {
        #[arg(last = true)]
        args: Vec<OsString>
    },
    Test,
    Check
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Cli::try_parse()?;

    // load the workspace, a package without one is its own
    let workspace = Workspace::load(Path::new(&args.manifest_path))?;
    let target_folder = workspace.folder().join("target"); // todo move me to central folder w/ override

    // choose the output folders and load the locked versions
    let settings = CompilerSettings::dev();
    let layout = Layout::new(&target_folder, settings.prefix());
    let lock = LockFile::load(layout.lock_file(), &workspace.folder().join("Cargo.lock"))?;

    // setup resolver, the path is added as one element since absolute ones are not parsed correctly
    let mut local_dep_store: VirtualFile = "local://.".into();
    local_dep_store.append(PathElement::Path(target_folder.display().to_string()));
    let mut resolver = PackageResolver::new(local_dep_store, lock);

    // resolve the chosen packages
    let mut project = Project::from_workspace(
        &workspace,
        &args.packages,
        &args.features,
        &mut resolver
    ).await?;
    resolver.save_lock(layout.lock_file())?;
    if let Command::Run { .. } = args.command { project = project.select_program()?; }
    project.resolve_project(&mut resolver).await?;

    // dispatch command
    match args.command {
        Command::Build => {
            let target = BuildTarget::host().await?;
            let built = Builder::new(settings, target, layout)
                .build(&project)
                .await?;
            for package in built { println!("Build complete and saved to {:?}", package.file); }
        },
        Command::Run { args } => {
            let mut builder = Builder::new(settings, BuildTarget::host().await?, layout);
            let built = builder.build(&project).await?;
            let (Some(package), Some(built)) = (project.roots().first(), built.first())
                else { anyhow::bail!("There is no program to run") };
            let mut program = builder.program(package, built)?;
            program.args(args);
            eprintln!("Running {:?}", built.file);
            start(program)?;
        },
        Command::Check => {
            Builder::new(settings, BuildTarget::host().await?, layout)
                .check(&project)
                .await?;
            println!("Check complete");
        },
        x => println!("TODO command \"{x:?}\"")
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
