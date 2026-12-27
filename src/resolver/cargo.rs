use std::{collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque}, fmt, path::{Path, PathBuf}};

use anyhow::Context;
use flate2::read::GzDecoder;
use nebfs::{File, LocalFileBackend, PathElement, VirtualFile, WriteMode};
use semver::{Version, VersionReq};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tar::Archive;

use crate::{BuildTarget, Dependency, DependencyKind, Edition, FeatureArgs, Package, PackageId, PackageSource, PackageType};

/// Selects crates from crates.io and loads them into the local dependency store.
///
/// Fields:
/// * http_client: Client used for every download.
/// * local_dep_store: Folder that crates are saved to.
/// * index: Index entries downloaded so far, by crate name.
/// * selected: Selected crates, with at most one version per compatible range.
/// * requests: Requests whose features and dependencies still need to be selected.
/// * shared_ranges: Ranges that caused a conflict, versions matching all of them are preferred.
/// * banned: Versions that caused a conflict and cannot be selected.
pub struct CargoResolver {
    http_client: reqwest::Client,
    local_dep_store: VirtualFile,
    index: HashMap<String, Vec<CrateMetadata>>,
    selected: BTreeMap<(String, Compat), SelectedCrate>,
    requests: VecDeque<CrateRequest>,
    shared_ranges: HashMap<(String, Compat), Vec<VersionReq>>,
    banned: HashSet<(String, Version)>
}

/// Metadata of one published version of a crate, as stored in the crates.io index.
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

/// A dependency listed in the crates.io index.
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
/// * source: Where the dependency comes from, always crates.io for published crates.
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
    #[serde(skip)]
    pub source: PackageSource
}

/// A semver compatible range, versions in the same one can replace each other.
///
/// Variants:
/// * Major: Every `x.*.*` version, for `x` above 0.
/// * Minor: Every `0.x.*` version, for `x` above 0.
/// * Patch: Only version `0.0.x`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Compat {
    Major(u64),
    Minor(u64),
    Patch(u64)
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
/// * metadata: Index entry of the selected version.
/// * ranges: Every range that dependents asked for.
/// * requested_features: Features that dependents asked for.
/// * features: Every enabled feature, including those enabled by other features.
/// * dependencies: Dependencies that are used with these features on this target.
#[derive(Debug, Clone)]
struct SelectedCrate {
    metadata: CrateMetadata,
    ranges: Vec<VersionReq>,
    requested_features: BTreeSet<String>,
    features: BTreeSet<String>,
    dependencies: Vec<Dependency>
}

/// Features that a dependent needs from a selected crate.
///
/// Fields:
/// * key: Name and range of the selected crate.
/// * features: Features to enable.
/// * default_features: Whether to enable the default features.
#[derive(Debug)]
struct CrateRequest {
    key: (String, Compat),
    features: Vec<String>,
    default_features: bool
}

/// A set of selected versions that cannot work, another set has to be tried.
///
/// Fields:
/// * message: What went wrong.
/// * culprit: Crate version to avoid, `None` if the root package is at fault.
/// * shared: Crate that is needed in several ranges, and those ranges.
#[derive(Debug, Clone)]
struct VersionConflict {
    message: String,
    culprit: Option<(String, Version)>,
    shared: Option<((String, Compat), Vec<VersionReq>)>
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

/// The `[package]` section of a published crate.
#[derive(Debug, Deserialize)]
struct ManifestPackage {
    #[serde(default)]
    edition: Edition
}

/// The `[lib]` section of a published crate.
#[derive(Debug, Default, Deserialize)]
struct ManifestLib {
    path: Option<PathBuf>,
    #[serde(default, rename = "proc-macro", alias = "proc_macro")]
    proc_macro: bool
}

impl CargoResolver {
    /// Creates a resolver without any selected crates.
    ///
    /// # Parameters
    /// * http_client: Client to use for every download.
    /// * local_dep_store: Folder to save crates to.
    pub fn new(http_client: reqwest::Client, local_dep_store: VirtualFile) -> Self {
        Self {
            http_client,
            local_dep_store,
            index: HashMap::new(),
            selected: BTreeMap::new(),
            requests: VecDeque::new(),
            shared_ranges: HashMap::new(),
            banned: HashSet::new()
        }
    }

    /// Counts the crates selected by `select_crates`.
    pub fn selected_count(&self) -> usize { self.selected.len() }

    /// Resolves a crates.io package into the internal `Package` representation.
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
    pub async fn resolve(&self, package_id: &PackageId) -> anyhow::Result<Package> {
        let name = package_id.name();
        let version = package_id.version();

        // get the selected features and dependencies
        let SelectedCrate { metadata, features, dependencies, .. } = self.selected
            .get(&(name.clone(), Compat::from(version)))
            .filter(|selected| selected.metadata.vers == *version)
            .with_context(|| format!("Crate {name:?} with version {version} was not selected"))?
            .clone();

        // determine file locations for everyting
        let mut cargo_folder = self.local_dep_store.clone();
        let crate_file_name = format!("{}-{}.crate", name, metadata.vers);
        let dep_folder_name = format!("{}-{}", name, metadata.vers);
        cargo_folder.append(PathElement::Path("cargo".into()));
        let mut archive = cargo_folder.clone();
        archive.append(PathElement::Path(crate_file_name.clone()));
        let mut dep_folder = cargo_folder.clone();
        dep_folder.append(PathElement::Path(dep_folder_name));

        // download and unpack crate
        if dep_folder.metadata().await.is_err() {
            download_crate_archive(&self.http_client, &metadata, &archive, &crate_file_name).await?;
            extract_crate(&archive, &metadata, &dep_folder).await?;
            archive.delete().await?;
        }

        // load the manifest, using the defaults cargo has for anything it leaves out
        let source = LocalFileBackend::new()?.resolve_path(&dep_folder);
        let mut manifest = dep_folder.clone();
        manifest.append(PathElement::Path("Cargo.toml".into()));
        let manifest = manifest.read_string(None).await?;
        let manifest: CrateManifest = toml::from_str(&manifest).context("Failed to parse")?;
        let lib = manifest.lib.unwrap_or_default();
        let package_type = if lib.proc_macro { PackageType::ProcMacro } else { PackageType::Lib };
        let lib_root = source.join(lib.path.unwrap_or_else(|| "src/lib.rs".into()));

        Ok(Package::new(
            package_id.clone(),
            metadata.name,
            manifest.package.edition,
            package_type,
            lib_root,
            None, // todo read and exec build scripts
            metadata.links,
            metadata.cksum,
            dependencies,
            features.into_iter().collect()
        ))
    }

    /// Selects the features and dependencies of the root package and of every crate it needs.
    ///
    /// Starts over with other versions if the selected ones conflict.  This finds a working set in
    /// most cases, but not always, since only one crate is blamed for each conflict.
    ///
    /// # Parameters
    /// * root: Metadata of the root package.
    /// * requested: Features of the root package to enable.
    ///
    /// # Errors
    /// * The build target cannot be read from rustc.
    /// * The index of a crate cannot be downloaded.
    /// * A requested feature does not exist.
    /// * No working set of versions was found, returns the first conflict.
    pub async fn select_crates(
        &mut self,
        root: &CrateMetadata,
        requested: &BTreeSet<String>
    ) -> anyhow::Result<(BTreeSet<String>, Vec<Dependency>)> {
        let target = BuildTarget::host().await?;
        let enabled = root
            .expand_features(requested)
            .with_context(|| format!("Failed to enable features of {:?}", root.name))?;

        // try again after each conflict, until there is nothing left to change
        let mut first_error = None;
        loop {
            let error = match self.try_select_crates(root, &enabled, &target).await {
                Ok(dependencies) => return Ok((enabled.features, dependencies)),
                Err(error) => error
            };
            let Some(conflict) = error.downcast_ref::<VersionConflict>().cloned()
                else { return Err(error) };

            // later conflicts are caused by the changes made here, so the first explains the most
            let error = first_error.take().unwrap_or(error);
            if !self.avoid_conflict(conflict) { return Err(error) }
            first_error = Some(error);
        }
    }

    /// Selects every crate once.  Fails with a `VersionConflict` if other versions may work.
    ///
    /// A crate is visited again whenever it gains features, since those can enable dependencies.
    async fn try_select_crates(
        &mut self,
        root: &CrateMetadata,
        enabled: &EnabledFeatures,
        target: &BuildTarget
    ) -> anyhow::Result<Vec<Dependency>> {
        self.selected.clear();
        self.requests.clear();
        let mut visited = HashSet::new();

        let root_dependencies = self.select_dependencies(root, enabled, target, None).await?;
        while let Some(request) = self.requests.pop_front() {
            let selected = self.selected
                .get_mut(&request.key)
                .with_context(|| format!("Crate {:?} was never selected", request.key.0))?;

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
            let id = (metadata.name.clone(), metadata.vers.clone());
            let enabled = metadata
                .expand_features(&selected.requested_features)
                .map_err(|error| VersionConflict {
                    message: format!("Failed to enable features of {:?} {}: {error}", id.0, id.1),
                    culprit: Some(id.clone()),
                    shared: None
                })?;
            let dependencies = self
                .select_dependencies(&metadata, &enabled, target, Some(&id))
                .await
                .with_context(|| format!("Failed to select dependencies of {:?} {}", id.0, id.1))?;

            // save the results, replacing those of any earlier visit
            if let Some(selected) = self.selected.get_mut(&request.key) {
                selected.features = enabled.features;
                selected.dependencies = dependencies;
            }
        }

        Ok(root_dependencies)
    }

    /// Selects every dependency of a package that is used with its enabled features.
    async fn select_dependencies(
        &mut self,
        metadata: &CrateMetadata,
        enabled: &EnabledFeatures,
        target: &BuildTarget,
        dependent: Option<&(String, Version)>
    ) -> anyhow::Result<Vec<Dependency>> {
        let mut dependencies = Vec::new();
        for dep in &metadata.deps {
            // todo use the dev dependencies of the root package for tests
            let kind = match dep.kind.as_deref() {
                Some("dev") => continue,
                Some("build") => DependencyKind::Build,
                _ => DependencyKind::Normal
            };
            if dep.optional && !enabled.deps.contains(&dep.name) { continue }
            if !target.matches(dep.target.as_deref())? { continue }

            // add the features that this package's own features enable on the dependency
            let mut features = dep.features.clone();
            features.extend(enabled.dep_features.get(&dep.name).into_iter().flatten().cloned());

            // only crates.io has versions to select from
            let version = if dep.source == PackageSource::Cargo {
                self.request_crate(dep, &features, dependent).await?
            } else { Version::new(0, 0, 0) };

            // renamed dependencies store their real name in `package`
            let name = dep.package.as_ref().unwrap_or(&dep.name);
            let id = PackageId::new(name.clone(), version, dep.source.clone());
            dependencies.push(Dependency::new(dep.name.clone(), id, features, kind));
        }

        Ok(dependencies)
    }

    /// Selects a version for a dependency and queues its features, sharing versions if possible.
    async fn request_crate(
        &mut self,
        dep: &CrateDependency,
        features: &[String],
        dependent: Option<&(String, Version)>
    ) -> anyhow::Result<Version> {
        let CrateDependency { req, default_features, .. } = dep;
        let name = dep.package.as_ref().unwrap_or(&dep.name);
        if !self.index.contains_key(name) {
            let entries = download_crate_index(&self.http_client, name).await?;
            self.index.insert(name.clone(), entries);
        }

        // share an already selected version, otherwise pick the best one
        let selected = self.selected
            .values()
            .map(|selected| &selected.metadata)
            .find(|metadata| metadata.name == *name && req.matches(&metadata.vers));
        let metadata = selected
            .or_else(|| self.find_best_version(name, req))
            .ok_or_else(|| VersionConflict {
                message: format!("No usable version of {name:?} matches {req}"),
                culprit: dependent.cloned(),
                shared: None
            })?
            .clone();
        let version = metadata.vers.clone();
        let key = (name.clone(), Compat::from(&version));

        // remember every range, they are all needed to solve a conflict
        let selected = self.selected
            .entry(key.clone())
            .or_insert_with(|| SelectedCrate::new(metadata));
        if !selected.ranges.contains(req) { selected.ranges.push(req.clone()); }
        if selected.metadata.vers != version {
            anyhow::bail!(VersionConflict {
                message: format!(
                    "Crate {name:?} is needed as {req}, but {} is already selected",
                    selected.metadata.vers
                ),
                culprit: dependent.cloned(),
                shared: Some((key, selected.ranges.clone()))
            });
        }

        // queue the features, they may enable more dependencies
        self.requests.push_back(CrateRequest {
            key,
            features: features.to_vec(),
            default_features: *default_features
        });

        Ok(version)
    }

    /// Finds the newest version matching `req`, preferring ones that avoid conflicts.
    fn find_best_version(&self, name: &str, req: &VersionReq) -> Option<&CrateMetadata> {
        self.index
            .get(name)?
            .iter()
            .filter(|entry| req.matches(&entry.vers) && self.is_usable(entry))
            .max_by_key(|entry| {
                let avoids_conflicts = self.shared_ranges
                    .get(&(entry.name.clone(), Compat::from(&entry.vers)))
                    .is_none_or(|ranges| ranges.iter().all(|range| range.matches(&entry.vers)));
                (avoids_conflicts, &entry.vers)
            })
    }

    /// Checks if a version can be selected, it cannot if it was yanked or banned.
    fn is_usable(&self, entry: &CrateMetadata) -> bool {
        !entry.yanked && !self.banned.contains(&(entry.name.clone(), entry.vers.clone()))
    }

    /// Changes which versions are selected to avoid a conflict.  Returns false if that is impossible.
    fn avoid_conflict(&mut self, conflict: VersionConflict) -> bool {
        // prefer a version that matches every range, if there is one and it was not tried yet
        if let Some((key, ranges)) = conflict.shared {
            let can_share = self.index
                .get(&key.0)
                .into_iter()
                .flatten()
                .filter(|entry| Compat::from(&entry.vers) == key.1 && self.is_usable(entry))
                .any(|entry| ranges.iter().all(|range| range.matches(&entry.vers)));
            let known = self.shared_ranges.entry(key).or_default();
            let old_count = known.len();
            for range in ranges {
                if !known.contains(&range) { known.push(range); }
            }
            if can_share && known.len() > old_count { return true }
        }

        // otherwise avoid the version that caused it, the ranges may not matter without it
        let Some(culprit) = conflict.culprit else { return false };
        self.shared_ranges.clear();
        self.banned.insert(culprit)
    }
}

impl CrateMetadata {
    /// Gets the features to enable for the feature arguments of the command line.
    ///
    /// # Parameters
    /// * args: Feature arguments the user passed.
    pub fn requested_features(&self, args: &FeatureArgs) -> BTreeSet<String> {
        let mut requested = args.features
            .iter()
            .cloned()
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
    fn new(metadata: CrateMetadata) -> Self {
        Self {
            metadata,
            ranges: Vec::new(),
            requested_features: BTreeSet::new(),
            features: BTreeSet::new(),
            dependencies: Vec::new()
        }
    }
}

impl EnabledFeatures {
    /// Enables a feature on a dependency, which only matters if the dependency is used.
    fn add_dep_feature(&mut self, dep: &str, feature: &str) {
        self.dep_features
            .entry(dep.to_string())
            .or_default()
            .insert(feature.to_string());
    }
}

/// Downloads the index entries of every published version of a crate.
async fn download_crate_index(
    http_client: &reqwest::Client,
    name: &str
) -> anyhow::Result<Vec<CrateMetadata>> {
    anyhow::ensure!(!name.is_empty() && name.is_ascii(), "Invalid crate name {name:?}");

    // determine index crates io url
    let lower = name.to_lowercase();
    let index_path = match lower.len() {
        1 => format!("1/{lower}"),
        2 => format!("2/{lower}"),
        3 => format!("3/{}/{lower}", &lower[..1]),
        _ => format!("{}/{}/{lower}", &lower[..2], &lower[2..4])
    };
    let url = format!("https://index.crates.io/{index_path}");

    // download the index file
    let body = http_client
        .get(&url)
        .send()
        .await
        .with_context(|| format!("Failed to request crate index from {url:?}"))?
        .error_for_status()
        .with_context(|| format!("Failed to find crate {name:?}"))?
        .text()
        .await
        .with_context(|| format!("Failed to read response from {url:?}"))?;

    // each line describes one version
    body.lines()
        .map(|line| {
            let mut metadata: CrateMetadata = serde_json::from_str(line)
                .with_context(|| format!("Failed to parse index entry of {name:?}"))?;
            metadata.features.extend(std::mem::take(&mut metadata.features2));
            Ok(metadata)
        })
        .collect()
}

/// Downloads the `.crate` archive of a crate into the local dependency store.
async fn download_crate_archive(
    http_client: &reqwest::Client,
    metadata: &CrateMetadata,
    file: &VirtualFile,
    file_name: &str
) -> anyhow::Result<()> {
    let CrateMetadata { name, vers, cksum, .. } = metadata;

    // reuse an earlier download if it is still intact
    if file.metadata().await.is_ok() {
        let existing = file.read(None).await?;
        if verify_checksum(&existing, cksum).is_ok() { return Ok(()) }
    }

    // download the archive
    let url = format!("https://static.crates.io/crates/{name}/{file_name}");
    let bytes = http_client
        .get(&url)
        .send()
        .await
        .with_context(|| format!("Failed to request {url:?}"))?
        .error_for_status()
        .with_context(|| format!("Failed to download crate {name} v{vers}"))?
        .bytes()
        .await
        .with_context(|| format!("Failed to read response from {url:?}"))?;

    // check the archive before anything is saved
    verify_checksum(&bytes, cksum)
        .with_context(|| format!("Failed to verify crate {name} v{vers}"))?;

    // write to a temporary file then rename, so a crash never leaves half an archive at `file`
    let folder = file.parent()?;
    let mut temp_file = folder.clone();
    temp_file.append(PathElement::Path(format!("{file_name}.{}.tmp", std::process::id())));
    folder.mkdirs().await?;
    temp_file.write(&bytes, WriteMode::CREATE_IF_NOT_EXISTS).await?;
    temp_file.mv(&file).await?;

    Ok(())
}

/// Unpacks a verified `.crate` archive next to it and returns the folder of its source code.
async fn extract_crate(
    archive: &VirtualFile,
    metadata: &CrateMetadata,
    target_folder: &VirtualFile
) -> anyhow::Result<()> {
    anyhow::ensure!(archive.backend() == "local", "Can only unpack to local folders");

    // find the folders to unpack into
    let crate_name = format!("{}-{}", metadata.name, metadata.vers);
    let target_folder = LocalFileBackend::new()?.resolve_path(&target_folder);
    let temp = target_folder
        .parent()
        .context("Attempting to store to target folder that is at root of file system")?
        .join(format!("{crate_name}.{}.tmp", std::process::id()));

    // the output is only renamed into place once complete, so if it exists it can be reused
    if target_folder.is_dir() { return Ok(()) }

    // unpack on a blocking thread, flate2 and tar are not async
    let bytes = archive.read(None).await?;
    tokio::task::spawn_blocking(move || {
        unpack_archive(&bytes, &crate_name, &temp)
            .with_context(|| format!("Failed to unpack {crate_name}"))?;

        // move the finished folder into place, then remove the empty temporary folder
        std::fs::rename(temp.join(&crate_name), &target_folder)
            .with_context(|| format!("Failed to move {crate_name} to {target_folder:?}"))?;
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
    let actual = Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    anyhow::ensure!(
        actual.eq_ignore_ascii_case(expected),
        "Checksum mismatch, expected {expected} but got {actual}"
    );

    Ok(())
}
