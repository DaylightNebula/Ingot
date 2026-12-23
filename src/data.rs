use std::{collections::BTreeSet, path::PathBuf};

use derive_more::Constructor;
use getset::{CopyGetters, Getters};

/// The internal representation of a package we need to build including what the package is,
/// how to build it, its content hash, its links and finally dependencies.
#[derive(Constructor, Getters, CopyGetters, Debug, Clone, PartialEq, Eq, Hash)]
pub struct Package {
    #[getset(get = "pub")]
    id: PackageId,
    #[getset(get = "pub")]
    name: String,
    #[getset(get_copy = "pub")]
    edition: Edition,
    #[getset(get_copy = "pub")]
    package_type: PackageType,
    #[getset(get = "pub")]
    lib_root: Option<PathBuf>,
    #[getset(get = "pub")]
    build_script: Option<PathBuf>,
    #[getset(get = "pub")]
    links: Option<String>,
    #[getset(get = "pub")]
    content_hash: String,
    #[getset(get = "pub")]
    dependencies: Vec<ResolvedDependency>
}

/// The identifier of a package containg its basic information including
/// its name, version and the repository of its package fragment or
/// build source.
#[derive(Constructor, Getters, Debug, Clone, PartialEq, Eq, Hash)]
pub struct PackageId {
    #[getset(get = "pub")]
    name: String,
    #[getset(get = "pub")]
    version: semver::Version,
    #[getset(get = "pub")]
    source: PackageSource
}

/// A dependency of a package including its ID, the external name of the package
/// and what kind of dependency it is.
#[derive(Constructor, Getters, CopyGetters, Debug, Clone, PartialEq, Eq, Hash)]
pub struct ResolvedDependency {
    #[getset(get = "pub")]
    package: PackageId,
    #[getset(get = "pub")]
    extern_name: String,
    #[getset(get_copy = "pub")]
    kind: DependencyKind
}

/// The actual build unit when building or looking up a build fragment.  Includes
/// the packages ID, feature set, target architecture (i.e. x86_64-pc-windows-gnu),
/// rustc version, compiler settings, and hash.
#[derive(Constructor, Getters, CopyGetters, Debug, Clone, PartialEq, Eq, Hash)]
pub struct BuildUnit {
    #[getset(get = "pub")]
    package: PackageId,
    #[getset(get = "pub")]
    features: BTreeSet<String>,
    #[getset(get = "pub")]
    target_architecture: String,
    #[getset(get = "pub")]
    rustc_version: String,
    #[getset(get_copy = "pub")]
    compiler_settings: CompilerSettings,
    #[getset(get_copy = "pub")]
    hash: [u8; 32]
}

/// A representation of how we are telling rustc to build a package.  Includes
/// all information the compiler may need to know like optimization info, debug
/// settings, lto, and the panic strategy.
#[derive(Constructor, CopyGetters, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CompilerSettings {
    #[getset(get_copy = "pub")]
    opt_level: OptLevel,
    #[getset(get_copy = "pub")]
    debug_info: DebugInfo,
    #[getset(get_copy = "pub")]
    panic: PanicStrategy,
    #[getset(get_copy = "pub")]
    strip: Strip,
    #[getset(get_copy = "pub")]
    lto: Lto,
    #[getset(get_copy = "pub")]
    codegen_units: u32,
    #[getset(get_copy = "pub")]
    debug_assertions: bool,
    #[getset(get_copy = "pub")]
    overflow_checks: bool
}

/// Answers the question: where am I getting the source to build this package?
/// These packages can come from the local system, cargo, git or a remote url.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PackageSource {
    Local { path: PathBuf },
    Remote { url: String },
    Cargo { repo: String },
    Git { url: String, commit: String, branch: Option<String> }
}

/// What kind of dependency is this?  Options: normal, build, or development.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DependencyKind {
    Normal, Build, Dev
}

/// What kind of package is this?  Options: a normal library, a rlib,
/// a proc macro or a cdylib.  Executable packages are the root and
/// do not need to worry about this kind of package resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PackageType {
    Lib,
    Rlib,
    ProcMacro,
    Cdylib
}

/// What edition of rust are we using for this package?
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Edition {
    E2015, E2018,
    E2021, E2024
}

/// What rustc optimization level are we using for this package?
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OptLevel {
    L0, L1,
    L2, L3,
    S, Z
}

/// How much debug information do we need?  None, line tables, or
/// full debug information.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DebugInfo {
    None,
    LineTables,
    Full
}

/// Should a panic abort or unwind?
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PanicStrategy {
    Unwind,
    Abort
}

/// What LTO optimizations should be used?  None, thin or flat.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Lto {
    None,
    Thin,
    Flat
}

/// What needs to be stripped from the final build?  None,
/// symbols or just debug information.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Strip {
    None,
    DebugInfo,
    Symbols
}
