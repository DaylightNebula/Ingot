use std::{fs, process::{Command, ExitStatus}};

use anyhow::Context;
use clap::Args;

use crate::{BuiltPackage, Builder, Goal, Package, Project, Purpose, is_integration};

/// How tests and benchmarks are run.
///
/// Fields:
/// * no_run: Whether to only compile them.
/// * no_fail_fast: Whether to continue with the next crate after a test failed.
/// * filter: Only run tests with this text in their name.
/// * args: Arguments for the programs with the tests.
#[derive(Debug, Clone, Default, Args)]
#[command(about = None, long_about = None)]
pub struct TestArgs {
    #[arg(long, help = "Compile the tests without running them")]
    pub no_run: bool,
    #[arg(long, help = "Run every test, even if one fails")]
    pub no_fail_fast: bool,
    #[arg(value_name = "FILTER", help = "Only run tests with this in their name")]
    pub filter: Option<String>,
    #[arg(last = true, help = "Arguments for the programs with the tests")]
    pub args: Vec<String>
}

/// Builds the tests or benchmarks of a project, then runs them one crate at a time like cargo.
///
/// # Parameters
/// * builder: Builder that has not built anything yet.
/// * project: Project to test, must be resolved.
/// * args: How to run the tests.
/// * is_bench: Whether to run benchmarks instead of tests.
///
/// # Errors
/// * Something cannot be compiled.
/// * A test fails or cannot be started.
pub async fn run_tests(
    builder: &mut Builder,
    project: &Project,
    args: &TestArgs,
    is_bench: bool
) -> anyhow::Result<()> {
    let built = builder.build_goals(project, Purpose::Test).await?;
    let goals = project
        .goals()
        .zip(&built)
        .collect::<Vec<_>>();
    let mut test_args = args.filter
        .iter()
        .chain(&args.args)
        .map(String::as_str)
        .collect::<Vec<_>>();
    if is_bench { test_args.push("--bench"); }

    // documentation comes last, only its libraries are not compiled as a test
    let (tests, others) = goals
        .into_iter()
        .partition::<Vec<_>, _>(|((_, goal), _)| goal.is_test);
    let libraries = others
        .into_iter()
        .filter(|((_, goal), _)| goal.is_library() && !args.no_run && !is_bench);
    let mut failed = Vec::new();
    for ((package, goal), built) in tests.into_iter().chain(libraries) {
        let name = describe(package, goal);
        if args.no_run {
            eprintln!("Executable {name} ({})", built.file.display());
            continue
        }

        let status = if goal.is_test {
            eprintln!("Running {name} ({})", built.file.display());
            wait(builder.test_program(package, &goal.target, built)?.args(&test_args))?
        } else {
            eprintln!("Running {name}");
            run_doc_tests(builder, package, goal, built, &test_args)?
        };
        if status.success() { continue }
        failed.push(format!("{name} of {:?} ({status})", package.name()));
        if !args.no_fail_fast { break }
    }

    // other builds could delete the files until now
    builder.close_stores();
    let kind = if is_bench { "Benchmarks" } else { "Tests" };
    anyhow::ensure!(failed.is_empty(), "{kind} failed: {}", failed.join(", "));
    Ok(())
}

/// Runs the examples in the documentation of a library.
fn run_doc_tests(
    builder: &Builder,
    package: &Package,
    goal: &Goal,
    built: &BuiltPackage,
    test_args: &[&str]
) -> anyhow::Result<ExitStatus> {
    let (mut rustdoc, temp) = builder.doc_tests(package, &goal.target, built)?;
    for arg in test_args { rustdoc.args(["--test-args", arg]); }
    let status = wait(&mut rustdoc);
    fs::remove_dir_all(&temp).with_context(|| format!("Failed to remove {temp:?}"))?;
    status
}

/// Runs a program in the terminal of the user until it ends.
fn wait(program: &mut Command) -> anyhow::Result<ExitStatus> {
    program.status().with_context(|| format!("Failed to start {:?}", program.get_program()))
}

/// Gets what is tested for messages.
fn describe(package: &Package, goal: &Goal) -> String {
    let target = &goal.target;
    let path = target.path
        .strip_prefix(package.root_dir())
        .unwrap_or(&target.path)
        .display();
    match goal.is_test {
        true if is_integration(target.kind) => path.to_string(),
        true => format!("unittests {path}"),
        false => format!("doc tests of {}", target.crate_name())
    }
}
