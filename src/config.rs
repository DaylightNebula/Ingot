use std::{collections::HashMap, fs, path::{Path, PathBuf}};

use anyhow::Context;
use getset::{CopyGetters, Getters};
use semver::VersionReq;
use serde::{Serialize, Deserialize, de::DeserializeOwned};

use crate::{CrateDependency, CrateMetadata, GitReference, ManifestLib, ManifestPackage, ManifestTarget, PackageSource, WorkspaceRoot, hash_json, hide_credentials};

/// The sections of a manifest that list dependencies.
const DEPENDENCY_SECTIONS: [&str; 3] = ["dependencies", "build-dependencies", "dev-dependencies"];

/// The config of the package that is being built or of a local package, read from its manifest.
///
/// Fields:
/// * package: General information about the package.
/// * lib: Settings of its library, if there are any.
/// * bins: Settings of its programs.
/// * examples: Settings of its examples.
/// * tests: Settings of its integration tests.
/// * benches: Settings of its benchmarks.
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
    lib: Option<ManifestLib>,
    #[getset(get = "pub")]
    #[serde(default, rename = "bin")]
    bins: Vec<ManifestTarget>,
    #[getset(get = "pub")]
    #[serde(default, rename = "example")]
    examples: Vec<ManifestTarget>,
    #[getset(get = "pub")]
    #[serde(default, rename = "test")]
    tests: Vec<ManifestTarget>,
    #[getset(get = "pub")]
    #[serde(default, rename = "bench")]
    benches: Vec<ManifestTarget>,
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
    /// Loads the manifest of a package, including what it inherits from its workspace.
    ///
    /// # Parameters
    /// * folder: Folder of the package.
    /// * limit: Folder that the workspace has to be in, if there is one.
    ///
    /// # Errors
    /// * The manifest does not exist or is not valid.
    /// * The manifest inherits a value, but there is no workspace or the workspace does not have it.
    /// * A dependency has git keys that contradict each other.
    pub fn load(folder: &Path, limit: Option<&Path>) -> anyhow::Result<LoadedManifest> {
        let file = folder.join("Cargo.toml");
        let content = fs::read_to_string(&file)
            .with_context(|| format!("There is no readable manifest at {file:?}"))?;
        Self::parse(&content, folder, limit)
            .with_context(|| format!("Failed to load the manifest {file:?}"))
    }

    /// Parses the manifest of a package in a folder.
    fn parse(content: &str, folder: &Path, limit: Option<&Path>) -> anyhow::Result<LoadedManifest> {
        let mut manifest = parse_toml(content).context("Failed to parse the manifest")?;
        let Some(key) = find_inherited(&manifest) else {
            check_git_keys(&manifest)?;
            let config = parse_toml(content).context("Failed to parse the manifest")?;
            return Ok(LoadedManifest { config, content_hash: hash_json(&content)? })
        };

        // the inherited values are part of the hash, but not the rest of the workspace
        WorkspaceRoot::find(folder, limit)?
            .with_context(|| format!("{key:?} is inherited from a workspace, but the package is not in one"))?
            .inherit(&mut manifest, folder)?;
        check_git_keys(&manifest)?;
        let content_hash = hash_json(&manifest)?;
        let config = manifest.try_into().context("Failed to parse the manifest")?;
        Ok(LoadedManifest { config, content_hash })
    }

    /// Converts this config to the format of the crates.io index.
    ///
    /// Lets the root package and packages that are not published use the same feature and dependency
    /// selection as every other crate.
    ///
    /// # Parameters
    /// * root: Folder of the package, paths of local dependencies start here.
    ///
    /// # Errors
    /// * A dependency uses a custom repository, these are not supported yet.
    /// * A dependency has both the name and the url of a registry.
    pub fn to_crate_metadata(&self, root: &Path) -> anyhow::Result<CrateMetadata> {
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
                deps.push(config.to_crate_dependency(name, kind, target.cloned(), root)?);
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

/// The manifest of a package, with everything it inherits filled in.
///
/// Fields:
/// * config: Parsed manifest.
/// * content_hash: Hash of the manifest, source files are tracked while compiling.
#[derive(Debug)]
pub struct LoadedManifest {
    pub config: Config,
    pub content_hash: String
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

/// The `[package]` section of the package that is being built or of a local package.
///
/// Fields:
/// * name: Name of the package.
/// * version: Version of the package, 0.0.0 if there is none.
/// * default_run: Program to run if the user does not choose one.
/// * autolib: Whether a `src/lib.rs` is the library without a `[lib]` section.
/// * autobins: Whether files in `src/bin` are programs without a section, like the next ones this is
///   decided by the edition if it is not set.
/// * autoexamples: The same for files in `examples`.
/// * autotests: The same for files in `tests`.
/// * autobenches: The same for files in `benches`.
/// * manifest: Everything else, shared with published packages.
#[derive(Debug, Serialize, Deserialize, Getters, CopyGetters)]
pub struct PackageConfig {
    #[getset(get = "pub")]
    name: String,
    #[getset(get = "pub")]
    #[serde(default = "default_version")]
    version: semver::Version,
    #[getset(get = "pub")]
    #[serde(default, rename = "default-run")]
    default_run: Option<String>,
    #[getset(get_copy = "pub")]
    #[serde(default)]
    autolib: Option<bool>,
    #[getset(get_copy = "pub")]
    #[serde(default)]
    autobins: Option<bool>,
    #[getset(get_copy = "pub")]
    #[serde(default)]
    autoexamples: Option<bool>,
    #[getset(get_copy = "pub")]
    #[serde(default)]
    autotests: Option<bool>,
    #[getset(get_copy = "pub")]
    #[serde(default)]
    autobenches: Option<bool>,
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
/// * Git: Package in a git repository, its version must match `version` if there is one.  Uses the
///   latest commit of `master` or `main` if there is no `commit`, `branch` or `tag`.
/// * Local: Package in a local folder, its version must match `version` if there is one.
/// * Remote: Crate from a registry, crates.io if there is neither a `registry` name nor the url of a
///   `registry_index`.  A `repository` is not supported yet.
#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DependencyConfig {
    VersionOnly(semver::VersionReq),
    Git {
        #[serde(alias = "url")]
        git: String,
        #[serde(default, alias = "rev")]
        commit: Option<String>,
        #[serde(default)]
        branch: Option<String>,
        #[serde(default)]
        tag: Option<String>,
        #[serde(default)]
        version: VersionReq,
        #[serde(default)]
        features: Vec<String>,
        #[serde(default = "default_features", rename = "default-features", alias = "default_features")]
        default_features: bool,
        #[serde(default)]
        package: Option<String>,
        #[serde(default)]
        optional: bool
    },
    Local {
        path: PathBuf,
        #[serde(default)]
        version: VersionReq,
        #[serde(default)]
        features: Vec<String>,
        #[serde(default = "default_features", rename = "default-features", alias = "default_features")]
        default_features: bool,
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
        registry: Option<String>,
        #[serde(default, rename = "registry-index")]
        registry_index: Option<String>,
        #[serde(default)]
        features: Vec<String>,
        #[serde(default = "default_features", rename = "default-features", alias = "default_features")]
        default_features: bool,
        #[serde(default)]
        package: Option<String>,
        #[serde(default)]
        optional: bool
    }
}

impl DependencyConfig {
    /// Converts this dependency to the format of the crates.io index.
    ///
    /// # Parameters
    /// * name: Name of the dependency in the manifest.
    /// * kind: `normal`, `build` or `dev`.
    /// * target: Target the dependency is limited to, if there is one.
    /// * root: Folder that the path of the dependency starts at.
    ///
    /// # Errors
    /// * The dependency uses a custom repository, or both the name and the url of a registry.
    pub fn to_crate_dependency(
        &self,
        name: &str,
        kind: &str,
        target: Option<String>,
        root: &Path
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
            registry: None,
            source: PackageSource::Cargo
        };

        // fill in everything that is configured
        match self {
            Self::VersionOnly(version) => dependency.req = version.clone(),
            Self::Local { path, version, features, default_features, package, optional } => {
                dependency.req = version.clone();
                dependency.features = features.clone();
                dependency.default_features = *default_features;
                dependency.package = package.clone();
                dependency.optional = *optional;
                dependency.source = PackageSource::Local { path: root.join(path) };
            },
            Self::Remote {
                version, repository, registry, registry_index, features, default_features, package, optional
            } => {
                anyhow::ensure!(
                    repository.is_none(),
                    "Dependency {name:?} uses a custom repository, these are not supported yet"
                );
                dependency.req = version.clone();
                dependency.features = features.clone();
                dependency.default_features = *default_features;
                dependency.package = package.clone();
                dependency.optional = *optional;
                dependency.source = match (registry, registry_index) {
                    (Some(_), Some(_)) => anyhow::bail!(
                        "Dependency {name:?} can only have one of \"registry\" and \"registry-index\""
                    ),
                    (Some(name), None) => PackageSource::Registry { name: name.clone() },
                    (None, Some(url)) => PackageSource::Remote { url: url.clone() },
                    (None, None) => PackageSource::Cargo
                };
            },
            Self::Git {
                git, commit, branch, tag, version, features, default_features, package, optional
            } => {
                let reference = match (commit, tag, branch) {
                    (Some(commit), _, _) => GitReference::Commit(commit.clone()),
                    (_, Some(tag), _) => GitReference::Tag(tag.clone()),
                    (_, _, Some(branch)) => GitReference::Branch(branch.clone()),
                    _ => GitReference::Default
                };
                dependency.req = version.clone();
                dependency.features = features.clone();
                dependency.default_features = *default_features;
                dependency.package = package.clone();
                dependency.optional = *optional;
                dependency.source = PackageSource::Git { url: git.clone(), reference, folder: None };
            }
        }

        Ok(dependency)
    }
}

/// Parses a manifest.  Errors show the line with the problem, but never the password of a url.
///
/// # Parameters
/// * content: Content of the manifest.
///
/// # Errors
/// * The content is not valid, or does not fit the type.
pub fn parse_toml<T: DeserializeOwned>(content: &str) -> anyhow::Result<T> {
    toml::from_str(content).map_err(|error| anyhow::anyhow!(hide_credentials(&error.to_string())))
}

fn default_features() -> bool { true }

/// Cargo's version for packages that do not set one.
fn default_version() -> semver::Version { semver::Version::new(0, 0, 0) }

/// Lists every dependency section that exists in a manifest, with its full name.
fn dependency_sections(manifest: &toml::Table) -> Vec<(String, &toml::Table)> {
    let mut sections = Vec::new();
    for section in DEPENDENCY_SECTIONS {
        sections.push((section.to_string(), manifest.get(section)));
    }
    for (target, config) in manifest.get("target").and_then(toml::Value::as_table).into_iter().flatten() {
        for section in DEPENDENCY_SECTIONS {
            sections.push((format!("target.{target}.{section}"), config.get(section)));
        }
    }

    sections
        .into_iter()
        .filter_map(|(name, section)| Some((name, section?.as_table()?)))
        .collect()
}

/// Lists every dependency section that exists in a manifest, so it can be changed.
///
/// # Parameters
/// * manifest: Manifest to search.
pub fn dependency_sections_mut(manifest: &mut toml::Table) -> Vec<&mut toml::Table> {
    let mut sections = Vec::new();
    for (key, value) in manifest {
        let Some(value) = value.as_table_mut() else { continue };
        if DEPENDENCY_SECTIONS.contains(&key.as_str()) { sections.push(value); }
        else if key == "target" {
            let targets = value.iter_mut().filter_map(|(_, config)| config.as_table_mut());
            sections.extend(targets.flatten()
                .filter(|(key, _)| DEPENDENCY_SECTIONS.contains(&key.as_str()))
                .filter_map(|(_, section)| section.as_table_mut()));
        }
    }
    sections
}

/// Checks if a value or dependency has `workspace = true`.
///
/// # Parameters
/// * value: Value from a manifest.
pub fn is_inherited(value: &toml::Value) -> bool {
    value.get("workspace").and_then(toml::Value::as_bool) == Some(true)
}

/// Rejects git dependencies with keys that contradict each other, with the same rules as cargo.
///
/// Without this, serde would silently ignore keys or only say that nothing matched.
fn check_git_keys(manifest: &toml::Table) -> anyhow::Result<()> {
    for (section, dependencies) in dependency_sections(manifest) {
        for (name, config) in dependencies { check_git_keys_of(&format!("{section}.{name}"), config)?; }
    }

    Ok(())
}

/// Rejects a dependency with git keys that contradict each other.
///
/// # Parameters
/// * name: Full name of the dependency, for errors.
/// * config: Value of the dependency in the manifest.
///
/// # Errors
/// * There are several references or locations, a reference without a repository, or an invalid commit.
pub(crate) fn check_git_keys_of(name: &str, config: &toml::Value) -> anyhow::Result<()> {
    let used = |keys: &[&'static str]| {
        keys.iter()
            .copied()
            .filter(|key| config.get(key).is_some())
            .collect::<Vec<_>>()
    };

    // a commit is chosen in one way, and only in a repository
    let references = used(&["commit", "rev", "branch", "tag"]);
    anyhow::ensure!(references.len() < 2, "{name:?} can only have one of {references:?}");
    let locations = used(&["git", "url", "path", "repository", "registry"]);
    let is_git = config.get("git").is_some() || config.get("url").is_some();
    if !is_git {
        anyhow::ensure!(references.is_empty(), "{name:?} has {references:?} but no \"git\" url");
        return Ok(())
    }
    anyhow::ensure!(locations.len() < 2, "{name:?} can only have one of {locations:?}");

    // names are only accepted where cargo accepts them
    let commit = config.get("commit").and_then(toml::Value::as_str).unwrap_or("0000");
    anyhow::ensure!(
        (4..=64).contains(&commit.len()) && commit.chars().all(|c| c.is_ascii_hexdigit()),
        "{name:?} has the commit {commit:?}, but that is not a commit hash.  \
        Use \"branch\" or \"tag\" for names"
    );
    Ok(())
}

/// Finds a value or dependency that has `workspace = true`, returns its key.
fn find_inherited(manifest: &toml::Table) -> Option<String> {
    // list every section that can inherit something ingot uses
    let package = manifest.get("package").and_then(toml::Value::as_table);
    let mut sections = dependency_sections(manifest);
    sections.extend(package.map(|package| ("package".to_string(), package)));

    sections
        .into_iter()
        .find_map(|(name, section)| {
            let (key, _) = section.iter().find(|(key, value)| {
                // tools can store anything in `package.metadata`
                (name != "package" || *key != "metadata") && is_inherited(value)
            })?;
            Some(format!("{name}.{key}"))
        })
}
