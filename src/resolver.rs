use anyhow::Context;
use nebfs::{File, LocalFileBackend, VirtualFile};

use crate::{Config, Package, PackageId, PackageSource, PackageType};

/// Resolves a package config into the internal `Package` representation.
///
/// Uses the directory containing `metadata_file` as the root of the package, and picks the package
/// type by looking for `src/main.rs` then `src/lib.rs`.  Dependencies are not supported yet, so the
/// content hash and dependency list of the returned package are always empty.
///
/// # Parameters
/// * config: Parsed config of the package to resolve.
/// * metadata_file: Location of the file `config` was read from.
///
/// # Errors
/// * `metadata_file` is not a local file.
/// * The config lists any dependencies.
/// * The package version is not a valid semantic version.
/// * Neither `src/main.rs` nor `src/lib.rs` exist.
pub fn resolve(
    config: &Config,
    metadata_file: &VirtualFile,
    package_type: PackageType
) -> anyhow::Result<Package> {
    let name = config.package().name();

    // reject anything we cannot resolve yet
    anyhow::ensure!(
        metadata_file.backend() == "local",
        "Cannot resolve package {name:?}, only local packages are supported"
    );

    println!("Dependencies: {:?}", config.dependencies());

    // TODO: resolve dependencies into their own packages (start with local paths), then compile them
    // in order and pass them to rustc with `--extern`
    anyhow::ensure!(
        config.dependencies().is_empty(),
        "Cannot resolve package {name:?}, dependencies are not supported yet: {:?}",
        config.dependencies().keys()
    );

    // find the package root and the files that define how it is built
    let root = LocalFileBackend::new()?.resolve_path(&metadata_file.parent()?);
    let main_root = root.join("src/main.rs");
    let lib_root = root.join("src/lib.rs");
    let build_script = root.join("build.rs");

    // resolve lib root based on if main root or lib root exists
    let lib_root =
        if main_root.metadata().is_ok() { Some(main_root) }
        else if lib_root.metadata().is_ok() { Some(lib_root) }
        else { None };

    // build the package id
    let version = semver::Version::parse(config.package().version())
        .with_context(|| format!("Package {name:?} has an invalid version"))?;
    let id = PackageId::new(name.clone(), version, PackageSource::Local { path: root });

    // TODO: compute a real content hash before adding caching, every package has the same one now
    Ok(Package::new(
        id,
        name.clone(),
        *config.package().edition(),
        package_type,
        lib_root,
        build_script.is_file().then_some(build_script),
        None,
        String::new(),
        Vec::new()
    ))
}
