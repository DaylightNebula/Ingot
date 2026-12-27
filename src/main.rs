use std::collections::HashMap;

use clap::{Args, Parser, Subcommand};
use nebfs::{File, LocalFileBackend, PathElement, VirtualFile};

pub mod compiler;
pub mod config;
pub mod package;
pub mod project;
pub mod resolver;

pub use compiler::*;
pub use config::*;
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

#[derive(Debug, Subcommand)]
pub enum Command {
    Build,
    Run,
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

    // setup resolver
    let mut resolver = PackageResolver::new(local_dep_store);

    // resolve the root package and target from our config
    let target = find_target(&root).await?;
    let mut project = Project::from_config(&config, &root, &args.features, &mut resolver).await?;
    project.resolve_project(&mut resolver).await?;

    // dispatch command
    match args.command {
        Command::Build => {
            let backend = LocalFileBackend::new()?;
            let settings = CompilerSettings::dev();

            // get target path
            let target = backend.resolve_path(&target);

            // get output path
            let mut output = root.clone();
            output.append(PathElement::Path("target".into()));
            output.append(PathElement::Path(settings.prefix().into()));
            let output = backend.resolve_path(&output);

            // compile every dependency
            let deps_path = output.join("deps");
            let mut libraries = HashMap::new();
            let order = project.build_order()?;
            let total = order.len() + 1;
            for (i, package) in order.into_iter().enumerate() {
                eprintln!("Compiling [{}/{total}] {}", i + 1, package.name());
                let source = package.local_path().clone();
                let library = settings
                    .compile(package, source, deps_path.clone(), &deps_path, &libraries)
                    .await?;
                libraries.insert(package.id().clone(), library);
            }

            // compile the root package
            eprintln!("Compiling [{total}/{total}] {}", project.root().name());
            let final_file = settings
                .compile(project.root(), target, output, &deps_path, &libraries)
                .await?;
            println!("Build complete and saved to {:?}", final_file);
        },
        x => println!("TODO command \"{x:?}\"")
    }

    Ok(())
}

async fn find_target(root: &VirtualFile) -> anyhow::Result<VirtualFile> {
    let mut main = root.clone();
    main.extend([PathElement::Path("src".into()), PathElement::Path("main.rs".into())].into_iter());
    let mut lib = root.clone();
    lib.extend([PathElement::Path("src".into()), PathElement::Path("lib.rs".into())].into_iter());

    if main.metadata().await.is_ok() { return Ok(main) }
    else if lib.metadata().await.is_ok() { return Ok(lib) }
    else { anyhow::bail!("Failed to find target src/main or src/lib") }
}
