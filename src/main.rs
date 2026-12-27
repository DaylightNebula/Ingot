use std::ffi::OsString;

use anyhow::Context;
use clap::{Args, Parser, Subcommand};
use nebfs::{File, LocalFileBackend, PathElement, VirtualFile};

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

/// Arguments of the ingot command line.
///
/// Fields:
/// * manifest_path: Manifest of the package to build.
/// * features: Features of the package to enable.
/// * command: What to do with the package.
#[derive(Debug, Parser)]
#[command(name = "ingot", version, about, long_about = None)]
pub struct Cli {
    #[arg(long, short, global = true, default_value = "Cargo.toml")]
    manifest_path: String,
    #[command(flatten)]
    features: FeatureArgs,
    #[command(subcommand)]
    command: Command
}

/// Selects the features of the root package.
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

/// What to do with the package.
///
/// Variants:
/// * Build: Compile the package.
/// * Run: Compile the package and start it, `args` are passed to the program.
/// * Test: Run the tests of the package.
/// * Check: Look for errors in the package without creating its final file.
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

    // load ingot config
    let file: &str = &format!("local://{}", args.manifest_path);
    let file: VirtualFile = file.into();
    let content = file.read_string(None).await?;
    let config: Config = toml::from_str(&content)?;

    // find local folders
    let root = file.parent()?;
    let mut local_dep_store = root.clone();
    local_dep_store.append(PathElement::Path("target".into())); // todo move me to central folder w/ override

    // choose the output folders and load the locked versions
    let backend = LocalFileBackend::new()?;
    let settings = CompilerSettings::dev();
    let layout = Layout::new(&std::path::absolute(backend.resolve_path(&local_dep_store))?, settings.prefix());
    let cargo_lock = backend.resolve_path(&root).join("Cargo.lock");
    let lock = LockFile::load(layout.lock_file(), &cargo_lock)?;

    // setup resolver
    let mut resolver = PackageResolver::new(local_dep_store, lock);

    // resolve the root package from our config
    let mut project = Project::from_config(&config, &root, &args.features, &mut resolver).await?;
    resolver.save_lock(layout.lock_file())?;
    if let Command::Run { .. } = args.command {
        anyhow::ensure!(
            project.root().package_type() == PackageType::Bin,
            "Cannot run package {:?}, it is a library without a src/main.rs",
            project.root().name()
        );
    }
    project.resolve_project(&mut resolver).await?;

    // dispatch command
    match args.command {
        Command::Build => {
            let target = BuildTarget::host().await?;
            let built = Builder::new(settings, target, layout)
                .build(&project)
                .await?;
            println!("Build complete and saved to {:?}", built.file);
        },
        Command::Run { args } => {
            let mut builder = Builder::new(settings, BuildTarget::host().await?, layout);
            let built = builder.build(&project).await?;
            let mut program = builder.program(project.root(), &built)?;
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
