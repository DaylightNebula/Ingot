use std::{collections::BTreeSet, fmt, fs, path::{Path, PathBuf}};

use anyhow::Context;
use clap::Args;
use serde::{Deserialize, Serialize};

use crate::{Config, Edition, ManifestLib, Package, PackageId, PackageType, matches_pattern};

/// Names that programs cannot have, since their files would replace folders in `target`.
const RESERVED_NAMES: [&str; 4] = ["build", "deps", "examples", "incremental"];

/// What a crate of a package is for.
///
/// Variants:
/// * Lib: The library, other packages can use it.
/// * Bin: A program.
/// * Test: An integration test.
/// * Example: An example, usually a program.
/// * Bench: A benchmark.
/// * Script: The build script.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
pub enum TargetKind {
    Lib,
    Bin,
    Test,
    Example,
    Bench,
    Script
}

impl TargetKind {
    /// Gets the folder that cargo searches for crates of this kind.
    fn folder(self) -> &'static str {
        match self {
            Self::Lib | Self::Script => "src",
            Self::Bin => "src/bin",
            Self::Test => "tests",
            Self::Example => "examples",
            Self::Bench => "benches"
        }
    }
}

impl fmt::Display for TargetKind {
    /// Writes the name that manifests and options use.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Lib => "lib",
            Self::Bin => "bin",
            Self::Test => "test",
            Self::Example => "example",
            Self::Bench => "bench",
            Self::Script => "build script"
        })
    }
}

/// A crate of a package.
///
/// Fields:
/// * kind: What the crate is for.
/// * name: Name of the crate or program, can have hyphens.
/// * crate_type: Kind of file that other crates use, tests are always programs.
/// * crate_types: Every kind of file it is compiled to, starts with `crate_type`.
/// * path: Root source file.
/// * required_features: Features the package needs for this crate.
/// * harness: Whether rustc adds a `main` that runs the tests.
/// * test: Whether `ingot test` runs its tests.
/// * bench: Whether `ingot bench` runs its benchmarks.
/// * doctest: Whether `ingot test` runs the examples in its documentation.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Target {
    pub kind: TargetKind,
    pub name: String,
    pub crate_type: PackageType,
    pub crate_types: Vec<PackageType>,
    pub path: PathBuf,
    pub required_features: Vec<String>,
    pub harness: bool,
    pub test: bool,
    pub bench: bool,
    pub doctest: bool
}

/// A `[[bin]]`, `[[test]]`, `[[example]]` or `[[bench]]` section of a manifest.
///
/// Fields:
/// * name: Name of the crate.
/// * path: Root source file, found by the name if there is none.
/// * crate_type: Kinds of files to compile, only used for examples.
/// * required_features: Features the package needs for this crate.
/// * harness: Whether rustc adds a `main` that runs the tests.
/// * test: Whether tests are run by default.
/// * bench: Whether benchmarks are run by default.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", default)]
pub struct ManifestTarget {
    pub name: Option<String>,
    pub path: Option<PathBuf>,
    #[serde(alias = "crate_type")]
    pub crate_type: Vec<String>,
    pub required_features: Vec<String>,
    pub harness: Option<bool>,
    pub test: Option<bool>,
    pub bench: Option<bool>
}

impl Target {
    /// Creates a crate with the settings cargo uses if the manifest has none.
    ///
    /// # Parameters
    /// * kind: What the crate is for.
    /// * name: Name of the crate.
    /// * crate_type: Kind of file it is compiled to.
    /// * path: Root source file.
    pub fn new(kind: TargetKind, name: &str, crate_type: PackageType, path: PathBuf) -> Self {
        let is_main = matches!(kind, TargetKind::Lib | TargetKind::Bin);
        Self {
            kind,
            name: name.to_string(),
            crate_type,
            crate_types: vec![crate_type],
            path,
            required_features: Vec::new(),
            harness: true,
            test: is_main || kind == TargetKind::Test,
            bench: is_main || kind == TargetKind::Bench,
            doctest: kind == TargetKind::Lib
        }
    }

    /// Creates the library of a package, without checking if its file exists.
    ///
    /// # Parameters
    /// * lib: The `[lib]` section of its manifest, if there is one.
    /// * package: Name of the package.
    /// * root: Folder of the package.
    pub fn library(lib: Option<&ManifestLib>, package: &str, root: &Path) -> Self {
        let default = ManifestLib::default();
        let lib = lib.unwrap_or(&default);
        let name = lib.name.clone().unwrap_or_else(|| package.replace('-', "_"));
        let path = root.join(lib.path.as_deref().unwrap_or(Path::new("src/lib.rs")));

        // a macro cannot have other types
        let types = if lib.proc_macro { vec![PackageType::ProcMacro] } else { parse_types(&lib.crate_type, PackageType::Lib) };
        let crate_type = types[0];
        Self {
            crate_types: types,
            harness: lib.harness.unwrap_or(true),
            test: lib.test.unwrap_or(true),
            bench: lib.bench.unwrap_or(true),
            doctest: lib.doctest.unwrap_or(true) && crate_type.is_linkable(),
            ..Self::new(TargetKind::Lib, &name, crate_type, path)
        }
    }

    /// Gets the name of the crate in code.
    pub fn crate_name(&self) -> String { self.name.replace('-', "_") }

    /// Checks if the name can be used for a crate and its file.
    fn check_name(&self) -> anyhow::Result<()> {
        let Self { kind, name, .. } = self;
        anyhow::ensure!(
            !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || "-_".contains(c)),
            "The {kind} {name:?} can only have letters, numbers, - and _ in its name"
        );
        anyhow::ensure!(
            *kind != TargetKind::Bin || !RESERVED_NAMES.contains(&name.as_str()),
            "The {kind} {name:?} needs another name, that one is used for a folder in target"
        );
        Ok(())
    }
}

/// Finds every crate of a package except its library and build script, with the same rules as cargo.
///
/// Returns them sorted by kind and name.
///
/// # Parameters
/// * config: Manifest of the package.
/// * root: Folder of the package.
///
/// # Errors
/// * A section of the manifest has no name, or its file does not exist.
/// * A crate type does not exist.
/// * Two crates of the same kind have the same name.
/// * A source folder cannot be read.
/// * The program of `default-run` does not exist.
pub fn find_targets(config: &Config, root: &Path) -> anyhow::Result<Vec<Target>> {
    let package = config.package();
    let mut targets = Vec::new();
    let lib_types = config.lib().iter().flat_map(|lib| &lib.crate_type);
    let example_types = config.examples().iter().flat_map(|example| &example.crate_type);
    for name in lib_types.chain(example_types) {
        anyhow::ensure!(PackageType::from_name(name).is_some(), "There is no crate type {name:?}");
    }
    for (kind, listed, auto) in [
        (TargetKind::Bin, config.bins(), package.autobins()),
        (TargetKind::Test, config.tests(), package.autotests()),
        (TargetKind::Example, config.examples(), package.autoexamples()),
        (TargetKind::Bench, config.benches(), package.autobenches())
    ] {
        // list the files that need no settings
        let mut found = list_sources(&root.join(kind.folder()))?;
        let main = root.join("src/main.rs");
        if kind == TargetKind::Bin && main.is_file() { found.push((package.name().clone(), main)); }

        let first = targets.len();
        for section in listed { targets.push(configured_target(kind, section, &found, root)?); }

        // add the other files, packages with the oldest edition have to ask for that
        let is_automatic = auto.unwrap_or(package.manifest().edition != Edition::E2015 || listed.is_empty());
        if is_automatic {
            let listed = targets[first..].to_vec();
            let is_listed = |name: &str, path: &Path| {
                listed.iter().any(|target| target.name == name || target.path == path)
            };
            for (name, path) in found {
                if is_listed(&name, &path) { continue }
                targets.push(Target::new(kind, &name, PackageType::Bin, path));
            }
        }

        targets[first..].sort_by(|a, b| a.name.cmp(&b.name));
        if let Some(same) = targets[first..].windows(2).find(|pair| pair[0].name == pair[1].name) {
            anyhow::bail!("Two crates of the kind {kind} are named {:?}, {:?} and {:?}", same[0].name, same[0].path, same[1].path);
        }
    }

    if let Some(name) = package.default_run() {
        anyhow::ensure!(
            targets.iter().any(|target| target.kind == TargetKind::Bin && target.name == *name),
            "The default-run program {name:?} does not exist"
        );
    }
    Ok(targets)
}

/// Creates a crate from a section of the manifest, `found` has the files that need no settings.
fn configured_target(
    kind: TargetKind,
    section: &ManifestTarget,
    found: &[(String, PathBuf)],
    root: &Path
) -> anyhow::Result<Target> {
    let name = section.name
        .as_deref()
        .with_context(|| format!("A [[{kind}]] in the manifest has no name"))?;

    // without a path the file is found by its name
    let path = match &section.path {
        Some(path) => root.join(path),
        None => {
            let mut paths = found.iter().filter(|(found, _)| found == name).map(|(_, path)| path);
            let folder = kind.folder();
            match (paths.next(), paths.next()) {
                (Some(path), None) => path.clone(),
                _ => anyhow::bail!(
                    "Cannot find the {kind} {name:?} at either {folder}/{name}.rs or {folder}/{name}/main.rs, \
                    set its path in the manifest"
                )
            }
        }
    };
    anyhow::ensure!(path.is_file(), "The file {path:?} of the {kind} {name:?} does not exist");

    // only examples can be something else than a program
    let names = if kind == TargetKind::Example { section.crate_type.as_slice() } else { &[] };
    let crate_types = parse_types(names, PackageType::Bin);
    let default = Target::new(kind, name, crate_types[0], path);
    Ok(Target {
        crate_types,
        required_features: section.required_features.clone(),
        harness: section.harness.unwrap_or(default.harness),
        test: section.test.unwrap_or(default.test),
        bench: section.bench.unwrap_or(default.bench),
        ..default
    })
}

/// Finds crate types by their names, `default` is used if there are none.  The type that other crates use comes
/// first.
fn parse_types(names: &[String], default: PackageType) -> Vec<PackageType> {
    let mut types = Vec::new();
    for crate_type in names.iter().filter_map(|name| PackageType::from_name(name)) {
        if !types.contains(&crate_type) { types.push(crate_type); }
    }
    if types.is_empty() { types.push(default); }

    // like cargo, prefer static linking if both are possible
    types.sort_by_key(|crate_type| match crate_type {
        PackageType::Bin | PackageType::Lib | PackageType::Rlib | PackageType::ProcMacro => 0,
        PackageType::Dylib => 1,
        PackageType::Cdylib => 2,
        PackageType::Staticlib => 3
    });
    types
}

/// Lists the crates in a folder, these are files and folders with a `main.rs`.
fn list_sources(folder: &Path) -> anyhow::Result<Vec<(String, PathBuf)>> {
    if !folder.is_dir() { return Ok(Vec::new()) }
    let mut sources = Vec::new();
    for entry in fs::read_dir(folder).with_context(|| format!("Failed to list {folder:?}"))? {
        let path = entry?.path();
        let name = |name: Option<&std::ffi::OsStr>| name.unwrap_or_default().to_string_lossy().into_owned();
        if name(path.file_name()).starts_with('.') { continue }

        let main = path.join("main.rs");
        if main.is_file() { sources.push((name(path.file_name()), main)); }
        else if path.extension().is_some_and(|extension| extension == "rs") && path.is_file() {
            sources.push((name(path.file_stem()), path));
        }
    }
    Ok(sources)
}

/// Selects crates of the chosen packages.  Names can be patterns like `name*`.
///
/// Fields:
/// * lib: Whether to use the library.
/// * bins: Whether to use every program.
/// * bin: Programs to use.
/// * examples: Whether to use every example.
/// * example: Examples to use.
#[derive(Debug, Clone, Default, Args)]
#[command(about = None, long_about = None)]
pub struct TargetArgs {
    #[arg(long, help = "Only use the library")]
    pub lib: bool,
    #[arg(long, help = "Use every program")]
    pub bins: bool,
    #[arg(long, value_name = "NAME", help = "Use this program")]
    pub bin: Vec<String>,
    #[arg(long, help = "Use every example")]
    pub examples: bool,
    #[arg(long, value_name = "NAME", help = "Use this example")]
    pub example: Vec<String>
}

/// What the chosen crates are compiled for.
///
/// Variants:
/// * Build: Compile them as they are.
/// * Run: Start one program.
/// * Test: Run their tests.
/// * Bench: Run their benchmarks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BuildMode {
    #[default]
    Build,
    Run,
    Test,
    Bench
}

/// Everything that decides which crates of the chosen packages are compiled.
///
/// Fields:
/// * mode: What they are compiled for.
/// * args: Crates to use, the defaults of cargo if there are none.
/// * tests: Integration tests to use.
/// * benches: Benchmarks to use.
/// * doc: Whether to only run the examples in the documentation.
/// * has_filter: Whether the user asked for tests with a name, which leaves out what is never named.
/// * no_run: Whether tests are only compiled.
#[derive(Debug, Clone, Default)]
pub struct TargetRequest {
    pub mode: BuildMode,
    pub args: TargetArgs,
    pub tests: Vec<String>,
    pub benches: Vec<String>,
    pub doc: bool,
    pub has_filter: bool,
    pub no_run: bool
}

/// A crate that has to be compiled for the user.
///
/// Fields:
/// * package: Package of the crate.
/// * target: The crate.
/// * is_test: Whether to compile its tests or benchmarks instead of the crate itself.
#[derive(Debug, Clone)]
pub struct Goal {
    pub package: PackageId,
    pub target: Target,
    pub is_test: bool
}

/// A chosen package, with what is needed to choose its crates.
///
/// Fields:
/// * package: The package, with all of its crates.
/// * features: Enabled features, those of dependencies are `dependency/feature`.
/// * default_run: Program to run if the user does not choose one.
#[derive(Debug)]
pub struct RootPackage {
    pub package: Package,
    pub features: BTreeSet<String>,
    pub default_run: Option<String>
}

impl Goal {
    /// Creates a goal.
    fn new(root: &RootPackage, target: &Target, is_test: bool) -> Self {
        Self { package: root.package.id().clone(), target: target.clone(), is_test }
    }

    /// Checks if this is the library itself, which is the same file that other packages use.
    pub fn is_library(&self) -> bool { self.target.kind == TargetKind::Lib && !self.is_test }
}

impl RootPackage {
    /// Lists every crate of the package.
    fn targets(&self) -> impl Iterator<Item = &Target> {
        self.package.library().iter().chain(self.package.targets())
    }

    /// Lists the features a crate needs that are not enabled.
    fn missing_features<'a>(&self, target: &'a Target) -> Vec<&'a String> {
        target.required_features
            .iter()
            .filter(|feature| !self.features.contains(*feature))
            .collect()
    }

    /// Fails if a crate needs features that are not enabled.
    fn check_features(&self, target: &Target) -> anyhow::Result<()> {
        let missing = self.missing_features(target);
        anyhow::ensure!(
            missing.is_empty(),
            "The {} {:?} of package {:?} needs the features {missing:?}, enable them with --features",
            target.kind,
            target.name,
            self.package.name()
        );
        Ok(())
    }
}

impl TargetRequest {
    /// Checks if any of the crates can use dev-dependencies.
    pub fn uses_dev(&self) -> bool {
        matches!(self.mode, BuildMode::Test | BuildMode::Bench) || self.args.examples || !self.args.example.is_empty()
    }

    /// Chooses the crates to compile, with the same defaults as cargo.
    ///
    /// Integration tests and benchmarks can start the programs of their package, so these are added too.
    ///
    /// # Parameters
    /// * roots: Packages the user chose.
    ///
    /// # Errors
    /// * A crate the user asked for does not exist, or needs a feature that is not enabled.
    /// * There is not exactly one program to run.
    /// * The name of a crate is not allowed.
    pub fn choose(&self, roots: &[RootPackage]) -> anyhow::Result<Vec<Goal>> {
        self.check_names(roots)?;
        let goals = if self.mode == BuildMode::Run { vec![self.choose_program(roots)?] }
            else { self.choose_all(roots)? };
        for goal in &goals { goal.target.check_name()?; }

        // these have the same file name in `target`
        let programs = goals
            .iter()
            .filter(|goal| !goal.is_test && matches!(goal.target.kind, TargetKind::Bin | TargetKind::Example))
            .collect::<Vec<_>>();
        for (index, goal) in programs.iter().enumerate() {
            let is_same = |other: &&Goal| (other.target.kind, &other.target.name) == (goal.target.kind, &goal.target.name);
            if let Some(other) = programs[..index].iter().copied().find(is_same) {
                eprintln!(
                    "warning: The packages {:?} and {:?} both have the {} {:?}, only the last one is kept in target",
                    other.package.name(),
                    goal.package.name(),
                    goal.target.kind,
                    goal.target.name
                );
            }
        }
        Ok(goals)
    }

    /// Gets the names the user asked for with each kind of crate.
    fn names(&self) -> [(TargetKind, &[String]); 4] {
        [
            (TargetKind::Bin, &self.args.bin),
            (TargetKind::Example, &self.args.example),
            (TargetKind::Test, &self.tests),
            (TargetKind::Bench, &self.benches)
        ]
    }

    /// Checks if the user did not choose any crates.
    fn is_default(&self) -> bool {
        let TargetArgs { lib, bins, examples, .. } = self.args;
        !(lib || bins || examples || self.doc) && self.names().iter().all(|(_, names)| names.is_empty())
    }

    /// Checks if the user asked for a crate by its name.
    fn is_named(&self, target: &Target) -> bool {
        self.names()
            .iter()
            .filter(|(kind, _)| *kind == target.kind)
            .any(|(_, names)| names.iter().any(|name| matches_pattern(name, &target.name)))
    }

    /// Checks if everything the user asked for exists.
    fn check_names(&self, roots: &[RootPackage]) -> anyhow::Result<()> {
        let packages = roots.iter().map(|root| root.package.name()).collect::<Vec<_>>();
        for (kind, names) in self.names() {
            let existing = roots
                .iter()
                .flat_map(RootPackage::targets)
                .filter(|target| target.kind == kind)
                .map(|target| &target.name)
                .collect::<BTreeSet<_>>();
            for name in names {
                anyhow::ensure!(
                    existing.iter().any(|existing| matches_pattern(name, existing)),
                    "There is no {kind} {name:?} in {packages:?}, only {existing:?}"
                );
            }
        }
        anyhow::ensure!(
            !(self.args.lib || self.doc) || roots.iter().any(|root| root.package.library().is_some()),
            "There is no library in {packages:?}"
        );
        Ok(())
    }

    /// Chooses every crate to build or test.
    fn choose_all(&self, roots: &[RootPackage]) -> anyhow::Result<Vec<Goal>> {
        let is_default = self.is_default();
        let is_tested = matches!(self.mode, BuildMode::Test | BuildMode::Bench);
        let mut goals = Vec::new();
        for root in roots {
            let first = goals.len();
            for target in root.targets() {
                let is_named = self.is_named(target);
                let is_example = target.kind == TargetKind::Example;
                let is_chosen = match (is_default, self.mode) {
                    (false, _) => is_named || match target.kind {
                        TargetKind::Lib => self.args.lib,
                        TargetKind::Bin => self.args.bins,
                        TargetKind::Example => self.args.examples,
                        _ => false
                    },

                    // examples have to compile, even if they have no tests
                    (true, BuildMode::Test) => target.test || is_example && !self.has_filter,
                    (true, BuildMode::Bench) => target.bench,
                    (true, _) => matches!(target.kind, TargetKind::Lib | TargetKind::Bin)
                };
                if !is_chosen { continue }

                // only a crate the user named has to be possible
                if is_named { root.check_features(target)?; }
                if !root.missing_features(target).is_empty() { continue }
                let is_test = is_tested && (!is_default || !is_example || self.has_test(target));
                goals.push(Goal::new(root, target, is_test));
            }

            // integration tests start the programs, and examples in the documentation use the library
            if goals[first..].iter().any(|goal| goal.is_test && is_integration(goal.target.kind)) {
                let programs = root.targets()
                    .filter(|target| target.kind == TargetKind::Bin && root.missing_features(target).is_empty())
                    .map(|target| Goal::new(root, target, false));
                goals.extend(programs);
            }
            if self.has_doc_tests() {
                let library = root.package.library().iter().filter(|library| library.doctest);
                goals.extend(library.map(|library| Goal::new(root, library, false)));
            }
        }
        Ok(goals)
    }

    /// Checks if a crate is tested without being chosen.
    fn has_test(&self, target: &Target) -> bool {
        if self.mode == BuildMode::Bench { target.bench } else { target.test }
    }

    /// Checks if the examples in the documentation are run.  Like in cargo, a filter leaves them out.
    fn has_doc_tests(&self) -> bool {
        self.doc || self.mode == BuildMode::Test && self.is_default() && !self.has_filter && !self.no_run
    }

    /// Chooses the only program to run.
    fn choose_program(&self, roots: &[RootPackage]) -> anyhow::Result<Goal> {
        let is_default = self.is_default();
        let list = |is_candidate: &dyn Fn(&RootPackage, &Target) -> bool| {
            roots
                .iter()
                .flat_map(|root| root.targets().map(move |target| (root, target)))
                .filter(|(root, target)| is_candidate(root, target))
                .collect::<Vec<_>>()
        };
        let mut programs = list(&|_, target| {
            if is_default { target.kind == TargetKind::Bin } else { self.is_named(target) }
        });

        // a default only helps if the packages do not have several
        let defaults = list(&|root, target| {
            target.kind == TargetKind::Bin && root.default_run.as_ref() == Some(&target.name)
        });
        if is_default && defaults.len() == 1 { programs = defaults; }

        let (root, target) = match programs[..] {
            [program] => program,
            [] => anyhow::bail!(
                "Cannot run {:?}, a program needs a src/main.rs, a file in src/bin or a [[bin]] in the manifest",
                roots.iter().map(|root| root.package.name()).collect::<Vec<_>>()
            ),
            _ => anyhow::bail!(
                "Cannot choose which program to run, select one of {:?} with --bin, or its package with \
                --package.  A package can choose one with default-run in its manifest",
                programs.iter().map(|(_, target)| &target.name).collect::<Vec<_>>()
            )
        };
        root.check_features(target)?;
        anyhow::ensure!(
            target.crate_type == PackageType::Bin,
            "Cannot run the {} {:?}, it is a library",
            target.kind,
            target.name
        );
        Ok(Goal::new(root, target, false))
    }
}

/// Checks if crates of a kind can start the programs of their package.
///
/// # Parameters
/// * kind: Kind of the crate.
pub fn is_integration(kind: TargetKind) -> bool { matches!(kind, TargetKind::Test | TargetKind::Bench) }

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resolver::test_packages::{message, test_folder};

    /// Creates a package with some empty files, and finds its crates.
    fn find(root: &Path, manifest: &str, files: &[&str]) -> anyhow::Result<Vec<String>> {
        if root.exists() { fs::remove_dir_all(root)?; }
        for file in files {
            let file = root.join(file);
            fs::create_dir_all(file.parent().context("File has no folder")?)?;
            fs::write(file, "")?;
        }
        fs::write(root.join("Cargo.toml"), format!("[package]\nname = \"app\"\n{manifest}"))?;
        let loaded = Config::load(root, None)?;
        Ok(find_targets(&loaded.config, root)?
            .iter()
            .map(|target| {
                let path = target.path.strip_prefix(root).unwrap_or(&target.path);
                format!("{} {} {}", target.kind, target.name, path.display())
            })
            .collect())
    }

    #[test]
    fn finds_the_same_crates_as_cargo() -> anyhow::Result<()> {
        let root = test_folder("targets-find")?;
        let files = [
            "src/main.rs", "src/bin/b.rs", "src/bin/a/main.rs", "src/bin/a/part.rs", "src/bin/empty/other.rs", "src/bin/.hidden.rs",
            "src/bin/note.txt", "tests/t.rs", "tests/common/mod.rs", "examples/e/main.rs", "benches/m.rs"
        ];
        let everything = [
            "bin a src/bin/a/main.rs", "bin app src/main.rs", "bin b src/bin/b.rs", "test t tests/t.rs",
            "example e examples/e/main.rs", "bench m benches/m.rs"
        ];
        assert_eq!(find(&root, "edition = \"2021\"", &files)?, everything);

        // a section replaces the file with the same name or path
        let sections = "[[bin]]\nname = \"b\"\npath = \"src/bin/a/part.rs\"\n[[bin]]\nname = \"new\"\npath = \"src/main.rs\"\n\
            [[bench]]\nname = \"m\"";
        let found = find(&root, &format!("edition = \"2021\"\nautotests = false\nautoexamples = false\n{sections}"), &files)?;
        assert_eq!(found, ["bin a src/bin/a/main.rs", "bin b src/bin/a/part.rs", "bin new src/main.rs", "bench m benches/m.rs"]);

        // the oldest edition only finds other files if there is no section, or if it is asked to
        let found = find(&root, sections, &files)?;
        assert_eq!(found[..3], ["bin b src/bin/a/part.rs", "bin new src/main.rs", "test t tests/t.rs"]);
        assert_eq!(find(&root, &format!("autobins = true\n{sections}"), &files)?.len(), 6);

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn wrong_sections_are_clear_errors() -> anyhow::Result<()> {
        let root = test_folder("targets-errors")?;
        for (manifest, expected) in [
            ("[[bin]]\npath = \"src/main.rs\"", "A [[bin]] in the manifest has no name"),
            ("[[bin]]\nname = \"x\"", "Cannot find the bin \"x\" at either src/bin/x.rs or src/bin/x/main.rs"),
            ("[[test]]\nname = \"x\"\npath = \"x.rs\"", "of the test \"x\" does not exist"),
            ("[lib]\ncrate-type = [\"clib\"]", "There is no crate type \"clib\""),
            ("default-run = \"x\"", "default-run program \"x\" does not exist"),
            ("[[bin]]\nname = \"b\"\npath = \"src/main.rs\"\n[[bin]]\nname = \"b\"\npath = \"src/bin/b.rs\"", "Two crates of the kind bin")
        ] {
            let error = message(find(&root, manifest, &["src/main.rs", "src/bin/b.rs"]));
            assert!(error.contains(expected), "{error}");
        }

        // the type that other crates link comes first
        let types = ["staticlib", "cdylib", "dylib", "lib"].map(str::to_string);
        let found = parse_types(&types, PackageType::Lib);
        assert_eq!(found, [PackageType::Lib, PackageType::Dylib, PackageType::Cdylib, PackageType::Staticlib]);

        // names are only checked for crates that are compiled
        for (kind, name, is_allowed) in [
            (TargetKind::Bin, "a-b", true), (TargetKind::Bin, "examples", false), (TargetKind::Test, "examples", true),
            (TargetKind::Bin, "../a", false)
        ] {
            let target = Target::new(kind, name, PackageType::Bin, PathBuf::new());
            assert_eq!(target.check_name().is_ok(), is_allowed, "{name}");
        }

        fs::remove_dir_all(&root)?;
        Ok(())
    }
}
