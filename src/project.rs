use std::{collections::{BTreeSet, HashMap, HashSet}};

use anyhow::Context;
use getset::Getters;

use crate::{
    DependencyKind, FeatureArgs, Goal, LoadedManifest, Package, PackageArgs, PackageId, PackageResolver, RootPackage, Target,
    TargetKind, TargetRequest, Workspace
};

/// The packages that are built, and everything they need.
///
/// Fields:
/// * roots: Packages the user asked for.  They are also in `packages` if another crate needs their library,
///   which includes their own programs and tests.
/// * goals: Crates of these packages to compile.
/// * unresolved: Dependencies that still have to be loaded.
/// * packages: Every dependency that is loaded.
#[derive(Debug, Getters)]
pub struct Project {
    #[getset(get = "pub")]
    roots: Vec<Package>,
    goals: Vec<Goal>,
    #[getset(get = "pub")]
    unresolved: HashSet<PackageId>,
    #[getset(get = "pub")]
    packages: HashMap<PackageId, Package>
}

impl Project {
    /// Creates a project that has not loaded any dependency yet.
    ///
    /// # Parameters
    /// * roots: Packages the user chose, those without a goal are left out.
    /// * goals: Crates of these packages to compile.
    pub fn new(mut roots: Vec<Package>, goals: Vec<Goal>) -> Self {
        roots.retain(|root| goals.iter().any(|goal| goal.package == *root.id()));
        let mut unresolved = roots
            .iter()
            .flat_map(Package::dependencies)
            .map(|dependency| dependency.package().clone())
            .collect::<HashSet<_>>();

        // the library is a dependency of every other crate in its package
        let libraries = roots
            .iter()
            .filter(|root| needs_library(root, &goals))
            .map(|root| root.id().clone());
        unresolved.extend(libraries);

        Self {
            roots,
            goals,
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
    /// * targets: Which of their crates to compile.
    /// * resolver: Selects the crates, needed again to resolve the project.
    ///
    /// # Errors
    /// * A chosen package does not exist, or has no crates.
    /// * The crates cannot be chosen, see `TargetRequest::choose`.
    /// * None of the chosen packages has a requested feature.
    /// * A dependency uses a custom repository, these are not supported yet.
    /// * No set of crate versions and features satisfies the dependencies.
    pub async fn from_workspace(
        workspace: &Workspace,
        packages: &PackageArgs,
        features: &FeatureArgs,
        targets: &TargetRequest,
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
        let ids = resolver.select(members, &requested, targets.uses_dev()).await?;
        let mut roots = Vec::new();
        for (id, (_, member)) in ids.iter().zip(chosen) {
            let root = create_root(id, member, resolver)
                .with_context(|| format!("Failed to load package {:?}", id.name()))?;
            roots.push(root);
        }

        let goals = targets.choose(&roots)?;
        let roots = roots
            .into_iter()
            .map(|root| root.package)
            .collect();
        Ok(Self::new(roots, goals))
    }

    /// Lists the crates to compile, each with its package.
    pub fn goals(&self) -> impl Iterator<Item = (&Package, &Goal)> {
        self.goals
            .iter()
            .filter_map(|goal| Some((self.roots.iter().find(|root| *root.id() == goal.package)?, goal)))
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
            .filter_map(|(id, package)| Some((id.clone(), package.library().as_ref().map(Target::crate_name)?)))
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
    /// Leaves out the roots, unless something needs their library.
    ///
    /// # Errors
    /// * A dependency is not resolved yet, see `resolve_project`.
    pub fn build_order(&self) -> anyhow::Result<Vec<&Package>> {
        let mut visited = HashSet::new();
        let mut order = Vec::new();
        for root in &self.roots {
            for dependency in root.dependencies() {
                self.add_package(dependency.package(), &mut visited, &mut order)?;
            }
            if needs_library(root, &self.goals) { self.add_package(root.id(), &mut visited, &mut order)?; }
        }
        Ok(order)
    }

    /// Adds a package to the build order, after everything it needs.  Its tests are never needed.
    fn add_package<'a>(
        &'a self,
        id: &'a PackageId,
        visited: &mut HashSet<&'a PackageId>,
        order: &mut Vec<&'a Package>
    ) -> anyhow::Result<()> {
        if !visited.insert(id) { return Ok(()) }
        let package = self.packages
            .get(id)
            .with_context(|| format!("Dependency {:?} is not resolved", id.name()))?;
        for dependency in package.dependencies() {
            if dependency.kind() == DependencyKind::Dev { continue }
            self.add_package(dependency.package(), visited, order)?;
        }
        order.push(package);
        Ok(())
    }
}

/// Checks if the goals of a package link its library.  The tests of a library are compiled into it.
fn needs_library(root: &Package, goals: &[Goal]) -> bool {
    root.library().is_some() && goals
        .iter()
        .any(|goal| goal.package == *root.id() && goal.target.kind != TargetKind::Lib)
}

/// Loads a package the user asked for, with what is needed to choose its crates.
fn create_root(id: &PackageId, member: &LoadedManifest, resolver: &PackageResolver) -> anyhow::Result<RootPackage> {
    let package = resolver.resolve_root(id)?;

    // crates can also need a feature of a dependency
    let mut features = package.features()
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>();
    for dependency in package.dependencies() {
        let (enabled, _) = resolver.selection(dependency.package())?;
        features.extend(enabled.into_iter().map(|feature| format!("{}/{feature}", dependency.name())));
    }

    let default_run = member.config.package().default_run().clone();
    Ok(RootPackage { package, features, default_run })
}
