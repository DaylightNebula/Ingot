use std::{collections::BTreeMap, env, fs, path::{Path, PathBuf}};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{CompilerSettings, Edition, PackageType};

/// Version of the key and record formats, raise it whenever either of them changes.
const FORMAT_VERSION: u32 = 1;

/// Everything that is known to affect a compiled file before rustc runs.
///
/// Fields:
/// * rustc: Full output of `rustc -vV`, includes the commit and host.
/// * deployment_target: Value of `MACOSX_DEPLOYMENT_TARGET`, which rustc reads without reporting it.
/// * name: Name of the package.
/// * version: Version of the package.
/// * source: Checksum of a published package, or a hash of the manifest of a local one.
/// * crate_name: Name of the crate that is compiled.
/// * crate_type: Kind of file that is compiled, build scripts are a `Bin`.
/// * edition: Rust edition of the crate.
/// * features: Enabled features, sorted.
/// * settings: Compiler settings.
/// * dependencies: Name in code and artifact id of every direct dependency, sorted.
/// * build_script: Digest of what the build script produced, if there is one.
#[derive(Debug, Serialize)]
pub struct BuildUnit<'a> {
    pub rustc: &'a str,
    pub deployment_target: Option<String>,
    pub name: &'a str,
    pub version: String,
    pub source: &'a str,
    pub crate_name: &'a str,
    pub crate_type: PackageType,
    pub edition: Edition,
    pub features: &'a [String],
    pub settings: &'a CompilerSettings,
    pub dependencies: Vec<(String, String)>,
    pub build_script: Option<&'a str>
}

impl BuildUnit<'_> {
    /// Hashes this unit into the key that names its compiled file.
    ///
    /// # Errors
    /// * The unit cannot be serialized.
    pub fn key(&self) -> anyhow::Result<String> { hash_json(&(FORMAT_VERSION, self)) }
}

/// Inputs that are only known after rustc or a build script ran, with the values they had.
///
/// Fields:
/// * env: Environment variables that were read, `None` if they were not set.
/// * files: Hash of every file or folder that was read, `None` if it did not exist.
/// * root: Folder of the package, `None` if its location was not used.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedInputs {
    pub env: BTreeMap<String, Option<String>>,
    pub files: BTreeMap<String, Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<PathBuf>
}

impl ObservedInputs {
    /// Saves the current value of an environment variable.
    ///
    /// # Parameters
    /// * name: Name of the variable.
    pub fn add_env(&mut self, name: &str) {
        self.env.insert(name.to_string(), env::var(name).ok());
    }

    /// Saves the current hash of a file or folder.
    ///
    /// # Parameters
    /// * root: Folder that relative paths start at.
    /// * path: File or folder, relative to `root` or absolute.
    ///
    /// # Errors
    /// * The path exists but cannot be read.
    pub fn add_file(&mut self, root: &Path, path: &str) -> anyhow::Result<()> {
        // an empty path is the whole package, which also contains files that are not part of it
        let hash = hash_path(&root.join(path), path.is_empty())?;
        self.files.insert(path.to_string(), hash);
        Ok(())
    }

    /// Checks if every input still has the value that was saved.
    ///
    /// # Parameters
    /// * root: Folder that relative paths start at.
    ///
    /// # Errors
    /// * A file exists but cannot be read.
    pub fn is_current(&self, root: &Path) -> anyhow::Result<bool> {
        let mut current = Self::default();
        for name in self.env.keys() { current.add_env(name); }
        for path in self.files.keys() { current.add_file(root, path)?; }
        if self.root.is_some() { current.root = Some(root.to_path_buf()); }
        Ok(current == *self)
    }
}

/// Saved next to a compiled file, a build can only reuse the file if this is still correct.
///
/// Fields:
/// * key: Key of the unit that was compiled, the root package has no key in its file name.
/// * id: Hash of the key and the observed inputs, dependents use it in their own key.
/// * observed: Inputs that were found while compiling.
/// * portable: Whether the file is free of paths of this machine.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtifactRecord {
    pub key: String,
    pub id: String,
    pub observed: ObservedInputs,
    pub portable: bool
}

impl ArtifactRecord {
    /// Creates the record of a file that was just compiled.
    ///
    /// # Parameters
    /// * key: Key of the unit that was compiled.
    /// * observed: Inputs that were found while compiling.
    /// * portable: Whether the file is free of paths of this machine.
    ///
    /// # Errors
    /// * The inputs cannot be serialized.
    pub fn new(key: &str, observed: ObservedInputs, portable: bool) -> anyhow::Result<Self> {
        Ok(Self { key: key.to_string(), id: hash_json(&(key, &observed))?, observed, portable })
    }
}

/// Hashes any serializable value.  Maps must be sorted for the hash to be stable.
///
/// # Parameters
/// * value: Value to hash.
///
/// # Errors
/// * The value cannot be serialized.
pub fn hash_json(value: &impl Serialize) -> anyhow::Result<String> {
    let json = serde_json::to_vec(value).context("Failed to serialize a hash input")?;
    Ok(hash_bytes(&json))
}

/// Hashes bytes with SHA-256 and returns lowercase hex.
///
/// # Parameters
/// * bytes: Bytes to hash.
pub fn hash_bytes(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Hashes a file, or every file below a folder.
///
/// # Parameters
/// * path: File or folder to hash.
/// * is_package: Whether to skip `target` and hidden folders.
///
/// # Errors
/// * The path exists but cannot be read.
pub fn hash_path(path: &Path, is_package: bool) -> anyhow::Result<Option<String>> {
    if !path.exists() { return Ok(None) }
    if !path.is_dir() {
        let bytes = fs::read(path).with_context(|| format!("Failed to read {path:?}"))?;
        return Ok(Some(hash_bytes(&bytes)))
    }

    // hash the name and content of every entry
    let mut entries = BTreeMap::new();
    for entry in fs::read_dir(path).with_context(|| format!("Failed to list {path:?}"))? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_skipped = is_package && (name == "target" || name.starts_with('.'));
        if is_skipped && entry.file_type()?.is_dir() { continue }
        entries.insert(name, hash_path(&entry.path(), is_package)?);
    }
    Ok(Some(hash_json(&entries)?))
}

/// Reads a JSON record, returns `None` if it is missing or cannot be used.
///
/// # Parameters
/// * path: File of the record.
pub fn read_record<T: for<'a> Deserialize<'a>>(path: &Path) -> Option<T> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

/// Writes a JSON record.
///
/// # Parameters
/// * path: File to write.
/// * record: Record to save.
///
/// # Errors
/// * The record cannot be serialized or written.
pub fn write_record(path: &Path, record: &impl Serialize) -> anyhow::Result<()> {
    let json = serde_json::to_vec_pretty(record).context("Failed to serialize a record")?;
    fs::write(path, json).with_context(|| format!("Failed to write {path:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Creates a unit that tests can change.
    fn unit(settings: &CompilerSettings) -> BuildUnit<'_> {
        BuildUnit {
            rustc: "rustc 1.0.0",
            deployment_target: None,
            name: "a",
            version: "1.0.0".to_string(),
            source: "checksum",
            crate_name: "a",
            crate_type: PackageType::Lib,
            edition: Edition::E2021,
            features: &[],
            settings,
            dependencies: vec![("b".to_string(), "id".to_string())],
            build_script: None
        }
    }

    #[test]
    fn key_is_stable_and_depends_on_every_input() -> anyhow::Result<()> {
        let settings = CompilerSettings::dev();
        let features = ["x".to_string()];
        let key = unit(&settings).key()?;
        assert_eq!(key, unit(&settings).key()?);

        // change one input at a time
        let changed = [
            BuildUnit { rustc: "rustc 1.0.1", ..unit(&settings) },
            BuildUnit { deployment_target: Some("15.0".to_string()), ..unit(&settings) },
            BuildUnit { version: "1.0.1".to_string(), ..unit(&settings) },
            BuildUnit { source: "other", ..unit(&settings) },
            BuildUnit { crate_type: PackageType::ProcMacro, ..unit(&settings) },
            BuildUnit { edition: Edition::E2024, ..unit(&settings) },
            BuildUnit { features: &features, ..unit(&settings) },
            BuildUnit { dependencies: vec![("b".to_string(), "id2".to_string())], ..unit(&settings) },
            BuildUnit { build_script: Some("digest"), ..unit(&settings) }
        ];
        let mut keys = changed
            .iter()
            .map(BuildUnit::key)
            .collect::<anyhow::Result<Vec<_>>>()?;
        keys.push(key);
        keys.sort();
        keys.dedup();
        assert_eq!(keys.len(), changed.len() + 1);
        Ok(())
    }

    #[test]
    fn observed_inputs_notice_changed_and_new_files() -> anyhow::Result<()> {
        let root = env::temp_dir().join(format!("ingot-observed-{}", std::process::id()));
        fs::create_dir_all(root.join("target"))?;
        fs::write(root.join("a.txt"), "1")?;
        let mut observed = ObservedInputs::default();
        observed.add_file(&root, "a.txt")?;
        observed.add_file(&root, "missing.txt")?;
        let mut package = ObservedInputs::default();
        package.add_file(&root, "")?;

        // writing the same content again or building does not count as a change
        fs::write(root.join("a.txt"), "1")?;
        fs::write(root.join("target/file"), "1")?;
        assert!(observed.is_current(&root)?);
        assert!(package.is_current(&root)?);

        // a file that did not exist before does
        fs::write(root.join("missing.txt"), "")?;
        assert!(!observed.is_current(&root)?);
        assert!(!package.is_current(&root)?);
        fs::remove_file(root.join("missing.txt"))?;
        fs::write(root.join("a.txt"), "2")?;
        assert!(!observed.is_current(&root)?);

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn record_id_depends_on_observed_inputs() -> anyhow::Result<()> {
        let mut observed = ObservedInputs::default();
        let first = ArtifactRecord::new("key", observed.clone(), true)?;
        observed.env.insert("A".to_string(), Some("1".to_string()));
        let second = ArtifactRecord::new("key", observed, true)?;
        assert_ne!(first.id, second.id);
        Ok(())
    }
}
