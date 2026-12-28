use std::{collections::{BTreeMap, BTreeSet, HashMap}, fs, path::{Path, PathBuf}};

use anyhow::Context;
use getset::{CopyGetters, Getters};
use serde::Deserialize;

use crate::{Config, Edition, LoadedManifest, PackageArgs, PackageSource, dependency_sections_mut, is_inherited, parse_toml};

/// The packages that are built together, with one `target` folder and one lock file.
///
/// Fields:
/// * folder: Folder of the root manifest, `target` is created in here.
/// * is_shared: Whether there is a `[workspace]`, otherwise this is a single package.
/// * members: Manifest of every member by its folder.
/// * default_members: Folders of the members to use if the user does not choose any.
#[derive(Debug, Getters, CopyGetters)]
pub struct Workspace {
    #[getset(get = "pub")]
    folder: PathBuf,
    #[getset(get_copy = "pub")]
    is_shared: bool,
    #[getset(get = "pub")]
    members: BTreeMap<PathBuf, LoadedManifest>,
    default_members: BTreeSet<PathBuf>
}

/// A manifest with a `[workspace]` section.
///
/// Fields:
/// * folder: Folder of the manifest.
/// * has_package: Whether the manifest is a package too.
/// * config: The `[workspace]` section.
#[derive(Debug, Getters)]
pub struct WorkspaceRoot {
    #[getset(get = "pub")]
    folder: PathBuf,
    has_package: bool,
    config: WorkspaceConfig
}

/// The `[workspace]` section of a manifest.
///
/// Fields:
/// * members: Folders of the members, can be patterns.
/// * exclude: Folders that are not part of the workspace.
/// * default_members: Folders of the members to use if the user does not choose any.
/// * package: Values that members can inherit for their `[package]` section.
/// * dependencies: Dependencies that members can inherit.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "kebab-case", default)]
struct WorkspaceConfig {
    members: Vec<String>,
    exclude: Vec<String>,
    default_members: Option<Vec<String>>,
    package: toml::Table,
    dependencies: toml::Table
}

impl Workspace {
    /// Loads the workspace of a manifest with all of its members.
    ///
    /// The root is searched in the folder of the manifest and above it.  A package without one is
    /// loaded as the only member.
    ///
    /// # Parameters
    /// * manifest: `Cargo.toml` of the root or of a member.
    ///
    /// # Errors
    /// * The file does not exist, or is not a `Cargo.toml`.
    /// * A manifest cannot be loaded, or a member does not exist.
    /// * The package is inside of a workspace, but neither a member nor excluded.
    /// * A member belongs to another workspace, or two members have the same name.
    pub fn load(manifest: &Path) -> anyhow::Result<Self> {
        anyhow::ensure!(
            manifest.file_name().is_some_and(|name| name == "Cargo.toml") && manifest.is_file(),
            "There is no manifest at {manifest:?}, it has to be the path of a Cargo.toml"
        );
        let manifest = std::path::absolute(manifest)?;
        let folder = manifest.parent().context("Manifest has no folder")?;
        let current = fs::canonicalize(folder)?;

        // a single package is its own workspace
        let Some(root) = WorkspaceRoot::find(&current, None)? else {
            let package = Config::load(folder, None)?;
            return Ok(Self {
                folder: folder.to_path_buf(),
                is_shared: false,
                members: BTreeMap::from([(folder.to_path_buf(), package)]),
                default_members: BTreeSet::from([folder.to_path_buf()])
            })
        };

        let members = root.load_members()?;
        anyhow::ensure!(
            current == root.folder || members.contains_key(&current),
            "Package {current:?} is in the folder of the workspace {:?}, but not a member of it.  \
            Add it to workspace.members or workspace.exclude, or add an empty [workspace] to its manifest",
            root.folder
        );
        let default_members = if current == root.folder {
            root.default_members(&members)?
        } else {
            BTreeSet::from([current])
        };
        Ok(Self { folder: root.folder, is_shared: true, members, default_members })
    }

    /// Finds the members the user chose.
    ///
    /// Without a choice this is the package in the current folder.  In the folder of the root these are
    /// the default members, or else the package of the root, or else every member.
    ///
    /// # Parameters
    /// * args: Package arguments of the command line.
    ///
    /// # Errors
    /// * The workspace has no members.
    /// * No member matches one of the packages the user asked for.
    pub fn select(&self, args: &PackageArgs) -> anyhow::Result<Vec<(&PathBuf, &LoadedManifest)>> {
        anyhow::ensure!(!self.members.is_empty(), "Workspace {:?} has no members", self.folder);

        // find the folders of the packages, a version can be added after an @
        let mut folders = self.default_members.clone();
        if !args.package.is_empty() { folders.clear(); }
        for spec in &args.package {
            let (pattern, version) = spec.split_once('@').unwrap_or((spec, ""));
            let matching = self.members
                .iter()
                .filter(|(_, member)| {
                    let package = member.config.package();
                    let found = format!("{}.", package.version());
                    let has_version = version.is_empty() || found.starts_with(&format!("{version}."));
                    has_version && matches_pattern(pattern, package.name())
                })
                .map(|(folder, _)| folder.clone())
                .collect::<Vec<_>>();
            anyhow::ensure!(
                !matching.is_empty(),
                "Package {spec:?} is not a member of the workspace, it only has {:?}",
                self.members.values().map(|member| member.config.package().name()).collect::<BTreeSet<_>>()
            );
            folders.extend(matching);
        }

        Ok(self.members
            .iter()
            .filter(|(folder, _)| args.workspace || folders.contains(*folder))
            .collect())
    }
}

impl WorkspaceRoot {
    /// Finds the workspace a package belongs to, with the same rules as cargo.
    ///
    /// Uses the closest manifest above the package that has a `[workspace]` which does not exclude it, or
    /// that names its workspace with `package.workspace`.  Does not check if the package is a member.
    ///
    /// # Parameters
    /// * folder: Folder of the package, must not contain symbolic links.
    /// * limit: Folder that the workspace has to be in, if there is one.
    ///
    /// # Errors
    /// * A manifest above the package cannot be parsed.
    /// * `package.workspace` leads to something that is not a workspace, or that is outside of `limit`.
    pub fn find(folder: &Path, limit: Option<&Path>) -> anyhow::Result<Option<Self>> {
        for current in folder.ancestors() {
            if limit.is_some_and(|limit| !current.starts_with(limit)) { break }
            if !current.join("Cargo.toml").is_file() { continue }

            // use this manifest if it is a root
            let manifest = read_manifest(current)?;
            if let Some(root) = Self::from_manifest(current, &manifest)? {
                if root.is_excluded(folder) { continue }
                return Ok(Some(root))
            }

            // otherwise it can say where the root is
            let pointer = manifest
                .get("package")
                .and_then(|package| package.get("workspace"))
                .and_then(toml::Value::as_str);
            let Some(pointer) = pointer else { continue };
            let path = current.join(pointer);
            let path = fs::canonicalize(&path)
                .with_context(|| format!("Workspace {path:?} of package {current:?} does not exist"))?;
            anyhow::ensure!(
                limit.is_none_or(|limit| path.starts_with(limit)),
                "Workspace {path:?} of package {current:?} is outside of its repository"
            );
            let root = Self::from_manifest(&path, &read_manifest(&path)?)?;
            return root
                .map(Some)
                .with_context(|| format!("Package {current:?} uses the workspace {path:?}, but that has no [workspace]"))
        }

        Ok(None)
    }

    /// Reads the `[workspace]` section of a manifest, `None` if there is none.
    fn from_manifest(folder: &Path, manifest: &toml::Table) -> anyhow::Result<Option<Self>> {
        let Some(config) = manifest.get("workspace") else { return Ok(None) };
        let config = config
            .clone()
            .try_into()
            .with_context(|| format!("Failed to parse the [workspace] of {folder:?}"))?;
        let has_package = manifest.contains_key("package");
        Ok(Some(Self { folder: folder.to_path_buf(), has_package, config }))
    }

    /// Checks if a folder is excluded.  Like in cargo, only a member without a pattern overrides this.
    fn is_excluded(&self, folder: &Path) -> bool {
        let contains = |paths: &[String]| {
            paths.iter().any(|path| folder.starts_with(self.folder.join(path)))
        };
        contains(&self.config.exclude) && !contains(&self.config.members)
    }

    /// Loads the manifest of every member, including path dependencies inside of the workspace.
    fn load_members(&self) -> anyhow::Result<BTreeMap<PathBuf, LoadedManifest>> {
        let mut members = BTreeMap::new();
        if self.has_package { self.add_member(&self.folder, false, &mut members)?; }
        for pattern in &self.config.members {
            for folder in self.expand(pattern)? {
                self.add_member(&folder, false, &mut members)
                    .with_context(|| format!(
                        "Failed to load member {folder:?}, listed as {pattern:?} by workspace {:?}",
                        self.folder
                    ))?;
            }
        }

        // members are chosen by name, and their programs are saved by name
        let mut names = HashMap::new();
        for (folder, member) in &members {
            let name = member.config.package().name();
            if let Some(other) = names.insert(name, folder) {
                anyhow::bail!("Two members are named {name:?}, in {other:?} and {folder:?}");
            }
        }
        Ok(members)
    }

    /// Adds a member and its path dependencies, unless it is excluded.
    fn add_member(
        &self,
        folder: &Path,
        is_dependency: bool,
        members: &mut BTreeMap<PathBuf, LoadedManifest>
    ) -> anyhow::Result<()> {
        if self.is_excluded(folder) { return Ok(()) }
        let folder = fs::canonicalize(folder).with_context(|| format!("Folder {folder:?} does not exist"))?;
        if members.contains_key(&folder) || self.is_excluded(&folder) { return Ok(()) }

        // a dependency somewhere else is only a member if it asks for that
        let root = Self::find(&folder, None)?.map(|root| root.folder);
        let is_member = root.as_ref() == Some(&self.folder);
        if is_dependency && !is_member && !folder.starts_with(&self.folder) { return Ok(()) }
        let package = Config::load(&folder, None)?;
        match root {
            _ if is_member => {},
            Some(root) => anyhow::bail!(
                "{folder:?} is a member of the workspace {:?}, but belongs to the workspace {root:?}",
                self.folder
            ),
            None => anyhow::bail!(
                "Member {folder:?} is not below the workspace {:?}, set package.workspace in its manifest",
                self.folder
            )
        }

        // like cargo, look at every dependency, even if this build does not use it
        let dependencies = package.config.to_crate_metadata(&folder)?.deps;
        members.insert(folder, package);
        for dependency in dependencies {
            let PackageSource::Local { path } = &dependency.source else { continue };
            self.add_member(path, true, members)
                .with_context(|| format!("Failed to load dependency {:?}", dependency.name))?;
        }
        Ok(())
    }

    /// Finds the members to use if the user does not choose any.
    fn default_members(
        &self,
        members: &BTreeMap<PathBuf, LoadedManifest>
    ) -> anyhow::Result<BTreeSet<PathBuf>> {
        let Some(patterns) = &self.config.default_members else {
            if self.has_package { return Ok(BTreeSet::from([self.folder.clone()])) }
            return Ok(members.keys().cloned().collect())
        };

        // like in cargo, a listed member that is excluded is ignored here too
        let mut listed = Vec::new();
        for pattern in &self.config.members { listed.extend(self.expand(pattern)?); }
        let mut defaults = BTreeSet::new();
        for pattern in patterns {
            for folder in self.expand(pattern)? {
                if listed.contains(&folder) && self.is_excluded(&folder) { continue }
                let folder = fs::canonicalize(&folder)
                    .with_context(|| format!("Default member {folder:?} does not exist"))?;
                anyhow::ensure!(
                    members.contains_key(&folder),
                    "{folder:?} is one of the workspace.default-members of {:?}, but not a member",
                    self.folder
                );
                defaults.insert(folder);
            }
        }
        Ok(defaults)
    }

    /// Finds the folders a pattern matches.  One without wildcards is used even if it does not exist.
    fn expand(&self, pattern: &str) -> anyhow::Result<Vec<PathBuf>> {
        let mut folders = vec![self.folder.clone()];
        let is_wildcard = |part: &str| part.contains(['*', '?', '[']);
        for part in Path::new(pattern).components() {
            let part = part.as_os_str().to_string_lossy();
            if !is_wildcard(&part) {
                for folder in &mut folders { folder.push(&*part); }
                continue
            }

            // replace each folder with the ones below it that match
            let mut matching = Vec::new();
            for folder in &folders {
                if part == "**" { matching.push(folder.clone()); }
                add_folders(folder, &part, &mut matching)?;
            }
            folders = matching;
        }

        if is_wildcard(pattern) {
            folders.retain(|folder| folder.is_dir());
            anyhow::ensure!(
                !folders.is_empty(),
                "{pattern:?} does not match any folder of the workspace {:?}",
                self.folder
            );
        }
        Ok(folders)
    }

    /// Replaces everything in the manifest of a package that has `workspace = true`.
    ///
    /// Paths are changed so they start at the package.  They stay relative, so the result does not depend
    /// on where the workspace is.
    ///
    /// # Parameters
    /// * manifest: Manifest to change.
    /// * folder: Folder of the package.
    ///
    /// # Errors
    /// * The workspace does not define an inherited value.
    /// * An inherited dependency is optional in the workspace, only members can decide that.
    pub fn inherit(&self, manifest: &mut toml::Table, folder: &Path) -> anyhow::Result<()> {
        let to_root = path_between(folder, &self.folder);
        let from_package = |path: &str| toml::Value::String(to_root.join(path).display().to_string());

        // replace the values of the package
        let package = manifest.get_mut("package").and_then(toml::Value::as_table_mut);
        for (key, value) in package.into_iter().flatten() {
            if key == "metadata" || !is_inherited(value) { continue }
            let shared = self.config.package
                .get(key)
                .with_context(|| format!("\"workspace.package.{key}\" is inherited, but not defined in {:?}", self.folder))?;
            *value = match (key.as_str(), shared) {
                ("readme" | "license-file", toml::Value::String(path)) => from_package(path),
                ("readme", toml::Value::Boolean(true)) => from_package("README.md"),
                _ => shared.clone()
            };
        }

        // like in cargo, older editions cannot turn off the default features of the workspace
        let edition = manifest
            .get("package")
            .and_then(|package| package.get("edition"))
            .and_then(|edition| edition.clone().try_into::<Edition>().ok());
        let can_disable_defaults = edition == Some(Edition::E2024);

        // replace the dependencies, then add what the package set itself
        for section in dependency_sections_mut(manifest) {
            for (name, value) in section {
                if !is_inherited(value) { continue }
                let shared = self.config.dependencies
                    .get(name)
                    .with_context(|| format!("\"workspace.dependencies.{name}\" is inherited, but not defined in {:?}", self.folder))?;
                let mut merged = match shared {
                    toml::Value::Table(shared) => shared.clone(),
                    version => toml::Table::from_iter([("version".to_string(), version.clone())])
                };
                anyhow::ensure!(
                    merged.get("optional").and_then(toml::Value::as_bool) != Some(true),
                    "\"workspace.dependencies.{name}\" is optional in {:?}, only members can set that",
                    self.folder
                );
                if let Some(path) = merged.get("path").and_then(toml::Value::as_str) {
                    merged.insert("path".to_string(), from_package(path));
                }

                if let Some(optional) = value.get("optional") {
                    merged.insert("optional".to_string(), optional.clone());
                }
                if let Some(added) = value.get("features").and_then(toml::Value::as_array) {
                    let features = merged
                        .entry("features")
                        .or_insert_with(|| toml::Value::Array(Vec::new()));
                    if let Some(features) = features.as_array_mut() { features.extend(added.iter().cloned()); }
                }
                let default_features = value
                    .get("default-features")
                    .or_else(|| value.get("default_features"))
                    .and_then(toml::Value::as_bool);
                if let Some(enabled) = default_features.filter(|enabled| *enabled || can_disable_defaults) {
                    merged.remove("default_features");
                    merged.insert("default-features".to_string(), enabled.into());
                }
                *value = toml::Value::Table(merged);
            }
        }
        Ok(())
    }
}

/// Reads the manifest in a folder without interpreting it.
///
/// # Parameters
/// * folder: Folder of the manifest.
///
/// # Errors
/// * The manifest does not exist or cannot be parsed.
pub(crate) fn read_manifest(folder: &Path) -> anyhow::Result<toml::Table> {
    let file = folder.join("Cargo.toml");
    let content = fs::read_to_string(&file).with_context(|| format!("There is no readable manifest at {file:?}"))?;
    parse_toml(&content).with_context(|| format!("Failed to parse the manifest {file:?}"))
}

/// Adds the folders in a folder whose name matches a pattern, and everything below it for `**`.
fn add_folders(folder: &Path, pattern: &str, folders: &mut Vec<PathBuf>) -> anyhow::Result<()> {
    if !folder.is_dir() { return Ok(()) }
    for entry in fs::read_dir(folder).with_context(|| format!("Failed to list {folder:?}"))? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_dir() || !matches_pattern(pattern, &entry.file_name().to_string_lossy()) { continue }

        // links could lead back to a folder above them
        if pattern == "**" && !entry.file_type()?.is_symlink() { add_folders(&path, pattern, folders)?; }
        folders.push(path);
    }
    Ok(())
}

/// Checks if a name matches a pattern with the wildcards `*`, `?`, `[ab]`, `[a-z]` and `[!ab]`.
pub(crate) fn matches_pattern(pattern: &str, name: &str) -> bool {
    let mut pattern = pattern.chars();
    let Some(first) = pattern.next() else { return name.is_empty() };
    if first == '*' {
        return name
            .char_indices()
            .map(|(index, _)| &name[index..])
            .chain([""])
            .any(|rest| matches_pattern(pattern.as_str(), rest))
    }

    // everything else matches exactly one character
    let mut name = name.chars();
    let Some(found) = name.next() else { return false };
    let (is_match, rest) = match (first, pattern.as_str().split_once(']')) {
        ('?', _) => (true, pattern.as_str()),
        ('[', Some((set, rest))) => (matches_set(set, found), rest),
        _ => (first == found, pattern.as_str())
    };
    is_match && matches_pattern(rest, name.as_str())
}

/// Checks if a character is part of a set like `a-z_`, or not part of one that starts with `!`.
fn matches_set(set: &str, found: char) -> bool {
    let (is_negated, set) = set.strip_prefix('!').map_or((false, set), |set| (true, set));
    let mut set = set.chars().collect::<Vec<_>>();
    let mut is_match = false;
    while !set.is_empty() {
        let is_range = set.len() > 2 && set[1] == '-';
        let last = if is_range { set[2] } else { set[0] };
        is_match |= (set[0]..=last).contains(&found);
        set.drain(..if is_range { 3 } else { 1 });
    }
    is_match != is_negated
}

/// Gets the relative path that leads from one folder to another.
pub(crate) fn path_between(from: &Path, to: &Path) -> PathBuf {
    let shared = from
        .components()
        .zip(to.components())
        .take_while(|(a, b)| a == b)
        .count();
    let up = from
        .components()
        .skip(shared)
        .map(|_| std::path::Component::ParentDir);
    up.chain(to.components().skip(shared)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        BuildTarget, Builder, BuiltPackage, CompilerSettings, FeatureArgs, LockFile, Package, PackageResolver,
        Project, TargetArgs, TargetRequest, BuildMode, resolver::test_packages::{message, test_folder, test_layout, write_package}
    };

    /// Writes the root manifest of a workspace, `keys` is everything in its `[workspace]`.
    fn write_root(root: &Path, keys: &str) -> anyhow::Result<()> {
        Ok(fs::write(root.join("Cargo.toml"), format!("[workspace]\n{keys}"))?)
    }

    /// Loads the workspace from a folder.
    fn load(folder: PathBuf) -> anyhow::Result<Workspace> { Workspace::load(&folder.join("Cargo.toml")) }

    /// Creates package arguments that choose some packages.
    fn choose(names: &[&str]) -> PackageArgs {
        PackageArgs { package: names.iter().map(|name| name.to_string()).collect(), workspace: false }
    }

    /// Lists the names of the packages that are chosen in a folder.
    fn selected(folder: PathBuf, args: &PackageArgs) -> anyhow::Result<Vec<String>> {
        Ok(load(folder)?
            .select(args)?
            .into_iter()
            .map(|(_, member)| member.config.package().name().clone())
            .collect())
    }

    /// Lists the names of every member.
    fn members(folder: PathBuf) -> anyhow::Result<Vec<String>> {
        selected(folder, &PackageArgs { workspace: true, ..Default::default() })
    }

    /// Creates feature arguments.
    fn enable(features: &[&str]) -> FeatureArgs {
        let features = features.iter().map(|feature| feature.to_string()).collect();
        FeatureArgs { features, ..Default::default() }
    }

    /// Resolves packages of the workspace in a folder.
    async fn resolve(folder: &Path, packages: &PackageArgs, features: &FeatureArgs) -> anyhow::Result<Project> {
        resolve_targets(folder, packages, features, &TargetRequest::default()).await
    }

    /// Resolves some crates of the packages of a workspace.
    async fn resolve_targets(
        folder: &Path,
        packages: &PackageArgs,
        features: &FeatureArgs,
        targets: &TargetRequest
    ) -> anyhow::Result<Project> {
        let workspace = load(folder.to_path_buf())?;
        let mut resolver = PackageResolver::new(&test_layout(workspace.folder()), LockFile::default());
        let mut project = Project::from_workspace(&workspace, packages, features, targets, &mut resolver).await?;
        project.resolve_project(&mut resolver).await?;
        Ok(project)
    }

    /// Resolves the program that `ingot run` starts, `names` are the values of `--bin`.
    async fn resolve_program(root: &Path, packages: &PackageArgs, names: &[&str]) -> anyhow::Result<Project> {
        let bin = names.iter().map(|name| name.to_string()).collect();
        let args = TargetArgs { bin, ..Default::default() };
        let request = TargetRequest { mode: BuildMode::Run, args, ..Default::default() };
        resolve_targets(root, packages, &enable(&[]), &request).await
    }

    /// Resolves and builds packages of the workspace in `root`.
    async fn build(root: &Path, packages: &PackageArgs, features: &FeatureArgs) -> anyhow::Result<Vec<BuiltPackage>> {
        let project = resolve(root, packages, features).await?;
        builder(root).await?.build(&project).await
    }

    /// Creates a builder that writes to the `target` of a workspace.
    async fn builder(root: &Path) -> anyhow::Result<Builder> {
        let layout = test_layout(root);
        Ok(Builder::new(CompilerSettings::dev(), BuildTarget::host().await?, layout))
    }

    /// Runs a built program and returns what it prints.
    fn run(root: &Path, name: &str) -> anyhow::Result<String> {
        let output = std::process::Command::new(root.join("target/debug").join(name)).output()?;
        Ok(String::from_utf8(output.stdout)?.trim().to_string())
    }

    #[test]
    fn patterns_match_like_a_shell() {
        for (pattern, name) in [("*", ""), ("a*c", "abbc"), ("?b", "ab"), ("[a-c]x", "bx"), ("[!a]", "b"), ("[a_]", "_")] {
            assert!(matches_pattern(pattern, name), "{pattern} {name}");
        }
        for (pattern, name) in [("a", "ab"), ("?", ""), ("[!a]", "a"), ("[a-c]", "d"), ("a*b", "abc")] {
            assert!(!matches_pattern(pattern, name), "{pattern} {name}");
        }
    }

    #[test]
    fn finds_the_same_members_as_cargo() -> anyhow::Result<()> {
        let root = test_folder("ws-members")?;
        write_package(&root, "in/a", "[dependencies]\ndep = { path = \"../../dep\" }", "lib.rs", "")?;
        write_package(&root, "in/b", "[dev-dependencies]\nskipped = { path = \"../../out/skipped\" }", "lib.rs", "")?;
        write_package(&root, "in/deep/c", "", "lib.rs", "")?;
        write_package(&root, "dep", "", "lib.rs", "")?;
        write_package(&root, "out/skipped", "", "lib.rs", "")?;
        write_package(&root, "out/listed", "", "lib.rs", "")?;
        for name in ["in/a", "in/b", "in/deep/c", "out/skipped", "out/listed"] {
            let file = root.join(name).join("Cargo.toml");
            let content = fs::read_to_string(&file)?.replace(&format!("{name:?}"), &format!("{:?}", &name[name.rfind('/').unwrap_or(0) + 1..]));
            fs::write(file, content)?;
        }

        // files are ignored, dependencies are found, and only a name without a pattern beats `exclude`
        fs::write(root.join("in/file"), "")?;
        write_root(&root, "members = [\"in/*\", \"out/listed\"]\nexclude = [\"in/deep\", \"out\", \"target\"]")?;
        assert_eq!(members(root.clone())?, ["dep", "a", "b", "listed"]);
        assert_eq!(members(root.join("in/a"))?, ["dep", "a", "b", "listed"]);
        write_root(&root, "members = [\"in/**/[!a]\"]")?;
        assert_eq!(members(root.clone())?, ["b", "c", "skipped"]);

        // an excluded package is on its own, and has its own target folder
        write_root(&root, "members = [\"in/a\"]\nexclude = [\"out\"]")?;
        let skipped = load(root.join("out/skipped"))?;
        assert!(!skipped.is_shared());
        assert_eq!(skipped.folder(), &root.join("out/skipped"));
        assert_eq!(load(root.join("in/a"))?.folder(), &root);

        // a package inside of the folder has to be one of both
        let error = message(load(root.join("in/deep/c")));
        assert!(error.contains("but not a member of it"), "{error}");

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn members_can_be_somewhere_else() -> anyhow::Result<()> {
        let root = test_folder("ws-pointer")?;
        write_package(&root, "main", "[dependencies]\nb = { path = \"../b\" }\n[workspace]\nmembers = [\"../a\"]", "main.rs", "")?;
        write_package(&root, "b", "", "lib.rs", "")?;
        write_package(&root, "a", "", "lib.rs", "")?;
        let error = message(load(root.join("main")));
        assert!(error.contains("is not below the workspace"), "{error}");

        // `b` stays a dependency, since it does not name the workspace
        write_package(&root, "a", "workspace = \"../main\"", "lib.rs", "")?;
        assert_eq!(members(root.join("a"))?, ["a", "main"]);
        assert_eq!(load(root.join("a"))?.folder(), &root.join("main"));
        assert!(!load(root.join("b"))?.is_shared());

        write_package(&root, "a", "workspace = \"../b\"", "lib.rs", "")?;
        let error = message(load(root.join("a")));
        assert!(error.contains("that has no [workspace]"), "{error}");

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn broken_workspaces_are_clear_errors() -> anyhow::Result<()> {
        let root = test_folder("ws-errors")?;
        write_package(&root, "a", "", "lib.rs", "")?;
        write_package(&root, "nested", "[workspace]", "lib.rs", "")?;
        write_package(&root, "lost", "[dependencies]\nx = { path = \"../x\", optional = true }", "lib.rs", "")?;
        write_package(&root.join("copy"), "a", "", "lib.rs", "")?;
        fs::create_dir_all(root.join("target"))?;

        for (keys, expected) in [
            ("members = [\"none\"]", "none\" does not exist"),
            ("members = [\"none/*\"]", "does not match any folder"),
            ("members = [\"t*\"]", "no readable manifest at"),
            ("members = [\"nested\"]", "but belongs to the workspace"),
            ("members = [\"lost\"]", "Failed to load dependency \"x\""),
            ("members = [\"a\", \"copy/a\"]", "Two members are named \"a\""),
            ("members = [\"a\"]\ndefault-members = [\"copy/a\"]", "but not a member"),
            ("members = 1", "Failed to parse the [workspace]"),
            ("", "has no members")
        ] {
            write_root(&root, keys)?;
            let error = message(members(root.clone()));
            assert!(error.contains(expected), "{keys}: {error}");
        }

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn chooses_the_same_packages_as_cargo() -> anyhow::Result<()> {
        let root = test_folder("ws-choose")?;
        for name in ["a", "b", "ab"] { write_package(&root, name, "", "lib.rs", "")?; }
        write_root(&root, "members = [\"*\"]\nexclude = [\"target\", \"shared\"]")?;
        let default = PackageArgs::default();
        assert_eq!(selected(root.clone(), &default)?, ["a", "ab", "b"]);
        assert_eq!(selected(root.join("b"), &default)?, ["b"]);

        // packages can be chosen from every folder
        assert_eq!(selected(root.join("b"), &choose(&["a@0.1", "b"]))?, ["a", "b"]);
        assert_eq!(selected(root.join("b"), &choose(&["a*"]))?, ["a", "ab"]);
        for name in ["c", "a@0.2.0", "x*"] {
            let error = message(selected(root.clone(), &choose(&[name])));
            assert!(error.contains("is not a member of the workspace"), "{error}");
        }

        // the default members are only used in the folder of the root
        write_root(&root, "members = [\"*\"]\nexclude = [\"target\", \"shared\"]\ndefault-members = [\"a*\"]")?;
        assert_eq!(selected(root.clone(), &default)?, ["a", "ab"]);
        assert_eq!(selected(root.join("b"), &default)?, ["b"]);

        // a root that is a package only uses itself
        let package = "[package]\nname = \"main\"\nedition = \"2021\"\n[workspace]\nmembers = [\"a\"]";
        for (keys, expected) in [("", "main"), ("\ndefault-members = [\"a\"]", "a")] {
            fs::write(root.join("Cargo.toml"), format!("{package}{keys}"))?;
            assert_eq!(selected(root.clone(), &default)?, [expected]);
            assert_eq!(members(root.clone())?, ["main", "a"]);
        }

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn inherits_the_same_values_as_cargo() -> anyhow::Result<()> {
        let root = test_folder("ws-inherit")?;
        let shared = "members = [\"in/a\"]\n[workspace.package]\nversion = \"1.2.3\"\nedition = \"2024\"\nauthors = [\"x\"]\n\
            readme = true\nlicense-file = \"LICENSE\"\n[workspace.dependencies]\nplain = \"1\"\n\
            on = { version = \"2\", features = [\"w\"] }\n\
            off = { path = \"libs/off\", package = \"real\", default-features = false }\n";
        write_root(&root, shared)?;
        let member = |edition: &str, rest: &str| {
            let package = "[package]\nname = \"a\"\nversion.workspace = true\nauthors.workspace = true\n\
                readme.workspace = true\nlicense-file.workspace = true\nmetadata.tool = { workspace = true }\n";
            fs::create_dir_all(root.join("in/a"))?;
            fs::write(root.join("in/a/Cargo.toml"), format!("{package}{edition}\n{rest}"))?;
            Config::load(&root.join("in/a"), None)
        };

        let dependencies = "[dependencies]\nplain.workspace = true\n\
            on = { workspace = true, features = [\"m\"], optional = true, default-features = false }\n\
            [target.'cfg(unix)'.build-dependencies]\noff = { workspace = true }";
        let loaded = member("edition.workspace = true", dependencies)?;
        let env = loaded.config.package().manifest().cargo_env("a", loaded.config.package().version(), &root);
        let expected = [("VERSION", "1.2.3"), ("AUTHORS", "x"), ("README", "../../README.md"), ("LICENSE_FILE", "../../LICENSE")];
        for (name, value) in expected { assert_eq!(env[&format!("CARGO_PKG_{name}")], value); }
        assert_eq!(loaded.config.package().manifest().edition, Edition::E2024);

        // check everything a dependency can add
        let describe = |loaded: &LoadedManifest| -> anyhow::Result<Vec<String>> {
            let deps = loaded.config.to_crate_metadata(&root.join("in/a"))?.deps;
            Ok(deps
                .iter()
                .map(|dep| format!("{} {} {:?} {} {}", dep.name, dep.req, dep.features, dep.optional, dep.default_features))
                .collect())
        };
        let mut expected = ["off * [] false false", "on ^2 [\"w\", \"m\"] true false", "plain ^1 [] false true"];
        assert_eq!(describe(&loaded)?, expected);
        let deps = loaded.config.to_crate_metadata(&root.join("in/a"))?.deps;
        assert_eq!(deps[0].source, PackageSource::Local { path: root.join("in/a/../../libs/off") });
        assert_eq!((deps[0].package.as_deref(), deps[0].target.as_deref()), (Some("real"), Some("cfg(unix)")));

        // only the 2024 edition can turn default features off, but every edition can turn them on
        expected[1] = "on ^2 [\"w\", \"m\"] true true";
        assert_eq!(describe(&member("edition = \"2021\"", dependencies)?)?, expected);
        let on = "[dependencies]\noff = { workspace = true, default-features = true }";
        assert_eq!(describe(&member("edition = \"2021\"", on)?)?, ["off * [] false true"]);

        // only inherited values change the hash
        let hash = member("edition = \"2021\"", on)?.content_hash;
        write_root(&root, &shared.replace("plain = \"1\"", "plain = \"3\""))?;
        assert_eq!(member("edition = \"2021\"", on)?.content_hash, hash);
        write_root(&root, &shared.replace("1.2.3", "1.2.4"))?;
        assert_ne!(member("edition = \"2021\"", on)?.content_hash, hash);

        // missing values are errors
        write_root(&root, &format!("{shared}bad = {{ version = \"1\", optional = true }}"))?;
        for (rest, expected) in [
            ("homepage.workspace = true", "\"workspace.package.homepage\" is inherited, but not defined"),
            ("[dependencies]\nnone.workspace = true", "\"workspace.dependencies.none\" is inherited, but not defined"),
            ("[dependencies]\nbad.workspace = true", "only members can set that")
        ] {
            let error = message(member("edition = \"2021\"", rest));
            assert!(error.contains(expected), "{error}");
        }

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[tokio::test]
    async fn path_dependencies_use_their_own_workspace() -> anyhow::Result<()> {
        let root = test_folder("ws-path")?;
        fs::create_dir_all(root.join("other"))?;
        write_package(
            &root,
            "app",
            "[dependencies]\nlib = { path = \"../other/lib\" }",
            "main.rs",
            "fn main() { println!(\"{}\", lib::VALUE); }"
        )?;
        write_package(
            &root.join("other"),
            "lib",
            "description.workspace = true\n[dependencies]\nleaf.workspace = true",
            "lib.rs",
            "pub const VALUE: &str = concat!(env!(\"CARGO_PKG_DESCRIPTION\"), leaf::name!());"
        )?;
        write_package(&root.join("other"), "leaf", "", "lib.rs", "#[macro_export] macro_rules! name { () => { \"-leaf\" } }")?;
        let shared = "members = [\"lib\"]\ndependencies.leaf = { path = \"leaf\" }\npackage.description = ";
        write_root(&root.join("other"), &format!("{shared}\"one\""))?;

        // the package that is built has no workspace, so it keeps its own target folder
        let app = root.join("app");
        let args = (PackageArgs::default(), FeatureArgs::default());
        build(&app, &args.0, &args.1).await?;
        assert_eq!(run(&app, "app")?, "one-leaf");
        write_root(&root.join("other"), &format!("{shared}\"two\""))?;
        build(&app, &args.0, &args.1).await?;
        assert_eq!(run(&app, "app")?, "two-leaf");

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[tokio::test]
    async fn versions_do_not_depend_on_the_chosen_member() -> anyhow::Result<()> {
        // both versions are locked, so nothing is downloaded and neither one is preferred
        let root = test_folder("ws-versions")?;
        let index = root.join("shared/sources/v1/crates.io/index");
        fs::create_dir_all(&index)?;
        let entry = |name: &str, version: &str| format!(
            "{{\"name\":{name:?},\"vers\":{version:?},\"deps\":[],\"cksum\":\"sum\",\"features\":{{}},\"yanked\":false}}\n"
        );
        fs::write(index.join("dep"), entry("dep", "1.0.0") + &entry("dep", "2.0.0"))?;
        fs::write(index.join("extra"), entry("extra", "1.0.0"))?;
        let locked = [("dep", "1.0.0"), ("dep", "2.0.0"), ("extra", "1.0.0")]
            .map(|(name, version)| format!("[[package]]\nname = {name:?}\nversion = {version:?}\nchecksum = \"sum\"\n"));
        let lock_file = root.join("target/ingot.lock");
        let lock = format!("version = 1\n{}", locked.concat());

        // on its own, `b` would use version 2
        write_package(&root, "a", "[dependencies]\ndep = \"=1.0.0\"", "main.rs", "")?;
        write_package(
            &root,
            "b",
            "[dependencies]\ndep = \">=1\"\nextra = { version = \"1\", optional = true }",
            "main.rs",
            ""
        )?;
        write_root(&root, "members = [\"a\", \"b\"]")?;
        let mut locks = BTreeSet::new();
        fs::create_dir_all(root.join("target"))?;
        for (folder, args) in [("a", choose(&[])), ("b", choose(&[])), (".", choose(&["b"])), (".", choose(&[]))] {
            fs::write(&lock_file, &lock)?;
            let workspace = load(root.join(folder))?;
            assert_eq!(workspace.folder(), &root);
            let lock = LockFile::load(&lock_file, &root.join("Cargo.lock"))?;
            let mut resolver = PackageResolver::new(&test_layout(&root), lock);
            let project = Project::from_workspace(&workspace, &args, &FeatureArgs::default(), &TargetRequest::default(), &mut resolver).await?;
            for package in project.roots() {
                let versions = package.dependencies()
                    .iter()
                    .map(|dependency| dependency.package().version().to_string())
                    .collect::<Vec<_>>();
                assert_eq!(versions, ["1.0.0"], "{}", package.name());
            }
            resolver.save_lock(&lock_file)?;
            locks.insert(fs::read_to_string(&lock_file)?);
        }

        // like in cargo, the lock file also has what optional features need
        assert_eq!(locks.len(), 1);
        assert!(locks.iter().all(|lock| lock.contains("extra") && !lock.contains("2.0.0")), "{locks:?}");

        // a package without a workspace is not affected by any of this
        fs::remove_file(root.join("Cargo.toml"))?;
        let workspace = load(root.join("b"))?;
        let lock = toml::from_str(&lock)?;
        let mut resolver = PackageResolver::new(&test_layout(&root), lock);
        let project = Project::from_workspace(&workspace, &choose(&[]), &FeatureArgs::default(), &TargetRequest::default(), &mut resolver).await?;
        assert_eq!(project.roots()[0].dependencies()[0].package().version().to_string(), "2.0.0");

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[tokio::test]
    async fn dev_dependencies_never_change_a_build() -> anyhow::Result<()> {
        // every crate is locked, so nothing is downloaded
        let root = test_folder("ws-dev")?;
        let index = root.join("shared/sources/v1/crates.io/index");
        fs::create_dir_all(&index)?;
        fs::create_dir_all(root.join("target"))?;
        let mut lock = "version = 1\n".to_string();
        for (name, versions) in [("dep", &["1.0.0", "1.1.0"][..]), ("only-dev", &["1.0.0"])] {
            let mut entries = String::new();
            for version in versions {
                entries += &format!(
                    "{{\"name\":{name:?},\"vers\":{version:?},\"deps\":[],\"cksum\":\"sum\",\"features\":{{\"x\":[]}},\"yanked\":false}}\n"
                );
                lock += &format!("[[package]]\nname = {name:?}\nversion = {version:?}\nchecksum = \"sum\"\n");
            }
            fs::write(index.join(name), entries)?;
        }

        // the tests of `lib` need `app`, which depends on it, and those of `app` need an older version
        let dependencies = "[dependencies]\ndep = \"1\"\nlib = { path = \"../lib\" }\n\
            [dev-dependencies]\ndep = { version = \"=1.0.0\", features = [\"x\"] }";
        write_package(&root, "app", dependencies, "main.rs", "")?;
        fs::write(root.join("app/src/lib.rs"), "")?;
        write_package(&root, "lib", "[dev-dependencies]\napp = { path = \"../app\" }\nonly-dev = \"1\"", "lib.rs", "")?;
        write_root(&root, "members = [\"app\", \"lib\"]")?;

        // building and testing select the same versions, only tests use the other dependencies and features
        let workspace = load(root.clone())?;
        let lock_file = root.join("target/ingot.lock");
        let mut locks = BTreeSet::new();
        for (mode, expected) in [
            (BuildMode::Build, vec!["dep 1.0.0 []", "lib 0.1.0 []"]),
            (BuildMode::Test, vec!["dep 1.0.0 [\"x\"]", "dep 1.0.0 [\"x\"]", "lib 0.1.0 []"])
        ] {
            fs::write(&lock_file, &lock)?;
            let mut resolver = PackageResolver::new(&test_layout(&root), toml::from_str(&lock)?);
            let request = TargetRequest { mode, ..Default::default() };
            let project = Project::from_workspace(&workspace, &choose(&["app"]), &enable(&[]), &request, &mut resolver).await?;
            let mut found = Vec::new();
            for dependency in project.roots()[0].dependencies() {
                let (id, (features, needed)) = (dependency.package(), resolver.selection(dependency.package())?);
                found.push(format!("{} {} {:?}", id.name(), id.version(), features));

                // `lib` was not chosen, so its own tests do not matter
                assert!(needed.is_empty(), "{needed:?}");
            }
            found.sort();
            assert_eq!(found.iter().map(|text| text.replace('{', "[").replace('}', "]")).collect::<Vec<_>>(), expected);
            resolver.save_lock(&lock_file)?;
            locks.insert(fs::read_to_string(&lock_file)?);
        }
        assert_eq!(locks.len(), 1);
        assert!(locks.iter().all(|lock| lock.contains("only-dev") && !lock.contains("1.1.0")), "{locks:?}");

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[tokio::test]
    async fn features_are_only_combined_between_chosen_packages() -> anyhow::Result<()> {
        let root = test_folder("ws-features")?;
        write_root(&root, "members = [\"*\"]\nexclude = [\"target\", \"shared\"]")?;
        write_package(
            &root,
            "lib",
            "[features]\ndefault = [\"d\"]\nd = []\nx = []\ny = []",
            "lib.rs",
            "pub fn show() -> [bool; 3] { [cfg!(feature = \"d\"), cfg!(feature = \"x\"), cfg!(feature = \"y\")] }"
        )?;
        for (name, feature) in [("a", "x"), ("b", "y")] {
            let manifest = format!(
                "[features]\nboth = []\nonly-{name} = []\n\
                [dependencies]\nlib = {{ path = \"../lib\", default-features = false, features = [{feature:?}] }}"
            );
            let code = format!("fn main() {{ println!(\"{{:?}} {{}} {{}}\", lib::show(), cfg!(feature = \"both\"), cfg!(feature = \"only-{name}\")); }}");
            write_package(&root, name, &manifest, "main.rs", &code)?;
        }

        // on its own `a` only gets what it asked for, `lib` enables its default if it is chosen too
        let none = enable(&[]);
        build(&root, &choose(&["a"]), &none).await?;
        assert_eq!(run(&root, "a")?, "[false, true, false] false false");
        build(&root, &choose(&["a", "b"]), &none).await?;
        assert_eq!(run(&root, "a")?, "[false, true, true] false false");
        build(&root, &choose(&[]), &none).await?;
        assert_eq!(run(&root, "b")?, "[true, true, true] false false");

        // features apply to every chosen package that has them, or to a named one
        build(&root, &choose(&[]), &enable(&["both", "only-a"])).await?;
        assert_eq!(run(&root, "a")?, "[true, true, true] true true");
        assert_eq!(run(&root, "b")?, "[true, true, true] true false");
        build(&root, &choose(&["a", "b"]), &enable(&["b/both"])).await?;
        assert_eq!(run(&root, "a")?, "[false, true, true] false false");
        assert_eq!(run(&root, "b")?, "[false, true, true] true false");
        for feature in ["none", "only-a", "a/only-a"] {
            let error = message(resolve(&root, &choose(&["b"]), &enable(&[feature])).await);
            assert!(error.contains(&format!("Feature {feature:?} does not exist")), "{error}");
        }

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[tokio::test]
    async fn members_are_built_once_and_in_order() -> anyhow::Result<()> {
        let root = test_folder("ws-order")?;
        write_root(&root, "members = [\"*\"]\nexclude = [\"target\", \"shared\"]")?;
        let manifest = "[dependencies]\nz-macro = { path = \"../z-macro\" }";
        write_package(&root, "a", manifest, "main.rs", "fn main() { println!(\"{}\", z_macro::two!()); }")?;
        write_package(&root, "b", manifest, "lib.rs", "pub fn b() -> u8 { z_macro::two!() }")?;
        write_package(
            &root,
            "z-macro",
            "[lib]\nproc-macro = true",
            "lib.rs",
            "#[proc_macro] pub fn two(_: proc_macro::TokenStream) -> proc_macro::TokenStream { \"2\".parse().unwrap() }"
        )?;

        // every member gets a file, in the order of the project
        let everything = PackageArgs { workspace: true, ..Default::default() };
        let built = build(&root, &everything, &enable(&[])).await?;
        let project = resolve(&root, &everything, &enable(&[])).await?;
        assert_eq!(project.roots().iter().map(|root| root.name().as_str()).collect::<Vec<_>>(), ["a", "b", "z-macro"]);
        assert!(built.iter().all(|package| package.is_new && package.file.is_file()));
        assert_eq!(run(&root, "a")?, "2");
        assert!(project.roots().iter().all(Package::is_local));

        // building them one at a time, from any folder, finds the same files
        for (name, before) in ["a", "b", "z-macro"].into_iter().zip(&built) {
            let project = resolve(&root.join(name), &choose(&[]), &enable(&[])).await?;
            let again = builder(&root).await?.build(&project).await?;
            assert_eq!((&again[0].file, again[0].is_new), (&before.file, false));
        }
        for name in ["b", "z-macro"] {
            assert_eq!(fs::read_dir(root.join("target/ingot/v1/units").join(name))?.count(), 1);
            assert!(!root.join(name).join("target").exists());
        }

        // checking finds errors in every chosen member, but not in others
        write_package(&root, "b", "", "lib.rs", "#![deny(dead_code)] fn unused() {}")?;
        let error = message(builder(&root).await?.check(&project).await);
        assert!(error.contains("Failed to check \"b\""), "{error}");
        let project = resolve(&root, &choose(&["a"]), &enable(&[])).await?;
        builder(&root).await?.check(&project).await?;

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[tokio::test]
    async fn only_a_single_program_can_run() -> anyhow::Result<()> {
        let root = test_folder("ws-run")?;
        write_root(&root, "members = [\"*\"]\nexclude = [\"target\", \"shared\"]")?;
        write_package(&root, "a", "", "main.rs", "fn main() {}")?;
        write_package(&root, "lib", "", "lib.rs", "")?;
        let project = resolve_program(&root, &choose(&[]), &[]).await?;
        assert_eq!(project.roots().len(), 1);
        assert_eq!(project.roots()[0].name(), "a");

        let error = message(resolve_program(&root, &choose(&["lib"]), &[]).await);
        assert!(error.contains("Cannot run [\"lib\"]"), "{error}");
        write_package(&root, "b", "", "main.rs", "fn main() {}")?;
        let error = message(resolve_program(&root, &choose(&[]), &[]).await);
        assert!(error.contains("one of [\"a\", \"b\"]"), "{error}");

        // a named program or a default is enough
        assert_eq!(resolve_program(&root, &choose(&[]), &["b"]).await?.roots()[0].name(), "b");
        write_package(&root, "a", "default-run = \"a\"", "main.rs", "fn main() {}")?;
        assert_eq!(resolve_program(&root, &choose(&[]), &[]).await?.roots()[0].name(), "a");

        fs::remove_dir_all(&root)?;
        Ok(())
    }
}
