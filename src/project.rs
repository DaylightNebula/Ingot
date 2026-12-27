use std::{collections::{HashMap, HashSet}, path::Path};

use anyhow::Context;
use getset::Getters;

use crate::{FeatureArgs, LoadedManifest, Package, PackageArgs, PackageId, PackageType, PackageResolver, Workspace};

/// The packages that are built, and everything they need.
///
/// Fields:
/// * roots: Packages the user asked for.  A program is only listed here, a library can also be in
///   `packages` if another package needs it.
/// * unresolved: Dependencies that still have to be loaded.
/// * packages: Every dependency that is loaded.
#[derive(Debug, Getters)]
pub struct Project {
    #[getset(get = "pub")]
    roots: Vec<Package>,
    #[getset(get = "pub")]
    unresolved: HashSet<PackageId>,
    #[getset(get = "pub")]
    packages: HashMap<PackageId, Package>
}

impl Project {
    /// Creates a project that has not loaded any dependency yet.
    ///
    /// # Parameters
    /// * roots: Packages to build.
    pub fn new(roots: Vec<Package>) -> Self {
        let unresolved = roots
            .iter()
            .flat_map(Package::dependencies)
            .map(|dependency| dependency.package().clone())
            .collect();

        Self {
            roots,
            unresolved,
            packages: HashMap::default()
        }
    }

    /// Creates a project from the packages the user chose, and selects the version and features of every
    /// crate they use.
    ///
    /// Versions are always selected for the whole workspace with every feature, like cargo does for its
    /// lock file.  So they stay the same no matter which member is built.
    ///
    /// # Parameters
    /// * workspace: Workspace of the packages.
    /// * packages: Which members to use.
    /// * features: Features of these members to enable.
    /// * resolver: Selects the crates, needed again to resolve the project.
    ///
    /// # Errors
    /// * A chosen package does not exist, or has neither a `src/main.rs` nor a library.
    /// * None of the chosen packages has a requested feature.
    /// * A dependency uses a custom repository, these are not supported yet.
    /// * No set of crate versions and features satisfies the dependencies.
    pub async fn from_workspace(
        workspace: &Workspace,
        packages: &PackageArgs,
        features: &FeatureArgs,
        resolver: &mut PackageResolver
    ) -> anyhow::Result<Project> {
        // choose the packages and their features
        let chosen = workspace.select(packages)?;
        let mut requested = Vec::new();
        for (folder, member) in &chosen {
            let metadata = member.config.to_crate_metadata(folder)?;
            let features = metadata.requested_features(features);
            requested.push((metadata, folder.to_path_buf(), features));
        }
        for feature in &features.features {
            anyhow::ensure!(
                requested.iter().any(|(metadata, ..)| metadata.find_feature(feature).is_some()),
                "Feature {feature:?} does not exist in any of the packages {:?}",
                requested.iter().map(|(metadata, ..)| &metadata.name).collect::<Vec<_>>()
            );
        }

        // select the versions, a single package only needs those of the features it uses
        let mut members = Vec::new();
        if workspace.is_shared() {
            let every_feature = FeatureArgs { all_features: true, ..Default::default() };
            for (folder, member) in workspace.members() {
                let metadata = member.config.to_crate_metadata(folder)?;
                let features = metadata.requested_features(&every_feature);
                members.push((metadata, folder.clone(), features));
            }
        }
        let members = if workspace.is_shared() { &members } else { &requested };

        // reduce that to what the chosen packages need
        let ids = resolver.select(members, &requested).await?;
        let mut roots = Vec::new();
        for (id, (folder, member)) in ids.iter().zip(chosen) {
            let root = create_root(id, folder, member, workspace.is_shared(), resolver)
                .await
                .with_context(|| format!("Failed to load package {:?}", id.name()))?;
            roots.push(root);
        }
        Ok(Self::new(roots))
    }

    /// Reduces the project to its only program, must be called before it is resolved.
    ///
    /// # Errors
    /// * There is no program, or more than one.
    pub fn select_program(self) -> anyhow::Result<Self> {
        let names = |roots: &[Package]| {
            roots
                .iter()
                .map(|root| root.name().clone())
                .collect::<Vec<_>>()
        };
        let all = names(&self.roots);
        let programs = self.roots
            .into_iter()
            .filter(|root| root.package_type() == PackageType::Bin)
            .collect::<Vec<_>>();
        anyhow::ensure!(!programs.is_empty(), "Cannot run {all:?}, a program needs a src/main.rs");
        anyhow::ensure!(
            programs.len() == 1,
            "Cannot choose which program to run, select one of {:?} with --package",
            names(&programs)
        );
        Ok(Self::new(programs))
    }

    pub fn is_fully_resolved(&self) -> bool {
        self.unresolved.is_empty()
    }

    pub async fn resolve_project(&mut self, resolver: &mut PackageResolver) -> anyhow::Result<()> {
        let total = resolver.count_packages(&self.unresolved);
        while !self.is_fully_resolved() {
            self.resolve_step(resolver, total).await?;
        }

        // dependencies that are not renamed use the crate name of their package
        let crate_names = self.packages
            .iter()
            .map(|(id, package)| (id.clone(), package.crate_name().clone()))
            .collect::<HashMap<_, _>>();
        for package in self.packages.values_mut().chain(&mut self.roots) {
            for dependency in package.dependencies_mut() {
                let is_renamed = dependency.name() != dependency.package().name();
                let Some(crate_name) = crate_names.get(dependency.package()) else { continue };
                if !is_renamed { dependency.set_crate_name(crate_name.clone()); }
            }
        }

        Ok(())
    }

    pub async fn resolve_step(&mut self, resolver: &mut PackageResolver, total: usize) -> anyhow::Result<()> {
        let to_resolve = self.unresolved.clone();
        self.unresolved.clear();

        for resolve in to_resolve.into_iter() {
            if self.packages().contains_key(&resolve) { continue }

            // load the package, everything in `packages` is already done
            let current = self.packages.len() + 1;
            eprintln!("Fetching [{current}/{total}] {}", resolve.name());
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

    /// Lists every package the roots need, each one after its own dependencies.
    ///
    /// Leaves out the roots, unless another package needs them as a library.
    ///
    /// # Errors
    /// * A dependency is not resolved yet, see `resolve_project`.
    pub fn build_order(&self) -> anyhow::Result<Vec<&Package>> {
        let mut visited = HashSet::new();
        let mut order = Vec::new();
        for root in &self.roots { self.add_dependencies(root, &mut visited, &mut order)?; }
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

/// Loads a package the user asked for, as a program if it has a `src/main.rs`.
async fn create_root(
    id: &PackageId,
    folder: &Path,
    member: &LoadedManifest,
    is_shared: bool,
    resolver: &mut PackageResolver
) -> anyhow::Result<Package> {
    // todo get package type from config for libs that are not in a workspace
    let main_root = folder.join("src/main.rs");
    let lib_root = folder.join("src/lib.rs");
    let (root_path, package_type) =
        if main_root.is_file() { (main_root, PackageType::Bin) }
        else if is_shared {
            // other members can depend on this library, so it has to be exactly the same package
            return resolver.resolve(id).await
        }
        else if lib_root.is_file() { (lib_root, PackageType::Lib) }
        else { anyhow::bail!("Failed to find lib.rs or main.rs file") };

    let (features, dependencies) = resolver.selection(id)?;
    let (name, manifest) = (id.name(), member.config.package().manifest());
    Ok(Package::new(
        id.clone(),
        name.clone(),
        name.replace('-', "_"),
        manifest.edition,
        package_type,
        folder.to_path_buf(),
        root_path,
        manifest.build_script(folder),
        manifest.links.clone(),
        member.content_hash.clone(),
        dependencies,
        features.into_iter().collect(),
        manifest.cargo_env(name, id.version(), folder)
    ))
}
