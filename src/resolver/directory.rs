use std::{collections::{BTreeMap, HashMap}, fs, path::{Path, PathBuf}};

use anyhow::Context;
use semver::Version;
use serde::Deserialize;

use crate::{Config, CrateMetadata, hash_bytes, hash_json, move_folder, parse_toml, temporary_path};

/// File in every vendored package with the checksums of the other ones.
const CHECKSUM_FILE: &str = ".cargo-checksum.json";

/// Packages in folders that `cargo vendor` created.
///
/// Fields:
/// * packages: Folders of every package by name, for each vendor folder that was used already.
#[derive(Debug, Default)]
pub struct VendoredPackages {
    packages: HashMap<PathBuf, BTreeMap<String, Vec<PathBuf>>>
}

/// A package in a vendor folder.
///
/// Fields:
/// * folder: Folder of the package.
/// * metadata: The same data as in the index of a registry.  The checksum is empty if the package is not
///   from a registry.
#[derive(Debug, Clone)]
pub struct VendoredPackage {
    pub folder: PathBuf,
    pub metadata: CrateMetadata
}

/// The content of `CHECKSUM_FILE`.
///
/// Fields:
/// * files: SHA-256 of the files by their path.
/// * package: SHA-256 of the `.crate` file, `None` for packages from git.
#[derive(Debug, Deserialize)]
struct Checksums {
    files: BTreeMap<String, String>,
    #[serde(default)]
    package: Option<String>
}

impl VendoredPackages {
    /// Finds every version of a package.
    ///
    /// # Parameters
    /// * directory: Vendor folder.
    /// * name: Name of the package.
    ///
    /// # Errors
    /// * The vendor folder or a manifest in it cannot be read.
    /// * The folder does not have the package, or its checksums are missing.
    pub fn find(&mut self, directory: &Path, name: &str) -> anyhow::Result<Vec<VendoredPackage>> {
        if !self.packages.contains_key(directory) {
            let packages = list_packages(directory)
                .with_context(|| format!("Failed to read the vendored packages in {directory:?}"))?;
            self.packages.insert(directory.to_path_buf(), packages);
        }
        let folders = self.packages[directory]
            .get(name)
            .with_context(|| format!("There is no package {name:?} in {directory:?}, run `cargo vendor` again"))?;

        folders
            .iter()
            .map(|folder| {
                let mut metadata = Config::load(folder, Some(folder))?.config.to_crate_metadata(folder)?;
                metadata.cksum = read_checksums(folder)?.package.unwrap_or_default();
                Ok(VendoredPackage { folder: folder.clone(), metadata })
            })
            .collect()
    }
}

/// Checks the files of a vendored package, and copies them to a folder that never changes.
///
/// The folder depends on every file, so a package that was changed never replaces the original one.
/// Returns the folder and the hash of its content.
///
/// # Parameters
/// * folder: Folder of the package in the vendor folder.
/// * name: Name of the package.
/// * version: Version of the package.
/// * target: Finds the folder to copy to for a hash.
///
/// # Errors
/// * A file is missing or does not match its checksum.
/// * The files cannot be copied.
pub fn copy_vendored(
    folder: &Path,
    name: &str,
    version: &Version,
    target: impl Fn(&str) -> PathBuf
) -> anyhow::Result<(PathBuf, String)> {
    let checksums = read_checksums(folder)?;
    let mut paths = Vec::new();
    list_files(folder, Path::new(""), &mut paths)?;

    // like in cargo, files without a checksum are allowed
    let mut hashes = BTreeMap::new();
    for path in &paths {
        let file = folder.join(path);
        let hash = hash_bytes(&fs::read(&file).with_context(|| format!("Failed to read {file:?}"))?);
        hashes.insert(portable_path(path), hash);
    }
    for (path, expected) in &checksums.files {
        let actual = hashes
            .get(path)
            .with_context(|| format!("The vendored file {path:?} of {name:?} {version} is missing in {folder:?}"))?;
        anyhow::ensure!(
            actual.eq_ignore_ascii_case(expected),
            "The vendored file {path:?} of {name:?} {version} was changed in {folder:?}.  Use [patch] to change \
            a package, or `cargo vendor` to restore it"
        );
    }

    // several builds can do this at the same time, all but the first one throw their files away
    let hash = hash_json(&("vendored", checksums.package, &hashes))?;
    let target = target(&hash).join(format!("{name}-{version}"));
    if target.is_dir() { return Ok((target, hash)) }
    let temp = temporary_path(&target);
    for path in &paths {
        let (from, to) = (folder.join(path), temp.join(path));
        let parent = to.parent().context("File has no folder")?;
        fs::create_dir_all(parent).with_context(|| format!("Failed to create {parent:?}"))?;
        fs::copy(&from, &to).with_context(|| format!("Failed to copy {from:?} to {to:?}"))?;
    }
    move_folder(&temp, &target)?;
    Ok((target, hash))
}

/// Finds the folders of every package in a vendor folder by name.
fn list_packages(directory: &Path) -> anyhow::Result<BTreeMap<String, Vec<PathBuf>>> {
    let mut packages = BTreeMap::<String, Vec<PathBuf>>::new();
    for entry in fs::read_dir(directory).context("Failed to list the folder")? {
        // like cargo, ignore everything that is not a package
        let entry = entry?;
        let folder = entry.path();
        let manifest = folder.join("Cargo.toml");
        if entry.file_name().to_string_lossy().starts_with('.') || !manifest.is_file() { continue }

        let content = fs::read_to_string(&manifest).with_context(|| format!("Failed to read {manifest:?}"))?;
        let manifest_content = parse_toml::<toml::Table>(&content)
            .with_context(|| format!("Failed to parse {manifest:?}"))?;
        let name = manifest_content
            .get("package")
            .and_then(|package| package.get("name")?.as_str())
            .with_context(|| format!("The package in {manifest:?} has no name"))?;
        packages
            .entry(name.to_string())
            .or_default()
            .push(folder);
    }
    Ok(packages)
}

/// Reads the checksums of a vendored package.
fn read_checksums(folder: &Path) -> anyhow::Result<Checksums> {
    let file = folder.join(CHECKSUM_FILE);
    let content = fs::read(&file).with_context(|| format!("Failed to read {file:?}"))?;
    serde_json::from_slice(&content).with_context(|| format!("Failed to parse {file:?}"))
}

/// Lists every file of a package, relative to its folder.
fn list_files(root: &Path, folder: &Path, files: &mut Vec<PathBuf>) -> anyhow::Result<()> {
    let path = root.join(folder);
    for entry in fs::read_dir(&path).with_context(|| format!("Failed to list {path:?}"))? {
        let entry = entry?;
        let path = folder.join(entry.file_name());
        if path == Path::new(CHECKSUM_FILE) { continue }
        if entry.path().is_dir() { list_files(root, &path, files)?; } else { files.push(path); }
    }
    Ok(())
}

/// Writes a path like it is in `CHECKSUM_FILE`, which is the same on every system.
fn portable_path(path: &Path) -> String {
    path.components()
        .map(|part| part.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}
