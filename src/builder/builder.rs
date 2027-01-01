use std::{
    cell::{Cell, RefCell}, collections::{BTreeMap, BTreeSet, HashMap}, env, env::consts, ffi::OsString, fmt, fs,
    path::{Path, PathBuf}, process::Stdio, rc::Rc, thread, time::SystemTime
};

use anyhow::Context;
use serde::Serialize;
use tokio::{process::Command, sync::OnceCell, task::spawn_blocking};

use crate::{
    ActiveWork, ArtifactRecord, BuildTarget, BuildUnit, CompilerFlags, CompilerSettings, CrateSource, DependencyKind, FLAG_VARIABLES, JobServer, Jobs, Layout,
    ObservedInputs, DebugInfo, Package, PackageId, PackageType, Plan, Profile, Progress, Project, Purpose, Purposes, ScriptFolder,
    ScriptOutput, ScriptRecord, Step, Store, Target, TargetKind, compiler_environment, copy_folder, crate_type_name, describe_duration, edition_name, elapsed, flag_files, has_linkable_library, hash_bytes, hash_json,
    is_integration, read_record, rename, run_steps, secret_variables, show_message, supports_escapes, write_record
};

/// Length of an output folder that leaves little room for the files in it, since many tools on Windows
/// do not support paths with more than 260 characters.
const LONG_OUT_DIR: usize = 150;

/// The output of a build script, empty until it ran.
type ScriptCell = Rc<OnceCell<ScriptRun>>;

/// Compiles the packages of a project, reusing everything that is already up to date.
///
/// Fields:
/// * profile: How the packages are compiled.
/// * target: The rustc that is used and what it builds for.
/// * layout: Folders to write to.
/// * purposes: Which packages are compiled more than once.
/// * built: Packages whose library is done.
/// * scripts: Build scripts that ran, the crates of a package with the same purpose use the same output.
/// * stores: Every open store by its folder.
/// * folders: Folder of every store that was used.
/// * secrets: Variables that shared results must not depend on, see `secret_variables`.
/// * jobs: Limits how many programs run at the same time.
/// * job_server: Limits the threads of all compilers, created by the first one.
/// * started: How many steps of the plan started, for messages.
/// * has_secret_flag: Whether the flags of the user contain one of them, then nothing can be shared.
pub struct Builder {
    profile: Profile,
    target: BuildTarget,
    layout: Layout,
    purposes: Purposes,
    built: RefCell<HashMap<(PackageId, Purpose), Rc<BuiltPackage>>>,
    scripts: RefCell<HashMap<(PackageId, Purpose), ScriptCell>>,
    stores: RefCell<HashMap<PathBuf, Rc<Store>>>,
    folders: RefCell<BTreeSet<PathBuf>>,
    secrets: Vec<String>,
    has_secret_flag: bool,
    jobs: Jobs,
    job_server: OnceCell<Option<JobServer>>,
    started: Cell<usize>
}

/// The place of a step in the build for messages, it is known once the step does something.
///
/// Fields:
/// * started: How many steps started, shared by all of them.
/// * total: How many steps there are.
/// * number: Number of this step.
struct StepNumber<'a> {
    started: &'a Cell<usize>,
    total: usize,
    number: Cell<Option<usize>>
}

impl fmt::Display for StepNumber<'_> {
    /// Writes the number like `[1/2]`, a step without one gets the next.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let number = self.number.get().unwrap_or_else(|| {
            self.started.set(self.started.get() + 1);
            self.started.get()
        });
        self.number.set(Some(number));
        write!(f, "[{number}/{}]", self.total)
    }
}

/// A crate of a package that is compiled, with everything its dependents need.
///
/// Fields:
/// * file: The compiled file.
/// * id: Id of the compiled file, part of the key of every dependent.
/// * crate_folders: Folders rustc needs to find this crate and all of its dependencies.
/// * link_search: Search paths of this package and all of its dependencies.
/// * script_env: `DEP_*` variables for the build scripts of direct dependents.
/// * program_env: Variables of its own build script, `ingot run` sets them for the program too.
/// * is_new: Whether it was compiled now, so its warnings were shown.
/// * is_private: Whether it is a published package that is not shared, so its dependents cannot be either.
/// * is_linkable: Whether other crates can use the file.
/// * outputs: Files in the output folder, only for crates the user asked for.
#[derive(Debug, Clone)]
pub struct BuiltPackage {
    pub file: PathBuf,
    pub id: String,
    pub crate_folders: BTreeSet<PathBuf>,
    pub link_search: Vec<String>,
    pub script_env: BTreeMap<String, String>,
    pub program_env: BTreeMap<String, String>,
    pub is_new: bool,
    pub is_private: bool,
    pub is_linkable: bool,
    pub outputs: Vec<PathBuf>
}

/// A compiled crate.
///
/// Fields:
/// * file: The compiled file.
/// * record: Record of the file.
/// * is_new: Whether it was compiled now.
/// * is_private: Whether it is in the store of the project, even though it is a published package.
struct CompiledCrate {
    file: PathBuf,
    record: ArtifactRecord,
    is_new: bool,
    is_private: bool
}

/// A build script that ran.
///
/// Fields:
/// * output: What the script printed.
/// * digest: Hash of what the script produced.
/// * out_dir: Folder the script wrote its files to.
/// * is_private: Whether the package cannot be shared because of its script.
struct ScriptRun {
    output: ScriptOutput,
    digest: String,
    out_dir: PathBuf,
    is_private: bool
}

/// How to run a build script.
///
/// Fields:
/// * settings: How the package is compiled, scripts can use the same settings for other compilers.
/// * binary: The compiled script.
/// * key: Key of the run.
/// * slot: Slot of the run.
/// * env: Metadata of dependencies.
/// * is_root: Whether the package only has programs, no other package can use its files.
struct ScriptPlan {
    settings: CompilerSettings,
    binary: PathBuf,
    key: String,
    slot: String,
    env: BTreeMap<String, String>,
    is_root: bool
}

impl ScriptRun {
    /// Gets the variables the package is compiled with because of this script.
    fn env(&self) -> BTreeMap<String, String> {
        let mut env = self.output.env.clone();
        env.entry("OUT_DIR".to_string())
            .or_insert_with(|| self.out_dir.display().to_string());
        env
    }
}

impl Builder {
    /// Creates a builder that has not compiled anything yet.
    ///
    /// # Parameters
    /// * profile: How to compile the packages.
    /// * target: The rustc to use.
    /// * layout: Folders to write to.
    pub fn new(profile: impl Into<Profile>, target: BuildTarget, layout: Layout) -> Self {
        let secrets = secret_variables();
        let CompilerFlags { rustflags, linker } = target.flags();
        let linker = linker.as_ref().map(|linker| linker.display().to_string());
        let has_secret_flag = secrets
            .iter()
            .filter_map(|name| env::var(name).ok())
            .any(|secret| rustflags.iter().chain(&linker).any(|flag| flag.contains(&secret)));
        Self {
            profile: profile.into(),
            target,
            layout,
            purposes: Purposes::default(),
            built: RefCell::default(),
            scripts: RefCell::default(),
            stores: RefCell::default(),
            folders: RefCell::default(),
            secrets,
            has_secret_flag,
            jobs: Jobs::new(thread::available_parallelism().map_or(1, usize::from)),
            job_server: OnceCell::new(),
            started: Cell::new(0)
        }
    }

    /// Changes how many compilers and build scripts run at the same time, there is one for each core otherwise.
    ///
    /// # Parameters
    /// * jobs: Number of programs, at least 1.
    pub fn with_jobs(mut self, jobs: usize) -> Self {
        self.jobs = Jobs::new(jobs);
        self
    }

    /// Builds every dependency of a project, then its goals.
    ///
    /// Returns the goals in the order of the project.
    ///
    /// # Parameters
    /// * project: Project to build, must be resolved.
    ///
    /// # Errors
    /// * A build script fails.
    /// * A package cannot be compiled.
    /// * The build folders cannot be read or written.
    pub async fn build(&mut self, project: &Project) -> anyhow::Result<Vec<BuiltPackage>> {
        let mut goals = self.build_goals(project, Purpose::Normal).await?;
        for ((_, goal), built) in project.goals().zip(&mut goals) {
            built.outputs = if goal.is_library() { self.copy_library(&goal.target, built).await? } else { vec![built.file.clone()] };
        }
        self.close_stores();
        Ok(goals)
    }

    /// Does the same as `build`, but other builds cannot delete the results until `close_stores`.
    ///
    /// # Parameters
    /// * project: Project to build, must be resolved.
    /// * library: What the libraries among the goals are for.
    ///
    /// # Errors
    /// * The same as for `build`.
    pub async fn build_goals(&mut self, project: &Project, library: Purpose) -> anyhow::Result<Vec<BuiltPackage>> {
        self.purposes = Purposes::new(project, &self.profile)?;
        let plan = Plan::new(project, &self.purposes, library, false)?;
        let built = self.run(&plan).await?;
        plan.goals
            .iter()
            .map(|step| built[*step].as_deref().cloned().context("A goal was not compiled"))
            .collect()
    }

    /// Builds every dependency of a project, then checks its goals for errors.
    ///
    /// The dependencies are the same files `build` uses.  Nothing is saved for the goals, so their
    /// warnings are shown every time and the files of an earlier build stay valid.
    ///
    /// # Parameters
    /// * project: Project to check, must be resolved.
    ///
    /// # Errors
    /// * A build script fails.
    /// * A dependency cannot be compiled, or a goal has errors.
    /// * The build folders cannot be read or written.
    pub async fn check(&mut self, project: &Project) -> anyhow::Result<()> {
        self.purposes = Purposes::new(project, &self.profile)?;
        let plan = Plan::new(project, &self.purposes, Purpose::Normal, true)?;
        self.run(&plan).await?;
        self.close_stores();
        Ok(())
    }

    /// Runs every step of a plan.  Returns the compiled crate of each one, there is none for a check.
    async fn run(&self, plan: &Plan<'_>) -> anyhow::Result<Vec<Option<Rc<BuiltPackage>>>> {
        self.started.set(0);
        let reused = Cell::new(0);
        let total = plan.steps.len();
        let needs = plan.steps
            .iter()
            .map(|step| step.needs.as_slice())
            .collect::<Vec<_>>();
        let progress = Progress::start("Building", total);
        let results = run_steps(&needs, &self.jobs, |index| {
            let (reused, progress) = (&reused, &progress);
            Box::pin(async move {
                let number = StepNumber { started: &self.started, total, number: Cell::new(None) };
                let result = self.run_step(&plan.steps[index], &number).await?;
                if result.as_ref().is_some_and(|built| !built.is_new) { reused.set(reused.get() + 1); }

                // steps that only reuse something count too
                let _ = number.to_string();
                progress.advance();
                Ok(result)
            })
        }).await?;
        drop(progress);

        // show the result
        if reused.get() > 0 { eprintln!("Reused {} of {total} crates", reused.get()); }
        let (name, time) = (self.profile.name(), describe_duration(elapsed()));
        eprintln!("Finished `{name}` profile [{}] in {time}", self.profile.description());
        Ok(results)
    }

    /// Compiles or checks one crate, and saves libraries for the crates that use them.
    async fn run_step(&self, step: &Step<'_>, progress: &StepNumber<'_>) -> anyhow::Result<Option<Rc<BuiltPackage>>> {
        let Step { package, source, is_check, .. } = step;
        let key = (package.id().clone(), source.purpose);
        let is_library = source.target.kind == TargetKind::Lib && !source.is_test;
        if *is_check {
            // a library that was just compiled already showed its warnings, an older one did not
            let library = self.built.borrow().get(&key).filter(|_| is_library).cloned();
            if !library.is_some_and(|built| built.is_new) { self.check_crate(package, *source, progress).await?; }
            return Ok(None)
        }

        let built = Rc::new(self.build_crate(package, *source, progress).await?);
        if is_library { self.built.borrow_mut().insert(key, built.clone()); }
        Ok(Some(built))
    }

    /// Opens the stores a package can be in, starting with the one it belongs to.
    ///
    /// Published packages are shared, unless they depend on something private.  Local ones are in the
    /// `target` of their own project.  Everything else is in the project that is built.
    fn stores(&self, package: &Package, is_private: bool) -> anyhow::Result<Vec<Rc<Store>>> {
        let project = self.layout.project_store().clone();
        let owner = if package.is_local() { self.layout.owner_store(package.root_dir()) }
            else if is_private { project.clone() }
            else { self.layout.shared_store() };
        let mut folders = vec![owner];
        if folders[0] != project { folders.push(project); }

        folders
            .into_iter()
            .map(|folder| {
                if let Some(store) = self.stores.borrow().get(&folder) { return Ok(store.clone()) }
                let store = Rc::new(Store::open(&folder)?);
                self.folders.borrow_mut().insert(folder.clone());
                self.stores.borrow_mut().insert(folder, store.clone());
                Ok(store)
            })
            .collect()
    }

    /// Lets other builds delete old results again, and does the same for the stores that were used.
    pub fn close_stores(&mut self) {
        let shared = self.layout.shared_store();
        for (folder, store) in self.stores.get_mut().drain() {
            if let Some(store) = Rc::into_inner(store) { store.close(folder == shared); }
        }
    }

    /// Prepares the program of a built package to be started like `cargo run` does.
    ///
    /// It gets the same variables, and can find dynamic libraries that build scripts created.
    ///
    /// # Parameters
    /// * package: Package of the program.
    /// * built: The compiled program.
    ///
    /// # Errors
    /// * The library search path cannot be created.
    pub fn program(
        &self,
        package: &Package,
        built: &BuiltPackage
    ) -> anyhow::Result<std::process::Command> {
        let mut program = std::process::Command::new(&built.file);
        self.prepare(&mut program, package, built, &self.target.library_folders())?;
        Ok(program)
    }

    /// Prepares the tests or benchmarks of a crate to be started like `cargo test` does.
    ///
    /// # Parameters
    /// * package: Package of the crate.
    /// * target: The crate.
    /// * built: The compiled tests.
    ///
    /// # Errors
    /// * The library search path cannot be created.
    /// * The folder for files of integration tests cannot be created.
    pub fn test_program(
        &self,
        package: &Package,
        target: &Target,
        built: &BuiltPackage
    ) -> anyhow::Result<std::process::Command> {
        let mut program = std::process::Command::new(&built.file);
        self.prepare(&mut program, package, built, &self.target.library_folders())?;
        program
            .current_dir(package.root_dir())
            .envs(self.integration_env(package, target.kind)?);
        Ok(program)
    }

    /// Prepares rustdoc to run the examples in the documentation of a library.
    ///
    /// Also returns a temporary folder, that has to exist until rustdoc is done.
    ///
    /// # Parameters
    /// * package: Package of the library, which must be compiled.
    /// * library: The library.
    /// * built: The compiled library.
    ///
    /// # Errors
    /// * The library or one of its dependencies is not compiled.
    /// * The temporary folder cannot be written.
    pub fn doc_tests(
        &self,
        package: &Package,
        library: &Target,
        built: &BuiltPackage
    ) -> anyhow::Result<(std::process::Command, PathBuf)> {
        // the examples can use everything that tests can, and the library itself
        let purpose = self.purposes.of(package.id(), Purpose::Test);
        let mut dependencies = self.dependencies(package, DependencyKind::Normal, purpose)?;
        self.add_dev_dependencies(package, purpose, &mut dependencies)?;
        dependencies.push((library.crate_name(), Rc::new(built.clone())));

        let mut command = std::process::Command::new(self.target.rustdoc());
        self.prepare(&mut command, package, built, &self.target.library_folders())?;
        command
            .current_dir(package.root_dir())
            .args(["--test", "--crate-name", &library.crate_name()])
            .args(library.crate_types.iter().flat_map(|crate_type| ["--crate-type", crate_type_name(*crate_type)]))
            .args(["--edition", edition_name(package.edition())])
            .arg("--test-run-directory")
            .arg(package.root_dir());
        if let Some(linker) = &self.target.flags().linker { command.arg(format!("-Clinker={}", linker.display())); }
        for feature in package.features() { command.args(["--cfg", &format!("feature={feature:?}")]); }
        if library.crate_type == PackageType::ProcMacro { command.args(["--extern", "proc_macro"]); }
        let script = self.scripts.borrow().get(&(package.id().clone(), purpose)).cloned();
        if let Some(script) = script.as_ref().and_then(|script| script.get()) {
            for cfg in &script.output.cfgs { command.args(["--cfg", cfg]); }
            for cfg in &script.output.check_cfgs { command.args(["--check-cfg", cfg]); }
            for (kind, arg) in &script.output.link_args {
                if kind.is_empty() { command.arg(format!("-Clink-arg={arg}")); }
            }
        }

        let temp = self.project_store(package)?.create_temp()?;
        command.arg(write_dependency_args(&temp, &dependencies, &built.link_search)?);
        command.arg(library.path.strip_prefix(package.root_dir()).unwrap_or(&library.path));
        Ok((command, temp))
    }

    /// Sets the variables of a program, `folders` are searched for dynamic libraries too.
    fn prepare(
        &self,
        program: &mut std::process::Command,
        package: &Package,
        built: &BuiltPackage,
        folders: &[PathBuf]
    ) -> anyhow::Result<()> {
        program
            .envs(self.package_env(package))
            .envs(&built.program_env);

        let mut folders = folders.to_vec();
        folders.splice(..0, library_folders(&built.link_search, &self.folders.borrow()));
        if !folders.is_empty() {
            let (name, current) = library_path();
            let current = env::split_paths(&current).filter(|path| !path.as_os_str().is_empty());
            let paths = folders.into_iter().chain(current);
            program.env(name, env::join_paths(paths).context("Failed to create the library path")?);
        }
        Ok(())
    }

    /// Runs the build script of a package and compiles one of its crates, unless both are up to date.
    async fn build_crate(
        &self,
        package: &Package,
        source: CrateSource<'_>,
        progress: &StepNumber<'_>
    ) -> anyhow::Result<BuiltPackage> {
        let script = self.find_script(package, source.purpose, progress).await?;
        let script = script.as_ref().and_then(|script| script.get());
        let dependencies = self.crate_dependencies(package, &source)?;
        let link_search = collect_link_search(script, &dependencies);

        // compile the crate
        let CompiledCrate { file, record, is_new, is_private } = self
            .compile(package, source, &dependencies, script, &link_search, progress)
            .await?;

        // rename the metadata of the script to what dependents see
        let mut script_env = BTreeMap::new();
        if let (Some(links), Some(run)) = (package.links(), script) {
            for (key, value) in &run.output.metadata {
                script_env.insert(format!("DEP_{}_{}", env_name(links), env_name(key)), value.clone());
            }
        }

        // programs have to find dynamic libraries when they start
        let is_linkable = source.target.crate_type.is_linkable();
        let mut link_search = link_search;
        if source.target.kind == TargetKind::Lib && source.crate_types()[0] == PackageType::Dylib {
            link_search.extend(file.parent().map(|folder| format!("dependency={}", folder.display())));
        }

        // proc macros are already linked, so nothing has to find their dependencies
        let mut crate_folders = BTreeSet::new();
        if source.target.crate_type != PackageType::ProcMacro {
            crate_folders = collect_crate_folders(&dependencies);
        }
        crate_folders.extend(file.parent().map(Path::to_path_buf));

        let program_env = script.map(ScriptRun::env).unwrap_or_default();
        Ok(BuiltPackage {
            file,
            id: record.id,
            crate_folders,
            link_search,
            script_env,
            program_env,
            is_new,
            is_private,
            is_linkable,
            outputs: Vec::new()
        })
    }

    /// Runs the build script of a package, unless that already happened in this build.  Returns `None` if there
    /// is no script, otherwise the cell always has its result.
    async fn find_script(
        &self,
        package: &Package,
        purpose: Purpose,
        progress: &StepNumber<'_>
    ) -> anyhow::Result<Option<ScriptCell>> {
        let Some(path) = package.build_script() else { return Ok(None) };
        let key = (package.id().clone(), purpose);
        let script = self.scripts.borrow_mut().entry(key).or_default().clone();
        script.get_or_try_init(|| self.run_script(package, path, purpose, progress)).await?;
        Ok(Some(script))
    }

    /// Runs the build script of a package and checks one of its crates for errors, without saving a file.
    async fn check_crate(&self, package: &Package, source: CrateSource<'_>, progress: &StepNumber<'_>) -> anyhow::Result<()> {
        let script = self.find_script(package, source.purpose, progress).await?;
        let script = script.as_ref().and_then(|script| script.get());
        let dependencies = self.crate_dependencies(package, &source)?;
        let link_search = collect_link_search(script, &dependencies);

        // rustc has to write the metadata somewhere, but nothing uses it
        let _job = self.jobs.start().await?;
        let label = crate_label(package, &source);
        show_message(&format!("Checking {progress} {label}"));
        let _work = ActiveWork::start(label);
        let temp = self.project_store(package)?.create_temp()?;
        let metadata = self.stable_metadata(package, &source, true)?;
        let (mut command, _) = self
            .rustc_command(package, &source, &dependencies, script, &link_search, &metadata, &temp)?;
        command.arg(format!("--emit=metadata={}", temp.join("check.rmeta").display()));
        let result = self.wait_for_rustc(command).await?;
        show_message(&String::from_utf8_lossy(&result.stderr));
        fs::remove_dir_all(&temp).with_context(|| format!("Failed to remove {temp:?}"))?;

        let status = result.status;
        anyhow::ensure!(status.success(), "Failed to check {:?}, rustc {status}", package.name());
        Ok(())
    }

    /// Opens the store of the project that is built.
    fn project_store(&self, package: &Package) -> anyhow::Result<Rc<Store>> {
        self.stores(package, true)?
            .pop()
            .context("The project has no store")
    }

    /// Compiles a crate of a package, or finds the file of an earlier build.
    async fn compile(
        &self,
        package: &Package,
        source: CrateSource<'_>,
        dependencies: &[(String, Rc<BuiltPackage>)],
        script: Option<&ScriptRun>,
        link_search: &[String],
        progress: &StepNumber<'_>
    ) -> anyhow::Result<CompiledCrate> {
        // hash everything that is known before compiling
        let mut dependency_ids = dependencies
            .iter()
            .map(|(name, dependency)| (name.clone(), dependency.id.clone()))
            .collect::<Vec<_>>();
        dependency_ids.sort();
        let CrateSource { target, is_test, .. } = source;
        let crate_name = target.crate_name();
        let path = target.path.strip_prefix(package.root_dir()).unwrap_or(&target.path);
        let settings = self.settings(package, &source)?;
        let flags = self.target.flags();
        let unit = BuildUnit {
            rustc: self.target.version(),
            cfgs: self.target.raw_cfgs(),
            rustflags: &flags.rustflags,
            flag_files: flag_files(&flags.rustflags, package.root_dir())?,
            linker: flags.linker.as_deref(),
            environment: compiler_environment(),
            name: package.name(),
            version: package.id().version().to_string(),
            source: package.content_hash(),
            crate_name: &crate_name,
            crate_types: source.crate_types(),
            kind: target.kind,
            target: &target.name,
            path: path.display().to_string(),
            is_test,
            harness: target.harness,
            target_env: self.integration_env(package, target.kind)?,
            edition: package.edition(),
            features: package.features(),
            settings: &settings,
            dependencies: dependency_ids,
            build_script: script.map(|script| script.digest.as_str())
        };
        let (key, slot) = (unit.key()?, unit.slot()?);

        // only finished programs have a fixed location
        let is_program = !is_test && matches!(target.kind, TargetKind::Bin | TargetKind::Example);
        let mut file_names = Vec::new();
        for crate_type in source.crate_types() {
            let name = match crate_type {
                _ if target.kind == TargetKind::Script => format!("build-script{}", consts::EXE_SUFFIX),
                _ if is_test => format!("{}{}", target.name, consts::EXE_SUFFIX),
                PackageType::Bin => format!("{}{}", target.name, consts::EXE_SUFFIX),
                crate_type => crate_type.library_file(&crate_name)
            };
            if !file_names.contains(&name) { file_names.push(name); }
        }

        // reuse the file of an earlier build if its other inputs did not change either
        let has_private_input = self.has_secret_flag
            || script.is_some_and(|script| script.is_private)
            || dependencies.iter().any(|(_, dependency)| dependency.is_private);
        let project = self.project_store(package)?;
        let stores = if is_program { vec![project.clone()] } else { self.stores(package, has_private_input)? };
        let is_private = |store: &Store| !package.is_local() && store.folder() == project.folder();
        let out_dir = script.map(|script| script.out_dir.as_path());
        let find = || -> anyhow::Result<Option<CompiledCrate>> {
            if is_program { return self.find_program(package, target, &file_names, &key, out_dir) }
            for store in &stores {
                let found = store.find_unit(package.name(), &key, &file_names, package.root_dir(), out_dir)?;
                let Some((file, record)) = found else { continue };
                return Ok(Some(CompiledCrate { file, record, is_new: false, is_private: is_private(store) }))
            }
            Ok(None)
        };
        if let Some(found) = find()? { return Ok(found) }

        // only one build compiles it, the others wait and find it afterwards
        let store = find_writable(&stores)?;
        let lock = if is_program { store.lock(&format!("program-{}", target.kind), &target.name, package.name()).await? }
            else { store.lock("unit", &key, package.name()).await? };
        if let Some(found) = find()? { return Ok(found) }
        let _job = self.jobs.start().await?;
        let label = crate_label(package, &source);
        show_message(&format!("Compiling {progress} {label}"));
        let _work = ActiveWork::start(label);

        // shared files must not know any secrets.  Try without them, most packages do not notice that
        let is_shared = !package.is_local() && !is_private(store);
        let secrets = if is_shared { self.secrets.as_slice() } else { &[] };
        let compile = |secrets| self
            .run_rustc(package, &source, dependencies, script, link_search, &key[..16], &file_names, secrets);
        let mut result = compile(secrets).await?;
        let mut needs_secret = false;
        if result.as_ref().is_none_or(|(_, observed)| observed.has_any_env(secrets)) && !secrets.is_empty() {
            if let Some((temp, _)) = result.take() {
                fs::remove_dir_all(&temp).with_context(|| format!("Failed to remove {temp:?}"))?;
            }
            needs_secret = true;
            result = compile(&[]).await?;
        }
        let (temp, mut observed) = result
            .with_context(|| format!("Failed to compile {:?}", package.name()))?;
        if needs_secret { for name in secrets { observed.add_env(name); } }

        // check for paths of this machine
        let files = file_names.iter().map(|name| temp.join(name)).collect();
        let mut paths = vec![package.root_dir().clone(), self.layout.shared().clone(), project.folder().clone()];
        paths.extend(out_dir.map(Path::to_path_buf));
        let (content_hash, found) = spawn_blocking(move || inspect_files(files, &paths))
            .await
            .context("Reading a compiled file failed")??;
        let is_portable = !found[..3].contains(&true);
        if !is_portable && (!package.is_local() || is_test) { observed.root = Some(package.root_dir().clone()); }
        observed.out_dir = out_dir.filter(|_| found[3]).map(Path::to_path_buf);

        // move the finished file into place
        let is_private = is_private(store) || !package.is_local() && observed.has_private_env();
        let record = ArtifactRecord::new(&key, &slot, observed, &content_hash, is_portable)?;
        let (file, record) = if is_program {
            let folder = self.layout.programs(target.kind);
            self.save_program(target, &temp, &folder, &record)?;
            (folder.join(&file_names[0]), record)
        } else {
            write_record(&temp.join("record.json"), &record)?;
            let store = if is_private { &project } else { store };
            store.save_unit(&temp, package.name(), &file_names, record)?
        };
        drop(lock);
        Ok(CompiledCrate { file, record, is_new: true, is_private })
    }

    /// Finds the program of an earlier build, if it is still up to date.
    fn find_program(
        &self,
        package: &Package,
        target: &Target,
        file_names: &[String],
        key: &str,
        out_dir: Option<&Path>
    ) -> anyhow::Result<Option<CompiledCrate>> {
        let folder = self.layout.programs(target.kind);
        let has_files = file_names.iter().all(|name| folder.join(name).exists());
        let record = read_record::<ArtifactRecord>(&self.layout.program_record(target.kind, &target.name))
            .filter(|record| record.key == key && has_files);
        let Some(record) = record else { return Ok(None) };
        if !record.observed.is_current(package.root_dir(), out_dir)? { return Ok(None) }
        Ok(Some(CompiledCrate { file: folder.join(&file_names[0]), record, is_new: false, is_private: false }))
    }

    /// Copies every file of a library to the output folder, unless they are already there.
    async fn copy_library(&self, target: &Target, built: &BuiltPackage) -> anyhow::Result<Vec<PathBuf>> {
        let folder = self.layout.programs(target.kind);
        let from = built.file.parent().context("Library has no folder")?;
        let mut names = Vec::new();
        for entry in fs::read_dir(from).with_context(|| format!("Failed to list {from:?}"))? {
            let name = entry?.file_name();
            if name != "record.json" { names.push(name); }
        }
        names.sort();
        let outputs = names.iter().map(|name| folder.join(name)).collect::<Vec<_>>();

        let record_file = self.layout.program_record(target.kind, &target.name);
        let store = self.stores.borrow().get(self.layout.project_store()).cloned();
        let store = store.context("The project has no store")?;
        let _lock = store.lock("library", &target.name, &target.name).await?;
        let is_current = read_record::<String>(&record_file).is_some_and(|id| id == built.id);
        if is_current && outputs.iter().all(|file| file.exists()) { return Ok(outputs) }

        // the user can change these files, so they cannot be links to the store
        let temp = store.create_temp()?;
        copy_folder(from, &temp)?;
        fs::remove_file(temp.join("record.json")).context("Failed to remove the record of a library")?;
        self.replace_outputs(&temp, &folder, &record_file, &built.id)?;
        Ok(outputs)
    }

    /// Replaces the program of an earlier build.  Without its record it is never reused, so a crash in
    /// between only means that it is compiled again.
    fn save_program(
        &self,
        target: &Target,
        temp: &Path,
        folder: &Path,
        record: &ArtifactRecord
    ) -> anyhow::Result<()> {
        self.replace_outputs(temp, folder, &self.layout.program_record(target.kind, &target.name), record)
    }

    /// Moves everything in a temporary folder to the output folder, then writes the record of these files.
    fn replace_outputs(&self, temp: &Path, folder: &Path, record_file: &Path, record: &impl Serialize) -> anyhow::Result<()> {
        for folder in [Some(folder), record_file.parent()].into_iter().flatten() {
            fs::create_dir_all(folder).with_context(|| format!("Failed to create {folder:?}"))?;
        }
        if record_file.exists() {
            fs::remove_file(record_file).with_context(|| format!("Failed to remove {record_file:?}"))?;
        }
        move_files(temp, folder)?;
        write_record(record_file, record)
    }

    /// Compiles a crate into a new temporary folder, and finds the inputs that only rustc knows about.
    ///
    /// rustc cannot see the variables in `secrets`.  If there are any, returns `None` if it fails, since
    /// that may be the reason.
    #[allow(clippy::too_many_arguments)]
    async fn run_rustc(
        &self,
        package: &Package,
        source: &CrateSource<'_>,
        dependencies: &[(String, Rc<BuiltPackage>)],
        script: Option<&ScriptRun>,
        link_search: &[String],
        hash: &str,
        file_names: &[String],
        secrets: &[String]
    ) -> anyhow::Result<Option<(PathBuf, ObservedInputs)>> {
        // unfinished files are always in the project, so nothing private reaches the shared folder
        let temp = self.project_store(package)?.create_temp()?;
        let dep_info = temp.join("dep-info.d");
        let metadata = if package.is_local() { self.stable_metadata(package, source, false)? } else { hash.to_string() };
        let (mut command, env) = self
            .rustc_command(package, source, dependencies, script, link_search, &metadata, &temp)?;
        let file_name = &file_names[0];
        match source.crate_types().len() {
            1 => command.arg(format!("--emit=dep-info={},link={}", dep_info.display(), temp.join(file_name).display())),

            // rustc chooses the names in this case, these are the same
            _ => command.arg(format!("--emit=dep-info={},link", dep_info.display()))
        };
        let is_script = source.target.kind == TargetKind::Script;
        let runs_now = source.target.crate_type == PackageType::ProcMacro && !source.is_root || is_script;
        if runs_now && cfg!(target_os = "macos") {
            command.arg("-Clink-arg=-Wl,-S");

            // rustc can load several versions of a macro, so the name has to be unique
            if !is_script { command.arg(format!("-Clink-arg=-Wl,-install_name,@rpath/{hash}-{file_name}")); }
        }

        let start = SystemTime::now();
        for name in secrets.iter().filter(|name| !env.contains_key(*name)) { command.env_remove(name); }
        let result = self.wait_for_rustc(command).await?;

        // a failed attempt without secrets is repeated, so its messages would be shown twice
        if result.status.success() || secrets.is_empty() { show_message(&String::from_utf8_lossy(&result.stderr)); }
        if !result.status.success() {
            fs::remove_dir_all(&temp).with_context(|| format!("Failed to remove {temp:?}"))?;
            anyhow::ensure!(!secrets.is_empty(), "Failed to compile {:?}, rustc {}", package.name(), result.status);
            return Ok(None)
        }

        let content = fs::read_to_string(&dep_info).context("Failed to read dep-info")?;
        for file in [dep_info, temp.join("args")] {
            fs::remove_file(&file).with_context(|| format!("Failed to remove {file:?}"))?;
        }
        let observed = parse_dep_info(&content, package.root_dir(), &env, script, package.is_local(), start)?;
        Ok(Some((temp, observed)))
    }

    /// Runs rustc until it is done.  Its messages are returned as `stderr`, so those of several crates are never
    /// mixed.  They include what macros print, since stdout is for the program of the user.
    async fn wait_for_rustc(&self, mut command: Command) -> anyhow::Result<std::process::Output> {
        let has_colors = supports_escapes() && env::var_os("NO_COLOR").is_none_or(|value| value.is_empty());
        if has_colors { command.arg("--color=always"); }

        // each compiler has one thread that is always allowed
        let job_server = self.job_server.get_or_init(|| async {
            let store = self.stores.borrow().get(self.layout.project_store()).cloned();
            JobServer::create(&store?.create_temp().ok()?, self.jobs.count() - 1)
        }).await;
        command.envs(job_server.iter().map(JobServer::variable));

        let mut result = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("Failed to start rustc, is it installed and on your PATH?")?
            .wait_with_output()
            .await
            .context("Failed to wait for rustc")?;
        result.stderr.splice(..0, result.stdout.drain(..));
        Ok(result)
    }

    /// Gets how a crate is compiled.
    fn settings(&self, package: &Package, source: &CrateSource<'_>) -> anyhow::Result<CompilerSettings> {
        Ok(self.profile.settings(package, source.purpose)?.for_crate(package, source))
    }

    /// Creates the hash that makes the symbols of a local crate unique.
    ///
    /// rustc only uses its incremental data if this did not change, so unlike the key it stays the same if
    /// the code, the manifest or a dependency changes.
    fn stable_metadata(&self, package: &Package, source: &CrateSource<'_>, is_check: bool) -> anyhow::Result<String> {
        let id = (package.name(), package.id().version().to_string(), package.root_dir());
        let target = (source.target.kind, &source.target.name, source.crate_types(), source.is_test);
        let is_host = source.purpose == Purpose::Host;
        let settings = (self.settings(package, source)?, &self.target.flags().rustflags, package.features());
        let mut hash = hash_json(&(id, target, is_host, settings, is_check))?;
        hash.truncate(16);
        Ok(hash)
    }

    /// Creates the rustc command for a crate, without what it emits.  Also returns its variables.
    ///
    /// Uses `temp` for everything rustc writes, it would use the folder of the package otherwise.
    #[allow(clippy::too_many_arguments)]
    fn rustc_command(
        &self,
        package: &Package,
        source: &CrateSource<'_>,
        dependencies: &[(String, Rc<BuiltPackage>)],
        script: Option<&ScriptRun>,
        link_search: &[String],
        metadata: &str,
        temp: &Path
    ) -> anyhow::Result<(Command, BTreeMap<String, String>)> {
        // set the variables cargo sets, those of the build script come last
        let target = source.target;
        let mut env = self.package_env(package);
        env.extend(self.integration_env(package, target.kind)?);
        env.insert("CARGO_CRATE_NAME".to_string(), target.crate_name());
        if target.kind == TargetKind::Bin || target.kind == TargetKind::Example && target.crate_type == PackageType::Bin {
            env.insert("CARGO_BIN_NAME".to_string(), target.name.clone());
        }
        if source.is_root { env.insert("CARGO_PRIMARY_PACKAGE".to_string(), "1".to_string()); }
        if let Some(script) = script { env.extend(script.env()); }

        // add the dependencies and what the build script asked for
        let settings = self.settings(package, source)?;
        let mut command = settings.command(&self.target, package, source, metadata);
        if settings.incremental() { command.arg(format!("-Cincremental={}", self.layout.incremental().display())); }
        command
            .envs(&env)
            .arg("--out-dir")
            .arg(temp)
            .arg(write_dependency_args(temp, dependencies, link_search)?);

        // like in cargo, the flags of the user come before those of the build script
        let CompilerFlags { rustflags, linker } = self.target.flags();
        if let Some(linker) = linker { command.arg(format!("-Clinker={}", linker.display())); }
        command.args(rustflags);
        if let Some(script) = script { add_script_args(&mut command, script, package, source); }
        if !source.is_root {
            // hide the location of this machine, the most specific folder has to come last
            let name = format!("/ingot/{}-{}", package.name(), package.id().version());
            if package.is_local() {
                // the user has to find these files, so messages keep the real location
                command.arg("--remap-path-scope=object");
            }
            command.arg(format!("--remap-path-prefix={}={name}", package.root_dir().display()));
            if let Some(script) = script {
                command.arg(format!("--remap-path-prefix={}={name}/out", script.out_dir.display()));
            }
        }

        Ok((command, env))
    }

    /// Compiles and runs the build script of a package, unless its last output is up to date.
    async fn run_script(
        &self,
        package: &Package,
        path: &Path,
        purpose: Purpose,
        progress: &StepNumber<'_>
    ) -> anyhow::Result<ScriptRun> {
        let dependencies = self.dependencies(package, DependencyKind::Build, purpose)?;
        let mut link_search = Vec::new();
        for (_, dependency) in &dependencies { link_search.extend(dependency.link_search.clone()); }
        let target = Target::new(TargetKind::Script, "build_script_build", PackageType::Bin, path.to_path_buf());
        let host = self.purposes.combine(Purpose::Host);
        let source = CrateSource { target: &target, is_test: false, is_root: false, is_goal: false, purpose: host };
        let CompiledCrate { file: binary, record, mut is_private, .. } = self
            .compile(package, source, &dependencies, None, &link_search, progress)
            .await?;

        // the metadata of dependencies is an input too, but only that of normal ones
        let mut env = BTreeMap::new();
        is_private |= self.has_secret_flag;
        for (_, dependency) in self.dependencies(package, DependencyKind::Normal, purpose)? {
            env.extend(dependency.script_env.clone());
            is_private |= dependency.is_private;
        }
        let settings = self.profile.settings(package, purpose)?;
        let has_debug = settings.debug_info() != DebugInfo::None;
        let key = hash_json(&(&record.id, &env, settings.opt_level(), has_debug, self.profile.is_release()))?;
        let plan = ScriptPlan { settings, binary, key, slot: record.slot, env, is_root: package.library().is_none() };

        // reuse the last output if nothing the script asked to track changed
        let project = self.project_store(package)?;
        let stores = self.stores(package, is_private)?;
        let find = |store: &Store| -> anyhow::Result<Result<ScriptRun, PathBuf>> {
            let is_private = !package.is_local() && store.folder() == project.folder();
            Ok(match store.find_script(package.name(), &plan.key, package.root_dir())? {
                ScriptFolder::Finished(folder, record) => Ok(ScriptRun {
                    output: record.output,
                    digest: record.digest,
                    out_dir: folder.join("out"),
                    is_private
                }),
                ScriptFolder::Missing(folder) => Err(folder)
            })
        };
        for store in &stores {
            let Ok(run) = find(store)? else { continue };
            if package.is_local() { show_warnings(&run.output); }
            return Ok(run)
        }

        // a shared script must not see any secrets, if it needs one it runs again in the project
        let first = find_writable(&stores)?;
        let is_shared = !package.is_local() && first.folder() != project.folder();
        let mut attempts = vec![(first, if is_shared { self.secrets.as_slice() } else { &[] })];
        if is_shared { attempts.push((&project, &[])); }
        for (store, secrets) in attempts {
            let _lock = store.lock("script", &plan.key, package.name()).await?;
            let folder = match find(store)? {
                Ok(run) => return Ok(run),
                Err(folder) => folder
            };
            let can_be_private = store.folder() == project.folder();
            let record = self.execute_script(package, &plan, &folder, secrets, can_be_private).await?;
            if let Some(ScriptRecord { output, digest, .. }) = record {
                let is_private = !package.is_local() && can_be_private;
                return Ok(ScriptRun { output, digest, out_dir: folder.join("out"), is_private })
            }
        }
        anyhow::bail!("Build script of {:?} could not run", package.name())
    }

    /// Runs a build script and saves its output in `folder`.
    ///
    /// It cannot see the variables in `secrets`.  Returns `None` and deletes the output if the script has
    /// to run in the project instead, because it needs a secret or another private variable.
    async fn execute_script(
        &self,
        package: &Package,
        plan: &ScriptPlan,
        folder: &Path,
        secrets: &[String],
        can_be_private: bool
    ) -> anyhow::Result<Option<ScriptRecord>> {
        // start with an empty folder, there may be files of a build that was stopped
        let clear = || match folder.exists() {
            true => fs::remove_dir_all(folder).with_context(|| format!("Failed to clear {folder:?}")),
            false => Ok(())
        };
        clear()?;
        let out_dir = folder.join("out");
        fs::create_dir_all(&out_dir).with_context(|| format!("Failed to create {out_dir:?}"))?;

        let mut env = plan.env.clone();
        env.extend(self.package_env(package));
        env.extend(self.script_env(package, &plan.settings, &out_dir));
        if cfg!(unix) && !plan.is_root {
            // hide the location of this machine from C and C++ compilers too
            let name = format!("/ingot/{}-{}", package.name(), package.id().version());
            for variable in FLAG_VARIABLES {
                let flags = env::var(variable).unwrap_or_default();
                let root = package.root_dir().display();
                let out_dir = out_dir.display();
                let flags = format!(
                    "{flags} -ffile-prefix-map={root}={name} -ffile-prefix-map={out_dir}={name}/out"
                );
                env.insert(variable.to_string(), flags.trim().to_string());
            }
        }

        // run the script, its errors go to the terminal
        let _job = self.jobs.start().await?;
        let _work = ActiveWork::start(format!("{} (running build script)", package.name()));
        let start = SystemTime::now();
        let mut command = Command::new(&plan.binary);
        for name in secrets { command.env_remove(name); }
        command
            .current_dir(package.root_dir())
            .env_remove("RUSTFLAGS")
            .envs(&env);
        let result = command
            .output()
            .await
            .with_context(|| format!("Failed to start the build script of {:?}", package.name()))?;
        let stdout = String::from_utf8_lossy(&result.stdout);
        let output = ScriptOutput::parse(&stdout, &out_dir)
            .with_context(|| format!("Failed to read the build script of {:?}", package.name()));
        let is_failed = !result.status.success() || output.as_ref().map_or(true, |output| !output.errors.is_empty());
        if is_failed && !secrets.is_empty() {
            clear()?;
            return Ok(None)
        }
        let output = output?;

        // show messages, warnings of published packages are hidden like their lints are
        if package.is_local() { show_warnings(&output); }
        for error in &output.errors { show_message(&format!("error: {error}")); }
        if is_failed {
            show_message(&String::from_utf8_lossy(&result.stderr));
            if cfg!(windows) && out_dir.as_os_str().len() > LONG_OUT_DIR {
                show_message(&format!("note: The path {out_dir:?} may be too long, set INGOT_HOME to a short one like C:\\ingot"));
            }
            anyhow::bail!("Build script of {:?} failed with {}", package.name(), result.status);
        }

        // save what the script did
        let observed = output.observed_inputs(package.root_dir(), &out_dir, package.is_local(), &env, start)?;
        if observed.has_private_env() && !can_be_private && !package.is_local() {
            clear()?;
            return Ok(None)
        }
        let digest = output.digest(&out_dir)?;
        let record = ScriptRecord { key: plan.key.clone(), slot: plan.slot.clone(), observed, digest, output };
        write_record(&folder.join("record.json"), &record)?;
        Ok(Some(record))
    }

    /// Finds the compiled dependencies of a package with the name each one has in code, `purpose` is what the
    /// package is compiled for.
    fn dependencies(
        &self,
        package: &Package,
        kind: DependencyKind,
        purpose: Purpose
    ) -> anyhow::Result<Vec<(String, Rc<BuiltPackage>)>> {
        package.dependencies()
            .iter()
            .filter(|dependency| dependency.kind() == kind)
            .map(|dependency| {
                let purpose = self.purposes.of_dependency(dependency.package(), kind, purpose);
                let built = self.built
                    .borrow()
                    .get(&(dependency.package().clone(), purpose))
                    .cloned()
                    .with_context(|| format!("Dependency {:?} is not compiled", dependency.name()))?;
                Ok((dependency.crate_name().clone(), built))
            })
            .collect()
    }

    /// Finds everything a crate of a package can use, with the name each one has in code.
    fn crate_dependencies(
        &self,
        package: &Package,
        source: &CrateSource<'_>
    ) -> anyhow::Result<Vec<(String, Rc<BuiltPackage>)>> {
        let mut dependencies = self.dependencies(package, DependencyKind::Normal, source.purpose)?;
        let kind = source.target.kind;
        if source.is_test || is_integration(kind) || kind == TargetKind::Example {
            self.add_dev_dependencies(package, source.purpose, &mut dependencies)?;
        }

        // only the library cannot use itself
        if let Some(library) = package.library().as_ref().filter(|_| has_linkable_library(package)) && kind != TargetKind::Lib {
            let purpose = self.purposes.of(package.id(), source.purpose);
            let built = self.built
                .borrow()
                .get(&(package.id().clone(), purpose))
                .cloned()
                .with_context(|| format!("The library of {:?} is not compiled", package.name()))?;
            dependencies.push((library.crate_name(), built));
        }
        Ok(dependencies)
    }

    /// Adds the dev-dependencies of a package, leaving out those that it uses anyway.
    fn add_dev_dependencies(
        &self,
        package: &Package,
        purpose: Purpose,
        dependencies: &mut Vec<(String, Rc<BuiltPackage>)>
    ) -> anyhow::Result<()> {
        for (name, built) in self.dependencies(package, DependencyKind::Dev, purpose)? {
            let is_known = dependencies.iter().any(|(known, other)| *known == name && other.file == built.file);
            if !is_known { dependencies.push((name, built)); }
        }
        Ok(())
    }

    /// Gets the variables that only integration tests and benchmarks have, empty for other crates.
    fn integration_env(&self, package: &Package, kind: TargetKind) -> anyhow::Result<BTreeMap<String, String>> {
        if !is_integration(kind) { return Ok(BTreeMap::new()) }
        let folder = self.layout.test_files();
        fs::create_dir_all(&folder).with_context(|| format!("Failed to create {folder:?}"))?;

        let mut env = package.targets()
            .iter()
            .filter(|target| target.kind == TargetKind::Bin)
            .map(|target| {
                let file = self.layout.programs(target.kind).join(format!("{}{}", target.name, consts::EXE_SUFFIX));
                (format!("CARGO_BIN_EXE_{}", target.name), file.display().to_string())
            })
            .collect::<BTreeMap<_, _>>();
        env.insert("CARGO_TARGET_TMPDIR".to_string(), folder.display().to_string());
        Ok(env)
    }

    /// Gets the variables that describe a package, for rustc and build scripts.
    fn package_env(&self, package: &Package) -> BTreeMap<String, String> {
        let mut env = package.cargo_env().clone();
        let root = package.root_dir();
        env.insert("CARGO".to_string(), self.target.cargo().display().to_string());
        env.insert("CARGO_MANIFEST_DIR".to_string(), root.display().to_string());
        env.insert("CARGO_MANIFEST_PATH".to_string(), root.join("Cargo.toml").display().to_string());
        env
    }

    /// Gets the variables that only build scripts have.
    fn script_env(&self, package: &Package, settings: &CompilerSettings, out_dir: &Path) -> BTreeMap<String, String> {
        let profile = if self.profile.is_release() { "release" } else { "debug" };
        let mut env = self.target.script_env();
        env.extend([
            ("OUT_DIR".to_string(), out_dir.display().to_string()),
            ("OPT_LEVEL".to_string(), settings.opt_level_name().to_string()),
            ("DEBUG".to_string(), (settings.debug_info() != DebugInfo::None).to_string()),
            ("PROFILE".to_string(), profile.to_string()),
            ("NUM_JOBS".to_string(), self.jobs.count().to_string()),
            ("CARGO_CFG_FEATURE".to_string(), package.features().join(","))
        ]);
        for feature in package.features() {
            env.insert(format!("CARGO_FEATURE_{}", env_name(feature)), "1".to_string());
        }
        if let Some(links) = package.links() {
            env.insert("CARGO_MANIFEST_LINKS".to_string(), links.clone());
        }
        env
    }
}

/// Finds the first store that results can be saved to.
fn find_writable(stores: &[Rc<Store>]) -> anyhow::Result<&Rc<Store>> {
    stores
        .iter()
        .find(|store| store.is_writable())
        .with_context(|| format!("Nothing can be saved to {:?}", stores.iter().map(|store| store.folder()).collect::<Vec<_>>()))
}

/// Gets the name of a crate for messages.  The main crate of a package only has the name of the package.
fn crate_label(package: &Package, source: &CrateSource<'_>) -> String {
    let (name, target) = (package.name(), source.target);
    let is_only_program = package.library().is_none() && target.name == *name;
    match (target.kind, source.is_test) {
        (TargetKind::Script, _) => format!("{name} (build script)"),
        (TargetKind::Lib, false) => name.clone(),
        (TargetKind::Lib, true) => format!("{name} (lib tests)"),
        (TargetKind::Bin, false) if is_only_program => name.clone(),
        (kind, true) if !is_integration(kind) => format!("{name} ({kind} {:?} tests)", target.name),
        (kind, _) => format!("{name} ({kind} {:?})", target.name)
    }
}

/// Writes the arguments for the dependencies of a crate to a file in `temp`, since they can be too long for
/// a command on Windows.  Returns the argument that lets rustc and rustdoc read them.
fn write_dependency_args(
    temp: &Path,
    dependencies: &[(String, Rc<BuiltPackage>)],
    link_search: &[String]
) -> anyhow::Result<String> {
    let mut args = Vec::new();
    for folder in collect_crate_folders(dependencies) {
        args.extend(["-L".to_string(), format!("dependency={}", folder.display())]);
    }
    for (name, dependency) in dependencies.iter().filter(|(_, dependency)| dependency.is_linkable) {
        args.extend(["--extern".to_string(), format!("{name}={}", dependency.file.display())]);
    }
    for path in link_search { args.extend(["-L".to_string(), path.clone()]); }

    anyhow::ensure!(!args.iter().any(|arg| arg.contains('\n')), "Paths of dependencies cannot have line breaks");
    let file = temp.join("args");
    fs::write(&file, args.join("\n")).with_context(|| format!("Failed to write {file:?}"))?;
    Ok(format!("@{}", file.display()))
}

/// Collects the folders rustc needs to find the dependencies of a package, including indirect ones.
fn collect_crate_folders(dependencies: &[(String, Rc<BuiltPackage>)]) -> BTreeSet<PathBuf> {
    dependencies
        .iter()
        .flat_map(|(_, dependency)| dependency.crate_folders.iter().cloned())
        .collect()
}

/// Collects the search paths of a package and everything below it.
fn collect_link_search(
    script: Option<&ScriptRun>,
    dependencies: &[(String, Rc<BuiltPackage>)]
) -> Vec<String> {
    let mut link_search = script
        .map(|run| run.output.resolve_link_search(&run.out_dir))
        .unwrap_or_default();
    for (_, dependency) in dependencies {
        for path in &dependency.link_search {
            if !link_search.contains(path) { link_search.push(path.clone()); }
        }
    }
    link_search
}

/// Finds the search paths a program needs at run time.  Like cargo, only uses the ones inside of
/// the build folders, others have to be installed correctly.
fn library_folders(link_search: &[String], build_folders: &BTreeSet<PathBuf>) -> Vec<PathBuf> {
    link_search
        .iter()
        .map(|path| match path.split_once('=') {
            Some(("native" | "crate" | "dependency" | "framework" | "all", path)) => path,
            _ => path
        })
        .map(PathBuf::from)
        .filter(|path| build_folders.iter().any(|folder| path.starts_with(folder)))
        .collect()
}

/// Gets the variable the system searches for dynamic libraries, and its current value.
fn library_path() -> (&'static str, OsString) {
    let name = if cfg!(windows) { "PATH" }
        else if cfg!(target_os = "macos") { "DYLD_FALLBACK_LIBRARY_PATH" }
        else { "LD_LIBRARY_PATH" };
    let current = env::var_os(name).filter(|value| !value.is_empty());

    // setting the variable on macOS replaces these defaults
    let default = || {
        if !cfg!(target_os = "macos") { return OsString::new() }
        let mut paths = env::var_os("HOME").unwrap_or_default();
        paths.push("/lib:/usr/local/lib:/usr/lib");
        paths
    };
    (name, current.unwrap_or_else(default))
}

/// Shows the warnings of a build script.
fn show_warnings(output: &ScriptOutput) {
    for warning in &output.warnings { show_message(&format!("warning: {warning}")); }
}

/// Converts a name to the form used in environment variables.
fn env_name(name: &str) -> String { name.to_uppercase().replace('-', "_") }

/// Passes what a build script asked for to rustc.
fn add_script_args(command: &mut Command, script: &ScriptRun, package: &Package, source: &CrateSource<'_>) {
    let CrateSource { target, is_test, .. } = source;
    let types = source.crate_types();
    for cfg in &script.output.cfgs { command.args(["--cfg", cfg]); }
    for cfg in &script.output.check_cfgs { command.args(["--check-cfg", cfg]); }

    // like in cargo, other crates get the native libraries from the library of the package
    if target.kind == TargetKind::Lib || package.library().is_none() {
        for library in &script.output.link_libs { command.args(["-l", library]); }
    }

    // rlibs are not linked, so linker arguments only matter for the others
    let is_cdylib = types.contains(&PackageType::Cdylib) && !is_test;
    let is_linked = is_cdylib || types.iter().any(|crate_type| matches!(crate_type, PackageType::Bin | PackageType::Dylib));
    if !is_test && !is_linked { return }
    let (kind, program) = (target.kind.to_string(), format!("bin={}", target.name));
    for (wanted, arg) in &script.output.link_args {
        let is_used = match wanted.as_str() {
            "" => true,
            "cdylib" => is_cdylib,
            wanted => wanted == kind || target.kind == TargetKind::Bin && wanted == program
        };
        if is_used { command.arg(format!("-Clink-arg={arg}")); }
    }
}

/// Finds the files and variables rustc read, without the ones that are already part of the key.
fn parse_dep_info(
    dep_info: &str,
    root: &Path,
    known_env: &BTreeMap<String, String>,
    script: Option<&ScriptRun>,
    is_local: bool,
    start: SystemTime
) -> anyhow::Result<ObservedInputs> {
    let mut observed = ObservedInputs::default();
    for line in dep_info.lines() {
        if let Some(variable) = line.strip_prefix("# env-dep:") {
            let name = variable.split_once('=').map_or(variable, |(name, _)| name);
            if !known_env.contains_key(name) { observed.add_env(name); }

            // the key has no location, since most files are the same in every folder
            let is_location = ["CARGO_MANIFEST_DIR", "CARGO_MANIFEST_PATH"].contains(&name);
            if is_local && is_location { observed.root = Some(root.to_path_buf()); }
            continue
        }

        // every file is repeated on a line of its own that ends with a colon
        let Some(file) = line.strip_suffix(':') else { continue };
        let file = file.replace("\\ ", " ");
        let path = root.join(&file);
        let is_generated = script.is_some_and(|script| path.starts_with(&script.out_dir));
        let is_published = !is_local && path.starts_with(root);
        if is_generated || is_published || file.starts_with("/ingot/") { continue }
        let file = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .display()
            .to_string();
        observed.add_read_file(root, &file, start)?;
    }

    Ok(observed)
}

/// Moves everything out of a temporary folder, then deletes the folder.  On macOS the debug info of linked files
/// is a folder next to them.
fn move_files(temp: &Path, folder: &Path) -> anyhow::Result<()> {
    for entry in fs::read_dir(temp).with_context(|| format!("Failed to list {temp:?}"))? {
        let from = entry?.path();
        let to = folder.join(from.file_name().context("File has no name")?);
        if to.is_dir() { fs::remove_dir_all(&to).with_context(|| format!("Failed to replace {to:?}"))?; }
        rename(&from, &to)?;
    }
    fs::remove_dir_all(temp).with_context(|| format!("Failed to remove {temp:?}"))
}

/// Hashes the first of some files, and checks which of some paths any of them contains.
fn inspect_files(files: Vec<PathBuf>, paths: &[PathBuf]) -> anyhow::Result<(String, Vec<bool>)> {
    let mut hash = None;
    let mut found = vec![false; paths.len()];
    for file in files {
        let bytes = fs::read(&file).with_context(|| format!("Failed to read {file:?}"))?;
        hash.get_or_insert_with(|| hash_bytes(&bytes));
        for (path, found) in paths.iter().zip(&mut found) {
            *found = *found || contains_bytes(&bytes, path.display().to_string().as_bytes());
        }
    }
    Ok((hash.context("Nothing was compiled")?, found))
}

/// Checks if a file contains some bytes.
fn contains_bytes(bytes: &[u8], needle: &[u8]) -> bool {
    let Some((first, rest)) = needle.split_first() else { return true };
    let mut bytes = bytes;
    while let Some(index) = bytes.iter().position(|byte| byte == first) {
        bytes = &bytes[index + 1..];
        if bytes.starts_with(rest) { return true }
    }
    false
}

#[cfg(test)]
mod tests {
    use semver::Version;

    use super::*;
    use crate::{Dependency, PackageSource, resolver::test_packages::test_layout};

    /// Creates a local package from a folder, with a build script if the folder has one.
    fn package(
        root: &Path,
        name: &str,
        package_type: PackageType,
        links: Option<&str>,
        dependencies: Vec<Dependency>
    ) -> Package {
        let is_program = package_type == PackageType::Bin;
        let (kind, file) = if is_program { (TargetKind::Bin, "main.rs") } else { (TargetKind::Lib, "lib.rs") };
        let target = Target::new(kind, name, package_type, root.join(name).join(file));
        let (programs, libraries) = if is_program { (vec![target], None) } else { (Vec::new(), Some(target)) };
        Package::new(
            id(root, name),
            name.to_string(),
            crate::Edition::E2021,
            libraries,
            programs,
            root.join(name),
            Some(root.join(name).join("build.rs")).filter(|path| path.exists()),
            links.map(str::to_string),
            String::new(),
            dependencies,
            Vec::new(),
            BTreeMap::new()
        )
    }

    /// Creates the id of a local package.
    fn id(root: &Path, name: &str) -> PackageId {
        let source = PackageSource::Local { path: root.join(name) };
        PackageId::new(name.to_string(), Version::new(1, 0, 0), source)
    }

    /// Gets the only crate of a package from `package`.
    fn main_crate(package: &Package) -> anyhow::Result<CrateSource<'_>> {
        let target = package.library()
            .iter()
            .chain(package.targets())
            .next()
            .context("Package has no crate")?;
        Ok(CrateSource { target, is_test: false, is_root: target.kind == TargetKind::Bin, is_goal: true, purpose: Purpose::Normal })
    }

    /// Runs a program and returns what it printed.
    fn run(file: &Path) -> anyhow::Result<String> {
        let output = std::process::Command::new(file).output()?;
        Ok(String::from_utf8(output.stdout)?.trim().to_string())
    }

    #[tokio::test]
    async fn the_arguments_of_rustc_do_not_change_without_a_new_version() -> anyhow::Result<()> {
        let root = env::temp_dir().join(format!("ingot-args-{}", std::process::id()));
        fs::create_dir_all(&root)?;
        let root = fs::canonicalize(root)?;
        let builder = Builder::new(CompilerSettings::dev(), BuildTarget::host().await?, test_layout(&root));
        let package = package(Path::new("/p"), "lib", PackageType::Lib, None, Vec::new());
        let source = main_crate(&package)?;
        let (command, _) = builder.rustc_command(&package, &source, &[], None, &[], "hash", &root)?;
        let args = command
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().replace(&root.display().to_string(), "TEMP"))
            .collect::<Vec<_>>();

        // other versions of ingot would use wrong files, raise `FORMAT_VERSION` before changing this
        assert_eq!(args, [
            "--crate-name", "lib", "--crate-type", "lib", "--edition", "2021", "-Copt-level=0", "-Cdebuginfo=full",
            "-Cpanic=unwind", "-Cstrip=none", "-Cdebug-assertions=true", "-Coverflow-checks=true", "-Cembed-bitcode=no",
            "-Cmetadata=hash", "/p/lib/lib.rs", "-Cincremental=TEMP/target/ingot/v1/incremental", "--out-dir", "TEMP", "@TEMP/args",
            "--remap-path-scope=object", "--remap-path-prefix=/p/lib=/ingot/lib-1.0.0"
        ]);

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[tokio::test]
    async fn build_scripts_reach_the_package_and_its_dependents() -> anyhow::Result<()> {
        let root = env::temp_dir().join(format!("ingot-builder-{}", std::process::id()));
        if root.exists() { fs::remove_dir_all(&root)?; }
        for folder in ["native", "app"] {
            fs::create_dir_all(root.join(folder))?;
        }

        // the script of `app` reads the metadata of `native`, and generates code
        fs::write(root.join("native/lib.rs"), "#[cfg(from_script)] pub const N: u8 = 1;")?;
        fs::write(
            root.join("native/build.rs"),
            r#"fn main() { println!("cargo:rustc-cfg=from_script\ncargo:some-key=meta"); }"#
        )?;
        fs::write(
            root.join("app/main.rs"),
            r#"include!(concat!(env!("OUT_DIR"), "/code.rs"));
            fn main() { println!("{} {} {}", native::N, META, env!("FROM_SCRIPT")); }"#
        )?;
        fs::write(
            root.join("app/build.rs"),
            r#"fn main() {
                let meta = std::env::var("DEP_NATIVE_SOME_KEY").expect("metadata is missing");
                let file = std::env::var("OUT_DIR").expect("OUT_DIR is missing") + "/code.rs";
                std::fs::write(file, format!("const META: &str = {meta:?};")).expect("write failed");
                println!("cargo::rustc-env=FROM_SCRIPT=env\ncargo::rerun-if-changed=build.rs");
            }"#
        )?;

        // build both packages
        let layout = test_layout(&root);
        let settings = CompilerSettings::dev();
        let builder = Builder::new(settings, BuildTarget::host().await?, layout);
        let started = Cell::new(0);
        let number = StepNumber { started: &started, total: 1, number: Cell::new(None) };
        let native = package(&root, "native", PackageType::Lib, Some("native"), Vec::new());
        let built = builder.build_crate(&native, main_crate(&native)?, &number).await?;
        builder.built.borrow_mut().insert((native.id().clone(), Purpose::Normal), Rc::new(built));
        let dependency = Dependency::new(
            "native".to_string(),
            "native".to_string(),
            id(&root, "native"),
            Vec::new(),
            DependencyKind::Normal
        );
        let app = package(&root, "app", PackageType::Bin, None, vec![dependency]);
        let first = builder.build_crate(&app, main_crate(&app)?, &number).await?;
        assert_eq!(run(&first.file)?, "1 meta env");

        // building again reuses the file, changing the source does not
        let modified = fs::metadata(&first.file)?.modified()?;
        let again = builder.build_crate(&app, main_crate(&app)?, &number).await?;
        assert_eq!(again.id, first.id);
        assert_eq!(fs::metadata(&again.file)?.modified()?, modified);
        fs::write(root.join("app/main.rs"), r#"fn main() { println!("changed"); }"#)?;
        let changed = builder.build_crate(&app, main_crate(&app)?, &number).await?;
        assert_ne!(changed.id, first.id);
        assert_eq!(run(&changed.file)?, "changed");

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[tokio::test]
    async fn switching_settings_does_not_reuse_the_wrong_root() -> anyhow::Result<()> {
        let root = env::temp_dir().join(format!("ingot-switch-{}", std::process::id()));
        if root.exists() { fs::remove_dir_all(&root)?; }
        for folder in ["app"] {
            fs::create_dir_all(root.join(folder))?;
        }
        fs::write(root.join("app/main.rs"), r#"fn main() { println!("{}", cfg!(feature = "x")); }"#)?;

        // both variants are saved to the same file
        let layout = test_layout(&root);
        let builder = Builder::new(CompilerSettings::dev(), BuildTarget::host().await?, layout);
        let started = Cell::new(0);
        let number = StepNumber { started: &started, total: 1, number: Cell::new(None) };
        let plain = package(&root, "app", PackageType::Bin, None, Vec::new());
        let with_feature = Package::new(
            plain.id().clone(),
            plain.name().clone(),
            plain.edition(),
            None,
            plain.targets().clone(),
            plain.root_dir().clone(),
            None,
            None,
            String::new(),
            Vec::new(),
            vec!["x".to_string()],
            BTreeMap::new()
        );
        for (package, expected) in [(&plain, "false"), (&with_feature, "true"), (&plain, "false")] {
            let built = builder.build_crate(package, main_crate(package)?, &number).await?;
            assert_eq!(run(&built.file)?, expected);
        }

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn programs_only_search_libraries_of_the_build() {
        let paths = [
            "native=/p/target/ingot/v1/scripts/a/out",
            "/home/.ingot/builds/v1/scripts/b/out",
            "framework=/p/target/ingot/v1/scripts/c=d",
            "native=/usr/local/lib"
        ];
        let stores = BTreeSet::from(["/p/target/ingot/v1", "/home/.ingot/builds/v1"].map(PathBuf::from));
        let folders = library_folders(&paths.map(str::to_string), &stores);
        let expected = ["/p/target/ingot/v1/scripts/a/out", "/home/.ingot/builds/v1/scripts/b/out", "/p/target/ingot/v1/scripts/c=d"]
            .map(PathBuf::from);
        assert_eq!(folders, expected);
    }

    #[tokio::test]
    async fn versions_are_kept_apart_and_found_by_their_hash() -> anyhow::Result<()> {
        let root = env::temp_dir().join(format!("ingot-versions-{}", std::process::id()));
        if root.exists() { fs::remove_dir_all(&root)?; }
        for folder in ["dup", "app"] { fs::create_dir_all(root.join(folder))?; }
        fs::write(root.join("dup/lib.rs"), r#"pub const V: &str = env!("CARGO_PKG_VERSION");"#)?;
        fs::write(root.join("app/main.rs"), r#"fn main() { println!("{} {}", one::V, two::V); }"#)?;

        // two versions of one package only differ in their version
        let layout = test_layout(&root);
        let artifacts = layout.owner_store(&fs::canonicalize(root.join("dup"))?).join("units/dup");
        let builder = Builder::new(CompilerSettings::dev(), BuildTarget::host().await?, layout);
        let started = Cell::new(0);
        let number = StepNumber { started: &started, total: 1, number: Cell::new(None) };
        let versions = [Version::new(1, 0, 0), Version::new(2, 0, 0)].map(|version| {
            let source = PackageSource::Local { path: root.join("dup") };
            Package::new(
                PackageId::new("dup".to_string(), version.clone(), source),
                "dup".to_string(),
                crate::Edition::E2021,
                Some(Target::new(TargetKind::Lib, "dup", PackageType::Lib, root.join("dup/lib.rs"))),
                Vec::new(),
                root.join("dup"),
                None,
                None,
                String::new(),
                Vec::new(),
                Vec::new(),
                BTreeMap::from([("CARGO_PKG_VERSION".to_string(), version.to_string())])
            )
        });
        for package in &versions {
            let built = builder.build_crate(package, main_crate(package)?, &number).await?;
            assert!(built.file.with_file_name("record.json").exists());
            builder.built.borrow_mut().insert((package.id().clone(), Purpose::Normal), Rc::new(built));
        }
        assert_eq!(fs::read_dir(&artifacts)?.count(), 2);

        // the first version is still there after building the second
        let file = |package: &Package| builder.built.borrow()[&(package.id().clone(), Purpose::Normal)].file.clone();
        let modified = |package: &Package| fs::metadata(file(package))?.modified();
        let before = modified(&versions[0])?;
        let again = builder.build_crate(&versions[0], main_crate(&versions[0])?, &number).await?;
        assert_eq!(again.file, file(&versions[0]));
        assert_eq!(modified(&versions[0])?, before);

        // one program can use both
        let dependencies = ["one", "two"]
            .iter()
            .zip(&versions)
            .map(|(name, package)| Dependency::new(
                name.to_string(),
                name.to_string(),
                package.id().clone(),
                Vec::new(),
                DependencyKind::Normal
            ))
            .collect();
        let app = package(&root, "app", PackageType::Bin, None, dependencies);
        let app = builder.build_crate(&app, main_crate(&app)?, &number).await?;
        assert_eq!(run(&app.file)?, "1.0.0 2.0.0");

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn dep_info_only_keeps_unknown_inputs() -> anyhow::Result<()> {
        let dep_info = "out: src/lib.rs\n\nsrc/lib.rs:\n/elsewhere/data.txt:\n\n\
            # env-dep:KNOWN=1\n# env-dep:INGOT_TEST_UNSET\n";
        let known = BTreeMap::from([("KNOWN".to_string(), "1".to_string())]);
        let root = Path::new("/ingot-does-not-exist");

        let published = parse_dep_info(dep_info, root, &known, None, false, SystemTime::now())?;
        assert_eq!(published.env.keys().collect::<Vec<_>>(), ["INGOT_TEST_UNSET"]);
        assert_eq!(published.files.keys().collect::<Vec<_>>(), ["/elsewhere/data.txt"]);

        // the files of local packages can change
        let local = parse_dep_info(dep_info, root, &known, None, true, SystemTime::now())?;
        assert!(local.files.contains_key("src/lib.rs"));
        Ok(())
    }
}
