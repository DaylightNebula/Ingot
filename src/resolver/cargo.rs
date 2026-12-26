use std::{collections::HashMap, path::{Path, PathBuf}};

use anyhow::Context;
use flate2::read::GzDecoder;
use nebfs::{File, LocalFileBackend, PathElement, VirtualFile, WriteMode};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tar::Archive;

use crate::{Dependency, DependencyKind, Edition, Package, PackageId, PackageResolver, PackageSource, PackageType};

/// Metadata of one published version of a crate, as stored in the crates.io index.
///
/// Fields:
/// * name: Name of the crate.
/// * vers: Version this entry describes.
/// * deps: Every dependency, including optional, dev and build ones.
/// * cksum: SHA-256 of the `.crate` file.
/// * features: Features and what they enable.
/// * features2: Features using the newer `dep:` and `?/` syntax, merge with `features`.
/// * yanked: Whether this version was yanked.
/// * links: Native library this crate links to.
#[allow(unused)]
#[derive(Debug, Clone, Deserialize)]
pub struct CrateMetadata {
    pub name: String,
    pub vers: semver::Version,
    pub deps: Vec<CrateDependency>,
    pub cksum: String,
    pub features: HashMap<String, Vec<String>>,
    #[serde(default)]
    pub features2: HashMap<String, Vec<String>>,
    pub yanked: bool,
    pub links: Option<String>
}

/// A dependency listed in the crates.io index.
///
/// Fields:
/// * name: Name used by the dependent crate, an alias if `package` is set.
/// * req: Range of versions that are accepted.
/// * features: Features to enable on the dependency.
/// * optional: Whether a feature has to enable this dependency.
/// * default_features: Whether default features are enabled.
/// * target: Target triple or `cfg(...)` this dependency is limited to.
/// * kind: `normal`, `build` or `dev`.
/// * package: Real crate name if the dependency was renamed.
#[allow(unused)]
#[derive(Debug, Clone, Deserialize)]
pub struct CrateDependency {
    pub name: String,
    pub req: semver::VersionReq,
    pub features: Vec<String>,
    pub optional: bool,
    pub default_features: bool,
    pub target: Option<String>,
    pub kind: Option<String>,
    pub package: Option<String>
}

/// The parts of a published crate's `Cargo.toml` that the index does not include.
///
/// Fields:
/// * package: The `[package]` section.
/// * lib: The `[lib]` section, missing if the crate uses the defaults.
#[derive(Debug, Deserialize)]
struct CrateManifest {
    package: ManifestPackage,
    lib: Option<ManifestLib>
}

/// The `[package]` section of a published crate.
///
/// Fields:
/// * edition: Rust edition, 2015 if the crate does not set one.
#[derive(Debug, Deserialize)]
struct ManifestPackage {
    #[serde(default = "default_edition")]
    edition: Edition
}

/// The `[lib]` section of a published crate.
///
/// Fields:
/// * path: Root source file, `src/lib.rs` if missing.
/// * proc_macro: Whether the crate is a proc macro.
#[derive(Debug, Default, Deserialize)]
struct ManifestLib {
    path: Option<PathBuf>,
    #[serde(default, rename = "proc-macro", alias = "proc_macro")]
    proc_macro: bool
}

/// Resolves a crates.io package into the internal `Package` representation.
///
/// Downloads and unpacks the source of the crate into the local dependency store, then picks an
/// exact version for each of its dependencies.  Optional, target specific and dev dependencies are
/// skipped.
///
/// # Parameters
/// * resolver: Provides the HTTP client and the local dependency store.
/// * package_id: Name and exact version of the crate to resolve.
///
/// # Errors
/// * The crate or its version does not exist, or cannot be downloaded.
/// * The archive does not match its checksum or cannot be unpacked.
/// * The manifest of the crate cannot be read or parsed.
/// * No published version matches one of the dependencies.
pub async fn resolve_cargo(
    resolver: &mut PackageResolver,
    package_id: &PackageId
) -> anyhow::Result<Package> {
    let name = package_id.name();
    let version = package_id.version();

    // download crate metadata
    let metadata = download_crate_index(resolver, name)
        .await?
        .into_iter()
        .find(|entry| entry.vers == *version)
        .with_context(|| format!("Failed to find crate {name:?} with version {version}"))?;

    // determine file locations for everyting
    let mut cargo_folder = resolver.local_dep_store.clone();
    let crate_file_name = format!("{}-{}.crate", name, metadata.vers);
    let dep_folder_name = format!("{}-{}", name, metadata.vers);
    cargo_folder.append(PathElement::Path("cargo".into()));
    let mut archive = cargo_folder.clone();
    archive.append(PathElement::Path(crate_file_name.clone()));
    let mut dep_folder = cargo_folder.clone();
    dep_folder.append(PathElement::Path(dep_folder_name));

    // download and unpack crate
    if dep_folder.metadata().await.is_err() {
        download_crate_archive(resolver, &metadata, &archive, &crate_file_name).await?;
        extract_crate(&archive, &metadata, &dep_folder).await?;
        archive.delete().await?;
    }

    // load the manifest, using the defaults cargo has for anything it leaves out
    let source = LocalFileBackend::new()?.resolve_path(&dep_folder);
    let manifest = read_manifest(&source).await?;
    let lib = manifest.lib.unwrap_or_default();
    let package_type = if lib.proc_macro { PackageType::ProcMacro } else { PackageType::Lib };
    let lib_root = source.join(lib.path.unwrap_or_else(|| "src/lib.rs".into()));

    // pick an exact version for every dependency
    let dependencies = resolve_dependencies(resolver, &metadata.deps).await?;

    Ok(Package::new(
        package_id.clone(),
        metadata.name,
        manifest.package.edition,
        package_type,
        lib_root,
        None, // todo read and exec build scripts
        metadata.links,
        metadata.cksum,
        dependencies
    ))
}

/// Edition cargo uses when a manifest does not set one.
fn default_edition() -> Edition { Edition::E2015 }

/// Reads the manifest of an unpacked crate.
async fn read_manifest(source: &Path) -> anyhow::Result<CrateManifest> {
    let path = source.join("Cargo.toml");
    let content = tokio::fs::read_to_string(&path)
        .await
        .with_context(|| format!("Failed to read {path:?}"))?;

    toml::from_str(&content)
        .with_context(|| format!("Failed to parse {path:?}"))
}

/// Picks the newest matching version of every dependency that is always needed.
async fn resolve_dependencies(
    resolver: &PackageResolver,
    deps: &[CrateDependency]
) -> anyhow::Result<Vec<Dependency>> {
    let mut resolved = Vec::new();
    for dep in deps {
        // todo enable optional dependencies from features, and evaluate target cfgs
        if dep.optional || dep.target.is_some() { continue }
        let kind = match dep.kind.as_deref() {
            Some("dev") => continue,
            Some("build") => DependencyKind::Build,
            _ => DependencyKind::Normal
        };

        // renamed dependencies store their real name in `package`
        let name = dep.package.as_ref().unwrap_or(&dep.name);
        let newest = download_crate_index(resolver, name)
            .await?
            .into_iter()
            .filter(|entry| !entry.yanked && dep.req.matches(&entry.vers))
            .max_by(|a, b| a.vers.cmp(&b.vers))
            .with_context(|| format!("No version of {name:?} matches {}", dep.req))?;

        let id = PackageId::new(newest.name, newest.vers, PackageSource::Cargo);
        resolved.push(Dependency::new(id, dep.features.clone(), kind));
    }

    Ok(resolved)
}

/// Downloads the index entries of every published version of a crate.
async fn download_crate_index(
    resolver: &PackageResolver,
    name: &str
) -> anyhow::Result<Vec<CrateMetadata>> {
    anyhow::ensure!(!name.is_empty() && name.is_ascii(), "Invalid crate name {name:?}");

    // determine index crates io url
    let lower = name.to_lowercase();
    let index_path = match lower.len() {
        1 => format!("1/{lower}"),
        2 => format!("2/{lower}"),
        3 => format!("3/{}/{lower}", &lower[..1]),
        _ => format!("{}/{}/{lower}", &lower[..2], &lower[2..4])
    };
    let url = format!("https://index.crates.io/{index_path}");

    // download the index file
    let body = resolver.http_client
        .get(&url)
        .send()
        .await
        .with_context(|| format!("Failed to request crate index from {url:?}"))?
        .error_for_status()
        .with_context(|| format!("Failed to find crate {name:?}"))?
        .text()
        .await
        .with_context(|| format!("Failed to read response from {url:?}"))?;

    // each line describes one version
    body.lines()
        .map(|line| {
            serde_json::from_str(line)
                .with_context(|| format!("Failed to parse index entry of {name:?}"))
        })
        .collect()
}

/// Downloads the `.crate` archive of a crate into the local dependency store.
async fn download_crate_archive(
    resolver: &PackageResolver,
    metadata: &CrateMetadata,
    file: &VirtualFile,
    file_name: &str
) -> anyhow::Result<()> {
    let CrateMetadata { name, vers, cksum, .. } = metadata;

    // reuse an earlier download if it is still intact
    if file.metadata().await.is_ok() {
        let existing = file.read(None).await?;
        if verify_checksum(&existing, cksum).is_ok() { return Ok(()) }
    }

    // download the archive
    let url = format!("https://static.crates.io/crates/{name}/{file_name}");
    let bytes = resolver.http_client
        .get(&url)
        .send()
        .await
        .with_context(|| format!("Failed to request {url:?}"))?
        .error_for_status()
        .with_context(|| format!("Failed to download crate {name} v{vers}"))?
        .bytes()
        .await
        .with_context(|| format!("Failed to read response from {url:?}"))?;

    // check the archive before anything is saved
    verify_checksum(&bytes, cksum)
        .with_context(|| format!("Failed to verify crate {name} v{vers}"))?;

    // write to a temporary file then rename, so a crash never leaves half an archive at `file`
    let folder = file.parent()?;
    let mut temp_file = folder.clone();
    temp_file.append(PathElement::Path(format!("{file_name}.{}.tmp", std::process::id())));
    folder.mkdirs().await?;
    temp_file.write(&bytes, WriteMode::CREATE_IF_NOT_EXISTS).await?;
    temp_file.mv(&file).await?;

    Ok(())
}

/// Unpacks a verified `.crate` archive next to it and returns the folder of its source code.
async fn extract_crate(
    archive: &VirtualFile,
    metadata: &CrateMetadata,
    target_folder: &VirtualFile
) -> anyhow::Result<()> {
    anyhow::ensure!(archive.backend() == "local", "Can only unpack to local folders");

    // find the folders to unpack into
    let crate_name = format!("{}-{}", metadata.name, metadata.vers);
    let target_folder = LocalFileBackend::new()?.resolve_path(&target_folder);
    let temp = target_folder
        .parent()
        .context("Attempting to store to target folder that is at root of file system")?
        .join(format!("{crate_name}.{}.tmp", std::process::id()));

    // the output is only renamed into place once complete, so if it exists it can be reused
    if target_folder.is_dir() { return Ok(()) }

    // unpack on a blocking thread, flate2 and tar are not async
    let bytes = archive.read(None).await?;
    tokio::task::spawn_blocking(move || {
        unpack_archive(&bytes, &crate_name, &temp)
            .with_context(|| format!("Failed to unpack {crate_name}"))?;

        // move the finished folder into place, then remove the empty temporary folder
        std::fs::rename(temp.join(&crate_name), &target_folder)
            .with_context(|| format!("Failed to move {crate_name} to {target_folder:?}"))?;
        std::fs::remove_dir_all(&temp)
            .with_context(|| format!("Failed to remove {temp:?}"))?;

        Ok(())
    })
        .await
        .context("Unpack task failed")?
}

/// Unpacks gzipped tar `bytes` into `output`, every entry must be inside of the `root` folder.
fn unpack_archive(bytes: &[u8], root: &str, output: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(output)?;

    let mut archive = Archive::new(GzDecoder::new(bytes));
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        anyhow::ensure!(path.starts_with(root), "Unexpected file {path:?} outside of {root:?}");
        anyhow::ensure!(entry.unpack_in(output)?, "Unsafe path {path:?} in archive");
    }

    Ok(())
}

/// Checks that the SHA-256 of `bytes` matches the hex string `expected`.
fn verify_checksum(bytes: &[u8], expected: &str) -> anyhow::Result<()> {
    let actual = Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    anyhow::ensure!(
        actual.eq_ignore_ascii_case(expected),
        "Checksum mismatch, expected {expected} but got {actual}"
    );

    Ok(())
}
