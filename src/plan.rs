use std::collections::{HashMap, HashSet};

use anyhow::Context;

use crate::{CrateSource, DependencyKind, Goal, Package, PackageId, PackageType, Profile, Project, Purpose, TargetKind, is_integration};

/// Decides which packages have to be compiled more than once, because their purposes need other settings.
///
/// Fields:
/// * separate: Purposes with settings that differ from `Normal`.
/// * macros: Every macro of the project, these always run while compiling.
#[derive(Debug, Default)]
pub struct Purposes {
    separate: HashSet<Purpose>,
    macros: HashSet<PackageId>
}

/// A crate that has to be compiled or checked.
///
/// Fields:
/// * package: Package of the crate.
/// * source: The crate.
/// * needs: Steps that have to be done before this one, by their index in the plan.
/// * is_check: Whether to only look for errors.
#[derive(Debug)]
pub struct Step<'a> {
    pub package: &'a Package,
    pub source: CrateSource<'a>,
    pub needs: Vec<usize>,
    pub is_check: bool
}

/// Everything a build has to do, each step comes after the ones it needs.
///
/// Fields:
/// * steps: Crates to compile or check.
/// * goals: Step of each goal of the project.
/// * libraries: Step of every library that other crates use.
#[derive(Debug, Default)]
pub struct Plan<'a> {
    pub steps: Vec<Step<'a>>,
    pub goals: Vec<usize>,
    libraries: HashMap<(&'a PackageId, Purpose), usize>
}

impl Purposes {
    /// Compares the settings of every package in a project.
    ///
    /// # Parameters
    /// * project: Project to build, must be resolved.
    /// * profile: How it is compiled.
    ///
    /// # Errors
    /// * A setting of the profile is not valid.
    pub fn new(project: &Project, profile: &Profile) -> anyhow::Result<Self> {
        let mut purposes = Self::default();
        for package in project.packages().values().chain(project.roots()) {
            if package.library().as_ref().is_some_and(|library| library.crate_type == PackageType::ProcMacro) {
                purposes.macros.insert(package.id().clone());
            }
            let normal = profile.settings(package, Purpose::Normal)?;
            for purpose in [Purpose::Test, Purpose::Host] {
                if profile.settings(package, purpose)? != normal { purposes.separate.insert(purpose); }
            }
        }
        Ok(purposes)
    }

    /// Gets the purpose a library is compiled for, if something with the purpose `wanted` uses it.
    ///
    /// # Parameters
    /// * library: Package of the library.
    /// * wanted: Purpose of the crate that uses it.
    pub fn of(&self, library: &PackageId, wanted: Purpose) -> Purpose {
        self.combine(if self.macros.contains(library) { Purpose::Host } else { wanted })
    }

    /// Gets the purpose of the same library for a kind of dependency.
    ///
    /// # Parameters
    /// * library: Package of the library.
    /// * kind: How it is used, build scripts run while compiling.
    /// * user: Purpose of the crate that uses it.
    pub fn of_dependency(&self, library: &PackageId, kind: DependencyKind, user: Purpose) -> Purpose {
        self.of(library, if kind == DependencyKind::Build { Purpose::Host } else { user })
    }

    /// Replaces a purpose with `Normal` if it has the same settings.
    pub fn combine(&self, purpose: Purpose) -> Purpose {
        if self.separate.contains(&purpose) { purpose } else { Purpose::Normal }
    }
}

impl<'a> Plan<'a> {
    /// Plans the goals of a project with everything they need.
    ///
    /// # Parameters
    /// * project: Project to build, must be resolved.
    /// * purposes: Which packages are compiled more than once.
    /// * library: Purpose of libraries that are a goal, examples in the documentation are tests.
    /// * is_check: Whether to only look for errors in the goals.
    ///
    /// # Errors
    /// * A dependency is not resolved, or has no library.
    pub fn new(project: &'a Project, purposes: &Purposes, library: Purpose, is_check: bool) -> anyhow::Result<Self> {
        let mut plan = Self::default();
        for (root, goal) in project.goals() {
            let wanted = if goal.is_test { Purpose::Test } else if goal.is_library() { library } else { Purpose::Normal };
            let purpose = if goal.is_library() { purposes.of(root.id(), wanted) } else { purposes.combine(wanted) };

            // rustdoc needs the dev-dependencies too, but the library itself does not
            let has_docs = goal.is_library() && library == Purpose::Test;
            let mut needs = Vec::new();
            for dependency in root.dependencies() {
                let is_used = dependency.kind() != DependencyKind::Dev || uses_dev(goal);
                if !is_used && !has_docs { continue }
                let purpose = purposes.of_dependency(dependency.package(), dependency.kind(), purpose);
                let step = plan.add_library(project, purposes, find(project, dependency.package())?, purpose)?;
                if is_used { needs.push(step); }
            }

            // a library may already be there because something else needs it
            if goal.is_library() && !is_check {
                let package = project.packages().get(root.id()).unwrap_or(root);
                let step = plan.add_library(project, purposes, package, purpose)?;
                plan.steps[step].source.is_goal |= library != Purpose::Test;
                plan.goals.push(step);
                continue
            }
            if goal.target.kind != TargetKind::Lib && has_linkable_library(root) {
                let purpose = purposes.of(root.id(), purpose);
                needs.push(plan.add_library(project, purposes, find(project, root.id())?, purpose)?);
            }

            let source = CrateSource { target: &goal.target, is_test: goal.is_test, is_root: true, is_goal: true, purpose };
            plan.goals.push(plan.steps.len());
            plan.steps.push(Step { package: root, source, needs, is_check });
        }

        // a library that is compiled anyway shows its warnings, so it is checked after that
        for index in 0..plan.steps.len() {
            let Step { package, source, .. } = plan.steps[index];
            if !is_check || source.target.kind != TargetKind::Lib || !source.is_root || source.is_test { continue }
            let compiled = plan.libraries.get(&(package.id(), source.purpose)).copied();
            plan.steps[index].needs.extend(compiled);
        }
        Ok(plan)
    }

    /// Adds a library after everything it needs, returns its step.
    fn add_library(
        &mut self,
        project: &'a Project,
        purposes: &Purposes,
        package: &'a Package,
        purpose: Purpose
    ) -> anyhow::Result<usize> {
        if let Some(step) = self.libraries.get(&(package.id(), purpose)) { return Ok(*step) }
        let target = package.library()
            .as_ref()
            .with_context(|| format!("Package {:?} has no library", package.name()))?;

        if !target.crate_type.is_linkable() {
            eprintln!("warning: Other crates cannot use the library of {:?}, add \"lib\" to its crate-type", package.name());
        }

        // the tests of a library are never needed
        let mut needs = Vec::new();
        for dependency in package.dependencies() {
            if dependency.kind() == DependencyKind::Dev { continue }
            let purpose = purposes.of_dependency(dependency.package(), dependency.kind(), purpose);
            needs.push(self.add_library(project, purposes, find(project, dependency.package())?, purpose)?);
        }

        let step = self.steps.len();
        let source = CrateSource { target, is_test: false, is_root: false, is_goal: false, purpose };
        self.steps.push(Step { package, source, needs, is_check: false });
        self.libraries.insert((package.id(), purpose), step);
        Ok(step)
    }
}

/// Checks if a goal can use dev-dependencies.
fn uses_dev(goal: &Goal) -> bool {
    goal.is_test || is_integration(goal.target.kind) || goal.target.kind == TargetKind::Example
}

/// Checks if the other crates of a package can use its library.
///
/// # Parameters
/// * package: Package to check.
pub fn has_linkable_library(package: &Package) -> bool {
    package.library().as_ref().is_some_and(|library| library.crate_type.is_linkable())
}

/// Finds a package that something depends on.
fn find<'a>(project: &'a Project, id: &PackageId) -> anyhow::Result<&'a Package> {
    project.packages()
        .get(id)
        .with_context(|| format!("Dependency {:?} is not resolved", id.name()))
}
