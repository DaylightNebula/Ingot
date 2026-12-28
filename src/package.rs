use std::{collections::BTreeMap, env::consts::{DLL_PREFIX, DLL_SUFFIX}, fmt, path::PathBuf};

use derive_more::Constructor;
use getset::{CopyGetters, Getters, MutGetters, Setters};
use serde::{Deserialize, Serialize};

use crate::Target;

/// The internal representation of a package we need to build including which crates it has,
/// how to build it, its content hash, its links and finally dependencies.
///
/// Fields:
/// * id: Name, version and source of the package.
/// * name: Name of the package.
/// * edition: Rust edition the package is written in.
/// * library: The crate that other packages can use, if there is one.
/// * targets: Every other crate except the build script, only known for packages the user chose.
/// * root_dir: Folder of the package.
/// * build_script: Build script to run before compiling, if there is one.
/// * links: Native library the package links to.
/// * content_hash: Hash of the package's content.
/// * dependencies: Packages this package needs.
/// * features: Every enabled feature of the package.
/// * cargo_env: `CARGO_PKG_*` variables that describe the package.
#[derive(Constructor, Getters, CopyGetters, MutGetters, Setters, Debug, Clone, PartialEq, Eq, Hash)]
pub struct Package {
    #[getset(get = "pub")]
    id: PackageId,
    #[getset(get = "pub")]
    name: String,
    #[getset(get_copy = "pub")]
    edition: Edition,
    #[getset(get = "pub")]
    library: Option<Target>,
    #[getset(get = "pub", set = "pub")]
    targets: Vec<Target>,
    #[getset(get = "pub")]
    root_dir: PathBuf,
    #[getset(get = "pub")]
    build_script: Option<PathBuf>,
    #[getset(get = "pub")]
    links: Option<String>,
    #[getset(get = "pub", set = "pub")]
    content_hash: String,
    #[getset(get = "pub", get_mut = "pub")]
    dependencies: Vec<Dependency>,
    #[getset(get = "pub")]
    features: Vec<String>,
    #[getset(get = "pub")]
    cargo_env: BTreeMap<String, String>
}

impl Package {
    /// Checks if the package is in a local folder.
    ///
    /// The files of these can change, and like in cargo only these show their warnings.
    pub fn is_local(&self) -> bool { matches!(self.id.source, PackageSource::Local { .. }) }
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
///
/// Fields:
/// * name: Name used in code, differs from the name of the package if it was renamed.
/// * crate_name: Name of the crate in code, set once the package is loaded.
/// * package: Package that is depended on.
/// * features: Features this dependency asks for.
/// * kind: Whether the package, its build script or its tests need the dependency.
#[derive(Constructor, Getters, CopyGetters, Setters, Debug, Clone, PartialEq, Eq, Hash)]
pub struct Dependency {
    #[getset(get = "pub")]
    name: String,
    #[getset(get = "pub", set = "pub")]
    crate_name: String,
    #[getset(get = "pub")]
    package: PackageId,
    #[getset(get = "pub")]
    features: Vec<String>,
    #[getset(get_copy = "pub")]
    kind: DependencyKind
}

/// Answers the question: where am I getting the source to build this package?
/// These packages can come from the local system, cargo, git or a remote url.
///
/// Variants:
/// * Cargo: Published on crates.io, the default.
/// * Local: Folder on this machine.
/// * Registry: Name of a registry, as it is in a manifest.  `Registries::find` replaces it with `Remote`.
/// * Remote: Url of the index of a registry other than crates.io.
/// * Git: Package in a git repository, `folder` is its place in there if that is known.  Once it is
///   loaded, `reference` is always the full hash of a commit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PackageSource {
    #[default]
    Cargo,
    Local { path: PathBuf },
    Registry { name: String },
    Remote { url: String },
    Git { url: String, reference: GitReference, folder: Option<PathBuf> }
}

impl PackageSource {
    /// Checks if this is crates.io or another registry, so there can be several versions.
    pub fn is_registry(&self) -> bool { matches!(self, Self::Cargo | Self::Remote { .. }) }

    /// Gets the url of the index of a registry, `None` for crates.io and other sources.
    pub fn registry_url(&self) -> Option<&str> {
        match self {
            Self::Remote { url } => Some(url),
            _ => None
        }
    }
}

/// Which commit of a git repository is used.
///
/// Variants:
/// * Default: Latest commit of `master` or `main`.
/// * Branch: Latest commit of a branch.
/// * Tag: Commit a tag points to.
/// * Commit: Full or short hash of a commit.  Like in cargo, `rev` can also name a tag, branch or ref.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum GitReference {
    #[default]
    Default,
    Branch(String),
    Tag(String),
    Commit(String)
}

impl fmt::Display for GitReference {
    /// Writes the reference for messages and the lock file.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Default => write!(f, "default branch"),
            Self::Branch(name) => write!(f, "branch {name}"),
            Self::Tag(name) => write!(f, "tag {name}"),
            Self::Commit(name) => write!(f, "commit {name}")
        }
    }
}

/// What kind of dependency is this?  Options: normal, build, or development.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DependencyKind {
    Normal, Build, Dev
}

/// What kind of file is a crate compiled to?
///
/// Variants:
/// * Bin: A program.
/// * Lib: A library for other crates, the default.
/// * Rlib: The same.
/// * ProcMacro: A macro that rustc loads.
/// * Dylib: A dynamic library for other crates.
/// * Cdylib: A dynamic library for programs in other languages.
/// * Staticlib: A static library for programs in other languages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub enum PackageType {
    Bin,
    Lib,
    Rlib,
    ProcMacro,
    Dylib,
    Cdylib,
    Staticlib
}

impl PackageType {
    /// Finds a type by its name in a manifest.
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "bin" => Self::Bin,
            "lib" => Self::Lib,
            "rlib" => Self::Rlib,
            "proc-macro" => Self::ProcMacro,
            "dylib" => Self::Dylib,
            "cdylib" => Self::Cdylib,
            "staticlib" => Self::Staticlib,
            _ => return None
        })
    }

    /// Checks if other crates can use a file of this type.
    pub fn is_linkable(self) -> bool { matches!(self, Self::Lib | Self::Rlib | Self::ProcMacro | Self::Dylib) }

    /// Gets the name cargo and rustc give a library.
    ///
    /// # Parameters
    /// * crate_name: Name of the crate in code.
    pub fn library_file(self, crate_name: &str) -> String {
        match self {
            Self::Bin | Self::Lib | Self::Rlib => format!("lib{crate_name}.rlib"),
            Self::Staticlib if cfg!(target_env = "msvc") => format!("{crate_name}.lib"),
            Self::Staticlib => format!("lib{crate_name}.a"),
            Self::ProcMacro | Self::Dylib | Self::Cdylib => format!("{DLL_PREFIX}{crate_name}{DLL_SUFFIX}")
        }
    }
}

/// What edition of rust are we using for this package?
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Edition {
    #[serde(rename = "2015")]
    E2015,
    #[serde(rename = "2018")]
    E2018,
    #[serde(rename = "2021")]
    E2021,
    #[default]
    #[serde(rename = "2024")]
    E2024
}

/// What rustc optimization level are we using for this package?
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub enum OptLevel {
    L0, L1,
    L2, L3,
    S, Z
}

/// How much debug information do we need?
///
/// Variants:
/// * None: Nothing.
/// * LineDirectives: Only lines, for profilers of graphics cards.
/// * LineTables: Files and lines for backtraces.
/// * Limited: Everything except types and variables.
/// * Full: Everything.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub enum DebugInfo {
    None,
    LineDirectives,
    LineTables,
    Limited,
    Full
}

/// Where is the debug information of a program?
///
/// Variants:
/// * Off: In the program.
/// * Packed: In a single file or folder next to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub enum SplitDebugInfo {
    Off,
    Packed
}

/// Should a panic abort or unwind?
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub enum PanicStrategy {
    Unwind,
    Abort
}

/// What LTO optimizations should be used?
///
/// Variants:
/// * None: Nothing, not even between the parts of a crate.
/// * Local: Between the parts of a crate, this is the default.
/// * Bitcode: The same, but a program that uses the crate can optimize it further.
/// * Thin: Between all crates, faster to compile than `Flat`.
/// * Flat: Between all crates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub enum Lto {
    None,
    Local,
    Bitcode,
    Thin,
    Flat
}

/// What needs to be stripped from the final build?  None,
/// symbols or just debug information.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub enum Strip {
    None,
    DebugInfo,
    Symbols
}
