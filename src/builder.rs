use std::{collections::{BTreeMap, BTreeSet, HashMap, HashSet}, env, env::consts, ffi::OsString, fs, path::{Path, PathBuf}};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use tokio::process::Command;

use crate::{
    ArtifactRecord, BuildTarget, BuildUnit, CompilerSettings, CrateSource, DependencyKind, Layout,
    ObservedInputs, OptLevel, DebugInfo, Package, PackageId, PackageType, Project,
    ScriptOutput, hash_json, read_record, write_record
};

/// Compiles the packages of a project, reusing everything that is already up to date.
///
/// Fields:
/// * settings: How every package is compiled.
/// * target: The rustc that is used and what it builds for.
/// * layout: Folders to write to.
/// * built: Packages that are done.
pub struct Builder {
    settings: CompilerSettings,
    target: BuildTarget,
    layout: Layout,
    built: HashMap<PackageId, BuiltPackage>
}

/// A package that is compiled, with everything its dependents need.
///
/// Fields:
/// * file: The compiled file.
/// * id: Id of the compiled file, part of the key of every dependent.
/// * crate_folders: Folders rustc needs to find this crate and all of its dependencies.
/// * link_search: Search paths of this package and all of its dependencies.
/// * script_env: `DEP_*` variables for the build scripts of direct dependents.
/// * program_env: Variables of its own build script, `ingot run` sets them for the program too.
/// * is_new: Whether it was compiled now, so its warnings were shown.
#[derive(Debug, Clone)]
pub struct BuiltPackage {
    pub file: PathBuf,
    pub id: String,
    pub crate_folders: BTreeSet<PathBuf>,
    pub link_search: Vec<String>,
    pub script_env: BTreeMap<String, String>,
    pub program_env: BTreeMap<String, String>,
    pub is_new: bool
}

/// A build script that ran.
///
/// Fields:
/// * output: What the script printed.
/// * digest: Hash of what the script produced.
/// * out_dir: Folder the script wrote its files to.
struct ScriptRun {
    output: ScriptOutput,
    digest: String,
    out_dir: PathBuf
}

/// Saved after a build script ran, it only runs again if this is no longer correct.
///
/// Fields:
/// * observed: Inputs the script asked to be tracked.
/// * digest: Hash of what the script produced.
/// * output: What the script printed.
#[derive(Debug, Serialize, Deserialize)]
struct ScriptRecord {
    observed: ObservedInputs,
    digest: String,
    output: ScriptOutput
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
        Self { settings, target, layout, built: HashMap::new() }
    }

    /// Builds every dependency of a project, then its roots.
    ///
    /// Returns the roots in the order of the project.
    ///
    /// # Parameters
    /// * project: Project to build, must be resolved.
    ///
    /// # Errors
    /// * A build script fails.
    /// * A package cannot be compiled.
    /// * The build folders cannot be read or written.
    pub async fn build(&mut self, project: &Project) -> anyhow::Result<Vec<BuiltPackage>> {
        let (mut current, total) = self.build_dependencies(project).await?;
        let mut roots = Vec::new();
        for root in project.roots() {
            // a library may already be done because another package needs it
            if let Some(built) = self.find_library(root) {
                roots.push(built.clone());
                continue
            }

            // libraries can be used by other members later, only programs stay on this machine
            current += 1;
            let is_program = root.package_type() == PackageType::Bin;
            roots.push(self.build_package(root, is_program, &format!("[{current}/{total}]")).await?);
        }
        Ok(roots)
    }

    /// Builds every dependency of a project, then checks its roots for errors.
    ///
    /// The dependencies are the same files `build` uses.  Nothing is saved for the roots, so their
    /// warnings are shown every time and the files of an earlier build stay valid.
    ///
    /// # Parameters
    /// * project: Project to check, must be resolved.
    ///
    /// # Errors
    /// * A build script fails.
    /// * A dependency cannot be compiled, or a root has errors.
    /// * The build folders cannot be read or written.
    pub async fn check(&mut self, project: &Project) -> anyhow::Result<()> {
        let (mut current, total) = self.build_dependencies(project).await?;
        for root in project.roots() {
            // a library that was just compiled already showed its warnings, an older one did not
            let library = self.find_library(root);
            if library.is_some_and(|built| built.is_new) { continue }
            if library.is_none() { current += 1; }
            self.check_package(root, &format!("[{current}/{total}]")).await?;
        }
        Ok(())
    }

    /// Finds the compiled library of a root, if another package needed it.
    fn find_library(&self, root: &Package) -> Option<&BuiltPackage> {
        if root.package_type() == PackageType::Bin { return None }
        self.built.get(root.id())
    }

    /// Prepares the program of a built package to be started like `cargo run` does.
    ///
    /// It gets the same variables, and can find dynamic libraries that build scripts created.
    ///
    /// # Parameters
    /// * package: Package of the program.
    /// * built: The compiled package.
    ///
    /// # Errors
    /// * The library search path cannot be created.
    pub fn program(
        &self,
        package: &Package,
        built: &BuiltPackage
    ) -> anyhow::Result<std::process::Command> {
        let mut program = std::process::Command::new(&built.file);
        program
            .envs(self.package_env(package))
            .envs(&built.program_env);

        let folders = library_folders(&built.link_search, self.layout.outputs());
        if !folders.is_empty() {
            let (name, current) = library_path();
            let current = env::split_paths(&current).filter(|path| !path.as_os_str().is_empty());
            let paths = folders.into_iter().chain(current);
            program.env(name, env::join_paths(paths).context("Failed to create the library path")?);
        }
        Ok(program)
    }

    /// Builds every dependency of a project, returns how many there are and that number including the
    /// remaining roots.
    async fn build_dependencies(&mut self, project: &Project) -> anyhow::Result<(usize, usize)> {
        // make sure every output directory exists, rustc does not create them
        for folder in [self.layout.intermediates(), self.layout.artifacts(), self.layout.outputs()] {
            fs::create_dir_all(folder).with_context(|| format!("Failed to create {folder:?}"))?;
        }

        // build each package after its own dependencies
        let order = project.build_order()?;
        let count = order.len();
        let libraries = order
            .iter()
            .map(|package| package.id())
            .collect::<HashSet<_>>();
        let remaining = project.roots()
            .iter()
            .filter(|root| root.package_type() == PackageType::Bin || !libraries.contains(root.id()))
            .count();
        let total = count + remaining;
        for (i, package) in order.into_iter().enumerate() {
            let built = self.build_package(package, false, &format!("[{}/{total}]", i + 1)).await?;
            self.built.insert(package.id().clone(), built);
        }

        Ok((count, total))
    }

    /// Runs the build script of a package and compiles it, unless both are up to date.
    async fn build_package(
        &self,
        package: &Package,
        is_root: bool,
        progress: &str
    ) -> anyhow::Result<BuiltPackage> {
        let script = match package.build_script() {
            Some(path) => Some(self.run_script(package, path, is_root, progress).await?),
            None => None
        };
        let dependencies = self.dependencies(package, DependencyKind::Normal)?;

        let link_search = collect_link_search(script.as_ref(), &dependencies);

        // compile the package
        let source = main_crate(package, is_root);
        let (file, record, is_new) = self
            .compile(package, source, &dependencies, script.as_ref(), &link_search, progress)
            .await?;

        // rename the metadata of the script to what dependents see
        let mut script_env = BTreeMap::new();
        if let (Some(links), Some(run)) = (package.links(), &script) {
            for (key, value) in &run.output.metadata {
                script_env.insert(format!("DEP_{}_{}", env_name(links), env_name(key)), value.clone());
            }
        }

        // proc macros are already linked, so nothing has to find their dependencies
        let mut crate_folders = BTreeSet::new();
        if package.package_type() != PackageType::ProcMacro {
            crate_folders = collect_crate_folders(&dependencies);
        }
        crate_folders.extend(file.parent().map(Path::to_path_buf));

        let program_env = script.as_ref().map(ScriptRun::env).unwrap_or_default();
        Ok(BuiltPackage { file, id: record.id, crate_folders, link_search, script_env, program_env, is_new })
    }

    /// Runs the build script of a root and checks it for errors, without saving a file.
    async fn check_package(&self, package: &Package, progress: &str) -> anyhow::Result<()> {
        let script = match package.build_script() {
            Some(path) => Some(self.run_script(package, path, true, progress).await?),
            None => None
        };
        let dependencies = self.dependencies(package, DependencyKind::Normal)?;
        let link_search = collect_link_search(script.as_ref(), &dependencies);

        // rustc has to write the metadata somewhere, but nothing uses it
        eprintln!("Checking {progress} {}", package.name());
        let temp = self.layout.intermediates().join(format!("tmp-check-{}", package.crate_name()));
        fs::create_dir_all(&temp).with_context(|| format!("Failed to create {temp:?}"))?;
        let source = main_crate(package, true);
        let (mut command, _) = self
            .rustc_command(package, &source, &dependencies, script.as_ref(), &link_search, "check");
        let status = command
            .arg(format!("--emit=metadata={}", temp.join("check.rmeta").display()))
            .status()
            .await
            .context("Failed to start rustc, is it installed and on your PATH?")?;
        fs::remove_dir_all(&temp).with_context(|| format!("Failed to remove {temp:?}"))?;

        anyhow::ensure!(status.success(), "Failed to check {:?}, rustc {status}", package.name());
        Ok(())
    }

    /// Compiles a crate of a package, or finds the file of an earlier build.  Also returns whether it was
    /// compiled.
    async fn compile(
        &self,
        package: &Package,
        source: CrateSource<'_>,
        dependencies: &[(String, &BuiltPackage)],
        script: Option<&ScriptRun>,
        link_search: &[String],
        progress: &str
    ) -> anyhow::Result<(PathBuf, ArtifactRecord, bool)> {
        // hash everything that is known before compiling
        let mut dependency_ids = dependencies
            .iter()
            .map(|(name, dependency)| (name.clone(), dependency.id.clone()))
            .collect::<Vec<_>>();
        dependency_ids.sort();
        let key = BuildUnit {
            rustc: self.target.version(),
            deployment_target: env::var("MACOSX_DEPLOYMENT_TARGET").ok(),
            name: package.name(),
            version: package.id().version().to_string(),
            source: package.content_hash(),
            crate_name: source.crate_name,
            crate_type: source.crate_type,
            edition: package.edition(),
            features: package.features(),
            settings: &self.settings,
            dependencies: dependency_ids,
            build_script: script.map(|script| script.digest.as_str())
        }.key()?;

        // look in the folder of this unit, only the final program has a fixed location
        let hash = &key[..16];
        let is_script = source.path != package.local_path();
        let is_program = source.crate_type == PackageType::Bin && !is_script;
        let folder = self.layout.unit_folder(package.name(), &key);
        let file_name = match source.crate_type {
            PackageType::Bin if is_script => format!("build-script{}", consts::EXE_SUFFIX),
            PackageType::Bin => format!("{}{}", package.name(), consts::EXE_SUFFIX),
            PackageType::Lib | PackageType::Rlib => format!("lib{}.rlib", source.crate_name),
            PackageType::ProcMacro | PackageType::Cdylib =>
                format!("{}{}{}", consts::DLL_PREFIX, source.crate_name, consts::DLL_SUFFIX)
        };
        let (file, record_file) = if is_program {
            let record_name = format!("{}-root.json", package.name());
            (self.layout.outputs().join(&file_name), self.layout.intermediates().join(record_name))
        } else {
            (folder.join(&file_name), folder.join("record.json"))
        };

        // reuse the file of an earlier build if its other inputs did not change either
        let record = read_record::<ArtifactRecord>(&record_file)
            .filter(|record| record.key == key && file.exists());
        if let Some(record) = record && record.observed.is_current(package.root_dir())? {
            return Ok((file, record, false))
        }

        // compile next to the other intermediates, so an unfinished file is never reused
        eprintln!("Compiling {progress} {}{}", package.name(), if is_script { " (build script)" } else { "" });
        let temp = self.layout.intermediates().join(format!("tmp-{}-{hash}", source.crate_name));
        if temp.exists() {
            fs::remove_dir_all(&temp).with_context(|| format!("Failed to clear {temp:?}"))?;
        }
        fs::create_dir_all(&temp).with_context(|| format!("Failed to create {temp:?}"))?;
        let temp_file = temp.join(&file_name);
        let dep_info = temp.join("dep-info.d");

        let (mut command, env) = self
            .rustc_command(package, &source, dependencies, script, link_search, hash);
        command.arg(format!("--emit=dep-info={},link={}", dep_info.display(), temp_file.display()));
        if source.crate_type == PackageType::ProcMacro && !source.is_root {
            // the linker saves the paths of its inputs and output, dependents need neither
            command.arg("-Cdebuginfo=none");
            if cfg!(target_os = "macos") {
                // rustc can load several versions of a macro, so the name has to be unique
                command.arg(format!("-Clink-arg=-Wl,-S,-install_name,@rpath/{hash}-{file_name}"));
            }
        }

        let status = command
            .status()
            .await
            .context("Failed to start rustc, is it installed and on your PATH?")?;
        anyhow::ensure!(status.success(), "Failed to compile {:?}, rustc {status}", package.name());

        // find the inputs that only rustc knows about
        let dep_info_content = fs::read_to_string(&dep_info).context("Failed to read dep-info")?;
        fs::remove_file(&dep_info).context("Failed to remove dep-info")?;
        let observed = parse_dep_info(&dep_info_content, package.root_dir(), &env, script, package.is_local())?;

        // check for paths of this machine, then move the finished file into place
        let bytes = fs::read(&temp_file).with_context(|| format!("Failed to read {temp_file:?}"))?;
        let mut private_paths = vec![package.root_dir().display().to_string()];
        private_paths.push(self.layout.intermediates().display().to_string());
        let is_portable = private_paths
            .iter()
            .all(|path| !contains_bytes(&bytes, path.as_bytes()));
        let record = ArtifactRecord::new(&key, observed, is_portable)?;
        if is_program {
            let _ = fs::remove_file(&record_file);
            move_program(&temp, &temp_file, &file)?;
            write_record(&record_file, &record)?;
        } else {
            write_record(&temp.join("record.json"), &record)?;
            move_unit(&temp, &folder)?;
        }

        Ok((file, record, true))
    }

    /// Creates the rustc command for a crate, without what it emits.  Also returns its variables.
    fn rustc_command(
        &self,
        package: &Package,
        source: &CrateSource<'_>,
        dependencies: &[(String, &BuiltPackage)],
        script: Option<&ScriptRun>,
        link_search: &[String],
        metadata: &str
    ) -> (Command, BTreeMap<String, String>) {
        // set the variables cargo sets, those of the build script come last
        let is_script = source.path != package.local_path();
        let mut env = self.package_env(package);
        env.insert("CARGO_CRATE_NAME".to_string(), source.crate_name.to_string());
        if source.crate_type == PackageType::Bin && !is_script {
            env.insert("CARGO_BIN_NAME".to_string(), package.name().clone());
        }
        if source.is_root { env.insert("CARGO_PRIMARY_PACKAGE".to_string(), "1".to_string()); }
        if let Some(script) = script { env.extend(script.env()); }

        // add the dependencies and what the build script asked for
        let mut command = self.settings.command(&self.target, package, source, metadata);
        command.envs(&env);
        for folder in collect_crate_folders(dependencies) {
            command.arg("-L").arg(format!("dependency={}", folder.display()));
        }
        for (name, dependency) in dependencies {
            command.arg("--extern").arg(format!("{name}={}", dependency.file.display()));
        }
        for path in link_search { command.arg("-L").arg(path); }
        if let Some(script) = script { add_script_args(&mut command, script, source.crate_type); }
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

        (command, env)
    }

    /// Compiles and runs the build script of a package, unless its last output is up to date.
    async fn run_script(
        &self,
        package: &Package,
        path: &Path,
        is_root: bool,
        progress: &str
    ) -> anyhow::Result<ScriptRun> {
        let dependencies = self.dependencies(package, DependencyKind::Build)?;
        let mut link_search = Vec::new();
        for (_, dependency) in &dependencies { link_search.extend(dependency.link_search.clone()); }
        let source = CrateSource {
            crate_name: "build_script_build",
            crate_type: PackageType::Bin,
            path,
            is_root: false
        };
        let (binary, record, _) = self
            .compile(package, source, &dependencies, None, &link_search, progress)
            .await?;

        // the metadata of dependencies is an input too, but only that of normal ones
        let mut env = BTreeMap::new();
        for (_, dependency) in self.dependencies(package, DependencyKind::Normal)? {
            env.extend(dependency.script_env.clone());
        }
        let key = hash_json(&(&record.id, &env))?;
        let folder = self.layout.intermediates().join(package.name()).join(&key);
        let out_dir = folder.join("out");
        let record_file = folder.join("record.json");

        // reuse the last output if nothing the script asked to track changed
        let record = read_record::<ScriptRecord>(&record_file).filter(|_| out_dir.exists());
        if let Some(record) = record && record.observed.is_current(package.root_dir())? {
            if package.is_local() { show_warnings(&record.output); }
            return Ok(ScriptRun { output: record.output, digest: record.digest, out_dir })
        }

        // start with an empty folder
        if folder.exists() {
            fs::remove_dir_all(&folder).with_context(|| format!("Failed to clear {folder:?}"))?;
        }
        fs::create_dir_all(&out_dir).with_context(|| format!("Failed to create {out_dir:?}"))?;

        // run the script, its errors go to the terminal
        env.extend(self.package_env(package));
        env.extend(self.script_env(package, &out_dir));
        if cfg!(unix) && !is_root {
            // hide the location of this machine from C and C++ compilers too
            let name = format!("/ingot/{}-{}", package.name(), package.id().version());
            for variable in ["CFLAGS", "CXXFLAGS"] {
                let flags = env::var(variable).unwrap_or_default();
                let root = package.root_dir().display();
                let out_dir = out_dir.display();
                let flags = format!(
                    "{flags} -ffile-prefix-map={root}={name} -ffile-prefix-map={out_dir}={name}/out"
                );
                env.insert(variable.to_string(), flags.trim().to_string());
            }
        }
        let result = Command::new(&binary)
            .current_dir(package.root_dir())
            .envs(&env)
            .output()
            .await
            .with_context(|| format!("Failed to start the build script of {:?}", package.name()))?;
        let stdout = String::from_utf8_lossy(&result.stdout);
        let output = ScriptOutput::parse(&stdout, &out_dir)
            .with_context(|| format!("Failed to read the build script of {:?}", package.name()))?;

        // show messages, warnings of published packages are hidden like their lints are
        if package.is_local() { show_warnings(&output); }
        for error in &output.errors { eprintln!("error: {error}"); }
        if !result.status.success() || !output.errors.is_empty() {
            eprint!("{}", String::from_utf8_lossy(&result.stderr));
            anyhow::bail!("Build script of {:?} failed with {}", package.name(), result.status);
        }

        // save what the script did
        let observed = output.observed_inputs(package.root_dir(), package.is_local())?;
        let digest = output.digest(&out_dir)?;
        let record = ScriptRecord { observed, digest, output };
        write_record(&record_file, &record)?;
        Ok(ScriptRun { output: record.output, digest: record.digest, out_dir })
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

/// Gets the crate of a package that is not its build script.
fn main_crate(package: &Package, is_root: bool) -> CrateSource<'_> {
    CrateSource {
        crate_name: package.crate_name(),
        crate_type: package.package_type(),
        path: package.local_path(),
        is_root
    }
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
/// the build folder, others have to be installed correctly.
fn library_folders(link_search: &[String], build_folder: &Path) -> Vec<PathBuf> {
    link_search
        .iter()
        .map(|path| match path.split_once('=') {
            Some(("native" | "crate" | "dependency" | "framework" | "all", path)) => path,
            _ => path
        })
        .map(PathBuf::from)
        .filter(|path| path.starts_with(build_folder))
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
fn add_script_args(command: &mut Command, script: &ScriptRun, crate_type: PackageType) {
    let kind = match crate_type {
        PackageType::Bin => "bin",
        PackageType::Cdylib => "cdylib",
        _ => ""
    };
    for cfg in &script.output.cfgs { command.args(["--cfg", cfg]); }
    for cfg in &script.output.check_cfgs { command.args(["--check-cfg", cfg]); }
    for library in &script.output.link_libs { command.args(["-l", library]); }

    // rlibs are not linked, so linker arguments only matter for the others
    for (target, arg) in &script.output.link_args {
        if !kind.is_empty() && (target.is_empty() || target == kind) {
            command.arg(format!("-Clink-arg={arg}"));
        }
    }
}

/// Finds the files and variables rustc read, without the ones that are already part of the key.
fn parse_dep_info(
    dep_info: &str,
    root: &Path,
    known_env: &BTreeMap<String, String>,
    script: Option<&ScriptRun>,
    is_local: bool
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
        observed.add_file(root, &file)?;
    }

    Ok(observed)
}

/// Moves the finished folder of a unit into place, so a unit is never found half finished.
fn move_unit(temp: &Path, folder: &Path) -> anyhow::Result<()> {
    if folder.exists() {
        fs::remove_dir_all(folder).with_context(|| format!("Failed to clear {folder:?}"))?;
    }
    let parent = folder.parent().context("Unit folder has no parent")?;
    fs::create_dir_all(parent).with_context(|| format!("Failed to create {parent:?}"))?;
    fs::rename(temp, folder).with_context(|| format!("Failed to save {folder:?}"))
}

/// Moves a finished program and its debug info out of a temporary folder, then deletes the folder.
fn move_program(temp: &Path, temp_file: &Path, file: &Path) -> anyhow::Result<()> {
    // macOS saves the debug info of linked files in a folder next to them
    let debug_info = PathBuf::from(format!("{}.dSYM", temp_file.display()));
    if debug_info.exists() {
        let target = PathBuf::from(format!("{}.dSYM", file.display()));
        if target.exists() { fs::remove_dir_all(&target)?; }
        fs::rename(&debug_info, &target)?;
    }

    fs::rename(temp_file, file).with_context(|| format!("Failed to save {file:?}"))?;
    fs::remove_dir_all(temp).with_context(|| format!("Failed to remove {temp:?}"))
}

/// Checks if a file contains some bytes.
fn contains_bytes(bytes: &[u8], needle: &[u8]) -> bool {
    bytes
        .windows(needle.len())
        .any(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use semver::Version;

    use super::*;
    use crate::{Dependency, PackageSource};

    /// Creates a local package from a folder, with a build script if the folder has one.
    fn package(
        root: &Path,
        name: &str,
        package_type: PackageType,
        links: Option<&str>,
        dependencies: Vec<Dependency>
    ) -> Package {
        let file = if package_type == PackageType::Bin { "main.rs" } else { "lib.rs" };
        Package::new(
            id(root, name),
            name.to_string(),
            name.to_string(),
            crate::Edition::E2021,
            package_type,
            root.join(name),
            root.join(name).join(file),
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

    /// Runs a program and returns what it printed.
    fn run(file: &Path) -> anyhow::Result<String> {
        let output = std::process::Command::new(file).output()?;
        Ok(String::from_utf8(output.stdout)?.trim().to_string())
    }

    #[tokio::test]
    async fn build_scripts_reach_the_package_and_its_dependents() -> anyhow::Result<()> {
        let root = env::temp_dir().join(format!("ingot-builder-{}", std::process::id()));
        if root.exists() { fs::remove_dir_all(&root)?; }
        for folder in ["native", "app", "target/debug/build"] {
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
        let layout = Layout::new(&root.join("target"), "debug");
        let settings = CompilerSettings::dev();
        let mut builder = Builder::new(settings, BuildTarget::host().await?, layout);
        let native = package(&root, "native", PackageType::Lib, Some("native"), Vec::new());
        let built = builder.build_package(&native, false, "").await?;
        builder.built.insert(native.id().clone(), built);
        let dependency = Dependency::new(
            "native".to_string(),
            "native".to_string(),
            id(&root, "native"),
            Vec::new(),
            DependencyKind::Normal
        );
        let app = package(&root, "app", PackageType::Bin, None, vec![dependency]);
        let first = builder.build_package(&app, true, "").await?;
        assert_eq!(run(&first.file)?, "1 meta env");

        // building again reuses the file, changing the source does not
        let modified = fs::metadata(&first.file)?.modified()?;
        let again = builder.build_package(&app, true, "").await?;
        assert_eq!(again.id, first.id);
        assert_eq!(fs::metadata(&again.file)?.modified()?, modified);
        fs::write(root.join("app/main.rs"), r#"fn main() { println!("changed"); }"#)?;
        let changed = builder.build_package(&app, true, "").await?;
        assert_ne!(changed.id, first.id);
        assert_eq!(run(&changed.file)?, "changed");

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[tokio::test]
    async fn switching_settings_does_not_reuse_the_wrong_root() -> anyhow::Result<()> {
        let root = env::temp_dir().join(format!("ingot-switch-{}", std::process::id()));
        if root.exists() { fs::remove_dir_all(&root)?; }
        for folder in ["app", "target/debug/build"] {
            fs::create_dir_all(root.join(folder))?;
        }
        fs::write(root.join("app/main.rs"), r#"fn main() { println!("{}", cfg!(feature = "x")); }"#)?;

        // both variants are saved to the same file
        let layout = Layout::new(&root.join("target"), "debug");
        let builder = Builder::new(CompilerSettings::dev(), BuildTarget::host().await?, layout);
        let plain = package(&root, "app", PackageType::Bin, None, Vec::new());
        let with_feature = Package::new(
            plain.id().clone(),
            plain.name().clone(),
            plain.crate_name().clone(),
            plain.edition(),
            plain.package_type(),
            plain.root_dir().clone(),
            plain.local_path().clone(),
            None,
            None,
            String::new(),
            Vec::new(),
            vec!["x".to_string()],
            BTreeMap::new()
        );
        for (package, expected) in [(&plain, "false"), (&with_feature, "true"), (&plain, "false")] {
            let built = builder.build_package(package, true, "").await?;
            assert_eq!(run(&built.file)?, expected);
        }

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn programs_only_search_libraries_of_the_build() {
        let paths = [
            "native=/p/target/debug/build/a/out",
            "/p/target/debug/build/b/out",
            "framework=/p/target/debug/build/c=d",
            "native=/usr/local/lib"
        ];
        let folders = library_folders(&paths.map(str::to_string), Path::new("/p/target/debug"));
        let expected = ["a/out", "b/out", "c=d"]
            .map(|path| Path::new("/p/target/debug/build").join(path));
        assert_eq!(folders, expected);
    }

    #[tokio::test]
    async fn versions_are_kept_apart_and_found_by_their_hash() -> anyhow::Result<()> {
        let root = env::temp_dir().join(format!("ingot-versions-{}", std::process::id()));
        if root.exists() { fs::remove_dir_all(&root)?; }
        for folder in ["dup", "app", "target/debug/build"] { fs::create_dir_all(root.join(folder))?; }
        fs::write(root.join("dup/lib.rs"), r#"pub const V: &str = env!("CARGO_PKG_VERSION");"#)?;
        fs::write(root.join("app/main.rs"), r#"fn main() { println!("{} {}", one::V, two::V); }"#)?;

        // two versions of one package only differ in their version
        let layout = Layout::new(&root.join("target"), "debug");
        let artifacts = layout.artifacts().join("dup");
        let mut builder = Builder::new(CompilerSettings::dev(), BuildTarget::host().await?, layout);
        let versions = [Version::new(1, 0, 0), Version::new(2, 0, 0)].map(|version| {
            let source = PackageSource::Local { path: root.join("dup") };
            Package::new(
                PackageId::new("dup".to_string(), version.clone(), source),
                "dup".to_string(),
                "dup".to_string(),
                crate::Edition::E2021,
                PackageType::Lib,
                root.join("dup"),
                root.join("dup/lib.rs"),
                None,
                None,
                String::new(),
                Vec::new(),
                Vec::new(),
                BTreeMap::from([("CARGO_PKG_VERSION".to_string(), version.to_string())])
            )
        });
        for package in &versions {
            let built = builder.build_package(package, false, "").await?;
            assert!(built.file.with_file_name("record.json").exists());
            builder.built.insert(package.id().clone(), built);
        }
        assert_eq!(fs::read_dir(&artifacts)?.count(), 2);

        // the first version is still there after building the second
        let modified = |package: &Package| fs::metadata(&builder.built[package.id()].file)?.modified();
        let before = modified(&versions[0])?;
        let again = builder.build_package(&versions[0], false, "").await?;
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
        let app = builder.build_package(&app, true, "").await?;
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

        let published = parse_dep_info(dep_info, root, &known, None, false)?;
        assert_eq!(published.env.keys().collect::<Vec<_>>(), ["INGOT_TEST_UNSET"]);
        assert_eq!(published.files.keys().collect::<Vec<_>>(), ["/elsewhere/data.txt"]);

        // the files of local packages can change
        let local = parse_dep_info(dep_info, root, &known, None, true)?;
        assert!(local.files.contains_key("src/lib.rs"));
        Ok(())
    }
}
