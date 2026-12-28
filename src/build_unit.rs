use std::{collections::BTreeMap, env, fs, path::{Path, PathBuf}, time::SystemTime};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{CompilerSettings, Edition, PackageType, TargetKind, canonicalize, is_expected, unique_name};

/// Version of the key and record formats.  Raise it whenever either of them or the arguments for rustc
/// change, since every project of the user shares these files.
const FORMAT_VERSION: u32 = 4;

/// Variables that rustc and the linker read without reporting it.
const COMPILER_VARIABLES: [&str; 3] = ["MACOSX_DEPLOYMENT_TARGET", "SDKROOT", "RUSTC_BOOTSTRAP"];

/// Everything that is known to affect a compiled file before rustc runs.
///
/// Fields:
/// * rustc: Full output of `rustc -vV`, includes the commit and host.
/// * cfgs: Every cfg of the target, these can depend on the processor of this machine.
/// * rustflags: Arguments of the user for rustc.
/// * flag_files: Hash of every file in these arguments, see `flag_files`.
/// * linker: Program that links, if the user chose one.
/// * environment: Variables that affect every crate, see `compiler_environment`.
/// * name: Name of the package.
/// * version: Version of the package.
/// * source: Checksum of a published package, or a hash of the manifest of a local one.
/// * crate_name: Name of the crate that is compiled.
/// * crate_types: Kinds of files that are compiled, build scripts are a `Bin`.
/// * kind: What the crate is for.
/// * target: Name of the crate or program in the manifest, can have hyphens.
/// * path: Root source file, relative to the package.
/// * is_test: Whether the tests of the crate are compiled.
/// * harness: Whether rustc adds a `main` that runs the tests.
/// * target_env: Variables that only this kind of crate has, these can have paths of the project.
/// * edition: Rust edition of the crate.
/// * features: Enabled features, sorted.
/// * settings: Compiler settings.
/// * dependencies: Name in code and artifact id of every direct dependency, sorted.
/// * build_script: Digest of what the build script produced, if there is one.
#[derive(Debug, Serialize)]
pub struct BuildUnit<'a> {
    pub rustc: &'a str,
    pub cfgs: &'a str,
    pub rustflags: &'a [String],
    pub flag_files: BTreeMap<PathBuf, Option<String>>,
    pub linker: Option<&'a Path>,
    pub environment: BTreeMap<&'a str, Option<String>>,
    pub name: &'a str,
    pub version: String,
    pub source: &'a str,
    pub crate_name: &'a str,
    pub crate_types: &'a [PackageType],
    pub kind: TargetKind,
    pub target: &'a str,
    pub path: String,
    pub is_test: bool,
    pub harness: bool,
    pub target_env: BTreeMap<String, String>,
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

    /// Hashes only what stays the same if a crate or one of its dependencies changes.  Results with the
    /// same slot replace each other, so only the last ones are kept.
    ///
    /// # Errors
    /// * The unit cannot be serialized.
    pub fn slot(&self) -> anyhow::Result<String> {
        let target = (self.kind, self.target, self.is_test);
        hash_json(&(self.crate_name, self.crate_types, target, self.features, self.settings, self.rustflags))
    }
}

/// Reads the variables that affect every compiled file.
pub fn compiler_environment() -> BTreeMap<&'static str, Option<String>> {
    COMPILER_VARIABLES
        .into_iter()
        .map(|name| (name, env::var(name).ok()))
        .collect()
}

/// Hashes the files that arguments for rustc name, for example a linker script.  Nothing else notices if
/// these change.
///
/// # Parameters
/// * rustflags: Arguments for rustc.
/// * root: Folder that relative paths start at.
///
/// # Errors
/// * A file cannot be read.
pub fn flag_files(rustflags: &[String], root: &Path) -> anyhow::Result<BTreeMap<PathBuf, Option<String>>> {
    // paths can be behind other text, for example `-Clink-arg=-Wl,-T,path` or `-Clink-arg=-Tpath`
    rustflags
        .iter()
        .flat_map(|flag| flag.split(['=', ',']).chain([flag.as_str()]))
        .flat_map(|part| [Some(part), part.strip_prefix("-T")])
        .flatten()
        .filter(|part| part.contains(['/', '\\', '.']))
        .map(|part| root.join(part))
        .filter(|file| file.is_file())
        .map(|file| Ok((file.clone(), hash_path(&file, false)?)))
        .collect()
}

/// Inputs that are only known after rustc or a build script ran, with the values they had.
///
/// Fields:
/// * env: Hash of every environment variable that was read, `None` if it was not set.  The values can
///   be secret, so they are never saved.
/// * files: Hash of every file or folder that was read, `None` if it did not exist.
/// * root: Folder of the package, `None` if its location was not used.
/// * out_dir: Output folder of the build script, `None` if its location was not used.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedInputs {
    pub env: BTreeMap<String, Option<String>>,
    pub files: BTreeMap<String, Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub out_dir: Option<PathBuf>
}

impl ObservedInputs {
    /// Saves the hash of the current value of an environment variable.
    ///
    /// # Parameters
    /// * name: Name of the variable.
    pub fn add_env(&mut self, name: &str) {
        let value = env::var_os(name).map(|value| hash_bytes(value.as_encoded_bytes()));
        self.env.insert(name.to_string(), value);
    }

    /// Checks if a variable was set that shared results must not depend on.
    pub fn has_private_env(&self) -> bool {
        self.env.iter().any(|(name, value)| value.is_some() && !is_expected(name))
    }

    /// Checks if one of some variables was read.
    ///
    /// # Parameters
    /// * names: Names of the variables.
    pub fn has_any_env(&self, names: &[String]) -> bool { names.iter().any(|name| self.env.contains_key(name)) }

    /// Saves the current hash of a file or folder.
    ///
    /// # Parameters
    /// * root: Folder that relative paths start at.
    /// * path: File or folder, relative to `root` or absolute.
    ///
    /// # Errors
    /// * The path exists but cannot be read.
    pub fn add_file(&mut self, root: &Path, path: &str) -> anyhow::Result<()> {
        // the folder of the whole package also contains files that are not part of it
        let file = root.join(path);
        let is_package = path.is_empty() || canonicalize(&file) == canonicalize(root);
        self.files.insert(path.to_string(), hash_path(&file, is_package)?);
        Ok(())
    }

    /// Saves the current hash of a file or folder that was read since `start`.
    ///
    /// If it changed after that, nobody knows which content was read.  It is saved so that the result is
    /// never used again.
    ///
    /// # Parameters
    /// * root: Folder that relative paths start at.
    /// * path: File or folder, relative to `root` or absolute.
    /// * start: When something started to read it.
    ///
    /// # Errors
    /// * The path exists but cannot be read.
    pub fn add_read_file(&mut self, root: &Path, path: &str, start: SystemTime) -> anyhow::Result<()> {
        self.add_file(root, path)?;
        if is_changed_since(&root.join(path), start) {
            self.files.insert(path.to_string(), Some(format!("changed-{}", unique_name())));
        }
        Ok(())
    }

    /// Checks if every input still has the value that was saved.
    ///
    /// # Parameters
    /// * root: Folder that relative paths start at.
    /// * out_dir: Output folder of the build script, if there is one.
    ///
    /// # Errors
    /// * A file exists but cannot be read.
    pub fn is_current(&self, root: &Path, out_dir: Option<&Path>) -> anyhow::Result<bool> {
        let mut current = Self::default();
        for name in self.env.keys() { current.add_env(name); }
        for path in self.files.keys() { current.add_file(root, path)?; }
        if self.root.is_some() { current.root = Some(root.to_path_buf()); }
        if self.out_dir.is_some() { current.out_dir = out_dir.map(Path::to_path_buf); }
        Ok(current == *self)
    }
}

/// Saved next to a compiled file, a build can only reuse the file if this is still correct.
///
/// Fields:
/// * key: Key of the unit that was compiled, the root package has no key in its file name.
/// * slot: Same for all files that replace each other, see `BuildUnit::slot`.
/// * id: Hash of the key, the observed inputs and the file.  Dependents use it in their own key, so they
///   are never combined with another file than the one they were compiled with.
/// * observed: Inputs that were found while compiling.
/// * portable: Whether the file is free of paths of this machine.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtifactRecord {
    pub key: String,
    pub slot: String,
    pub id: String,
    pub observed: ObservedInputs,
    pub portable: bool
}

impl ArtifactRecord {
    /// Creates the record of a file that was just compiled.
    ///
    /// # Parameters
    /// * key: Key of the unit that was compiled.
    /// * slot: Slot of the unit.
    /// * observed: Inputs that were found while compiling.
    /// * content_hash: Hash of the compiled file.
    /// * portable: Whether the file is free of paths of this machine.
    ///
    /// # Errors
    /// * The inputs cannot be serialized.
    pub fn new(
        key: &str,
        slot: &str,
        observed: ObservedInputs,
        content_hash: &str,
        portable: bool
    ) -> anyhow::Result<Self> {
        let id = hash_json(&(key, &observed, content_hash))?;
        Ok(Self { key: key.to_string(), slot: slot.to_string(), id, observed, portable })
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

/// Checks if a file, or anything below a folder, changed since a moment.
fn is_changed_since(path: &Path, start: SystemTime) -> bool {
    let is_changed = fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .is_ok_and(|modified| modified >= start);
    is_changed || fs::read_dir(path).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|entry| is_changed_since(&entry.path(), start))
    })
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
            cfgs: "unix",
            rustflags: &[],
            flag_files: BTreeMap::new(),
            linker: None,
            environment: BTreeMap::new(),
            name: "a",
            version: "1.0.0".to_string(),
            source: "checksum",
            crate_name: "a",
            crate_types: &[PackageType::Lib],
            kind: TargetKind::Lib,
            target: "a",
            path: "src/lib.rs".to_string(),
            is_test: false,
            harness: true,
            target_env: BTreeMap::new(),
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
        let release = CompilerSettings::release();
        let features = ["x".to_string()];
        let key = unit(&settings).key()?;
        assert_eq!(key, unit(&settings).key()?);

        // change one input at a time
        let changed = [
            BuildUnit { rustc: "rustc 1.0.1", ..unit(&settings) },
            BuildUnit { cfgs: "unix\navx2", ..unit(&settings) },
            BuildUnit { rustflags: &features, ..unit(&settings) },
            BuildUnit { flag_files: BTreeMap::from([(PathBuf::from("a"), None)]), ..unit(&settings) },
            BuildUnit { linker: Some(Path::new("ld")), ..unit(&settings) },
            BuildUnit { environment: BTreeMap::from([("SDKROOT", None)]), ..unit(&settings) },
            BuildUnit { version: "1.0.1".to_string(), ..unit(&settings) },
            BuildUnit { source: "other", ..unit(&settings) },
            BuildUnit { crate_types: &[PackageType::Lib, PackageType::Cdylib], ..unit(&settings) },
            BuildUnit { kind: TargetKind::Example, ..unit(&settings) },
            BuildUnit { target: "a-b", ..unit(&settings) },
            BuildUnit { path: "src/other.rs".to_string(), ..unit(&settings) },
            BuildUnit { is_test: true, ..unit(&settings) },
            BuildUnit { harness: false, ..unit(&settings) },
            BuildUnit { target_env: BTreeMap::from([("A".to_string(), "1".to_string())]), ..unit(&settings) },
            BuildUnit { edition: Edition::E2024, ..unit(&settings) },
            BuildUnit { features: &features, ..unit(&settings) },
            BuildUnit { dependencies: vec![("b".to_string(), "id2".to_string())], ..unit(&settings) },
            BuildUnit { build_script: Some("digest"), ..unit(&settings) },
            BuildUnit { settings: &release, ..unit(&settings) }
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
    fn files_in_flags_are_found() -> anyhow::Result<()> {
        let root = env::temp_dir().join(format!("ingot-flags-{}", std::process::id()));
        fs::create_dir_all(&root)?;
        fs::write(root.join("link.ld"), "1")?;
        let file = root.join("link.ld");
        let find = |flag: &str| flag_files(&[flag.to_string()], &root);
        for flag in ["-Clink-arg=-Tlink.ld", "-Clink-arg=-Wl,-T,link.ld", "link.ld", &format!("-Cprofile-use={}", file.display())] {
            assert_eq!(find(flag)?.into_keys().collect::<Vec<_>>(), [file.clone()], "{flag}");
        }
        assert!(find("-Copt-level=3")?.is_empty() && find("-Clink-arg=missing.ld")?.is_empty());
        let before = find("link.ld")?;
        fs::write(&file, "2")?;
        assert_ne!(find("link.ld")?, before);
        fs::remove_dir_all(&root)?;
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
        assert!(observed.is_current(&root, None)?);
        assert!(package.is_current(&root, None)?);

        // a file that did not exist before does
        fs::write(root.join("missing.txt"), "")?;
        assert!(!observed.is_current(&root, None)?);
        assert!(!package.is_current(&root, None)?);
        fs::remove_file(root.join("missing.txt"))?;
        fs::write(root.join("a.txt"), "2")?;
        assert!(!observed.is_current(&root, None)?);

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn record_id_depends_on_observed_inputs() -> anyhow::Result<()> {
        let mut observed = ObservedInputs::default();
        let create = |observed: &ObservedInputs, content: &str| {
            ArtifactRecord::new("key", "slot", observed.clone(), content, true)
        };
        let first = create(&observed, "")?;
        assert_ne!(first.id, create(&observed, "other")?.id);
        observed.env.insert("A".to_string(), Some("1".to_string()));
        assert_ne!(first.id, create(&observed, "")?.id);
        Ok(())
    }

    #[test]
    fn a_file_that_changes_while_it_is_read_is_never_current() -> anyhow::Result<()> {
        let root = env::temp_dir().join(format!("ingot-changed-{}", std::process::id()));
        fs::create_dir_all(root.join("folder"))?;
        fs::write(root.join("folder/file"), "1")?;
        let before = SystemTime::UNIX_EPOCH;
        let after = SystemTime::now() + std::time::Duration::from_secs(60);
        for path in ["folder/file", "folder"] {
            let mut observed = ObservedInputs::default();
            observed.add_read_file(&root, path, after)?;
            assert!(observed.is_current(&root, None)?);
            observed.add_read_file(&root, path, before)?;
            assert!(!observed.is_current(&root, None)?);
        }

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn values_of_variables_are_not_saved() -> anyhow::Result<()> {
        let mut observed = ObservedInputs::default();
        observed.add_env("PATH");
        assert!(!observed.has_private_env());
        assert!(!serde_json::to_string(&observed)?.contains(&env::var("PATH")?));
        observed.env.insert("OTHER".to_string(), None);
        assert!(!observed.has_private_env());
        observed.env.insert("OTHER".to_string(), Some(String::new()));
        assert!(observed.has_private_env());
        Ok(())
    }
}
