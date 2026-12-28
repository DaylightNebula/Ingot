use std::{collections::{BTreeSet, HashMap}, path::{Path, PathBuf}};

use anyhow::Context;
use semver::{Version, VersionReq};

use crate::{Dependency, GitReference, Layout, LockFile, LockedPackage, Package, PackageId, PackageSource};

mod cargo;
mod credentials;
mod directory;
mod git;
mod local;
mod patch;
mod registry;
mod replacement;

pub use cargo::{CargoResolver, CrateDependency, CrateMetadata, ManifestLib, ManifestPackage, StringOrBool};
pub use credentials::{CredentialConfig, Provider, ProviderConfig, Token, TokenRequest, provider_variable, variable_name};
pub use directory::{VendoredPackages, copy_vendored};
pub use git::{GitIndex, GitResolver};
pub(crate) use git::{hide_credentials, repository_id};
pub use local::LocalResolver;
pub use patch::{Patch, load_patches};
pub use registry::{CRATES_IO_NAME, Registries, RegistryServer, index_prefix, registry_source};
pub(crate) use registry::read_config;
pub use replacement::{Location, SourceConfig, find_location};
#[cfg(test)]
pub(crate) use local::tests as test_packages;

/// Finds packages by passing them to the resolver of their source.
///
/// Fields:
/// * cargo: Resolves packages from registries, and selects the versions and features of every package.
/// * sources: Resolvers of every other source.
pub struct PackageResolver {
    cargo: CargoResolver,
    sources: SourceResolvers
}

/// Resolvers for sources that have a single version of a package instead of an index.
///
/// Fields:
/// * local: Resolves packages from local folders.
/// * git: Resolves packages from git repositories.
pub struct SourceResolvers {
    local: LocalResolver,
    git: GitResolver
}

/// A package whose source decides its version.
///
/// Fields:
/// * source: Exact location of the package.  Dependencies with an equal source share the package, so
///   it must not depend on how a manifest wrote the location.
/// * metadata: Version, features and dependencies of the package.  The sources of the dependencies
///   are passed to `SourceResolvers::load`.
#[derive(Debug, Clone)]
pub struct SourcePackage {
    pub source: PackageSource,
    pub metadata: CrateMetadata
}

impl SourceResolvers {
    /// Creates a resolver for every source except registries.
    ///
    /// # Parameters
    /// * git: Folder that repositories are saved to.
    /// * lock: Commits of git repositories to start with.
    pub fn new(git: PathBuf, lock: &LockFile) -> Self {
        Self {
            local: LocalResolver::default(),
            git: GitResolver::new(git, lock.commits().clone())
        }
    }

    /// Gets the commit of the last build for a git repository that is not needed itself, since its packages
    /// are vendored.  Returns the id of the repository and the commit.
    ///
    /// # Parameters
    /// * url: Url of the repository.
    /// * reference: Which commit is used.
    ///
    /// # Errors
    /// * The url cannot be used.
    /// * There is no commit in a lock file.
    pub fn locked_commit(&mut self, url: &str, reference: &GitReference) -> anyhow::Result<(String, String)> {
        self.git.locked_commit(url, reference)
    }

    /// Loads the package a dependency points to, so it can be part of the selection.
    ///
    /// Called every time a dependency is visited, so resolvers have to remember what they loaded.
    ///
    /// # Parameters
    /// * name: Name the package must have.
    /// * source: Location from the manifest of the dependent.
    ///
    /// # Errors
    /// * The package cannot be loaded or has another name.
    /// * The source is not supported yet.
    pub async fn load(&mut self, name: &str, source: &PackageSource) -> anyhow::Result<SourcePackage> {
        match source {
            PackageSource::Local { path } => self.local.load(name, path, None),
            PackageSource::Git { url, reference, folder } =>
                self.git.load(name, url, reference, folder.as_deref()).await,
            x => anyhow::bail!("Cannot load package {name:?}, source {x:?} is not supported yet")
        }
    }
}

impl PackageResolver {
    /// Creates a resolver for every supported source.
    ///
    /// # Parameters
    /// * layout: Folders that dependencies are saved to.
    /// * lock: Versions to prefer.
    pub fn new(layout: &Layout, lock: LockFile) -> Self {
        Self {
            sources: SourceResolvers::new(layout.git(), &lock),
            cargo: CargoResolver::new(reqwest::Client::new(), layout.crates(), lock)
        }
    }

    /// Uses the registries of a user, there is only crates.io without this.
    ///
    /// # Parameters
    /// * registries: Registries that dependencies can use.
    pub fn with_registries(mut self, registries: Registries) -> Self {
        self.cargo.set_registries(registries);
        self
    }

    /// Uses the patches of a workspace, those in the config files of cargo belong to the registries.
    ///
    /// # Parameters
    /// * patches: Patches from the root manifest, see `load_patches`.
    pub fn with_patches(mut self, patches: Vec<Patch>) -> Self {
        self.cargo.set_patches(patches);
        self
    }

    /// Finds the newest version of a crate in a registry, see `CargoResolver::find_newest`.
    ///
    /// # Parameters
    /// * name: Name of the crate.
    /// * source: Registry of the crate, can be a name.
    /// * req: Range the version has to be in.
    ///
    /// # Errors
    /// * The registry cannot be used, or has no matching version of the crate.
    pub async fn find_newest(
        &mut self,
        name: &str,
        source: &PackageSource,
        req: &VersionReq
    ) -> anyhow::Result<CrateMetadata> {
        self.cargo.find_newest(name, source, req).await
    }

    /// Selects the versions of everything a workspace needs, then the features of the chosen packages.
    ///
    /// Git dependencies start with the commit of the last build.  Only the remotes of those that the
    /// chosen packages use are asked for a newer one, and everything is selected again if there is one,
    /// since its dependencies can be different.
    ///
    /// # Parameters
    /// * members: Metadata and folder of every package in the workspace, with the features to enable.
    /// * chosen: The same for the packages to build, returns the id of each one.
    /// * uses_dev: Whether the chosen packages use their dev-dependencies.
    ///
    /// # Errors
    /// * No working set of versions and features was found, see `CargoResolver::select_crates`.
    /// * A git repository cannot be used, see `GitResolver::load`.
    pub async fn select(
        &mut self,
        members: &[(CrateMetadata, PathBuf, BTreeSet<String>)],
        chosen: &[(CrateMetadata, PathBuf, BTreeSet<String>)],
        uses_dev: bool
    ) -> anyhow::Result<Vec<PackageId>> {
        // every round asks remotes that were not asked before, so this ends once all were
        loop {
            self.sources.git.start_selection();
            if let Err(error) = self.select_versions(members).await {
                // a manifest may need something that is newer than the commits of the last build
                let unchecked = self.sources.git.unchecked_sources();
                if !self.sources.git.refresh(&unchecked).await? { return Err(error) }
                continue
            }

            let ids = self.select_features(chosen, uses_dev)?;
            let used = self.cargo.used_sources();
            if self.sources.git.refresh(&used).await? { continue }
            self.sources.git.show_commits(&used)?;
            self.cargo.show_unused_patches();
            return Ok(ids)
        }
    }

    /// Selects the versions of everything that some local packages need.
    ///
    /// # Parameters
    /// * packages: Metadata and folder of every package, with the features to enable.
    ///
    /// # Errors
    /// * No working set of versions and features was found, see `CargoResolver::select_crates`.
    async fn select_versions(
        &mut self,
        packages: &[(CrateMetadata, PathBuf, BTreeSet<String>)]
    ) -> anyhow::Result<()> {
        // the packages can depend on each other, so select them like dependencies of a package
        let deps = packages
            .iter()
            .map(|(metadata, folder, features)| CrateDependency {
                name: metadata.name.clone(),
                req: VersionReq::STAR,
                features: features.iter().cloned().collect(),
                optional: false,
                default_features: false,
                target: None,
                kind: None,
                package: None,
                registry: None,
                source: PackageSource::Local { path: folder.clone() }
            })
            .collect();
        let root = CrateMetadata {
            name: "workspace".to_string(),
            vers: Version::new(0, 0, 0),
            deps,
            cksum: String::new(),
            features: HashMap::new(),
            features2: HashMap::new(),
            yanked: false,
            links: None
        };
        self.cargo.select_crates(&root, &BTreeSet::new(), &mut self.sources).await?;
        Ok(())
    }

    /// Reduces the selection to some of the packages passed to `select_versions`, without changing any
    /// version.  Features are only combined between what these packages need.
    ///
    /// # Parameters
    /// * packages: Metadata and folder of every package, with the features to enable.
    /// * uses_dev: Whether these packages use their dev-dependencies.
    ///
    /// # Errors
    /// * A package was not selected before.
    fn select_features(
        &mut self,
        packages: &[(CrateMetadata, PathBuf, BTreeSet<String>)],
        uses_dev: bool
    ) -> anyhow::Result<Vec<PackageId>> {
        let mut requests = Vec::new();
        for (metadata, folder, features) in packages {
            let SourcePackage { source, metadata } = self.sources.local.load(&metadata.name, folder, None)?;
            requests.push((PackageId::new(metadata.name, metadata.vers, source), features.clone()));
        }
        self.cargo.select_features(&requests, uses_dev)?;
        Ok(requests.into_iter().map(|(id, _)| id).collect())
    }

    /// Gets the features and dependencies that were selected for a package.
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
        self.cargo.selection(package_id)
    }

    /// Gets the crates that `save_lock` saves.
    pub fn to_lock(&self) -> &BTreeSet<LockedPackage> { self.cargo.to_lock() }

    /// Saves the selected versions and commits to the lock file, if they changed.
    ///
    /// # Parameters
    /// * path: Lock file to write.
    ///
    /// # Errors
    /// * The lock file cannot be written.
    pub fn save_lock(&mut self, path: &Path) -> anyhow::Result<()> {
        self.cargo.save_lock(path, self.sources.git.used_commits())
    }

    /// Counts some selected packages and everything they need.
    ///
    /// # Parameters
    /// * packages: Packages to start with.
    pub fn count_packages<'a>(&'a self, packages: impl IntoIterator<Item = &'a PackageId>) -> usize {
        self.cargo.count_packages(packages)
    }

    /// Loads a package the user chose, with every crate it has.
    ///
    /// # Parameters
    /// * package_id: Local package, must already be selected.
    ///
    /// # Errors
    /// * The package is not local.
    /// * One of its crates is not configured correctly, or it has none.
    pub fn resolve_root(&self, package_id: &PackageId) -> anyhow::Result<Package> {
        let PackageSource::Local { path } = package_id.source()
            else { anyhow::bail!("Package {:?} is not local", package_id.name()) };
        let (features, dependencies) = self.cargo.selection(package_id)?;
        self.sources.local.resolve_root(package_id, path, features, dependencies)
    }

    /// Loads a package into the local dependency store.
    ///
    /// # Parameters
    /// * package_id: Package to load, must already be selected.
    ///
    /// # Errors
    /// * The package cannot be loaded from its source.
    /// * The source of the package is not supported yet.
    pub async fn resolve(&mut self, package_id: &PackageId) -> anyhow::Result<Package> {
        match package_id.source() {
            PackageSource::Cargo | PackageSource::Remote { .. } => self.cargo.resolve(package_id).await,
            PackageSource::Local { path } => {
                let (features, dependencies) = self.cargo.selection(package_id)?;
                self.sources.local.resolve(package_id, path, features, dependencies)
            },
            PackageSource::Git { .. } if self.cargo.is_vendored(package_id) => self.cargo.resolve(package_id).await,
            PackageSource::Git { .. } => {
                let (features, dependencies) = self.cargo.selection(package_id)?;
                self.sources.git.resolve(package_id, features, dependencies)
            },
            x => anyhow::bail!("No resolution method for source {x:?}")
        }
        .with_context(|| format!("Failed to resolve {:?} {}", package_id.name(), package_id.version()))
    }
}
