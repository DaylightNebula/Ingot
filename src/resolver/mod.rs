use std::{collections::BTreeSet, path::Path};

use nebfs::VirtualFile;

use crate::{Dependency, LockFile, Package, PackageId, PackageSource};

mod cargo;

pub use cargo::{CargoResolver, CrateDependency, CrateMetadata, ManifestPackage, StringOrBool};

/// Finds packages by passing them to the resolver of their source.
///
/// Fields:
/// * cargo: Resolves packages from crates.io.
pub struct PackageResolver {
    cargo: CargoResolver
}

impl PackageResolver {
    /// Creates a resolver for every supported source.
    ///
    /// # Parameters
    /// * local_dep_store: Folder that dependencies are saved to.
    /// * lock: Versions to prefer.
    pub fn new(local_dep_store: VirtualFile, lock: LockFile) -> Self {
        Self {
            cargo: CargoResolver::new(reqwest::Client::new(), local_dep_store, lock)
        }
    }

    /// Selects the features and dependencies of the root package and of everything it needs.
    ///
    /// # Parameters
    /// * root: Metadata of the root package.
    /// * requested: Features of the root package to enable.
    ///
    /// # Errors
    /// * No working set of versions and features was found, see `CargoResolver::select_crates`.
    pub async fn select_dependencies(
        &mut self,
        root: &CrateMetadata,
        requested: &BTreeSet<String>
    ) -> anyhow::Result<(BTreeSet<String>, Vec<Dependency>)> {
        self.cargo.select_crates(root, requested).await
    }

    /// Saves the selected versions to the lock file, if they changed.
    ///
    /// # Parameters
    /// * path: Lock file to write.
    ///
    /// # Errors
    /// * The lock file cannot be written.
    pub fn save_lock(&mut self, path: &Path) -> anyhow::Result<()> { self.cargo.save_lock(path) }

    /// Counts every package selected by `select_dependencies`, without the root package.
    pub fn package_count(&self) -> usize { self.cargo.selected_count() }

    /// Loads a package into the local dependency store.
    ///
    /// # Parameters
    /// * package_id: Package to load, must already be selected.
    ///
    /// # Errors
    /// * The package cannot be loaded from its source.
    ///
    /// # Panics
    /// * The source of the package is not supported yet.
    pub async fn resolve(&mut self, package_id: &PackageId) -> anyhow::Result<Package> {
        match package_id.source() {
            PackageSource::Cargo => self.cargo.resolve(package_id).await,
            x => todo!("No resolution method for source {x:?}")
        }
    }
}
