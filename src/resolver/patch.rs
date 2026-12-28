use std::path::{Path, PathBuf};

use anyhow::Context;

use crate::{CrateDependency, DependencyConfig, Workspace, canonicalize, check_git_keys_of, hide_credentials, read_manifest};

/// Settings of a dependency that do nothing in a patch, like in cargo.
const UNUSED_KEYS: [&str; 4] = ["features", "default-features", "default_features", "optional"];

/// An entry of a `[patch]` section, which replaces a package in the whole graph.
///
/// Fields:
/// * target: What is patched, `crates-io`, the name of a registry, or the url of a registry or repository.
/// * dependency: Where the replacement is.
/// * file: File that has the entry.
#[derive(Debug, Clone)]
pub struct Patch {
    pub target: String,
    pub dependency: CrateDependency,
    pub file: PathBuf
}

impl Patch {
    /// Reads every entry of a `[patch]` section.
    ///
    /// # Parameters
    /// * patches: The section, a table of dependencies for everything that is patched.
    /// * file: File of the section, for messages.
    /// * folder: Folder that paths start at.
    ///
    /// # Errors
    /// * An entry is not a valid dependency.
    pub fn parse(patches: &toml::Table, file: &Path, folder: &Path) -> anyhow::Result<Vec<Self>> {
        let mut parsed = Vec::new();
        for (target, entries) in patches {
            let shown = hide_credentials(target);
            let entries = entries
                .as_table()
                .with_context(|| format!("[patch.{shown:?}] in {file:?} is not a table"))?;
            for (name, value) in entries {
                let label = format!("patch.{shown}.{name}");
                check_git_keys_of(&label, value).with_context(|| format!("Failed to use {file:?}"))?;
                for key in UNUSED_KEYS {
                    if value.get(key).is_none() { continue }
                    eprintln!("warning: {key:?} of {label:?} does nothing, set it where the package is a dependency");
                }

                // the message of serde could show the password of a url
                let config = value
                    .clone()
                    .try_into::<DependencyConfig>()
                    .map_err(|error| anyhow::anyhow!(hide_credentials(&error.to_string())))
                    .with_context(|| format!("{label:?} in {file:?} is not a valid dependency"))?;
                let dependency = config.to_crate_dependency(name, "normal", None, folder)?;
                parsed.push(Self { target: target.clone(), dependency, file: file.to_path_buf() });
            }
        }
        Ok(parsed)
    }

    /// Checks if another entry is for the same thing and has the same key, so only one can be used.
    ///
    /// # Parameters
    /// * other: Entry to compare with.
    pub fn is_same_entry(&self, other: &Self) -> bool {
        self.target == other.target && self.dependency.name == other.dependency.name
    }
}

/// Reads the `[patch]` section of a workspace.
///
/// Like in cargo only the root can have one, shows a warning for those of other members.
///
/// # Parameters
/// * workspace: Workspace that is built.
///
/// # Errors
/// * A manifest cannot be read.
/// * An entry is not a valid dependency.
pub fn load_patches(workspace: &Workspace) -> anyhow::Result<Vec<Patch>> {
    let root = canonicalize(workspace.folder());
    for folder in workspace.members().keys() {
        if canonicalize(folder) == root || !read_manifest(folder)?.contains_key("patch") { continue }
        eprintln!(
            "warning: The [patch] of {:?} is ignored, move it to the root of the workspace in {:?}",
            folder.join("Cargo.toml"),
            workspace.folder()
        );
    }

    match read_manifest(workspace.folder())?.get("patch") {
        Some(toml::Value::Table(patches)) =>
            Patch::parse(patches, &workspace.folder().join("Cargo.toml"), workspace.folder()),
        Some(_) => anyhow::bail!("\"patch\" in {:?} is not a table", workspace.folder().join("Cargo.toml")),
        None => Ok(Vec::new())
    }
}
