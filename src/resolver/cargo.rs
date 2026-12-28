use std::{collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque}, fmt, path::{Path, PathBuf}};

use anyhow::Context;
use flate2::read::GzDecoder;
use nebfs::{File, LocalFileBackend, PathElement, VirtualFile, WriteMode};
use semver::{Version, VersionReq};
use serde::{Deserialize, Serialize};
use tar::Archive;

use crate::{BuildTarget, Dependency, DependencyKind, Edition, FeatureArgs, GitReference, LockFile, LockedCommit, LockedPackage, Location, Package, PackageId, PackageSource, Patch, Registries, RegistryServer, SourcePackage, SourceResolvers, Target, VendoredPackages, copy_vendored, hash_bytes, index_prefix, move_folder, registry_source, repository_id, temporary_path, unique_name, virtual_file};

/// Name of a package and where it comes from.  Registries can have different crates with the same name.
///
/// Fields:
/// * name: Name of the package.
/// * source: Registry or exact location of the package.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct CrateKey {
    name: String,
    source: PackageSource
}

/// A crate from a registry and its version.
type CrateVersion = (CrateKey, Version);

/// A range of versions, and the crate that asked for it.  `None` if that has no other versions to try,
/// like the root package.
type DependentRange = (VersionReq, Option<CrateVersion>);

/// Selects crates from registries and loads them into the local dependency store.
///
/// Packages from other sources are part of the same selection, so they share crates and features with
/// everything else.  They are loaded by `SourceResolvers`.
///
/// Fields:
/// * http_client: Client used for every download.
/// * crates: Folder that crates from crates.io and their index entries are saved to.
/// * registries: Finds every other registry, and has the folders of their crates.
/// * vendored: Packages in folders that replace a registry or git repository.
/// * vendored_git: Folders of the packages that replace those of a git repository.
/// * index: Index entries loaded so far.
/// * saved: Crates whose index entries come from an earlier build, they can miss newer versions.
/// * use_saved: Whether index entries of an earlier build can be used.
/// * patches: Patches from the root manifest.
/// * loaded_patches: The package of every patch, including those from the config files of cargo.
/// * unused_patches: Those that the last selection does not use.
/// * selected: Selected packages, with at most one version per compatible range or other source.
/// * slots: The version that is used for each compatible range of a crate.
/// * unused_ranges: Ranges of dependencies for other targets, they limit crates that are selected.
/// * requests: Requests whose features and dependencies still need to be selected.
/// * shared_ranges: Ranges that caused a conflict, versions matching all of them are preferred.
/// * banned: Sets of other versions that a version conflicts with.  It cannot be selected while all
///   versions of one of its sets are.
/// * lock: Versions of the last build, preferred over newer ones.
/// * to_lock: Crates that `select_crates` selected, `save_lock` saves them.
pub struct CargoResolver {
    http_client: reqwest::Client,
    crates: VirtualFile,
    registries: Registries,
    vendored: VendoredPackages,
    vendored_git: HashMap<PackageId, PathBuf>,
    index: HashMap<CrateKey, Vec<CrateMetadata>>,
    saved: HashSet<CrateKey>,
    use_saved: bool,
    patches: Vec<Patch>,
    loaded_patches: Vec<LoadedPatch>,
    unused_patches: Vec<String>,
    selected: BTreeMap<(CrateKey, Compat), SelectedCrate>,
    slots: BTreeMap<(CrateKey, Compat), Slot>,
    unused_ranges: Vec<UnusedRange>,
    requests: VecDeque<CrateRequest>,
    shared_ranges: HashMap<(CrateKey, Compat), Vec<VersionReq>>,
    banned: HashMap<CrateVersion, Vec<BTreeSet<CrateVersion>>>,
    lock: LockFile,
    to_lock: BTreeSet<LockedPackage>
}

/// Metadata of one published version of a crate, as stored in the index of a registry.
///
/// Fields:
/// * name: Name of the crate.
/// * vers: Version this entry describes.
/// * deps: Every dependency, including optional, dev and build ones.
/// * cksum: SHA-256 of the `.crate` file.
/// * features: Features and what they enable.
/// * features2: Features using the newer `dep:` and `?/` syntax, moved into `features` once downloaded.
/// * yanked: Whether this version was yanked.
/// * links: Native library this crate links to.
#[allow(unused)]
#[derive(Debug, Clone, Deserialize)]
pub struct CrateMetadata {
    pub name: String,
    pub vers: semver::Version,
    pub deps: Vec<CrateDependency>,
    pub cksum: String,
    pub features: HashMap<String, Vec<String>>,
    #[serde(default)]
    pub features2: HashMap<String, Vec<String>>,
    pub yanked: bool,
    pub links: Option<String>
}

/// A dependency listed in the index of a registry.
///
/// Fields:
/// * name: Name used by the dependent crate, an alias if `package` is set.
/// * req: Range of versions that are accepted.
/// * features: Features to enable on the dependency.
/// * optional: Whether a feature has to enable this dependency.
/// * default_features: Whether default features are enabled.
/// * target: Target triple or `cfg(...)` this dependency is limited to.
/// * kind: `normal`, `build` or `dev`.
/// * package: Real crate name if the dependency was renamed.
/// * registry: Index of the registry it comes from, `None` if that is the registry of the dependent.  Only
///   used to set `source`.
/// * source: Where the dependency comes from, passed to `Registries::find` before it is used.
#[allow(unused)]
#[derive(Debug, Clone, Deserialize)]
pub struct CrateDependency {
    pub name: String,
    pub req: semver::VersionReq,
    pub features: Vec<String>,
    pub optional: bool,
    pub default_features: bool,
    pub target: Option<String>,
    pub kind: Option<String>,
    pub package: Option<String>,
    #[serde(default)]
    pub registry: Option<String>,
    #[serde(skip)]
    pub source: PackageSource
}

/// What a selected package can be shared for.  Versions of a crate in the same semver compatible range
/// can replace each other, packages from other sources only have one version.
///
/// Variants:
/// * Major: Every `x.*.*` version, for `x` above 0.
/// * Minor: Every `0.x.*` version, for `x` above 0.
/// * Patch: Only version `0.0.x`.
/// * Source: Any version, for packages that are not from a registry.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Compat {
    Major(u64),
    Minor(u64),
    Patch(u64),
    Source
}

impl From<&Version> for Compat {
    /// Gets the range a version belongs to.
    fn from(version: &Version) -> Self {
        match (version.major, version.minor) {
            (0, 0) => Self::Patch(version.patch),
            (0, minor) => Self::Minor(minor),
            (major, _) => Self::Major(major)
        }
    }
}

/// A crate version that is part of the build, shared by everything that depends on it.
///
/// Fields:
/// * source: Where the package comes from.
/// * metadata: Index entry of the selected version, or the same data from a manifest.
/// * requested_features: Features that dependents asked for.
/// * features: Every enabled feature, including those enabled by other features.
/// * dependencies: Dependencies that are used with these features on this target, with their index in
///   `metadata`.
#[derive(Debug, Clone)]
struct SelectedCrate {
    source: PackageSource,
    metadata: CrateMetadata,
    requested_features: BTreeSet<String>,
    features: BTreeSet<String>,
    dependencies: Vec<(usize, Dependency)>
}

/// The version that is used for a compatible range of a crate.
///
/// A patched crate keeps its slot, so there is never an original version next to its replacement in the
/// same range.
///
/// Fields:
/// * package: Selected package, has another source than the slot if it is a patch.
/// * version: Version of the package.
/// * ranges: Every range that was asked for, and by which dependent.
#[derive(Debug)]
struct Slot {
    package: (CrateKey, Compat),
    version: Version,
    ranges: Vec<DependentRange>
}

/// A patch whose package is known.
///
/// Fields:
/// * registry: Registry that is patched, if the url can be one.
/// * repository: Id of the git repository that is patched, if the url can be one.
/// * source: Where the replacement comes from.
/// * metadata: Name, version, features and dependencies of the replacement.
#[derive(Debug, Clone)]
struct LoadedPatch {
    registry: Option<PackageSource>,
    repository: Option<String>,
    source: PackageSource,
    metadata: CrateMetadata
}

/// Features that a dependent needs from a selected crate.
///
/// Fields:
/// * key: Name and range of the selected crate.
/// * features: Features to enable.
/// * default_features: Whether to enable the default features.
#[derive(Debug)]
struct CrateRequest {
    key: (CrateKey, Compat),
    features: Vec<String>,
    default_features: bool
}

/// A range of a dependency that is not used on this target.
///
/// Some crates use these to keep the versions of related crates equal, for example `serde` and
/// `serde_derive`.
///
/// Fields:
/// * key: Crate the range is for.
/// * range: Range of versions that are accepted.
/// * dependent: Crate that has the dependency, `None` for the root package.
#[derive(Debug)]
struct UnusedRange {
    key: CrateKey,
    range: VersionReq,
    dependent: Option<CrateVersion>
}

/// A set of selected versions that cannot work, another set has to be tried.
///
/// Fields:
/// * message: What went wrong.
/// * culprits: Crate versions that cannot be used together, empty if the root package is at fault.
/// * shared: Crate that is needed in several ranges, and those ranges.
#[derive(Debug, Clone)]
struct VersionConflict {
    message: String,
    culprits: BTreeSet<CrateVersion>,
    shared: Option<((CrateKey, Compat), Vec<DependentRange>)>
}

impl fmt::Display for VersionConflict {
    /// Writes what went wrong.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(&self.message) }
}

impl std::error::Error for VersionConflict {}

/// Everything that is enabled by the requested features of a crate.
#[derive(Debug, Default)]
struct EnabledFeatures {
    features: BTreeSet<String>,
    deps: BTreeSet<String>,
    dep_features: BTreeMap<String, BTreeSet<String>>
}

/// The parts of a published crate's `Cargo.toml` that the index does not include.
#[derive(Debug, Deserialize)]
struct CrateManifest {
    package: ManifestPackage,
    lib: Option<ManifestLib>
}

/// The parts of a `[package]` section that build scripts and rustc need.
///
/// Fields:
/// * edition: Rust edition, 2015 if there is none.
/// * build: Path of the build script, or `false` if `build.rs` is not one.
/// * links: Native library the package links to.
/// * authors: Authors of the package.
/// * description: Short description.
/// * homepage: Website of the package.
/// * repository: Where the source code is.
/// * license: License of the package.
/// * license_file: File that contains the license.
/// * readme: Path of the readme, or whether there is one.
/// * rust_version: Oldest supported version of rustc.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", default)]
pub struct ManifestPackage {
    #[serde(default = "oldest_edition")]
    pub edition: Edition,
    pub build: Option<StringOrBool>,
    pub links: Option<String>,
    pub authors: Vec<String>,
    pub description: Option<String>,
    pub homepage: Option<String>,
    pub repository: Option<String>,
    pub license: Option<String>,
    pub license_file: Option<String>,
    pub readme: Option<StringOrBool>,
    pub rust_version: Option<String>
}

/// A setting that is either a path or can be turned on and off.
///
/// Variants:
/// * Bool: Whether to use the default path.
/// * String: Path to use.
#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum StringOrBool {
    Bool(bool),
    String(String)
}

impl ManifestPackage {
    /// Finds the build script of a package, `None` if it has none.
    ///
    /// # Parameters
    /// * root: Folder of the package.
    pub fn build_script(&self, root: &Path) -> Option<PathBuf> {
        match &self.build {
            Some(StringOrBool::String(path)) => Some(root.join(path)),
            Some(StringOrBool::Bool(false)) => None,
            _ => Some(root.join("build.rs")).filter(|path| path.is_file())
        }
    }

    /// Gets the `CARGO_PKG_*` variables, unset ones are empty like they are in cargo.
    ///
    /// # Parameters
    /// * name: Name of the package.
    /// * version: Version of the package.
    /// * root: Folder of the package.
    pub fn cargo_env(&self, name: &str, version: &Version, root: &Path) -> BTreeMap<String, String> {
        let default_readme = || {
            ["README.md", "README.txt", "README"]
                .into_iter()
                .find(|file| root.join(file).is_file())
                .map(str::to_string)
        };
        let readme = match &self.readme {
            Some(StringOrBool::String(path)) => Some(path.clone()),
            Some(StringOrBool::Bool(false)) => None,
            _ => default_readme()
        };

        [
            ("NAME", Some(name.to_string())),
            ("VERSION", Some(version.to_string())),
            ("VERSION_MAJOR", Some(version.major.to_string())),
            ("VERSION_MINOR", Some(version.minor.to_string())),
            ("VERSION_PATCH", Some(version.patch.to_string())),
            ("VERSION_PRE", Some(version.pre.to_string())),
            ("AUTHORS", Some(self.authors.join(":"))),
            ("DESCRIPTION", self.description.clone()),
            ("HOMEPAGE", self.homepage.clone()),
            ("REPOSITORY", self.repository.clone()),
            ("LICENSE", self.license.clone()),
            ("LICENSE_FILE", self.license_file.clone()),
            ("README", readme),
            ("RUST_VERSION", self.rust_version.clone())
        ]
            .into_iter()
            .map(|(key, value)| (format!("CARGO_PKG_{key}"), value.unwrap_or_default()))
            .collect()
    }
}

/// Cargo's edition for packages that do not set one.
fn oldest_edition() -> Edition { Edition::E2015 }

/// The `[lib]` section of a package.
///
/// Fields:
/// * name: Name of the crate, the name of the package if there is none.
/// * path: Root source file, `src/lib.rs` if there is none.
/// * proc_macro: Whether the library is a procedural macro.
/// * harness: Whether rustc adds a `main` that runs its tests.
/// * test: Whether its tests are run by default.
/// * bench: Whether its benchmarks are run by default.
/// * doctest: Whether the examples in its documentation are run.
/// * crate_type: Kinds of files to compile, a normal library if there are none.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct ManifestLib {
    pub name: Option<String>,
    pub path: Option<PathBuf>,
    #[serde(default, rename = "proc-macro", alias = "proc_macro")]
    pub proc_macro: bool,
    pub harness: Option<bool>,
    pub test: Option<bool>,
    pub bench: Option<bool>,
    pub doctest: Option<bool>,
    #[serde(default, rename = "crate-type", alias = "crate_type")]
    pub crate_type: Vec<String>
}

impl CargoResolver {
    /// Creates a resolver without any selected crates.
    ///
    /// # Parameters
    /// * http_client: Client to use for every download.
    /// * crates: Folder to save crates to, see `Layout::crates`.
    /// * lock: Versions to prefer.
    pub fn new(http_client: reqwest::Client, crates: VirtualFile, lock: LockFile) -> Self {
        Self {
            http_client,
            crates,
            registries: Registries::default(),
            vendored: VendoredPackages::default(),
            vendored_git: HashMap::new(),
            index: HashMap::new(),
            saved: HashSet::new(),
            use_saved: true,
            patches: Vec::new(),
            loaded_patches: Vec::new(),
            unused_patches: Vec::new(),
            selected: BTreeMap::new(),
            slots: BTreeMap::new(),
            unused_ranges: Vec::new(),
            requests: VecDeque::new(),
            shared_ranges: HashMap::new(),
            banned: HashMap::new(),
            lock,
            to_lock: BTreeSet::new()
        }
    }

    /// Changes which registries can be used, there is only crates.io without this.
    ///
    /// # Parameters
    /// * registries: Registries the user configured.
    pub fn set_registries(&mut self, registries: Registries) { self.registries = registries; }

    /// Changes the patches of the root manifest, those in the config files come from the registries.
    ///
    /// # Parameters
    /// * patches: Every entry of its `[patch]` section.
    pub fn set_patches(&mut self, patches: Vec<Patch>) { self.patches = patches; }

    /// Finds the newest version of a crate in a registry that was not yanked.
    ///
    /// Does not select it.  Misses new versions if one that matches `req` is locked.
    ///
    /// # Parameters
    /// * name: Name of the crate.
    /// * source: Registry of the crate, can be a name.
    /// * req: Range the version has to be in, `*` leaves out prereleases.
    ///
    /// # Errors
    /// * The registry is not configured, cannot be reached or does not have the crate.
    /// * No version matches the range.
    pub async fn find_newest(
        &mut self,
        name: &str,
        source: &PackageSource,
        req: &VersionReq
    ) -> anyhow::Result<CrateMetadata> {
        let key = CrateKey { name: name.to_string(), source: self.registries.find(source)? };
        self.load_index(&key, req).await?;
        self.index[&key]
            .iter()
            .filter(|entry| !entry.yanked && req.matches(&entry.vers))
            .max_by_key(|entry| &entry.vers)
            .cloned()
            .with_context(|| format!(
                "No version of {name:?} matches {req}, prereleases have to be named like {name}@1.0.0-alpha"
            ))
    }

    /// Shows a warning for every patch that the last selection does not use.
    pub fn show_unused_patches(&self) {
        for patch in &self.unused_patches {
            eprintln!(
                "warning: Patch {patch} is not used by this build, check if its version and features match \
                what the dependencies ask for"
            );
        }
    }

    /// Gets the crates that `save_lock` saves.
    pub fn to_lock(&self) -> &BTreeSet<LockedPackage> { &self.to_lock }

    /// Saves the selected versions to the lock file, if they changed.
    ///
    /// Only has crates from registries, the version of other packages is always read from their source.
    ///
    /// # Parameters
    /// * path: Lock file to write.
    /// * commits: Commits that were used of git repositories.
    ///
    /// # Errors
    /// * The lock file cannot be written.
    pub fn save_lock(&mut self, path: &Path, commits: BTreeSet<LockedCommit>) -> anyhow::Result<()> {
        self.lock.update(path, self.to_lock.clone(), commits)
    }

    /// Counts some selected packages and everything they need.
    ///
    /// # Parameters
    /// * packages: Packages to start with.
    pub fn count_packages<'a>(&'a self, packages: impl IntoIterator<Item = &'a PackageId>) -> usize {
        let mut queue = packages
            .into_iter()
            .collect::<Vec<_>>();
        let mut found = HashSet::new();
        while let Some(package) = queue.pop() {
            if !found.insert(package) { continue }
            let selected = self.selected.get(&selection_key(package));
            queue.extend(selected.into_iter().flat_map(|selected| {
                selected.dependencies.iter().map(|(_, dependency)| dependency.package())
            }));
        }
        found.len()
    }

    /// Gets the features and dependencies that `select_crates` selected for a package.
    ///
    /// # Parameters
    /// * package_id: Package from any source.
    ///
    /// # Errors
    /// * The package was not selected.
    pub fn selection(
        &self,
        package_id: &PackageId
    ) -> anyhow::Result<(BTreeSet<String>, Vec<Dependency>)> {
        let selected = self.find_selected(package_id)?;
        Ok((selected.features.clone(), selected.used_dependencies()))
    }

    /// Resolves a package from a registry into the internal `Package` representation.
    ///
    /// Downloads and unpacks the source of the crate into the local dependency store.  Its features and
    /// dependencies must already be selected by `select_crates`.
    ///
    /// # Parameters
    /// * package_id: Name and exact version of the crate to resolve.
    ///
    /// # Errors
    /// * The crate version was not selected or cannot be downloaded.
    /// * The archive does not match its checksum or cannot be unpacked.
    /// * The manifest of the crate cannot be read or parsed.
    /// * A vendored file was changed.
    pub async fn resolve(&mut self, package_id: &PackageId) -> anyhow::Result<Package> {
        let name = package_id.name();
        let version = package_id.version();

        // get the selected features and dependencies
        let selected = self.find_selected(package_id)?;
        let dependencies = selected.used_dependencies();
        let SelectedCrate { metadata, features, .. } = selected.clone();

        // determine file locations for everyting
        let mut content_hash = metadata.cksum.clone();
        let location = match self.vendored_git.get(package_id) {
            Some(folder) => Location::Directory(folder.clone()),
            None => self.registries.location(package_id.source())?
        };
        let mut dep_folder = match &location {
            Location::Directory(_) => {
                let folder = self.find_vendored(package_id, &location)?;
                let (folder, hash) = copy_vendored(&folder, name, version, |hash| self.registries.content_folder(hash))?;
                content_hash = hash;
                virtual_file(&folder)
            },
            // the checksum is only known to be one after the archive was checked
            Location::LocalRegistry(_) => virtual_file(&self.registries.content_folder(&hash_bytes(metadata.cksum.as_bytes()))),
            Location::Source(source) => self.folder(source)
        };
        if !matches!(location, Location::Directory(_)) {
            dep_folder.append(PathElement::Path(format!("{name}-{}", metadata.vers)));
        }

        // download and unpack crate
        if dep_folder.metadata().await.is_err() {
            let archive = match &location {
                Location::LocalRegistry(folder) => read_crate_archive(folder, &metadata)?,
                Location::Source(source) => {
                    let server = self.registries.server(&self.http_client, source, false).await?;
                    download_crate_archive(&self.http_client, &server, &metadata).await?
                },
                Location::Directory(_) => anyhow::bail!("Vendored package {name:?} was not copied")
            };
            extract_crate(archive, &metadata, &dep_folder).await?;
        }

        // load the manifest, using the defaults cargo has for anything it leaves out
        let source = std::path::absolute(LocalFileBackend::new()?.resolve_path(&dep_folder))?;
        let mut manifest = dep_folder.clone();
        manifest.append(PathElement::Path("Cargo.toml".into()));
        let manifest = manifest.read_string(None).await?;
        let manifest: CrateManifest = toml::from_str(&manifest).context("Failed to parse")?;
        let library = Target::library(manifest.lib.as_ref(), name, &source);
        let build_script = manifest.package.build_script(&source);
        let cargo_env = manifest.package.cargo_env(name, version, &source);

        Ok(Package::new(
            package_id.clone(),
            metadata.name,
            manifest.package.edition,
            Some(library),
            Vec::new(),
            source,
            build_script,
            metadata.links,
            content_hash,
            dependencies,
            features.into_iter().collect(),
            cargo_env
        ))
    }

    /// Checks if a package from a git repository is loaded from a vendor folder instead.
    ///
    /// # Parameters
    /// * package_id: Selected package.
    pub fn is_vendored(&self, package_id: &PackageId) -> bool { self.vendored_git.contains_key(package_id) }

    /// Finds the folder of a selected package that is vendored.
    fn find_vendored(&mut self, package_id: &PackageId, location: &Location) -> anyhow::Result<PathBuf> {
        if let Some(folder) = self.vendored_git.get(package_id) { return Ok(folder.clone()) }
        let Location::Directory(directory) = location else { anyhow::bail!("{package_id:?} is not vendored") };
        self.vendored
            .find(directory, package_id.name())?
            .into_iter()
            .find(|package| package.metadata.vers == *package_id.version())
            .map(|package| package.folder)
            .with_context(|| format!("{:?} {} is not in {directory:?}", package_id.name(), package_id.version()))
    }

    /// Selects the features and dependencies of the root package and of every crate it needs.
    ///
    /// Starts over if the selected versions conflict, and remembers which ones cannot be used together.
    /// This finds a working set in most cases, but not always, since a range that allows several
    /// incompatible versions only tries the best one.
    ///
    /// # Parameters
    /// * root: Metadata of the root package.  Local dependencies of it are the members of a workspace, so
    ///   their dev-dependencies are selected too.
    /// * requested: Features of the root package to enable.
    /// * sources: Loads the packages that are not from a registry.
    ///
    /// # Errors
    /// * The build target cannot be read from rustc.
    /// * The index of a crate cannot be downloaded.
    /// * A package from another source cannot be loaded, or has the wrong version.
    /// * Packages depend on each other in a cycle.
    /// * A requested feature does not exist.
    /// * No working set of versions was found, returns the first conflict.
    pub async fn select_crates(
        &mut self,
        root: &CrateMetadata,
        requested: &BTreeSet<String>,
        sources: &mut SourceResolvers
    ) -> anyhow::Result<(BTreeSet<String>, Vec<Dependency>)> {
        let target = BuildTarget::host().await?;
        let enabled = root
            .expand_features(requested)
            .with_context(|| format!("Failed to enable features of {:?}", root.name))?;

        // conflicts of an earlier selection may not exist anymore, for example with a newer git commit
        self.shared_ranges.clear();
        self.banned.clear();
        self.load_patches(sources).await?;

        // try again after each conflict, until there is nothing left to change
        let mut first_error = None;
        loop {
            let error = match self.try_select_crates(root, &enabled, &target, sources).await {
                Ok(dependencies) => {
                    self.to_lock = self.selected
                        .values()
                        .filter(|selected| selected.source.is_registry())
                        .map(|SelectedCrate { source, metadata, .. }| LockedPackage {
                            name: metadata.name.clone(),
                            version: metadata.vers.clone(),
                            registry: source.registry_url().map(str::to_string),
                            checksum: metadata.cksum.clone()
                        })
                        .collect();
                    self.unused_patches = self.find_unused_patches();
                    let dependencies = dependencies.into_iter().map(|(_, dependency)| dependency).collect();
                    return Ok((enabled.features, dependencies))
                },
                Err(error) => error
            };
            let Some(conflict) = error.downcast_ref::<VersionConflict>().cloned()
                else { return Err(error) };

            // a newer version may solve the conflict, so get the current index before anything else
            if self.forget_saved_index() { continue }

            // later conflicts are caused by the changes made here, so the first explains the most
            let error = first_error.take().unwrap_or(error);
            if !self.avoid_conflict(conflict) { return Err(error) }
            first_error = Some(error);
        }
    }

    /// Lists the source of every patch and of every dependency that is selected, as it is in the manifest.
    pub fn used_sources(&self) -> BTreeSet<PackageSource> {
        self.selected
            .values()
            .flat_map(|selected| {
                selected.dependencies.iter().map(|(index, _)| selected.metadata.deps[*index].source.clone())
            })
            .chain(self.active_patches().map(|patch| patch.dependency.source.clone()))
            .collect()
    }

    /// Reduces the selection to what some packages need with fewer features.
    ///
    /// Keeps the versions that `select_crates` selected, so they do not depend on which packages of a
    /// workspace are built.
    ///
    /// # Parameters
    /// * packages: Packages to keep and their requested features, which must have been part of the
    ///   earlier selection.
    /// * uses_dev: Whether these packages use their dev-dependencies.  Otherwise they and their features
    ///   are left out, every other package never uses its own.
    ///
    /// # Errors
    /// * A package was not selected, or has no feature with a requested name.
    pub fn select_features(
        &mut self,
        packages: &[(PackageId, BTreeSet<String>)],
        uses_dev: bool
    ) -> anyhow::Result<()> {
        let all = std::mem::take(&mut self.selected);
        let mut requests = packages
            .iter()
            .map(|(id, features)| (selection_key(id), features.clone()))
            .collect::<VecDeque<_>>();
        while let Some((key, features)) = requests.pop_front() {
            let full = all
                .get(&key)
                .with_context(|| format!("Package {:?} was never selected", key.0.name))?;

            // merge the requested features, skip the package if nothing changed
            let uses_dev = uses_dev && packages.iter().any(|(id, _)| selection_key(id) == key);
            let is_new = !self.selected.contains_key(&key);
            let selected = self.selected
                .entry(key)
                .or_insert_with(|| SelectedCrate::new(full.source.clone(), full.metadata.clone()));
            let old_count = selected.requested_features.len();
            selected.requested_features.extend(features);
            if !is_new && selected.requested_features.len() == old_count { continue }

            // keep the dependencies that are still used
            let enabled = full.metadata
                .expand_features(&selected.requested_features)
                .with_context(|| format!("Failed to enable features of {:?}", full.metadata.name))?;
            selected.features = enabled.features.clone();
            selected.dependencies.clear();
            for (index, dependency) in &full.dependencies {
                let dep = &full.metadata.deps[*index];
                if dep.optional && !enabled.deps.contains(&dep.name) { continue }
                if dependency.kind() == DependencyKind::Dev && !uses_dev { continue }
                let features = enabled.features_of(dep);
                let id = dependency.package().clone();
                let key = selection_key(&id);

                let mut requested = features
                    .iter()
                    .cloned()
                    .collect::<BTreeSet<_>>();
                let has_default = all
                    .get(&key)
                    .is_some_and(|selected| selected.metadata.features.contains_key("default"));
                if dep.default_features && has_default { requested.insert("default".to_string()); }
                requests.push_back((key, requested));
                let dependency = Dependency::new(
                    dependency.name().clone(),
                    dependency.crate_name().clone(),
                    id,
                    features,
                    dependency.kind()
                );
                selected.dependencies.push((*index, dependency));
            }
        }

        Ok(())
    }

    /// Selects every crate once.  Fails with a `VersionConflict` if other versions may work.
    ///
    /// A crate is visited again whenever it gains features, since those can enable dependencies.
    async fn try_select_crates(
        &mut self,
        root: &CrateMetadata,
        enabled: &EnabledFeatures,
        target: &BuildTarget,
        sources: &mut SourceResolvers
    ) -> anyhow::Result<Vec<(usize, Dependency)>> {
        self.selected.clear();
        self.slots.clear();
        self.unused_ranges.clear();
        self.requests.clear();
        let mut visited = HashSet::new();

        let root_dependencies = self
            .select_dependencies(root, enabled, target, None, false, sources)
            .await?;

        // like in cargo, the versions of dev-dependencies are always selected, so testing changes none
        let members = root_dependencies
            .iter()
            .map(|(_, dependency)| dependency.package())
            .filter(|package| matches!(package.source(), PackageSource::Local { .. }))
            .map(selection_key)
            .collect::<HashSet<_>>();
        while let Some(request) = self.requests.pop_front() {
            let selected = self.selected
                .get_mut(&request.key)
                .with_context(|| format!("Crate {:?} was never selected", request.key.0.name))?;

            // merge the requested features, skip the crate if nothing changed
            let old_count = selected.requested_features.len();
            selected.requested_features.extend(request.features);
            if request.default_features && selected.metadata.features.contains_key("default") {
                selected.requested_features.insert("default".to_string());
            }
            let gained_features = selected.requested_features.len() > old_count;
            if !visited.insert(request.key.clone()) && !gained_features { continue }

            // find out what those features enable, other versions may have different features
            let metadata = selected.metadata.clone();
            let id = (selected.key(), metadata.vers.clone());

            // only slots have other versions to try, so nothing else is to blame for a conflict
            let slot = match self.slots.contains_key(&request.key) {
                true => Some(&request.key),
                false => self.slots
                    .iter()
                    .find_map(|(key, slot)| (slot.package == request.key).then_some(key))
            };
            let culprit = slot.map(|(key, _)| (key.clone(), id.1.clone()));
            let culprit = culprit.as_ref();
            let enabled = metadata
                .expand_features(&selected.requested_features)
                .map_err(|error| VersionConflict {
                    message: format!("Failed to enable features of {:?} {}: {error}", id.0.name, id.1),
                    culprits: culprit.cloned().into_iter().collect(),
                    shared: None
                })?;
            let dependencies = self
                .select_dependencies(&metadata, &enabled, target, culprit, members.contains(&request.key), sources)
                .await
                .with_context(|| format!("Failed to select dependencies of {:?} {}", id.0.name, id.1))?;

            // save the results, replacing those of any earlier visit
            if let Some(selected) = self.selected.get_mut(&request.key) {
                selected.features = enabled.features;
                selected.dependencies = dependencies;
            }
        }

        self.check_unused_ranges()?;
        self.check_local_versions()?;
        let mut done = HashSet::new();
        for key in self.selected.keys() { self.check_cycles(key, &mut Vec::new(), &mut done)?; }
        Ok(root_dependencies)
    }

    /// Finds a selected package from any source.
    fn find_selected(&self, package_id: &PackageId) -> anyhow::Result<&SelectedCrate> {
        let (name, version) = (package_id.name(), package_id.version());
        self.selected
            .get(&selection_key(package_id))
            .filter(|selected| selected.metadata.vers == *version)
            .with_context(|| format!("Package {name:?} with version {version} was not selected"))
    }

    /// Rejects two folders that contain the same version of a package, like cargo does.
    fn check_local_versions(&self) -> anyhow::Result<()> {
        let mut folders = HashMap::new();
        for SelectedCrate { source, metadata, .. } in self.selected.values() {
            let PackageSource::Local { path } = source else { continue };
            let CrateMetadata { name, vers, .. } = metadata;
            if let Some(other) = folders.insert((name, vers), path) {
                anyhow::bail!("Local package {name:?} {vers} exists in both {other:?} and {path:?}");
            }
        }

        Ok(())
    }

    /// Checks that a package does not need itself.  `path` has the packages that lead to it, and `done`
    /// those that were already checked.
    fn check_cycles(
        &self,
        key: &(CrateKey, Compat),
        path: &mut Vec<(CrateKey, Compat)>,
        done: &mut HashSet<(CrateKey, Compat)>
    ) -> anyhow::Result<()> {
        if done.contains(key) { return Ok(()) }
        if let Some(start) = path.iter().position(|visited| visited == key) {
            let names = path[start..]
                .iter()
                .chain([key])
                .map(|(key, _)| format!("{:?}", key.name))
                .collect::<Vec<_>>();
            anyhow::bail!("Packages depend on each other in a cycle: {}", names.join(" -> "));
        }

        path.push(key.clone());
        for (_, dependency) in self.selected.get(key).into_iter().flat_map(|selected| &selected.dependencies) {
            // nothing depends on tests, so these can need the package itself
            if dependency.kind() == DependencyKind::Dev { continue }
            self.check_cycles(&selection_key(dependency.package()), path, done)?;
        }
        path.pop();
        done.insert(key.clone());
        Ok(())
    }

    /// Checks the selected versions against the dependencies for other targets, like cargo does.
    ///
    /// Only looks at crates that are selected anyway, the others are never built.
    fn check_unused_ranges(&self) -> anyhow::Result<()> {
        for UnusedRange { key: crate_key, range, dependent } in &self.unused_ranges {
            let is_selected = self.slots
                .iter()
                .any(|((key, _), slot)| key == crate_key && range.matches(&slot.version));
            if is_selected { continue }

            // the version has to work for every other target too, not only for this one
            let Some(key) = self.find_replaced(crate_key, range) else { continue };
            let slot = &self.slots[&key];
            let mut ranges = slot.ranges.clone();
            let unused_ranges = self.unused_ranges
                .iter()
                .filter(|unused| self.find_replaced(&unused.key, &unused.range).as_ref() == Some(&key))
                .map(|unused| (unused.range.clone(), unused.dependent.clone()));
            ranges.extend(unused_ranges);
            anyhow::bail!(VersionConflict {
                message: format!(
                    "Crate {:?} is needed as {range} on another target, but {} is selected",
                    crate_key.name,
                    slot.version
                ),
                culprits: dependent.iter().cloned().collect(),
                shared: Some((key, ranges))
            });
        }

        Ok(())
    }

    /// Finds the selected crate that has to change if it does not match `range`.  Returns `None` if
    /// cargo can add another version next to the selected ones.
    fn find_replaced(&self, key: &CrateKey, range: &VersionReq) -> Option<(CrateKey, Compat)> {
        let keys = self
            .entries(key)
            .filter(|entry| range.matches(&entry.vers))
            .map(|entry| (key.clone(), Compat::from(&entry.vers)))
            .collect::<BTreeSet<_>>();
        if !keys.iter().all(|key| self.slots.contains_key(key)) { return None }
        keys.into_iter().next_back()
    }

    /// Selects every dependency of a package that is used with its enabled features, and returns them with
    /// their index in the metadata.  Only members of the workspace can use their dev-dependencies.
    async fn select_dependencies(
        &mut self,
        metadata: &CrateMetadata,
        enabled: &EnabledFeatures,
        target: &BuildTarget,
        dependent: Option<&CrateVersion>,
        uses_dev: bool,
        sources: &mut SourceResolvers
    ) -> anyhow::Result<Vec<(usize, Dependency)>> {
        let mut dependencies = Vec::new();
        for (index, dep) in metadata.deps.iter().enumerate() {
            let kind = match dep.kind.as_deref() {
                Some("dev") if !uses_dev => continue,
                Some("dev") => DependencyKind::Dev,
                Some("build") => DependencyKind::Build,
                _ => DependencyKind::Normal
            };
            if dep.optional && !enabled.deps.contains(&dep.name) { continue }

            // renamed dependencies store their real name in `package`
            let source = self.registries
                .find(&dep.source)
                .with_context(|| format!("Failed to find the source of dependency {:?}", dep.name))?;
            let key = CrateKey { name: dep.package.as_ref().unwrap_or(&dep.name).clone(), source };
            if !target.matches(dep.target.as_deref())? {
                if key.source.is_registry() {
                    self.unused_ranges.push(UnusedRange {
                        key,
                        range: dep.req.clone(),
                        dependent: dependent.cloned()
                    });
                }
                continue
            }

            let features = enabled.features_of(dep);

            // only registries have versions to select from, anything else can still be patched
            let id = if key.source.is_registry() {
                self.request_crate(dep, &key, &features, dependent).await?
            } else if let Some(metadata) = self.find_source_patch(&key, &dep.req) {
                self.request_version(dep, &key, metadata, &features, dependent)?
            } else {
                self.request_source(dep, &features, sources).await?
            };
            let crate_name = dep.name.replace('-', "_");
            let dependency = Dependency::new(dep.name.clone(), crate_name, id, features, kind);
            dependencies.push((index, dependency));
        }

        Ok(dependencies)
    }

    /// Selects the package at the source of a dependency and queues its features.
    async fn request_source(
        &mut self,
        dep: &CrateDependency,
        features: &[String],
        sources: &mut SourceResolvers
    ) -> anyhow::Result<PackageId> {
        // renamed dependencies store their real name in `package`
        let name = dep.package.as_ref().unwrap_or(&dep.name);
        let SourcePackage { source, metadata } = self
            .load_source(name, &dep.source, sources)
            .await
            .with_context(|| format!("Failed to load dependency {:?}", dep.name))?;

        // no range also allows prereleases, which `*` does not match
        let version = metadata.vers.clone();
        anyhow::ensure!(
            dep.req == VersionReq::STAR || dep.req.matches(&version),
            "Dependency {:?} needs version {}, but {source:?} has version {version}",
            dep.name,
            dep.req
        );

        // select the package, then queue the features since they may enable more dependencies
        let id = PackageId::new(name.clone(), version, source.clone());
        let key = selection_key(&id);
        self.selected
            .entry(key.clone())
            .or_insert_with(|| SelectedCrate::new(source, metadata));
        self.requests.push_back(CrateRequest {
            key,
            features: features.to_vec(),
            default_features: dep.default_features
        });

        Ok(id)
    }

    /// Loads a package that is not from a registry, or its replacement in a vendor folder.
    async fn load_source(
        &mut self,
        name: &str,
        source: &PackageSource,
        sources: &mut SourceResolvers
    ) -> anyhow::Result<SourcePackage> {
        let PackageSource::Git { url, reference, .. } = source else { return sources.load(name, source).await };
        let Location::Directory(directory) = self.registries.location(source)?
            else { return sources.load(name, source).await };

        // the newest one without a checksum is from git, the folder does not say from which repository
        let package = self.vendored
            .find(&directory, name)?
            .into_iter()
            .filter(|package| package.metadata.cksum.is_empty())
            .max_by(|a, b| a.metadata.vers.cmp(&b.metadata.vers))
            .with_context(|| format!("The package {name:?} in {directory:?} is not from a git repository"))?;
        let (id, commit) = sources.locked_commit(url, reference)?;

        // path dependencies lead to other vendored packages of the same repository
        let mut metadata = package.metadata;
        for dep in &mut metadata.deps {
            if !matches!(dep.source, PackageSource::Local { .. }) { continue }
            dep.source = PackageSource::Git { url: url.clone(), reference: reference.clone(), folder: None };
        }
        let folder = package.folder.file_name().map(PathBuf::from);
        let source = PackageSource::Git { url: id, reference: GitReference::Commit(commit), folder };
        let id = PackageId::new(name.to_string(), metadata.vers.clone(), source.clone());
        self.vendored_git.insert(id, package.folder);
        Ok(SourcePackage { source, metadata })
    }

    /// Selects a version for a dependency and queues its features, sharing versions if possible.
    async fn request_crate(
        &mut self,
        dep: &CrateDependency,
        crate_key: &CrateKey,
        features: &[String],
        dependent: Option<&CrateVersion>
    ) -> anyhow::Result<PackageId> {
        let req = &dep.req;
        let name = &crate_key.name;

        // a patch that can be used is always the best version, the registry may not even have the crate
        let has_patch = self
            .find_best_version(crate_key, req)
            .is_some_and(|entry| {
                self.find_patch(crate_key, &entry.vers).is_some() && self.avoids_conflicts(crate_key, entry)
            });
        if !has_patch { self.load_index(crate_key, req).await?; }

        // share an already selected version, otherwise pick the best one
        let selected = self.slots
            .iter()
            .filter(|((key, _), slot)| key == crate_key && req.matches(&slot.version))
            .find_map(|(_, slot)| Some(&self.selected.get(&slot.package)?.metadata));
        let metadata = selected
            .or_else(|| self.find_best_version(crate_key, req))
            .ok_or_else(|| VersionConflict {
                message: format!("No usable version of {name:?} matches {req}"),
                culprits: self.find_culprits(crate_key, None, &[(req.clone(), dependent.cloned())]),
                shared: None
            })?
            .clone();
        self.request_version(dep, crate_key, metadata, features, dependent)
    }

    /// Selects a known version for a dependency, or the patch that replaces it, and queues its features.
    fn request_version(
        &mut self,
        dep: &CrateDependency,
        crate_key: &CrateKey,
        metadata: CrateMetadata,
        features: &[String],
        dependent: Option<&CrateVersion>
    ) -> anyhow::Result<PackageId> {
        let version = metadata.vers.clone();
        let patch = self
            .find_patch(crate_key, &version)
            .map(|patch| patch.source.clone());
        let id = PackageId::new(
            crate_key.name.clone(),
            version.clone(),
            patch.clone().unwrap_or_else(|| crate_key.source.clone())
        );
        let package = selection_key(&id);
        self.use_slot(crate_key, &package, &version, (dep.req.clone(), dependent.cloned()))?;

        // a patch from another registry also needs its place there
        if patch.is_some_and(|source| source.is_registry()) {
            let exact = VersionReq::parse(&format!("={version}"))?;
            self.use_slot(&package.0, &package, &version, (exact, dependent.cloned()))?;
        }

        // a published version never changes, so a new checksum means something is wrong
        let locked = self.lock.checksum(id.source(), id.name(), &version);
        anyhow::ensure!(
            locked.is_none_or(|checksum| checksum.is_empty() || checksum == metadata.cksum),
            "Checksum of {:?} {version} does not match the lock file",
            id.name()
        );

        // queue the features, they may enable more dependencies
        self.selected
            .entry(package.clone())
            .or_insert_with(|| SelectedCrate::new(id.source().clone(), metadata));
        self.requests.push_back(CrateRequest {
            key: package,
            features: features.to_vec(),
            default_features: dep.default_features
        });
        Ok(id)
    }

    /// Uses a version for its compatible range of a crate, fails if there is another one already.
    fn use_slot(
        &mut self,
        crate_key: &CrateKey,
        package: &(CrateKey, Compat),
        version: &Version,
        range: DependentRange
    ) -> anyhow::Result<()> {
        // remember every range, they are all needed to solve a conflict
        let key = (crate_key.clone(), Compat::from(version));
        let slot = self.slots
            .entry(key.clone())
            .or_insert_with(|| Slot { package: package.clone(), version: version.clone(), ranges: Vec::new() });
        if !slot.ranges.contains(&range) { slot.ranges.push(range.clone()); }

        if slot.version != *version {
            anyhow::bail!(VersionConflict {
                message: format!(
                    "Crate {:?} is needed as {}, but {} is already selected",
                    crate_key.name,
                    range.0,
                    slot.version
                ),
                culprits: range.1.into_iter().collect(),
                shared: Some((key, slot.ranges.clone()))
            });
        }
        Ok(())
    }

    /// Lists every patch that applies.  Like in cargo, config files replace the same entry of the manifest.
    fn active_patches(&self) -> impl Iterator<Item = &Patch> {
        let configured = self.registries.patches();
        let patches = self.patches
            .iter()
            .filter(|patch| !configured.iter().any(|other| other.is_same_entry(patch)));
        configured.iter().chain(patches)
    }

    /// Loads the package of every patch, so its version is known.
    async fn load_patches(&mut self, sources: &mut SourceResolvers) -> anyhow::Result<()> {
        self.loaded_patches.clear();
        let patches = self
            .active_patches()
            .cloned()
            .collect::<Vec<_>>();
        for patch in patches {
            let loaded = self
                .load_patch(&patch, sources)
                .await
                .with_context(|| format!("Failed to use patch {:?} in {:?}", patch.dependency.name, patch.file))?;
            self.loaded_patches.push(loaded);
        }
        Ok(())
    }

    /// Loads the package of a patch.
    async fn load_patch(&mut self, patch: &Patch, sources: &mut SourceResolvers) -> anyhow::Result<LoadedPatch> {
        let registry = self.registries.find_patched(&patch.target)?;
        let repository = repository_id(&patch.target).ok();
        let dep = &patch.dependency;
        let source = self.registries.find(&dep.source)?;
        let name = dep.package.as_ref().unwrap_or(&dep.name);

        // a package cannot replace itself
        let source_repository = match &source {
            PackageSource::Git { url, .. } => Some(repository_id(url)?),
            _ => None
        };
        let is_same = registry.as_ref() == Some(&source) || source_repository.is_some() && source_repository == repository;
        anyhow::ensure!(!is_same, "It points to the source that it patches, but has to point to another one");

        // only registries have several versions, prefer the locked one if a new one was published
        if source.is_registry() {
            let key = CrateKey { name: name.clone(), source: source.clone() };
            self.load_index(&key, &dep.req).await?;
            let mut matching = self.index[&key]
                .iter()
                .filter(|entry| dep.req.matches(&entry.vers))
                .collect::<Vec<_>>();
            let is_locked = |entry: &&CrateMetadata| self.lock.checksum(&source, name, &entry.vers).is_some();
            if matching.iter().any(is_locked) { matching.retain(is_locked); }
            else { matching.retain(|entry| !entry.yanked); }

            let versions = matching
                .iter()
                .map(|entry| entry.vers.to_string())
                .collect::<Vec<_>>();
            let [metadata] = matching.as_slice() else {
                anyhow::bail!(
                    "A patch needs exactly one version of {name:?} but {} matches {versions:?}, use one like \"=1.2.3\"",
                    dep.req
                )
            };
            return Ok(LoadedPatch { registry, repository, metadata: (*metadata).clone(), source })
        }

        let SourcePackage { source, metadata } = self.load_source(name, &source, sources).await?;
        anyhow::ensure!(
            dep.req == VersionReq::STAR || dep.req.matches(&metadata.vers),
            "The patch needs version {}, but {source:?} has version {}",
            dep.req,
            metadata.vers
        );
        Ok(LoadedPatch { registry, repository, source, metadata })
    }

    /// Lists the patches of a crate.
    fn patches_of<'a>(&'a self, key: &'a CrateKey) -> impl Iterator<Item = &'a LoadedPatch> {
        self.loaded_patches.iter().filter(|patch| patch.replaces(key))
    }

    /// Finds the patch that replaces a version of a crate.
    fn find_patch(&self, key: &CrateKey, version: &Version) -> Option<&LoadedPatch> {
        self.loaded_patches
            .iter()
            .find(|patch| patch.metadata.vers == *version && patch.replaces(key))
    }

    /// Finds the newest patch for a package that is not from a registry.
    fn find_source_patch(&self, key: &CrateKey, req: &VersionReq) -> Option<CrateMetadata> {
        // no range also allows prereleases, which `*` does not match
        self.patches_of(key)
            .map(|patch| &patch.metadata)
            .filter(|entry| *req == VersionReq::STAR || req.matches(&entry.vers))
            .filter(|entry| self.is_usable(key, entry))
            .max_by_key(|entry| &entry.vers)
            .cloned()
    }

    /// Lists every patch that no selected package needs.  Those for other targets are not reported.
    fn find_unused_patches(&self) -> Vec<String> {
        self.loaded_patches
            .iter()
            .filter(|patch| {
                let LoadedPatch { source, metadata, .. } = patch;
                let id = PackageId::new(metadata.name.clone(), metadata.vers.clone(), source.clone());
                let package = selection_key(&id);
                let is_selected = self.slots
                    .iter()
                    .any(|((key, _), slot)| slot.package == package && patch.replaces(key));
                let is_for_other_target = self.unused_ranges
                    .iter()
                    .any(|unused| patch.replaces(&unused.key) && unused.range.matches(&metadata.vers));
                !is_selected && !is_for_other_target
            })
            .map(|LoadedPatch { source, metadata, .. }| {
                let place = match source {
                    PackageSource::Local { path } => format!("{path:?}"),
                    PackageSource::Git { url, .. } | PackageSource::Remote { url } => format!("{url:?}"),
                    _ => "crates.io".to_string()
                };
                format!("{:?} {} from {place}", metadata.name, metadata.vers)
            })
            .collect()
    }

    /// Lists every version of a crate.  A patch replaces the published version it is for.
    fn entries<'a>(&'a self, key: &'a CrateKey) -> impl Iterator<Item = &'a CrateMetadata> {
        let published = self.index
            .get(key)
            .into_iter()
            .flatten()
            .filter(|entry| self.find_patch(key, &entry.vers).is_none());
        self.patches_of(key).map(|patch| &patch.metadata).chain(published)
    }

    /// Loads the index entries of a crate, from an earlier build if a locked version matches `req`.
    ///
    /// Published versions never change, so nothing newer is needed to select a locked one.
    async fn load_index(&mut self, key: &CrateKey, req: &VersionReq) -> anyhow::Result<()> {
        let CrateKey { name, source } = key;
        let can_use_saved = self.use_saved && self.lock.has_match(source, name, req);
        let is_loaded = self.index.contains_key(key);
        if is_loaded && (can_use_saved || !self.saved.contains(key)) { return Ok(()) }

        // names are used in paths and urls, and other registries may not check them
        anyhow::ensure!(
            !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_".contains(c)),
            "Invalid crate name {name:?}"
        );

        // a replaced registry keeps its identity, only its files are from somewhere else.  Files on this
        // machine are not saved, since they are always up to date
        let source = match self.registries.location(source)? {
            Location::Source(location) => location,
            location => {
                let entries = self
                    .read_local_index(key, &location)
                    .with_context(|| format!("Failed to find crate {name:?} in the replacement of its registry"))?;
                self.index.insert(key.clone(), entries);
                return Ok(())
            }
        };

        // use the saved file, unless it is damaged or older than the locked version
        let mut file = self.folder(&source);
        file.extend(["index", name.as_str()].map(|part| PathElement::Path(part.into())).into_iter());
        if can_use_saved
            && let Ok(body) = file.read_string(None).await
            && let Ok(entries) = parse_crate_index(key, &source, &body)
            && entries.iter().any(|entry| {
                req.matches(&entry.vers) && self.lock.checksum(&key.source, name, &entry.vers).is_some()
            })
        {
            self.index.insert(key.clone(), entries);
            self.saved.insert(key.clone());
            return Ok(())
        }

        // otherwise download it and save it for the next build
        let server = self.registries.server(&self.http_client, &source, true).await?;
        let body = server.download_index(&self.http_client, name).await?;
        let entries = parse_crate_index(key, &source, &body)?;
        if let Some(entry) = entries.iter().find(|entry| entry.name != *name) {
            anyhow::bail!("There is no crate {name:?}, did you mean {:?}?", entry.name);
        }
        save_file(&file, name, body.as_bytes()).await?;
        self.index.insert(key.clone(), entries);
        self.saved.remove(key);
        Ok(())
    }

    /// Reads the index entries of a crate from a folder that replaces its registry.
    fn read_local_index(&mut self, key: &CrateKey, location: &Location) -> anyhow::Result<Vec<CrateMetadata>> {
        match location {
            Location::Directory(folder) => Ok(self.vendored
                .find(folder, &key.name)?
                .into_iter()
                .map(|package| package.metadata)
                .collect()),
            Location::LocalRegistry(folder) => {
                let name = key.name.to_lowercase();
                let file = folder.join("index").join(index_prefix(&name)).join(&name);
                let body = std::fs::read_to_string(&file).with_context(|| format!("Failed to read {file:?}"))?;
                parse_crate_index(key, &key.source, &body)
            },
            Location::Source(source) => anyhow::bail!("{source:?} is not a folder")
        }
    }

    /// Gets the folder that the crates and index entries of a registry are saved to.
    fn folder(&self, source: &PackageSource) -> VirtualFile {
        match source {
            PackageSource::Remote { url } => self.registries.folder(url),
            _ => self.crates.clone()
        }
    }

    /// Removes every index entry of an earlier build, so they are downloaded when needed again.
    /// Returns false if there were none.
    fn forget_saved_index(&mut self) -> bool {
        self.use_saved = false;
        self.index.retain(|key, _| !self.saved.contains(key));
        let had_saved = !self.saved.is_empty();
        self.saved.clear();
        had_saved
    }

    /// Finds the newest version matching `req`, preferring ones that avoid conflicts and then patches.
    fn find_best_version<'a>(&'a self, key: &'a CrateKey, req: &VersionReq) -> Option<&'a CrateMetadata> {
        self.entries(key)
            .filter(|entry| req.matches(&entry.vers) && self.is_usable(key, entry))
            .max_by_key(|entry| {
                let is_patch = self.find_patch(key, &entry.vers).is_some();
                let is_locked = self.lock.checksum(&key.source, &key.name, &entry.vers).is_some();
                (self.avoids_conflicts(key, entry), is_patch, is_locked, &entry.vers)
            })
    }

    /// Checks if a version matches every range that caused a conflict before.
    fn avoids_conflicts(&self, key: &CrateKey, entry: &CrateMetadata) -> bool {
        self.shared_ranges
            .get(&(key.clone(), Compat::from(&entry.vers)))
            .is_none_or(|ranges| ranges.iter().all(|range| range.matches(&entry.vers)))
    }

    /// Checks if a version can be selected.  Yanked ones can only be if they are locked.
    fn is_usable(&self, key: &CrateKey, entry: &CrateMetadata) -> bool {
        let is_locked = self.lock.checksum(&key.source, &key.name, &entry.vers).is_some();
        (is_locked || !entry.yanked) && self.find_ban(key, entry).is_none()
    }

    /// Finds selected versions that a version cannot be used with, `None` if there are none.
    fn find_ban(&self, key: &CrateKey, entry: &CrateMetadata) -> Option<&BTreeSet<CrateVersion>> {
        self.banned
            .get(&(key.clone(), entry.vers.clone()))?
            .iter()
            .find(|others| {
                others.iter().all(|(key, version)| {
                    self.slots
                        .get(&(key.clone(), Compat::from(version)))
                        .is_some_and(|slot| slot.version == *version)
                })
            })
    }

    /// Finds every version of a crate that matches all `ranges`, even if it cannot be selected.
    fn find_matching<'a>(
        &'a self,
        key: &'a CrateKey,
        compat: Option<&'a Compat>,
        ranges: &'a [DependentRange]
    ) -> impl Iterator<Item = &'a CrateMetadata> {
        self.entries(key)
            .filter(move |entry| {
                compat.is_none_or(|compat| Compat::from(&entry.vers) == *compat)
                    && ranges.iter().all(|(range, _)| range.matches(&entry.vers))
            })
    }

    /// Finds the selected versions that leave no usable version of a crate: those that asked for the
    /// ranges, and those that the matching versions are banned for.
    fn find_culprits(
        &self,
        key: &CrateKey,
        compat: Option<&Compat>,
        ranges: &[DependentRange]
    ) -> BTreeSet<CrateVersion> {
        let dependents = ranges
            .iter()
            .filter_map(|(_, dependent)| dependent.as_ref());
        self.find_matching(key, compat, ranges)
            .filter_map(|entry| self.find_ban(key, entry))
            .flatten()
            .chain(dependents)
            .cloned()
            .collect()
    }

    /// Changes which versions are selected to avoid a conflict.  Returns false if that is impossible.
    ///
    /// Each call adds a new range or a new set of banned versions, so this cannot go on forever.
    fn avoid_conflict(&mut self, conflict: VersionConflict) -> bool {
        let mut culprits = conflict.culprits;
        if let Some((key, mut ranges)) = conflict.shared {
            let can_share = |ranges: &[DependentRange]| {
                self.find_matching(&key.0, Some(&key.1), ranges)
                    .any(|entry| self.is_usable(&key.0, entry))
            };

            if can_share(&ranges) {
                // prefer a version that matches every range, if that was not tried yet
                let known = self.shared_ranges.entry(key.clone()).or_default();
                let old_count = known.len();
                for (range, _) in ranges {
                    if !known.contains(&range) { known.push(range); }
                }
                if known.len() > old_count { return true }

                // the selected version is still wrong for whatever asked for another one
                let slot = self.slots.get(&key);
                culprits.extend(slot.map(|slot| (key.0, slot.version.clone())));
            } else {
                // only blame the earliest ranges that conflict, the others would be changed for nothing
                for index in (0..ranges.len()).rev() {
                    let range = ranges.remove(index);
                    if can_share(&ranges) { ranges.insert(index, range); }
                }
                culprits = self.find_culprits(&key.0, Some(&key.1), &ranges);
            }
        }

        // ban the culprits from being used together, the ranges may not matter without one of them
        self.shared_ranges.clear();
        let mut has_changed = false;
        for culprit in &culprits {
            let mut others = culprits.clone();
            others.remove(culprit);
            let known = self.banned.entry(culprit.clone()).or_default();
            if known.contains(&others) { continue }
            known.push(others);
            has_changed = true;
        }
        has_changed
    }
}

impl CrateMetadata {
    /// Gets the features to enable for the feature arguments of the command line.
    ///
    /// Leaves out features that this package does not have, other packages may have them.
    ///
    /// # Parameters
    /// * args: Feature arguments the user passed.
    pub fn requested_features(&self, args: &FeatureArgs) -> BTreeSet<String> {
        let mut requested = args.features
            .iter()
            .filter_map(|feature| self.find_feature(feature))
            .map(str::to_string)
            .collect::<BTreeSet<_>>();
        if !args.no_default_features && self.features.contains_key("default") {
            requested.insert("default".to_string());
        }

        // optional dependencies can be features too
        if args.all_features {
            let optional_deps = self.deps
                .iter()
                .map(|dep| &dep.name)
                .filter(|name| self.has_feature(name));
            requested.extend(self.features.keys().chain(optional_deps).cloned());
        }

        requested
    }

    /// Finds a feature the user asked for, either as `feature` or as `package/feature`.  Returns its name
    /// without the package, `None` if this package does not have it.
    ///
    /// # Parameters
    /// * feature: What the user asked for.
    pub fn find_feature<'a>(&self, feature: &'a str) -> Option<&'a str> {
        let name = match feature.split_once('/') {
            Some((package, name)) if package == self.name => name,
            _ => feature
        };
        self.has_feature(name).then_some(name)
    }

    /// Finds everything that is enabled by a set of requested features.
    fn expand_features(&self, requested: &BTreeSet<String>) -> anyhow::Result<EnabledFeatures> {
        let mut enabled = EnabledFeatures::default();
        let mut queue = requested
            .iter()
            .cloned()
            .collect::<Vec<_>>();

        while let Some(feature) = queue.pop() {
            if !enabled.features.insert(feature.clone()) { continue }

            // a feature without an entry is the implicit feature of an optional dependency
            let Some(values) = self.features.get(&feature) else {
                anyhow::ensure!(self.has_feature(&feature), "Feature {feature:?} does not exist");
                enabled.deps.insert(feature);
                continue
            };

            for value in values {
                if let Some(dep) = value.strip_prefix("dep:") {
                    enabled.deps.insert(dep.to_string());
                } else if let Some((dep, feature)) = value.split_once("?/") {
                    enabled.add_dep_feature(dep, feature);
                } else if let Some((dep, feature)) = value.split_once('/') {
                    enabled.deps.insert(dep.to_string());
                    enabled.add_dep_feature(dep, feature);
                    if self.has_feature(dep) { queue.push(dep.to_string()); }
                } else {
                    queue.push(value.clone());
                }
            }
        }

        Ok(enabled)
    }

    /// Checks if a feature exists.  Optional dependencies are features too, unless `dep:` is used.
    fn has_feature(&self, name: &str) -> bool {
        if self.features.contains_key(name) { return true }

        let is_optional_dep = self.deps
            .iter()
            .any(|dep| dep.optional && dep.name == name);
        let is_hidden = self.features
            .values()
            .flatten()
            .any(|value| value.strip_prefix("dep:") == Some(name));
        is_optional_dep && !is_hidden
    }
}

impl SelectedCrate {
    /// Creates a selected crate without any features or dependencies.
    fn new(source: PackageSource, metadata: CrateMetadata) -> Self {
        Self {
            source,
            metadata,
            requested_features: BTreeSet::new(),
            features: BTreeSet::new(),
            dependencies: Vec::new()
        }
    }

    /// Gets the dependencies that are used.
    fn used_dependencies(&self) -> Vec<Dependency> {
        self.dependencies
            .iter()
            .map(|(_, dependency)| dependency.clone())
            .collect()
    }

    /// Gets the name and source of the package.
    fn key(&self) -> CrateKey {
        CrateKey { name: self.metadata.name.clone(), source: self.source.clone() }
    }
}

impl LoadedPatch {
    /// Checks if this is a patch for a package.
    fn replaces(&self, key: &CrateKey) -> bool {
        if self.metadata.name != key.name { return false }
        match &key.source {
            PackageSource::Git { url, .. } =>
                self.repository.is_some() && repository_id(url).ok() == self.repository,
            source => self.registry.as_ref() == Some(source)
        }
    }
}

/// Gets the key a package is selected with.
fn selection_key(package_id: &PackageId) -> (CrateKey, Compat) {
    let source = package_id.source();
    let compat = if source.is_registry() { Compat::from(package_id.version()) } else { Compat::Source };
    (CrateKey { name: package_id.name().clone(), source: source.clone() }, compat)
}

impl EnabledFeatures {
    /// Gets the features to enable on a dependency, including those the package's own features add.
    fn features_of(&self, dep: &CrateDependency) -> Vec<String> {
        let mut features = dep.features.clone();
        features.extend(self.dep_features.get(&dep.name).into_iter().flatten().cloned());
        features
    }

    /// Enables a feature on a dependency, which only matters if the dependency is used.
    fn add_dep_feature(&mut self, dep: &str, feature: &str) {
        self.dep_features
            .entry(dep.to_string())
            .or_default()
            .insert(feature.to_string());
    }
}

/// Parses the index entries of a crate, each line describes one version.
///
/// `location` is the registry that the entries are from, which is not the one of the crate if that is
/// replaced.
fn parse_crate_index(key: &CrateKey, location: &PackageSource, body: &str) -> anyhow::Result<Vec<CrateMetadata>> {
    body.lines()
        .map(|line| {
            let mut metadata: CrateMetadata = serde_json::from_str(line)
                .with_context(|| format!("Failed to parse index entry of {:?}", key.name))?;
            metadata.features.extend(std::mem::take(&mut metadata.features2));

            // dependencies are from the same registry, unless they have another one
            for dep in &mut metadata.deps {
                dep.source = match dep.registry.take() {
                    Some(url) if registry_source(&url).is_ok_and(|source| source == *location) => key.source.clone(),
                    Some(url) => PackageSource::Remote { url },
                    None => key.source.clone()
                };
            }
            Ok(metadata)
        })
        .collect()
}

/// Downloads the `.crate` archive of a crate and checks it.  It is never saved, since other builds would
/// have to know when it can be deleted.
async fn download_crate_archive(
    http_client: &reqwest::Client,
    server: &RegistryServer,
    metadata: &CrateMetadata
) -> anyhow::Result<Vec<u8>> {
    let CrateMetadata { name, vers, cksum, .. } = metadata;
    let bytes = server.download_crate(http_client, name, vers, cksum).await?;

    // check the archive before anything uses it
    verify_checksum(&bytes, cksum)
        .with_context(|| format!("Failed to verify crate {name} v{vers}"))?;
    Ok(bytes)
}

/// Reads the `.crate` archive of a crate from a local registry and checks it.
fn read_crate_archive(folder: &Path, metadata: &CrateMetadata) -> anyhow::Result<Vec<u8>> {
    let CrateMetadata { name, vers, cksum, .. } = metadata;
    let file = folder.join(format!("{name}-{vers}.crate"));
    let bytes = std::fs::read(&file).with_context(|| format!("Failed to read {file:?}"))?;
    verify_checksum(&bytes, cksum).with_context(|| format!("Failed to verify {file:?}"))?;
    Ok(bytes)
}

/// Writes to a temporary file then renames it, so a crash never leaves half a file.
async fn save_file(file: &VirtualFile, name: &str, bytes: &[u8]) -> anyhow::Result<()> {
    let folder = file.parent()?;
    let mut temp_file = folder.clone();
    temp_file.append(PathElement::Path(format!("{name}.{}.tmp", unique_name())));
    folder.mkdirs().await?;
    temp_file.write(bytes, WriteMode::CREATE_IF_NOT_EXISTS).await?;
    temp_file.mv(file).await?;

    Ok(())
}

/// Unpacks a verified `.crate` archive into the folder of its source code.
///
/// Several builds can do this at the same time, all but the first one throw their files away.
async fn extract_crate(
    archive: Vec<u8>,
    metadata: &CrateMetadata,
    target_folder: &VirtualFile
) -> anyhow::Result<()> {
    anyhow::ensure!(target_folder.backend() == "local", "Can only unpack to local folders");
    let crate_name = format!("{}-{}", metadata.name, metadata.vers);
    let target_folder = LocalFileBackend::new()?.resolve_path(target_folder);
    let temp = temporary_path(&target_folder);

    // unpack on a blocking thread, flate2 and tar are not async
    tokio::task::spawn_blocking(move || {
        unpack_archive(&archive, &crate_name, &temp)
            .with_context(|| format!("Failed to unpack {crate_name}"))?;

        // move the finished folder into place, then remove the empty temporary folder
        move_folder(&temp.join(&crate_name), &target_folder)?;
        std::fs::remove_dir_all(&temp)
            .with_context(|| format!("Failed to remove {temp:?}"))?;

        Ok(())
    })
        .await
        .context("Unpack task failed")?
}

/// Unpacks gzipped tar `bytes` into `output`, every entry must be inside of the `root` folder.
fn unpack_archive(bytes: &[u8], root: &str, output: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(output)?;

    let mut archive = Archive::new(GzDecoder::new(bytes));
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        anyhow::ensure!(path.starts_with(root), "Unexpected file {path:?} outside of {root:?}");
        anyhow::ensure!(entry.unpack_in(output)?, "Unsafe path {path:?} in archive");
    }

    Ok(())
}

/// Checks that the SHA-256 of `bytes` matches the hex string `expected`.
fn verify_checksum(bytes: &[u8], expected: &str) -> anyhow::Result<()> {
    let actual = hash_bytes(bytes);
    anyhow::ensure!(
        actual.eq_ignore_ascii_case(expected),
        "Checksum mismatch, expected {expected} but got {actual}"
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Creates an index entry without dependencies.
    fn entry(version: Version, yanked: bool) -> CrateMetadata {
        CrateMetadata {
            name: "a".to_string(),
            vers: version,
            deps: Vec::new(),
            cksum: "sum".to_string(),
            features: HashMap::new(),
            features2: HashMap::new(),
            yanked,
            links: None
        }
    }

    /// Creates the key of a crate from crates.io.
    fn key(name: &str) -> CrateKey {
        CrateKey { name: name.to_string(), source: PackageSource::Cargo }
    }

    #[test]
    fn manifest_uses_the_defaults_of_cargo() -> anyhow::Result<()> {
        let manifest: CrateManifest = toml::from_str("[package]\nname = \"a\"")?;
        assert_eq!(manifest.package.edition, Edition::E2015);

        let manifest: CrateManifest = toml::from_str(
            "[package]\nedition = \"2021\"\nbuild = \"b/main.rs\"\n[lib]\nname = \"other\""
        )?;
        assert_eq!(manifest.package.edition, Edition::E2021);
        assert_eq!(manifest.package.build_script(Path::new("/a")), Some("/a/b/main.rs".into()));
        assert_eq!(manifest.lib.and_then(|lib| lib.name).as_deref(), Some("other"));

        // a package can turn its build script off
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let manifest: CrateManifest = toml::from_str("[package]\nbuild = false")?;
        assert_eq!(manifest.package.build_script(root), None);
        Ok(())
    }

    #[test]
    fn sets_every_package_variable() -> anyhow::Result<()> {
        let manifest: ManifestPackage = toml::from_str("authors = [\"a\", \"b\"]\nreadme = false")?;
        let env = manifest.cargo_env("x", &Version::parse("1.2.3-rc.1")?, Path::new("/a"));
        assert_eq!(env.len(), 14);
        assert_eq!(env["CARGO_PKG_VERSION_PRE"], "rc.1");
        assert_eq!(env["CARGO_PKG_AUTHORS"], "a:b");
        assert_eq!(env["CARGO_PKG_README"], "");
        Ok(())
    }

    /// Creates a dependency on a crate, `target` is a `cfg(...)` or `None`.
    fn dependency(name: &str, range: &str, target: Option<&str>) -> anyhow::Result<CrateDependency> {
        Ok(CrateDependency {
            name: name.to_string(),
            req: VersionReq::parse(range)?,
            features: Vec::new(),
            optional: false,
            default_features: true,
            target: target.map(str::to_string),
            kind: None,
            package: None,
            registry: None,
            source: PackageSource::Cargo
        })
    }

    /// Selects versions for a root package that depends on `main` and `derive`.
    ///
    /// `main` has versions 1.0.0 to 1.2.0 and pins `derive` to its own version for a target that is
    /// never used.  `derive` also has the versions 1.3.0 and 2.0.0.
    async fn select_pinned(
        dependencies: Vec<CrateDependency>
    ) -> anyhow::Result<BTreeSet<(String, String)>> {
        let mut resolver = CargoResolver::new(reqwest::Client::new(), "local://.".into(), LockFile::default());
        let mut main = Vec::new();
        let mut derive = vec![entry(Version::new(1, 3, 0), false), entry(Version::new(2, 0, 0), false)];
        for minor in 0..3 {
            let version = Version::new(1, minor, 0);
            let mut metadata = entry(version.clone(), false);
            metadata.deps = vec![dependency("derive", &format!("={version}"), Some("cfg(any())"))?];
            main.push(metadata);
            derive.push(entry(version, false));
        }
        for (name, mut entries) in [("main", main), ("derive", derive)] {
            for entry in &mut entries { entry.name = name.to_string(); }
            resolver.index.insert(key(name), entries);
        }

        let mut root = entry(Version::new(0, 1, 0), false);
        root.deps = dependencies;
        resolver
            .select_crates(&root, &BTreeSet::new(), &mut SourceResolvers::new(PathBuf::new(), &LockFile::default()))
            .await?;
        let selected = resolver.selected
            .values()
            .map(|selected| (selected.metadata.name.clone(), selected.metadata.vers.to_string()))
            .collect();
        Ok(selected)
    }

    /// Creates the expected result of `select_pinned`.
    fn versions(expected: &[(&str, &str)]) -> BTreeSet<(String, String)> {
        expected
            .iter()
            .map(|(name, version)| (name.to_string(), version.to_string()))
            .collect()
    }

    #[tokio::test]
    async fn pins_for_other_targets_limit_selected_crates() -> anyhow::Result<()> {
        // the newest `derive` has no matching `main`
        let selected = select_pinned(vec![
            dependency("derive", "1", None)?,
            dependency("main", "1", None)?
        ]).await?;
        assert_eq!(selected, versions(&[("derive", "1.2.0"), ("main", "1.2.0")]));

        // `main` has to move to an older version
        let selected = select_pinned(vec![
            dependency("derive", "=1.0.0", None)?,
            dependency("main", "1", None)?
        ]).await?;
        assert_eq!(selected, versions(&[("derive", "1.0.0"), ("main", "1.0.0")]));
        Ok(())
    }

    #[tokio::test]
    async fn pins_for_other_targets_never_add_crates() -> anyhow::Result<()> {
        // `derive` is not used at all
        let selected = select_pinned(vec![dependency("main", "1", None)?]).await?;
        assert_eq!(selected, versions(&[("main", "1.2.0")]));

        // another major version can be used next to the pinned one
        let selected = select_pinned(vec![
            dependency("derive", "2", None)?,
            dependency("main", "1", None)?
        ]).await?;
        assert_eq!(selected, versions(&[("derive", "2.0.0"), ("main", "1.2.0")]));
        Ok(())
    }

    #[tokio::test]
    async fn impossible_pins_are_an_error() -> anyhow::Result<()> {
        let error = select_pinned(vec![
            dependency("derive", "=1.3.0", None)?,
            dependency("derive", "=1.0.0", Some("cfg(any())"))?
        ]).await;
        assert!(error.is_err_and(|error| error.to_string().contains("on another target")));
        Ok(())
    }

    #[tokio::test]
    async fn conflicts_move_back_as_little_as_possible() -> anyhow::Result<()> {
        // the same shape as the releases of serde: `core` was split from `main` in 1.3.0, and every
        // version pins `derive` to its own for a target that is never used
        let unused = Some("cfg(any())");
        let mut index = BTreeMap::<&str, Vec<CrateMetadata>>::new();
        for minor in 0..6 {
            let version = Version::new(1, minor, 0);
            let pin = dependency("derive", &format!("={version}"), unused)?;
            let main = if minor < 3 {
                vec![dependency("derive", "1", None)?, pin.clone()]
            } else {
                vec![dependency("derive", "1", None)?, dependency("core", &format!("={version}"), None)?]
            };
            let mut crates = vec![("main", main), ("derive", Vec::new())];
            if minor >= 3 { crates.push(("core", vec![pin])); }

            // `json` needs `core` since 1.3.0, and limits `main` for other targets since 1.4.0
            let (name, range) = if minor < 3 { ("main", "1") } else { ("core", "1.3") };
            let mut json = vec![dependency(name, range, None)?];
            if minor >= 4 { json.push(dependency("main", "1.3", unused)?); }
            crates.push(("json", json));

            for (name, deps) in crates {
                let mut metadata = entry(version.clone(), false);
                metadata.name = name.to_string();
                metadata.deps = deps;
                index.entry(name).or_default().push(metadata);
            }
        }

        let mut resolver = CargoResolver::new(reqwest::Client::new(), "local://.".into(), LockFile::default());
        for (name, entries) in index { resolver.index.insert(key(name), entries); }

        // the second dependency is the same crate with another name
        let mut old = dependency("main-old", ">=1.0, <1.3", None)?;
        old.package = Some("main".to_string());
        let mut root = entry(Version::new(0, 1, 0), false);
        root.deps = vec![dependency("main", "1", None)?, old, dependency("json", "1", None)?];
        resolver
            .select_crates(&root, &BTreeSet::new(), &mut SourceResolvers::new(PathBuf::new(), &LockFile::default()))
            .await?;

        // `json` moves back until it works without `core`, `main` stays at the newest allowed version
        let selected = resolver.selected
            .values()
            .map(|selected| (selected.metadata.name.clone(), selected.metadata.vers.to_string()))
            .collect::<BTreeSet<_>>();
        assert_eq!(selected, versions(&[("derive", "1.2.0"), ("json", "1.2.0"), ("main", "1.2.0")]));
        Ok(())
    }

    /// Creates a resolver without network access that has version 1.1.0 of `a` locked and saved.
    fn offline_resolver(name: &str, saved: &str) -> anyhow::Result<(CargoResolver, PathBuf)> {
        let folder = std::env::temp_dir().join(format!("ingot-index-{name}-{}", std::process::id()));
        if folder.exists() { std::fs::remove_dir_all(&folder)?; }
        std::fs::create_dir_all(folder.join("index"))?;
        std::fs::write(folder.join("index/a"), saved)?;

        // nothing listens on this port, so every download fails
        let client = reqwest::Client::builder()
            .proxy(reqwest::Proxy::all("http://127.0.0.1:9")?)
            .build()?;
        let lock: LockFile = toml::from_str(
            "version = 1\n[[package]]\nname = \"a\"\nversion = \"1.1.0\"\nchecksum = \"sum\""
        )?;

        Ok((CargoResolver::new(client, crate::virtual_file(&folder), lock), folder))
    }

    /// An index file with version 1.1.0 of `a`.
    const SAVED_INDEX: &str =
        r#"{"name":"a","vers":"1.1.0","deps":[],"cksum":"sum","features":{},"yanked":false}"#;

    #[tokio::test]
    async fn saved_index_is_only_used_for_locked_versions() -> anyhow::Result<()> {
        let (mut resolver, folder) = offline_resolver("saved", SAVED_INDEX)?;
        resolver.load_index(&key("a"), &VersionReq::parse("1")?).await?;
        assert_eq!(resolver.index[&key("a")].len(), 1);

        // a range without a locked version needs the current index, even if the crate is loaded
        assert!(resolver.load_index(&key("a"), &VersionReq::parse("2")?).await.is_err());
        assert!(resolver.load_index(&key("b"), &VersionReq::parse("1")?).await.is_err());

        std::fs::remove_dir_all(&folder)?;
        Ok(())
    }

    #[tokio::test]
    async fn unusable_saved_index_is_downloaded_again() -> anyhow::Result<()> {
        let outdated = SAVED_INDEX.replace("1.1.0", "1.0.0");
        for (name, saved) in [("damaged", "garbage"), ("empty", ""), ("outdated", &outdated)] {
            let (mut resolver, folder) = offline_resolver(name, saved)?;
            assert!(resolver.load_index(&key("a"), &VersionReq::parse("1")?).await.is_err(), "{name}");
            std::fs::remove_dir_all(&folder)?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn conflicts_forget_only_the_saved_index() -> anyhow::Result<()> {
        let (mut resolver, folder) = offline_resolver("conflict", SAVED_INDEX)?;
        resolver.load_index(&key("a"), &VersionReq::parse("1")?).await?;
        resolver.index.insert(key("downloaded"), Vec::new());

        assert!(resolver.forget_saved_index());
        assert!(!resolver.index.contains_key(&key("a")));
        assert!(resolver.index.contains_key(&key("downloaded")));

        // the saved file stays unused from now on, and the next conflict is solved normally
        assert!(resolver.load_index(&key("a"), &VersionReq::parse("1")?).await.is_err());
        assert!(!resolver.forget_saved_index());

        std::fs::remove_dir_all(&folder)?;
        Ok(())
    }

    #[test]
    fn prefers_locked_versions_even_if_yanked() -> anyhow::Result<()> {
        let lock: LockFile = toml::from_str(
            "version = 1\n[[package]]\nname = \"a\"\nversion = \"1.1.0\"\nchecksum = \"sum\""
        )?;
        let mut resolver = CargoResolver::new(reqwest::Client::new(), "local://unused".into(), lock);
        let entries = vec![
            entry(Version::new(1, 1, 0), true),
            entry(Version::new(1, 2, 0), false),
            entry(Version::new(1, 3, 0), true)
        ];
        resolver.index.insert(key("a"), entries);

        let select = |range: &str| -> anyhow::Result<Option<Version>> {
            let key = key("a");
            let best = resolver.find_best_version(&key, &VersionReq::parse(range)?);
            Ok(best.map(|entry| entry.vers.clone()))
        };
        assert_eq!(select("1")?, Some(Version::new(1, 1, 0)));
        assert_eq!(select("1.2")?, Some(Version::new(1, 2, 0)));
        assert_eq!(select("1.3")?, None);
        Ok(())
    }

    #[tokio::test]
    async fn the_newest_version_is_stable_and_not_yanked() -> anyhow::Result<()> {
        let mut resolver = CargoResolver::new(reqwest::Client::new(), "local://unused".into(), LockFile::default());
        let entries = vec![
            entry(Version::new(1, 9, 0), false),
            entry(Version::new(1, 10, 0), false),
            entry(Version::new(1, 11, 0), true),
            entry(Version::parse("2.0.0-alpha")?, false)
        ];
        resolver.index.insert(key("a"), entries);

        for (range, expected) in [("*", "1.10.0"), ("~1.9", "1.9.0"), ("2.0.0-alpha", "2.0.0-alpha")] {
            let found = resolver.find_newest("a", &PackageSource::Cargo, &VersionReq::parse(range)?).await?;
            assert_eq!(found.vers.to_string(), expected);
        }
        assert!(resolver.find_newest("a", &PackageSource::Cargo, &VersionReq::parse("2")?).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn a_crate_can_be_unpacked_several_times_at_once() -> anyhow::Result<()> {
        let folder = crate::resolver::test_packages::test_folder("unpack")?;
        let mut archive = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), Default::default()));
        for index in 0..50 {
            let mut header = tar::Header::new_gnu();
            header.set_size(4);
            header.set_mode(0o644);
            archive.append_data(&mut header, format!("a-1.0.0/src/{index}.rs"), &b"test"[..])?;
        }
        let archive = archive.into_inner()?.finish()?;

        // only one of them can move its folder into place
        let metadata = entry(Version::new(1, 0, 0), false);
        let target = crate::virtual_file(&folder.join("a-1.0.0"));
        let extract = || extract_crate(archive.clone(), &metadata, &target);
        tokio::try_join!(extract(), extract(), extract(), extract())?;
        assert_eq!(std::fs::read_dir(&folder)?.count(), 1);
        assert_eq!(std::fs::read_dir(folder.join("a-1.0.0/src"))?.count(), 50);

        std::fs::remove_dir_all(&folder)?;
        Ok(())
    }

    #[tokio::test]
    async fn registries_keep_crates_with_the_same_name_apart() -> anyhow::Result<()> {
        // entries of a registry have the url of crates.io if they need a crate from there
        let other = |name: &str| CrateKey {
            name: name.to_string(),
            source: PackageSource::Remote { url: "sparse+https://example.com/".to_string() }
        };
        let dep = |registry: &str| format!(
            r#"{{"name":"a","req":"1","features":[],"optional":false,"default_features":true,"target":null,"kind":"normal"{registry}}}"#
        );
        let line = |name: &str, version: &str, deps: String| format!(
            r#"{{"name":{name:?},"vers":{version:?},"deps":[{deps}],"cksum":"{version}","features":{{}},"yanked":false}}"#
        );
        let mut resolver = CargoResolver::new(reqwest::Client::new(), "local://.".into(), LockFile::default());
        let crates_io = dep(r#","registry":"https://github.com/rust-lang/crates.io-index""#);
        for (key, body) in [
            (key("a"), line("a", "1.5.0", String::new())),
            (other("a"), line("a", "1.2.0", String::new())),
            (other("inner"), line("inner", "1.0.0", dep(""))),
            (other("outer"), line("outer", "1.0.0", crates_io))
        ] {
            let entries = parse_crate_index(&key, &key.source, &body)?;
            resolver.index.insert(key, entries);
        }

        // both versions of `a` are in the same range, but neither one replaces the other
        let mut root = entry(Version::new(0, 1, 0), false);
        for name in ["inner", "outer"] {
            let mut dependency = dependency(name, "1", None)?;
            dependency.source = other(name).source;
            root.deps.push(dependency);
        }
        let (_, dependencies) = resolver
            .select_crates(&root, &BTreeSet::new(), &mut SourceResolvers::new(PathBuf::new(), &LockFile::default()))
            .await?;
        for (dependency, version, source) in [
            (&dependencies[0], "1.2.0", &other("a").source),
            (&dependencies[1], "1.5.0", &PackageSource::Cargo)
        ] {
            let (_, needed) = resolver.selection(dependency.package())?;
            assert_eq!(needed[0].package().version().to_string(), version);
            assert_eq!(needed[0].package().source(), source);
        }

        // names of other registries cannot leave their folder
        for name in ["../a", "a/b", ""] {
            assert!(resolver.load_index(&other(name), &VersionReq::STAR).await.is_err(), "{name:?}");
        }
        Ok(())
    }

    /// Creates a dependency on a local package.
    fn local_dependency(name: &str, path: &Path) -> anyhow::Result<CrateDependency> {
        let mut dependency = dependency(name, "*", None)?;
        dependency.source = PackageSource::Local { path: path.to_path_buf() };
        Ok(dependency)
    }

    #[tokio::test]
    async fn local_packages_share_crates_with_the_rest() -> anyhow::Result<()> {
        // a local package has the name of a crate, and needs an older version of another
        let (mut resolver, folder) = offline_resolver("local", SAVED_INDEX)?;
        let folder = std::fs::canonicalize(folder)?;
        for (name, dependencies) in [
            ("main", "derive = { version = \"=1.0.0\", default-features = false, features = [\"x\"] }"),
            ("other", "main = { path = \"../main\" }\nreal = { version = \"1\", package = \"main\" }")
        ] {
            std::fs::create_dir_all(folder.join(name))?;
            std::fs::write(
                folder.join(name).join("Cargo.toml"),
                format!("[package]\nname = {name:?}\nversion = \"1.0.0\"\n[dependencies]\n{dependencies}")
            )?;
        }
        for (name, versions) in [("main", vec![5]), ("derive", vec![0, 1])] {
            let entries = versions
                .into_iter()
                .map(|minor| {
                    let mut entry = entry(Version::new(1, minor, 0), false);
                    entry.name = name.to_string();
                    entry.features = ["default", "x", "y"]
                        .map(|feature| (feature.to_string(), Vec::new()))
                        .into();
                    entry
                })
                .collect();
            resolver.index.insert(key(name), entries);
        }

        // the root package selects the newest version first
        let mut root = entry(Version::new(0, 1, 0), false);
        let mut derive = dependency("derive", "1", None)?;
        derive.features = vec!["y".to_string()];
        derive.default_features = false;
        root.deps = vec![
            derive,
            local_dependency("main", &folder.join("main"))?,
            local_dependency("other", &folder.join("main/../other"))?
        ];
        let (_, dependencies) = resolver
            .select_crates(&root, &BTreeSet::new(), &mut SourceResolvers::new(PathBuf::new(), &LockFile::default()))
            .await?;

        // everything uses the version and features that work for all of them
        let selected = resolver.selected
            .values()
            .filter(|selected| selected.source == PackageSource::Cargo)
            .map(|selected| (selected.metadata.name.as_str(), selected.metadata.vers.to_string()))
            .collect::<Vec<_>>();
        assert_eq!(selected, [("derive", "1.0.0".to_string()), ("main", "1.5.0".to_string())]);
        let (features, _) = resolver.selection(dependencies[0].package())?;
        assert_eq!(features, BTreeSet::from(["x".to_string(), "y".to_string()]));

        // `other` uses the local `main` and the crate next to each other
        let (_, other) = resolver.selection(dependencies[2].package())?;
        let main = other
            .iter()
            .map(|dependency| (dependency.name().as_str(), dependency.package().clone()))
            .collect::<BTreeMap<_, _>>();
        assert_eq!(&main["main"], dependencies[1].package());
        assert_eq!(main["real"].source(), &PackageSource::Cargo);

        // only the crates are locked
        let lock_file = folder.join("ingot.lock");
        resolver.save_lock(&lock_file, BTreeSet::new())?;
        let content = std::fs::read_to_string(&lock_file)?;
        assert_eq!(content.matches("[[package]]").count(), 2);
        assert!(!content.contains("other"));

        std::fs::remove_dir_all(&folder)?;
        Ok(())
    }
}
