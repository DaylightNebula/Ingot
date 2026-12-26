use std::collections::{HashMap, HashSet};

use getset::Getters;
use nebfs::{LocalFileBackend, VirtualFile};

use crate::{Config, Dependency, DependencyConfig, DependencyKind, Package, PackageId, PackageSource, PackageType, PackageResolver};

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

    pub fn from_config(config: &Config, root_folder: &VirtualFile) -> anyhow::Result<Project> {
        let name = config.package().name();

        // reject anything we cannot resolve yet
        anyhow::ensure!(
            root_folder.backend() == "local",
            "Cannot resolve package {name:?}, only local packages are supported"
        );

        // find the package root and the files that define how it is built
        let root = LocalFileBackend::new()?.resolve_path(&root_folder);
        let main_root = root.join("src/main.rs");
        let lib_root = root.join("src/lib.rs");
        let build_script = root.join("build.rs");

        // resolve lib root based on if main root or lib root exists
        // todo get package type from config for libs
        let (root_path, package_type) =
            if main_root.metadata().is_ok() { (main_root, PackageType::Bin) }
            else if lib_root.metadata().is_ok() { (lib_root, PackageType::Lib) }
            else { anyhow::bail!("Failed to find lib.rs or main.rs file") };

        // build the package id
        let version = config.package().version().clone();
        let id = PackageId::new(name.clone(), version, PackageSource::Local { path: root });

        // convert all dependencies
        let deps = config.dependencies()
            .into_iter()
            .map(|(name, dep)| Self::extract_dependency(name, dep))
            .collect();

        let package = Package::new(
            id,
            name.clone(),
            *config.package().edition(),
            package_type,
            root_path,
            build_script.is_file().then_some(build_script),
            None,
            String::new(),
            deps
        );

        Ok(Self::new(package))
    }

    pub fn is_fully_resolved(&self) -> bool {
        self.unresolved.is_empty()
    }

    pub fn extract_dependency(
        name: impl Into<String>,
        config: &DependencyConfig
    ) -> Dependency {
        let (source, version, features) = match config {
            DependencyConfig::Remote { version, repository, features } => {
                let source =
                    if let Some(_repo) = repository {
                        todo!("Non-cargo repos not supported yet")
                    } else { PackageSource::Cargo };

                (source, version.clone(), features.clone())
            },
            DependencyConfig::VersionOnly(version) =>
                (PackageSource::Cargo, version.clone(), vec![]),
            DependencyConfig::Git { url, commit, branch, features } =>
                (
                    PackageSource::Git {
                        url: url.clone(),
                        commit: commit.clone(),
                        branch: branch.clone()
                    },
                    semver::Version::new(0, 0, 0),
                    features.clone()
                ),
            DependencyConfig::Local { path, features } =>
                (
                    PackageSource::Local { path: path.clone() },
                    semver::Version::new(0, 0, 0),
                    features.clone()
                )
        };

        let package = PackageId::new(
            name.into(),
            version,
            source
        );

        Dependency::new(package, features, DependencyKind::Normal)
    }

    pub async fn resolve_project(&mut self, resolver: &mut PackageResolver) -> anyhow::Result<()> {
        while !self.is_fully_resolved() {
            self.resolve_step(resolver).await?;
        }

        Ok(())
    }

    pub async fn resolve_step(&mut self, resolver: &mut PackageResolver) -> anyhow::Result<()> {
        let to_resolve = self.unresolved.clone();
        self.unresolved.clear();

        for resolve in to_resolve.into_iter() {
            if self.packages().contains_key(&resolve) { continue }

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


}
