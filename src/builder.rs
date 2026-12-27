use std::{
    cell::RefCell, collections::{BTreeMap, BTreeSet, HashMap, HashSet}, env, env::consts, ffi::OsString, fs,
    path::{Path, PathBuf}, process::Stdio, rc::Rc, time::SystemTime
};

use anyhow::Context;
use tokio::process::Command;

use crate::{
    ArtifactRecord, BuildTarget, BuildUnit, CompilerSettings, CrateSource, DependencyKind, FLAG_VARIABLES, Layout,
    ObservedInputs, OptLevel, DebugInfo, Package, PackageId, PackageType, Project, ScriptFolder,
    ScriptOutput, ScriptRecord, Store, Target, TargetKind, compiler_environment, crate_type_name, edition_name, hash_json,
    is_integration, read_record, rename, secret_variables, write_record
};

/// Length of an output folder that leaves little room for the files in it, since many tools on Windows
/// do not support paths with more than 260 characters.
const LONG_OUT_DIR: usize = 150;

/// Compiles the packages of a project, reusing everything that is already up to date.
///
/// Fields:
/// * settings: How every package is compiled.
/// * target: The rustc that is used and what it builds for.
/// * layout: Folders to write to.
/// * built: Packages whose library is done.
/// * scripts: Build scripts that ran, every crate of a package uses the same output.
/// * stores: Every open store by its folder.
/// * folders: Folder of every store that was used.
/// * secrets: Variables that shared results must not depend on, see `secret_variables`.
pub struct Builder {
    settings: CompilerSettings,
    target: BuildTarget,
    layout: Layout,
    built: HashMap<PackageId, BuiltPackage>,
    scripts: RefCell<HashMap<PackageId, Rc<ScriptRun>>>,
    stores: RefCell<HashMap<PathBuf, Rc<Store>>>,
    folders: RefCell<BTreeSet<PathBuf>>,
    secrets: Vec<String>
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
#[derive(Debug, Clone)]
pub struct BuiltPackage {
    pub file: PathBuf,
    pub id: String,
    pub crate_folders: BTreeSet<PathBuf>,
    pub link_search: Vec<String>,
    pub script_env: BTreeMap<String, String>,
    pub program_env: BTreeMap<String, String>,
    pub is_new: bool,
    pub is_private: bool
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
/// * binary: The compiled script.
/// * key: Key of the run.
/// * slot: Slot of the run.
/// * env: Metadata of dependencies.
/// * is_root: Whether the package only has programs, no other package can use its files.
struct ScriptPlan {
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
    /// * settings: How to compile every package.
    /// * target: The rustc to use.
    /// * layout: Folders to write to.
    pub fn new(settings: CompilerSettings, target: BuildTarget, layout: Layout) -> Self {
        Self {
            settings,
            target,
            layout,
            built: HashMap::new(),
            scripts: RefCell::default(),
            stores: RefCell::default(),
            folders: RefCell::default(),
            secrets: secret_variables()
        }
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
        let goals = self.build_goals(project).await?;
        self.close_stores();
        Ok(goals)
    }

    /// Does the same as `build`, but other builds cannot delete the results until `close_stores`.
    ///
    /// # Parameters
    /// * project: Project to build, must be resolved.
    ///
    /// # Errors
    /// * The same as for `build`.
    pub async fn build_goals(&mut self, project: &Project) -> anyhow::Result<Vec<BuiltPackage>> {
        let (mut current, total) = self.build_dependencies(project).await?;
        let mut goals = Vec::new();
        for (root, goal) in project.goals() {
            // a library may already be done because something else needs it
            if goal.is_library() && let Some(built) = self.built.get(root.id()) {
                goals.push(built.clone());
                continue
            }

            // libraries can be used by other members later, everything else stays on this machine
            current += 1;
            let source = CrateSource { target: &goal.target, is_test: goal.is_test, is_root: !goal.is_library() };
            goals.push(self.build_crate(root, source, &format!("[{current}/{total}]")).await?);
        }
        Ok(goals)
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
        let (mut current, total) = self.build_dependencies(project).await?;
        for (root, goal) in project.goals() {
            // a library that was just compiled already showed its warnings, an older one did not
            let library = self.built.get(root.id()).filter(|_| goal.is_library());
            if library.is_some_and(|built| built.is_new) { continue }
            if library.is_none() { current += 1; }
            let source = CrateSource { target: &goal.target, is_test: goal.is_test, is_root: true };
            self.check_crate(root, source, &format!("[{current}/{total}]")).await?;
        }
        self.close_stores();
        Ok(())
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
        self.prepare(&mut program, package, built, &[])?;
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
        let mut dependencies = self.dependencies(package, DependencyKind::Normal)?;
        self.add_dev_dependencies(package, &mut dependencies)?;
        dependencies.push((library.crate_name(), built));

        let mut command = std::process::Command::new(self.target.rustdoc());
        self.prepare(&mut command, package, built, &self.target.library_folders())?;
        command
            .current_dir(package.root_dir())
            .args(["--test", "--crate-name", &library.crate_name()])
            .args(["--crate-type", crate_type_name(library.crate_type)])
            .args(["--edition", edition_name(package.edition())])
            .arg("--test-run-directory")
            .arg(package.root_dir());
        for feature in package.features() { command.args(["--cfg", &format!("feature={feature:?}")]); }
        if library.crate_type == PackageType::ProcMacro { command.args(["--extern", "proc_macro"]); }
        if let Some(script) = self.scripts.borrow().get(package.id()) {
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

    /// Builds every dependency of a project, returns how many there are and that number including the
    /// remaining goals.
    async fn build_dependencies(&mut self, project: &Project) -> anyhow::Result<(usize, usize)> {
        // build each package after its own dependencies
        let order = project.build_order()?;
        let count = order.len();
        let libraries = order
            .iter()
            .map(|package| package.id())
            .collect::<HashSet<_>>();
        let remaining = project
            .goals()
            .filter(|(root, goal)| !goal.is_library() || !libraries.contains(root.id()))
            .count();
        let total = count + remaining;
        for (i, package) in order.into_iter().enumerate() {
            let library = package.library()
                .as_ref()
                .with_context(|| format!("Package {:?} has no library", package.name()))?;
            let source = CrateSource { target: library, is_test: false, is_root: false };
            let built = self.build_crate(package, source, &format!("[{}/{total}]", i + 1)).await?;
            self.built.insert(package.id().clone(), built);
        }

        Ok((count, total))
    }

    /// Runs the build script of a package and compiles one of its crates, unless both are up to date.
    async fn build_crate(
        &self,
        package: &Package,
        source: CrateSource<'_>,
        progress: &str
    ) -> anyhow::Result<BuiltPackage> {
        let script = self.find_script(package, progress).await?;
        let script = script.as_deref();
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

        // proc macros are already linked, so nothing has to find their dependencies
        let mut crate_folders = BTreeSet::new();
        if source.target.crate_type != PackageType::ProcMacro {
            crate_folders = collect_crate_folders(&dependencies);
        }
        crate_folders.extend(file.parent().map(Path::to_path_buf));

        let program_env = script.map(ScriptRun::env).unwrap_or_default();
        Ok(BuiltPackage { file, id: record.id, crate_folders, link_search, script_env, program_env, is_new, is_private })
    }

    /// Runs the build script of a package, unless that already happened in this build.
    async fn find_script(&self, package: &Package, progress: &str) -> anyhow::Result<Option<Rc<ScriptRun>>> {
        let Some(path) = package.build_script() else { return Ok(None) };
        let known = self.scripts.borrow().get(package.id()).cloned();
        if known.is_some() { return Ok(known) }

        let script = Rc::new(self.run_script(package, path, progress).await?);
        self.scripts.borrow_mut().insert(package.id().clone(), script.clone());
        Ok(Some(script))
    }

    /// Runs the build script of a package and checks one of its crates for errors, without saving a file.
    async fn check_crate(&self, package: &Package, source: CrateSource<'_>, progress: &str) -> anyhow::Result<()> {
        let script = self.find_script(package, progress).await?;
        let script = script.as_deref();
        let dependencies = self.crate_dependencies(package, &source)?;
        let link_search = collect_link_search(script, &dependencies);

        // rustc has to write the metadata somewhere, but nothing uses it
        eprintln!("Checking {progress} {}", crate_label(package, &source));
        let temp = self.project_store(package)?.create_temp()?;
        let (mut command, _) = self
            .rustc_command(package, &source, &dependencies, script, &link_search, "check", &temp)?;
        let status = command
            .arg(format!("--emit=metadata={}", temp.join("check.rmeta").display()))
            .status()
            .await
            .context("Failed to start rustc, is it installed and on your PATH?")?;
        fs::remove_dir_all(&temp).with_context(|| format!("Failed to remove {temp:?}"))?;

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
        dependencies: &[(String, &BuiltPackage)],
        script: Option<&ScriptRun>,
        link_search: &[String],
        progress: &str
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
        let unit = BuildUnit {
            rustc: self.target.version(),
            environment: compiler_environment(),
            name: package.name(),
            version: package.id().version().to_string(),
            source: package.content_hash(),
            crate_name: &crate_name,
            crate_type: target.crate_type,
            kind: target.kind,
            target: &target.name,
            path: path.display().to_string(),
            is_test,
            harness: target.harness,
            target_env: self.integration_env(package, target.kind)?,
            edition: package.edition(),
            features: package.features(),
            settings: &self.settings,
            dependencies: dependency_ids,
            build_script: script.map(|script| script.digest.as_str())
        };
        let (key, slot) = (unit.key()?, unit.slot()?);

        // only finished programs have a fixed location
        let is_program = !is_test && matches!(target.kind, TargetKind::Bin | TargetKind::Example);
        let file_name = match target.crate_type {
            _ if target.kind == TargetKind::Script => format!("build-script{}", consts::EXE_SUFFIX),
            _ if is_test => format!("{}{}", target.name, consts::EXE_SUFFIX),
            PackageType::Bin => format!("{}{}", target.name, consts::EXE_SUFFIX),
            PackageType::Lib | PackageType::Rlib => format!("lib{crate_name}.rlib"),
            PackageType::ProcMacro | PackageType::Cdylib =>
                format!("{}{crate_name}{}", consts::DLL_PREFIX, consts::DLL_SUFFIX)
        };

        // reuse the file of an earlier build if its other inputs did not change either
        let has_private_input = script.is_some_and(|script| script.is_private)
            || dependencies.iter().any(|(_, dependency)| dependency.is_private);
        let project = self.project_store(package)?;
        let stores = if is_program { vec![project.clone()] } else { self.stores(package, has_private_input)? };
        let is_private = |store: &Store| !package.is_local() && store.folder() == project.folder();
        let out_dir = script.map(|script| script.out_dir.as_path());
        let find = || -> anyhow::Result<Option<CompiledCrate>> {
            if is_program { return self.find_program(package, target, &file_name, &key, out_dir) }
            for store in &stores {
                let found = store.find_unit(package.name(), &key, &file_name, package.root_dir(), out_dir)?;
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
        eprintln!("Compiling {progress} {}", crate_label(package, &source));

        // shared files must not know any secrets.  Try without them, most packages do not notice that
        let is_shared = !package.is_local() && !is_private(store);
        let secrets = if is_shared { self.secrets.as_slice() } else { &[] };
        let compile = |secrets| self
            .run_rustc(package, &source, dependencies, script, link_search, &key[..16], &file_name, secrets);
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
        let temp_file = temp.join(&file_name);
        let bytes = fs::read(&temp_file).with_context(|| format!("Failed to read {temp_file:?}"))?;
        let has_path = |path: &Path| contains_bytes(&bytes, path.display().to_string().as_bytes());
        let is_portable = [package.root_dir(), self.layout.shared(), project.folder()]
            .into_iter()
            .all(|path| !has_path(path));
        if !is_portable && (!package.is_local() || is_test) { observed.root = Some(package.root_dir().clone()); }
        observed.out_dir = out_dir.filter(|path| has_path(path)).map(Path::to_path_buf);

        // move the finished file into place
        let is_private = is_private(store) || !package.is_local() && observed.has_private_env();
        let record = ArtifactRecord::new(&key, &slot, observed, &bytes, is_portable)?;
        let (file, record) = if is_program {
            let file = self.layout.programs(target.kind).join(&file_name);
            self.save_program(target, &temp, &file, &record)?;
            (file, record)
        } else {
            write_record(&temp.join("record.json"), &record)?;
            let store = if is_private { &project } else { store };
            store.save_unit(&temp, package.name(), &file_name, record)?
        };
        drop(lock);
        Ok(CompiledCrate { file, record, is_new: true, is_private })
    }

    /// Finds the program of an earlier build, if it is still up to date.
    fn find_program(
        &self,
        package: &Package,
        target: &Target,
        file_name: &str,
        key: &str,
        out_dir: Option<&Path>
    ) -> anyhow::Result<Option<CompiledCrate>> {
        let file = self.layout.programs(target.kind).join(file_name);
        let record = read_record::<ArtifactRecord>(&self.layout.program_record(target.kind, &target.name))
            .filter(|record| record.key == key && file.exists());
        let Some(record) = record else { return Ok(None) };
        if !record.observed.is_current(package.root_dir(), out_dir)? { return Ok(None) }
        Ok(Some(CompiledCrate { file, record, is_new: false, is_private: false }))
    }

    /// Replaces the program of an earlier build.  Without its record it is never reused, so a crash in
    /// between only means that it is compiled again.
    fn save_program(
        &self,
        target: &Target,
        temp: &Path,
        file: &Path,
        record: &ArtifactRecord
    ) -> anyhow::Result<()> {
        let record_file = self.layout.program_record(target.kind, &target.name);
        for folder in [file.parent(), record_file.parent()].into_iter().flatten() {
            fs::create_dir_all(folder).with_context(|| format!("Failed to create {folder:?}"))?;
        }
        if record_file.exists() {
            fs::remove_file(&record_file).with_context(|| format!("Failed to remove {record_file:?}"))?;
        }
        move_program(temp, &temp.join(file.file_name().context("Program has no name")?), file)?;
        write_record(&record_file, record)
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
        dependencies: &[(String, &BuiltPackage)],
        script: Option<&ScriptRun>,
        link_search: &[String],
        hash: &str,
        file_name: &str,
        secrets: &[String]
    ) -> anyhow::Result<Option<(PathBuf, ObservedInputs)>> {
        // unfinished files are always in the project, so nothing private reaches the shared folder
        let temp = self.project_store(package)?.create_temp()?;
        let dep_info = temp.join("dep-info.d");
        let (mut command, env) = self
            .rustc_command(package, source, dependencies, script, link_search, hash, &temp)?;
        command.arg(format!("--emit=dep-info={},link={}", dep_info.display(), temp.join(file_name).display()));
        let is_script = source.target.kind == TargetKind::Script;
        if source.target.crate_type == PackageType::ProcMacro && !source.is_root || is_script {
            // the linker saves the paths of its inputs and output, dependents need neither
            command.arg("-Cdebuginfo=none");
            if cfg!(target_os = "macos") {
                command.arg("-Clink-arg=-Wl,-S");

                // rustc can load several versions of a macro, so the name has to be unique
                if !is_script { command.arg(format!("-Clink-arg=-Wl,-install_name,@rpath/{hash}-{file_name}")); }
            }
        }

        let start = SystemTime::now();
        for name in secrets.iter().filter(|name| !env.contains_key(*name)) { command.env_remove(name); }
        if !secrets.is_empty() { command.stderr(Stdio::piped()); }
        let result = command
            .spawn()
            .context("Failed to start rustc, is it installed and on your PATH?")?
            .wait_with_output()
            .await
            .context("Failed to wait for rustc")?;
        if !result.status.success() {
            fs::remove_dir_all(&temp).with_context(|| format!("Failed to remove {temp:?}"))?;
            anyhow::ensure!(!secrets.is_empty(), "Failed to compile {:?}, rustc {}", package.name(), result.status);
            return Ok(None)
        }
        eprint!("{}", String::from_utf8_lossy(&result.stderr));

        let content = fs::read_to_string(&dep_info).context("Failed to read dep-info")?;
        for file in [dep_info, temp.join("args")] {
            fs::remove_file(&file).with_context(|| format!("Failed to remove {file:?}"))?;
        }
        let observed = parse_dep_info(&content, package.root_dir(), &env, script, package.is_local(), start)?;
        Ok(Some((temp, observed)))
    }

    /// Creates the rustc command for a crate, without what it emits.  Also returns its variables.
    ///
    /// Uses `temp` for everything rustc writes, it would use the folder of the package otherwise.
    #[allow(clippy::too_many_arguments)]
    fn rustc_command(
        &self,
        package: &Package,
        source: &CrateSource<'_>,
        dependencies: &[(String, &BuiltPackage)],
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
        let mut command = self.settings.command(&self.target, package, source, metadata);
        command
            .envs(&env)
            .arg("--out-dir")
            .arg(temp)
            .arg(write_dependency_args(temp, dependencies, link_search)?);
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
        progress: &str
    ) -> anyhow::Result<ScriptRun> {
        let dependencies = self.dependencies(package, DependencyKind::Build)?;
        let mut link_search = Vec::new();
        for (_, dependency) in &dependencies { link_search.extend(dependency.link_search.clone()); }
        let target = Target::new(TargetKind::Script, "build_script_build", PackageType::Bin, path.to_path_buf());
        let source = CrateSource { target: &target, is_test: false, is_root: false };
        let CompiledCrate { file: binary, record, mut is_private, .. } = self
            .compile(package, source, &dependencies, None, &link_search, progress)
            .await?;

        // the metadata of dependencies is an input too, but only that of normal ones
        let mut env = BTreeMap::new();
        for (_, dependency) in self.dependencies(package, DependencyKind::Normal)? {
            env.extend(dependency.script_env.clone());
            is_private |= dependency.is_private;
        }
        let key = hash_json(&(&record.id, &env))?;
        let plan = ScriptPlan { binary, key, slot: record.slot, env, is_root: package.library().is_none() };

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
        env.extend(self.script_env(package, &out_dir));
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
        let start = SystemTime::now();
        let mut command = Command::new(&plan.binary);
        for name in secrets { command.env_remove(name); }
        command.current_dir(package.root_dir()).envs(&env);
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
        for error in &output.errors { eprintln!("error: {error}"); }
        if is_failed {
            eprint!("{}", String::from_utf8_lossy(&result.stderr));
            if cfg!(windows) && out_dir.as_os_str().len() > LONG_OUT_DIR {
                eprintln!("note: The path {out_dir:?} may be too long, set INGOT_HOME to a short one like C:\\ingot");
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

    /// Finds the compiled dependencies of a package with the name each one has in code.
    fn dependencies(
        &self,
        package: &Package,
        kind: DependencyKind
    ) -> anyhow::Result<Vec<(String, &BuiltPackage)>> {
        package.dependencies()
            .iter()
            .filter(|dependency| dependency.kind() == kind)
            .map(|dependency| {
                let built = self.built
                    .get(dependency.package())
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
    ) -> anyhow::Result<Vec<(String, &BuiltPackage)>> {
        let mut dependencies = self.dependencies(package, DependencyKind::Normal)?;
        let kind = source.target.kind;
        if source.is_test || is_integration(kind) || kind == TargetKind::Example {
            self.add_dev_dependencies(package, &mut dependencies)?;
        }

        // only the library cannot use itself
        if let Some(library) = package.library() && kind != TargetKind::Lib {
            let built = self.built
                .get(package.id())
                .with_context(|| format!("The library of {:?} is not compiled", package.name()))?;
            dependencies.push((library.crate_name(), built));
        }
        Ok(dependencies)
    }

    /// Adds the dev-dependencies of a package, leaving out those that it uses anyway.
    fn add_dev_dependencies<'a>(
        &'a self,
        package: &Package,
        dependencies: &mut Vec<(String, &'a BuiltPackage)>
    ) -> anyhow::Result<()> {
        for (name, built) in self.dependencies(package, DependencyKind::Dev)? {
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
    fn script_env(&self, package: &Package, out_dir: &Path) -> BTreeMap<String, String> {
        let opt_level = match self.settings.opt_level() {
            OptLevel::L0 => "0",
            OptLevel::L1 => "1",
            OptLevel::L2 => "2",
            OptLevel::L3 => "3",
            OptLevel::S => "s",
            OptLevel::Z => "z"
        };
        let profile = if self.settings.opt_level() == OptLevel::L0 { "debug" } else { "release" };
        let jobs = std::thread::available_parallelism().map_or(1, usize::from);

        let mut env = self.target.script_env();
        env.extend([
            ("OUT_DIR".to_string(), out_dir.display().to_string()),
            ("OPT_LEVEL".to_string(), opt_level.to_string()),
            ("DEBUG".to_string(), (self.settings.debug_info() != DebugInfo::None).to_string()),
            ("PROFILE".to_string(), profile.to_string()),
            ("NUM_JOBS".to_string(), jobs.to_string()),
            ("CARGO_ENCODED_RUSTFLAGS".to_string(), String::new()),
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
    dependencies: &[(String, &BuiltPackage)],
    link_search: &[String]
) -> anyhow::Result<String> {
    let mut args = Vec::new();
    for folder in collect_crate_folders(dependencies) {
        args.extend(["-L".to_string(), format!("dependency={}", folder.display())]);
    }
    for (name, dependency) in dependencies {
        args.extend(["--extern".to_string(), format!("{name}={}", dependency.file.display())]);
    }
    for path in link_search { args.extend(["-L".to_string(), path.clone()]); }

    anyhow::ensure!(!args.iter().any(|arg| arg.contains('\n')), "Paths of dependencies cannot have line breaks");
    let file = temp.join("args");
    fs::write(&file, args.join("\n")).with_context(|| format!("Failed to write {file:?}"))?;
    Ok(format!("@{}", file.display()))
}

/// Collects the folders rustc needs to find the dependencies of a package, including indirect ones.
fn collect_crate_folders(dependencies: &[(String, &BuiltPackage)]) -> BTreeSet<PathBuf> {
    dependencies
        .iter()
        .flat_map(|(_, dependency)| dependency.crate_folders.iter().cloned())
        .collect()
}

/// Collects the search paths of a package and everything below it.
fn collect_link_search(
    script: Option<&ScriptRun>,
    dependencies: &[(String, &BuiltPackage)]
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
    for warning in &output.warnings { eprintln!("warning: {warning}"); }
}

/// Converts a name to the form used in environment variables.
fn env_name(name: &str) -> String { name.to_uppercase().replace('-', "_") }

/// Passes what a build script asked for to rustc.
fn add_script_args(command: &mut Command, script: &ScriptRun, package: &Package, source: &CrateSource<'_>) {
    let CrateSource { target, is_test, .. } = source;
    for cfg in &script.output.cfgs { command.args(["--cfg", cfg]); }
    for cfg in &script.output.check_cfgs { command.args(["--check-cfg", cfg]); }

    // like in cargo, other crates get the native libraries from the library of the package
    if target.kind == TargetKind::Lib || package.library().is_none() {
        for library in &script.output.link_libs { command.args(["-l", library]); }
    }

    // rlibs are not linked, so linker arguments only matter for the others
    let is_cdylib = target.crate_type == PackageType::Cdylib && !is_test;
    if !is_test && !is_cdylib && target.crate_type != PackageType::Bin { return }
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

/// Moves a finished program and its debug info out of a temporary folder, then deletes the folder.
fn move_program(temp: &Path, temp_file: &Path, file: &Path) -> anyhow::Result<()> {
    // macOS saves the debug info of linked files in a folder next to them
    let debug_info = PathBuf::from(format!("{}.dSYM", temp_file.display()));
    if debug_info.exists() {
        let target = PathBuf::from(format!("{}.dSYM", file.display()));
        if target.exists() { fs::remove_dir_all(&target)?; }
        rename(&debug_info, &target)?;
    }

    rename(temp_file, file)?;
    fs::remove_dir_all(temp).with_context(|| format!("Failed to remove {temp:?}"))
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
        Ok(CrateSource { target, is_test: false, is_root: target.kind == TargetKind::Bin })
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
            "-Cpanic=unwind", "-Cstrip=none", "-Clto=off", "-Ccodegen-units=1", "-Cdebug-assertions=true",
            "-Coverflow-checks=true", "-Cmetadata=hash", "/p/lib/lib.rs", "--out-dir", "TEMP", "@TEMP/args",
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
        let mut builder = Builder::new(settings, BuildTarget::host().await?, layout);
        let native = package(&root, "native", PackageType::Lib, Some("native"), Vec::new());
        let built = builder.build_crate(&native, main_crate(&native)?, "").await?;
        builder.built.insert(native.id().clone(), built);
        let dependency = Dependency::new(
            "native".to_string(),
            "native".to_string(),
            id(&root, "native"),
            Vec::new(),
            DependencyKind::Normal
        );
        let app = package(&root, "app", PackageType::Bin, None, vec![dependency]);
        let first = builder.build_crate(&app, main_crate(&app)?, "").await?;
        assert_eq!(run(&first.file)?, "1 meta env");

        // building again reuses the file, changing the source does not
        let modified = fs::metadata(&first.file)?.modified()?;
        let again = builder.build_crate(&app, main_crate(&app)?, "").await?;
        assert_eq!(again.id, first.id);
        assert_eq!(fs::metadata(&again.file)?.modified()?, modified);
        fs::write(root.join("app/main.rs"), r#"fn main() { println!("changed"); }"#)?;
        let changed = builder.build_crate(&app, main_crate(&app)?, "").await?;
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
            let built = builder.build_crate(package, main_crate(package)?, "").await?;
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
        let mut builder = Builder::new(CompilerSettings::dev(), BuildTarget::host().await?, layout);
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
            let built = builder.build_crate(package, main_crate(package)?, "").await?;
            assert!(built.file.with_file_name("record.json").exists());
            builder.built.insert(package.id().clone(), built);
        }
        assert_eq!(fs::read_dir(&artifacts)?.count(), 2);

        // the first version is still there after building the second
        let modified = |package: &Package| fs::metadata(&builder.built[package.id()].file)?.modified();
        let before = modified(&versions[0])?;
        let again = builder.build_crate(&versions[0], main_crate(&versions[0])?, "").await?;
        assert_eq!(again.file, builder.built[versions[0].id()].file);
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
        let app = builder.build_crate(&app, main_crate(&app)?, "").await?;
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
