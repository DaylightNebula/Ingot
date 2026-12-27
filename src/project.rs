use std::collections::{HashMap, HashSet};

use anyhow::Context;
use getset::Getters;
use nebfs::{LocalFileBackend, VirtualFile};

use crate::{Config, FeatureArgs, Package, PackageId, PackageSource, PackageType, PackageResolver, hash_bytes};

#[derive(Debug, Getters)]
pub struct Project {
    #[getset(get = "pub")]
    root: Package,
    #[getset(get = "pub")]
    unresolved: HashSet<PackageId>,
    #[getset(get = "pub")]
    packages: HashMap<PackageId, Package>
}

impl Project {
    pub fn new(root: Package) -> Self {
        let unresolved = root.dependencies()
            .iter()
            .map(|a| a.package().clone())
            .collect();

        Self {
            root,
            unresolved,
            packages: HashMap::default()
        }
    }

    /// Creates a project from its config and selects the version and features of every crate it uses.
    ///
    /// # Parameters
    /// * config: Parsed config of the root package.
    /// * root_folder: Folder of the root package.
    /// * features: Features of the root package to enable.
    /// * resolver: Selects the crates, needed again to resolve the project.
    ///
    /// # Errors
    /// * `root_folder` is not local, or has neither a `src/main.rs` nor a `src/lib.rs`.
    /// * A dependency uses a custom repository, these are not supported yet.
    /// * No set of crate versions and features satisfies the dependencies.
    pub async fn from_config(
        config: &Config,
        root_folder: &VirtualFile,
        features: &FeatureArgs,
        resolver: &mut PackageResolver
    ) -> anyhow::Result<Project> {
        let name = config.package().name();

        // reject anything we cannot resolve yet
        anyhow::ensure!(
            root_folder.backend() == "local",
            "Cannot resolve package {name:?}, only local packages are supported"
        );

        // find the package root and the files that define how it is built
        let root = std::path::absolute(LocalFileBackend::new()?.resolve_path(&root_folder))?;
        let main_root = root.join("src/main.rs");
        let lib_root = root.join("src/lib.rs");
        let manifest = config.package().manifest();
        let build_script = manifest.build_script(&root);

        // resolve lib root based on if main root or lib root exists
        // todo get package type from config for libs
        let (root_path, package_type) =
            if main_root.metadata().is_ok() { (main_root, PackageType::Bin) }
            else if lib_root.metadata().is_ok() { (lib_root, PackageType::Lib) }
            else { anyhow::bail!("Failed to find lib.rs or main.rs file") };

        // build the package id
        let version = config.package().version().clone();
        let id = PackageId::new(name.clone(), version, PackageSource::Local { path: root.clone() });

        // select the features and dependencies
        let metadata = config.to_crate_metadata()?;
        let requested = metadata.requested_features(features);
        let (features, deps) = resolver.select_dependencies(&metadata, &requested).await?;

        // the source files are tracked while compiling, so only the manifest is hashed here
        let content = tokio::fs::read(root.join("Cargo.toml")).await?;
        let cargo_env = manifest.cargo_env(name, config.package().version(), &root);
        let package = Package::new(
            id,
            name.clone(),
            name.replace('-', "_"),
            manifest.edition,
            package_type,
            root,
            root_path,
            build_script,
            manifest.links.clone(),
            hash_bytes(&content),
            deps,
            features.into_iter().collect(),
            cargo_env
        );

        Ok(Self::new(package))
    }

    pub fn is_fully_resolved(&self) -> bool {
        self.unresolved.is_empty()
    }

    pub async fn resolve_project(&mut self, resolver: &mut PackageResolver) -> anyhow::Result<()> {
        while !self.is_fully_resolved() {
            self.resolve_step(resolver).await?;
        }

        // dependencies that are not renamed use the crate name of their package
        let crate_names = self.packages
            .iter()
            .map(|(id, package)| (id.clone(), package.crate_name().clone()))
            .collect::<HashMap<_, _>>();
        for package in self.packages.values_mut().chain([&mut self.root]) {
            for dependency in package.dependencies_mut() {
                let is_renamed = dependency.name() != dependency.package().name();
                let Some(crate_name) = crate_names.get(dependency.package()) else { continue };
                if !is_renamed { dependency.set_crate_name(crate_name.clone()); }
            }
        }

        Ok(())
    }

    pub async fn resolve_step(&mut self, resolver: &mut PackageResolver) -> anyhow::Result<()> {
        let to_resolve = self.unresolved.clone();
        self.unresolved.clear();

        for resolve in to_resolve.into_iter() {
            if self.packages().contains_key(&resolve) { continue }

            // load the package, everything in `packages` is already done
            let current = self.packages.len() + 1;
            eprintln!("Fetching [{current}/{}] {}", resolver.package_count(), resolve.name());
            let package = resolver.resolve(&resolve).await?;

            // queue the dependencies of this package for the next step
            let dependencies = package.dependencies()
                .iter()
                .map(|dependency| dependency.package().clone());
            self.unresolved.extend(dependencies);

            self.packages.insert(resolve, package);
        }

        Ok(())
    }

    /// Lists every package the root package needs, each one after its own dependencies.
    ///
    /// Leaves out the root package.
    ///
    /// # Errors
    /// * A dependency is not resolved yet, see `resolve_project`.
    pub fn build_order(&self) -> anyhow::Result<Vec<&Package>> {
        let mut visited = HashSet::new();
        let mut order = Vec::new();
        self.add_dependencies(&self.root, &mut visited, &mut order)?;
        Ok(order)
    }

    /// Adds the dependencies of a package to the build order, starting with the deepest ones.
    fn add_dependencies<'a>(
        &'a self,
        package: &'a Package,
        visited: &mut HashSet<&'a PackageId>,
        order: &mut Vec<&'a Package>
    ) -> anyhow::Result<()> {
        for dependency in package.dependencies() {
            if !visited.insert(dependency.package()) { continue }

            let package = self.packages
                .get(dependency.package())
                .with_context(|| format!("Dependency {:?} is not resolved", dependency.name()))?;
            self.add_dependencies(package, visited, order)?;
            order.push(package);
        }

        Ok(())
    }
}
