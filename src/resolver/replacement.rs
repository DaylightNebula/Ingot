use std::{collections::BTreeMap, path::{Path, PathBuf}};

use anyhow::Context;
use serde::Deserialize;

use crate::{CRATES_IO_NAME, GitReference, PackageSource, hide_credentials, registry_source, repository_id};

/// A `[source.<name>]` section in the config files of cargo.
///
/// Fields:
/// * registry: Index of a registry.
/// * local_registry: Folder with an `index` and `.crate` files.
/// * directory: Folder with a folder for each package, like `cargo vendor` creates it.
/// * git: Url of a git repository.
/// * branch: Branch of the repository, at most one of these three is set.
/// * tag: Tag of the repository.
/// * rev: Commit of the repository.
/// * replace_with: Name of the source to use instead, can also be a registry.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "kebab-case", default)]
pub struct SourceConfig {
    registry: Option<String>,
    local_registry: Option<PathBuf>,
    directory: Option<PathBuf>,
    git: Option<String>,
    branch: Option<String>,
    tag: Option<String>,
    rev: Option<String>,
    replace_with: Option<String>
}

/// Where the packages of a source are really loaded from.
///
/// Variants:
/// * Source: The source itself, or another registry with the same crates.
/// * LocalRegistry: Folder with an `index` and `.crate` files.
/// * Directory: Folder with a folder for each package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Location {
    Source(PackageSource),
    LocalRegistry(PathBuf),
    Directory(PathBuf)
}

impl SourceConfig {
    /// Gets the index of the registry this section describes, if there is one.
    pub fn registry(&self) -> Option<&str> { self.registry.as_deref() }

    /// Fills in everything that is not set yet.
    ///
    /// # Parameters
    /// * other: Section with the same name in a file that is less important.
    /// * base: Folder that the paths of `other` start at.
    pub fn merge(&mut self, other: Self, base: &Path) {
        let Self { registry, local_registry, directory, git, branch, tag, rev, replace_with } = other;
        for (value, other) in [
            (&mut self.registry, registry),
            (&mut self.git, git),
            (&mut self.branch, branch),
            (&mut self.tag, tag),
            (&mut self.rev, rev),
            (&mut self.replace_with, replace_with)
        ] {
            *value = value.take().or(other);
        }
        for (value, other) in [(&mut self.local_registry, local_registry), (&mut self.directory, directory)] {
            *value = value.take().or(other.map(|path| base.join(path)));
        }
    }

    /// Gets the place this section describes, `None` if it only has a name.
    fn location(&self, name: &str) -> anyhow::Result<Option<Location>> {
        let mut locations = Vec::new();
        if let Some(url) = &self.registry { locations.push(Location::Source(registry_source(url)?)); }
        if let Some(path) = &self.local_registry { locations.push(Location::LocalRegistry(path.clone())); }
        if let Some(path) = &self.directory { locations.push(Location::Directory(path.clone())); }
        if let Some(url) = &self.git {
            let reference = match (&self.rev, &self.tag, &self.branch) {
                (None, None, None) => GitReference::Default,
                (Some(rev), None, None) => GitReference::Commit(rev.clone()),
                (None, Some(tag), None) => GitReference::Tag(tag.clone()),
                (None, None, Some(branch)) => GitReference::Branch(branch.clone()),
                _ => anyhow::bail!("It can only have one of \"branch\", \"tag\" and \"rev\"")
            };
            locations.push(Location::Source(PackageSource::Git { url: repository_id(url)?, reference, folder: None }));
        }

        anyhow::ensure!(
            locations.len() < 2,
            "{name:?} can only have one of \"registry\", \"local-registry\", \"directory\" and \"git\""
        );
        Ok(locations.pop())
    }
}

/// Finds where the packages of a source are really loaded from, by following every `replace-with`.
///
/// # Parameters
/// * sources: Every `[source]` section by its name.
/// * index: Finds the index of a registry by its name.
/// * source: Registry as returned by `Registries::find`, or a git repository.
///
/// # Errors
/// * A section is not valid.
/// * A replacement does not exist, or leads back to itself.
/// * A git repository is replaced by something else than a directory, or a registry by a repository.
pub fn find_location(
    sources: &BTreeMap<String, SourceConfig>,
    index: impl Fn(&str) -> Option<String>,
    source: &PackageSource
) -> anyhow::Result<Location> {
    // the place of a package in its repository does not matter
    let source = match source {
        PackageSource::Git { url, reference, .. } =>
            PackageSource::Git { url: repository_id(url)?, reference: reference.clone(), folder: None },
        source => source.clone()
    };
    let original = Location::Source(source.clone());
    let locate = |name: &str| -> anyhow::Result<Location> {
        let config = sources.get(name);
        if let Some(location) = config.map(|config| config.location(name)).transpose()?.flatten() { return Ok(location) }
        if name == CRATES_IO_NAME { return Ok(Location::Source(PackageSource::Cargo)) }
        if let Some(url) = index(name) { return Ok(Location::Source(registry_source(&url)?)) }
        anyhow::ensure!(config.is_none(), "It needs a \"registry\", \"local-registry\", \"directory\" or \"git\"");
        anyhow::bail!("There is no source or registry with this name")
    };
    let locate = |name: &str| locate(name)
        .with_context(|| format!("Failed to use [source.{:?}] of cargo's config", hide_credentials(name)));

    // find the section of this source, others with the same location have no effect without a replacement
    let mut current = None;
    for (name, config) in sources {
        if config.replace_with.is_some() && locate(name)? == original { current = Some(name); }
    }
    let Some(start) = current else { return Ok(original) };

    // follow the names until there is nothing left to replace
    let mut visited = vec![start];
    while let Some(next) = sources.get(visited[visited.len() - 1]).and_then(|config| config.replace_with.as_ref()) {
        anyhow::ensure!(!visited.contains(&next), "The sources {visited:?} replace each other in a cycle");
        visited.push(next);
    }
    let location = locate(visited[visited.len() - 1])?;
    let is_supported = match (&source, &location) {
        (_, location) if *location == original => true,
        (PackageSource::Git { .. }, location) => matches!(location, Location::Directory(_)),
        (_, location) => !matches!(location, Location::Source(PackageSource::Git { .. }))
    };
    anyhow::ensure!(
        is_supported,
        "Source {start:?} cannot be replaced with {:?}, registries need a registry or folder and git \
        repositories need a \"directory\"",
        visited[visited.len() - 1]
    );
    Ok(location)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resolver::test_packages::message;

    /// Finds the location of a source with a config file in `/p/.cargo`.
    fn locate(config: &str, source: &PackageSource) -> anyhow::Result<Location> {
        let mut sources = BTreeMap::<String, SourceConfig>::new();
        for (name, config) in toml::from_str::<BTreeMap<String, SourceConfig>>(config)? {
            sources.entry(name).or_default().merge(config, Path::new("/p"));
        }
        let index = |name: &str| (name == "named").then(|| "sparse+https://named/".to_string());
        find_location(&sources, index, source)
    }

    #[test]
    fn replacements_are_followed_to_the_end() -> anyhow::Result<()> {
        let remote = |url: &str| PackageSource::Remote { url: url.to_string() };
        let config = "[crates-io]\nreplace-with = \"a\"\n\
            [a]\nregistry = \"sparse+https://a\"\nreplace-with = \"b\"\n[b]\ndirectory = \"vendor\"";
        for source in [PackageSource::Cargo, remote("sparse+https://a/")] {
            assert_eq!(locate(config, &source)?, Location::Directory("/p/vendor".into()));
        }
        let other = remote("sparse+https://other/");
        assert_eq!(locate(config, &other)?, Location::Source(other));

        // names of registries can be used, and a repository is the same however its url is written
        let config = "[crates-io]\nreplace-with = \"named\"";
        assert_eq!(locate(config, &PackageSource::Cargo)?, Location::Source(remote("sparse+https://named/")));
        let git = |branch: &str| PackageSource::Git {
            url: "https://github.com/A/B.git".to_string(),
            reference: GitReference::Branch(branch.to_string()),
            folder: Some("c".into())
        };
        let config = "[x]\ngit = \"https://github.com/a/b\"\nbranch = \"dev\"\nreplace-with = \"y\"\n[y]\ndirectory = \"/v\"";
        assert_eq!(locate(config, &git("dev"))?, Location::Directory("/v".into()));
        assert!(matches!(locate(config, &git("other"))?, Location::Source(_)));
        Ok(())
    }

    #[test]
    fn unusable_replacements_are_clear_errors() {
        for (config, expected) in [
            ("[crates-io]\nreplace-with = \"a\"\n[a]\ndirectory = \"v\"\nreplace-with = \"crates-io\"", "in a cycle"),
            ("[crates-io]\nreplace-with = \"crates-io\"", "in a cycle"),
            ("[crates-io]\nreplace-with = \"a\"", "no source or registry"),
            ("[crates-io]\nreplace-with = \"a\"\n[a]", "needs a \"registry\""),
            ("[crates-io]\nreplace-with = \"a\"\n[a]\ndirectory = \"v\"\nlocal-registry = \"r\"", "only have one of"),
            ("[crates-io]\nreplace-with = \"a\"\n[a]\ngit = \"https://a/b\"", "cannot be replaced with"),
            ("[crates-io]\nreplace-with = \"a\"\n[a]\ngit = \"https://a/b\"\ntag = \"c\"\nrev = \"d\"", "only have one of")
        ] {
            let error = message(locate(config, &PackageSource::Cargo));
            assert!(error.contains(expected), "{config}: {error}");
        }
    }
}
