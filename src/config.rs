use std::{collections::HashMap, path::PathBuf};

use getset::Getters;
use semver::VersionReq;
use serde::{Serialize, Deserialize};

use crate::{CrateDependency, CrateMetadata, ManifestPackage, PackageSource};

/// The config of the package that is being built, read from its manifest.
///
/// Fields:
/// * package: General information about the package.
/// * repositories: Custom repositories by name.
/// * dependencies: Dependencies of the package itself.
/// * build_dependencies: Dependencies of its build script.
/// * dev_dependencies: Dependencies of its tests.
/// * target: Dependencies that are only used on some targets, by triple or `cfg(...)`.
/// * features: Features of the package and what they enable.
#[derive(Debug, Serialize, Deserialize, Getters)]
pub struct Config {
    #[getset(get = "pub")]
    package: PackageConfig,
    #[getset(get = "pub")]
    #[serde(default)]
    repositories: HashMap<String, RepositoryConfig>,
    #[getset(get = "pub")]
    #[serde(default)]
    dependencies: HashMap<String, DependencyConfig>,
    #[getset(get = "pub")]
    #[serde(default, rename = "build-dependencies")]
    build_dependencies: HashMap<String, DependencyConfig>,
    #[getset(get = "pub")]
    #[serde(default, rename = "dev-dependencies")]
    dev_dependencies: HashMap<String, DependencyConfig>,
    #[getset(get = "pub")]
    #[serde(default)]
    target: HashMap<String, TargetConfig>,
    #[getset(get = "pub")]
    #[serde(default)]
    features: HashMap<String, Vec<String>>
}

impl Config {
    /// Converts this config to the format of the crates.io index.
    ///
    /// Lets the root package use the same feature and dependency selection as every other crate.
    ///
    /// # Errors
    /// * A dependency uses a custom repository, these are not supported yet.
    pub fn to_crate_metadata(&self) -> anyhow::Result<CrateMetadata> {
        // list every dependency section with its kind and target
        let mut sections = vec![
            (&self.dependencies, "normal", None),
            (&self.build_dependencies, "build", None),
            (&self.dev_dependencies, "dev", None)
        ];
        for (target, config) in &self.target {
            sections.push((&config.dependencies, "normal", Some(target)));
            sections.push((&config.build_dependencies, "build", Some(target)));
            sections.push((&config.dev_dependencies, "dev", Some(target)));
        }

        // convert the dependencies, sorted so the same versions are selected every time
        let mut deps = Vec::new();
        for (dependencies, kind, target) in sections {
            for (name, config) in dependencies {
                deps.push(config.to_crate_dependency(name, kind, target.cloned())?);
            }
        }
        deps.sort_by(|a, b| (&a.name, &a.kind, &a.target).cmp(&(&b.name, &b.kind, &b.target)));

        Ok(CrateMetadata {
            name: self.package.name.clone(),
            vers: self.package.version.clone(),
            deps,
            cksum: String::new(),
            features: self.features.clone(),
            features2: HashMap::new(),
            yanked: false,
            links: self.package.manifest.links.clone()
        })
    }
}

/// Dependencies that are only used on some targets.
///
/// Fields:
/// * dependencies: Dependencies of the package itself.
/// * build_dependencies: Dependencies of its build script.
/// * dev_dependencies: Dependencies of its tests.
#[derive(Debug, Serialize, Deserialize)]
pub struct TargetConfig {
    #[serde(default)]
    dependencies: HashMap<String, DependencyConfig>,
    #[serde(default, rename = "build-dependencies")]
    build_dependencies: HashMap<String, DependencyConfig>,
    #[serde(default, rename = "dev-dependencies")]
    dev_dependencies: HashMap<String, DependencyConfig>
}

/// The `[package]` section of the package that is being built.
///
/// Fields:
/// * name: Name of the package.
/// * version: Version of the package.
/// * manifest: Everything else, shared with published packages.
#[derive(Debug, Serialize, Deserialize, Getters)]
pub struct PackageConfig {
    #[getset(get = "pub")]
    name: String,
    #[getset(get = "pub")]
    version: semver::Version,
    #[getset(get = "pub")]
    #[serde(flatten)]
    manifest: ManifestPackage
}

#[derive(Debug, Serialize, Deserialize, Getters)]
pub struct RepositoryConfig {
    #[getset(get = "pub")]
    url: String,
}

/// Where a dependency comes from and which parts of it are used.  Every table can set `package` to
/// the real name of a renamed dependency, and `optional` if a feature has to enable it.
///
/// Variants:
/// * VersionOnly: Crate from crates.io with its default features.
/// * Local: Package in a local folder.
/// * Remote: Crate from a repository, crates.io if none is given.
/// * Git: Package in a git repository.
#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DependencyConfig {
    VersionOnly(semver::VersionReq),
    Local {
        path: PathBuf,
        #[serde(default)]
        features: Vec<String>,
        #[serde(default)]
        package: Option<String>,
        #[serde(default)]
        optional: bool
    },
    Remote {
        version: semver::VersionReq,
        #[serde(default)]
        repository: Option<String>,
        #[serde(default)]
        features: Vec<String>,
        #[serde(default = "default_features", rename = "default-features")]
        default_features: bool,
        #[serde(default)]
        package: Option<String>,
        #[serde(default)]
        optional: bool
    },
    Git {
        url: String,
        commit: String,
        #[serde(default)]
        branch: Option<String>,
        #[serde(default)]
        features: Vec<String>,
        #[serde(default)]
        package: Option<String>,
        #[serde(default)]
        optional: bool
    }
}

impl DependencyConfig {
    /// Converts this dependency to the format of the crates.io index.
    fn to_crate_dependency(
        &self,
        name: &str,
        kind: &str,
        target: Option<String>
    ) -> anyhow::Result<CrateDependency> {
        let mut dependency = CrateDependency {
            name: name.to_string(),
            req: VersionReq::STAR,
            features: Vec::new(),
            optional: false,
            default_features: true,
            target,
            kind: Some(kind.to_string()),
            package: None,
            source: PackageSource::Cargo
        };

        // fill in everything that is configured
        match self {
            Self::VersionOnly(version) => dependency.req = version.clone(),
            Self::Local { path, features, package, optional } => {
                dependency.features = features.clone();
                dependency.package = package.clone();
                dependency.optional = *optional;
                dependency.source = PackageSource::Local { path: path.clone() };
            },
            Self::Remote { version, repository, features, default_features, package, optional } => {
                anyhow::ensure!(
                    repository.is_none(),
                    "Dependency {name:?} uses a custom repository, these are not supported yet"
                );
                dependency.req = version.clone();
                dependency.features = features.clone();
                dependency.default_features = *default_features;
                dependency.package = package.clone();
                dependency.optional = *optional;
            },
            Self::Git { url, commit, branch, features, package, optional } => {
                dependency.features = features.clone();
                dependency.package = package.clone();
                dependency.optional = *optional;
                dependency.source = PackageSource::Git {
                    url: url.clone(),
                    commit: commit.clone(),
                    branch: branch.clone()
                };
            }
        }

        Ok(dependency)
    }
}

fn default_features() -> bool { true }
