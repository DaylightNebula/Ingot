use std::{env, ffi::OsStr, fs, path::{Path, PathBuf}};

use anyhow::Context;
use getset::Getters;
use nebfs::{File, PathElement, VirtualFile};

use crate::{TargetKind, WorkspaceRoot};

/// Variable that replaces the default location of the shared folder.
const HOME_VARIABLE: &str = "INGOT_HOME";

/// File in the shared folder that shows it belongs to ingot, and its content.
pub const SHARED_TAG_FILE: &str = "CACHEDIR.TAG";
pub const SHARED_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n# This folder was created by ingot.\n";

/// Folder of the current source format.  Older versions of ingot keep using theirs.
const SOURCES: &str = "sources/v1";

/// Version of the format of a `Store`, raise it whenever its folders or records change.  Like for the
/// sources, older versions of ingot keep using their own.
const BUILDS: &str = "v1";

/// Every folder a build writes to.  This is the only place that knows where they are.
///
/// Fields:
/// * lock_file: Lock file of the project.
/// * outputs: Compiled programs.
/// * project_store: Store of the project, for everything that is not shared.
/// * shared: Folder that every project of this user shares.
#[derive(Debug, Clone, Getters)]
#[getset(get = "pub")]
pub struct Layout {
    lock_file: PathBuf,
    outputs: PathBuf,
    project_store: PathBuf,
    shared: PathBuf
}

impl Layout {
    /// Lays out a build of a project.
    ///
    /// # Parameters
    /// * target: The `target` folder of the project.
    /// * profile: Folder name of the compiler settings, for example `debug`.
    /// * shared: Folder that every project shares, see `shared_folder`.
    pub fn new(target: &Path, profile: &str, shared: &Path) -> Self {
        // other projects find the same store by the real path of this project
        let project = target.parent().unwrap_or(Path::new(""));
        Self {
            lock_file: target.join("ingot.lock"),
            outputs: target.join(profile),
            project_store: canonicalize(project)
                .join(target.file_name().unwrap_or_default())
                .join("ingot")
                .join(BUILDS),
            shared: shared.to_path_buf()
        }
    }

    /// Gets the folder for crates from crates.io and their index entries.
    pub fn crates(&self) -> VirtualFile { virtual_file(&self.shared.join(SOURCES).join("crates.io")) }

    /// Gets the folder for every other registry, each one has a folder in it.
    pub fn registries(&self) -> PathBuf { self.shared.join(SOURCES).join("registries") }

    /// Gets the folder for git repositories.
    pub fn git(&self) -> PathBuf { self.shared.join(SOURCES).join("git") }

    /// Gets the store for packages from registries and git.
    pub fn shared_store(&self) -> PathBuf { self.shared.join("builds").join(BUILDS) }

    /// Gets the store of a local package, which is in the `target` of its own project.
    ///
    /// The project is the workspace the package is in, or else the package itself.
    ///
    /// # Parameters
    /// * package: Folder of the package, must not contain symbolic links.
    pub fn owner_store(&self, package: &Path) -> PathBuf {
        let workspace = WorkspaceRoot::find(package, None).ok().flatten();
        let project = workspace.as_ref().map_or(package, |root| root.folder());
        canonicalize(project).join("target").join("ingot").join(BUILDS)
    }

    /// Gets the folder for compiled programs, examples have their own.
    ///
    /// # Parameters
    /// * kind: What the program is for.
    pub fn programs(&self, kind: TargetKind) -> PathBuf {
        if kind == TargetKind::Example { self.outputs.join("examples") } else { self.outputs.clone() }
    }

    /// Gets the record of a program or library in `programs`, these have a fixed place.
    ///
    /// # Parameters
    /// * kind: What the program is for.
    /// * name: Name of the program.
    pub fn program_record(&self, kind: TargetKind, name: &str) -> PathBuf {
        let profile = self.outputs.file_name().unwrap_or_default().to_string_lossy();
        let folder = self.project_store.join("programs");
        let folder = match kind {
            TargetKind::Example => folder.join("examples"),
            TargetKind::Lib => folder.join("libraries"),
            _ => folder
        };
        folder.join(format!("{profile}-{name}.json"))
    }

    /// Gets the folder where rustc saves what it needs to compile local packages faster.  Only the project uses
    /// this, it is never shared.
    pub fn incremental(&self) -> PathBuf { self.project_store.join("incremental") }

    /// Gets the folder that integration tests and benchmarks can use for their own files.
    pub fn test_files(&self) -> PathBuf { self.outputs.with_file_name("tmp") }
}

/// Finds the folder that every project shares, without creating it.
///
/// This is `location` if there is one, then `INGOT_HOME` if that is set, otherwise `.ingot` in the home
/// folder of the user.
///
/// # Parameters
/// * location: Location the user chose for this build, as a path or a virtual path like `local://builds`.
///
/// # Errors
/// * The location is empty or not on this machine.
/// * The user has no home folder, and no other folder was chosen.
pub fn shared_location(location: Option<&OsStr>) -> anyhow::Result<PathBuf> {
    let home = env::var_os(HOME_VARIABLE).filter(|path| !path.is_empty());
    let folder = match location.or(home.as_deref()) {
        Some(location) => local_path(location)?,
        None => env::home_dir()
            .filter(|path| !path.as_os_str().is_empty())
            .with_context(|| format!("Failed to find your home folder, set {HOME_VARIABLE} to a folder for shared builds"))?
            .join(".ingot")
    };

    // compiled files can contain this path, so it has to be the same however the user wrote it
    Ok(canonicalize(&folder))
}

/// Finds the folder that every project shares, and creates it if it does not exist.
///
/// Like for cargo's `target`, a tag tells backup programs that everything in it can be created again.
///
/// # Parameters
/// * location: Location the user chose for this build, see `shared_location`.
///
/// # Errors
/// * The location cannot be used, see `shared_location`.
/// * The folder does not exist and cannot be created.
pub fn shared_folder(location: Option<&OsStr>) -> anyhow::Result<PathBuf> {
    let folder = shared_location(location)?;
    fs::create_dir_all(&folder)
        .with_context(|| format!("Failed to create {folder:?}, set {HOME_VARIABLE} to use another folder"))?;

    // the real path is only known once the folder exists
    let folder = canonicalize(&folder);
    let tag = folder.join(SHARED_TAG_FILE);
    if !tag.exists() { let _ = fs::write(tag, SHARED_TAG); }
    Ok(folder)
}

/// Gets the path of a location, which has to be on this machine.
///
/// rustc, git and build scripts can only use real files, so other backends are not supported.
fn local_path(location: &OsStr) -> anyhow::Result<PathBuf> {
    // only virtual paths have a backend, anything else is a normal path
    let path = match location.to_str().and_then(|text| Some((text, text.split_once("://")?.1))) {
        Some((text, path)) => {
            let file = VirtualFile::from(text);
            anyhow::ensure!(
                file.backend() == "local" && file.backend_args().is_empty(),
                "The shared folder cannot be {text:?}, only local folders are supported"
            );

            // parsing removes the first slash of absolute paths, so use the original text
            PathBuf::from(path)
        },
        None => PathBuf::from(location)
    };
    anyhow::ensure!(!path.as_os_str().is_empty(), "The location of the shared folder is empty");
    Ok(path)
}

/// Finds folders of older versions of ingot, which kept the downloads of every project apart.
///
/// Nothing uses them anymore, but only the user should delete them.
///
/// # Parameters
/// * target: The `target` folder of the project.
pub fn unused_folders(target: &Path) -> Vec<PathBuf> {
    [("cargo", "index"), ("git", "db")]
        .into_iter()
        .filter(|(folder, content)| target.join(folder).join(content).is_dir())
        .map(|(folder, _)| target.join(folder))
        .collect()
}

/// Gets the real path of a folder, or the same path if it does not exist.
///
/// Leaves out the prefix Windows adds, since many tools that build scripts use do not support it.
///
/// # Parameters
/// * path: Path of the folder.
pub fn canonicalize(path: &Path) -> PathBuf {
    let real = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if !cfg!(windows) { return real }
    let text = real.to_string_lossy();
    match text.strip_prefix(r"\\?\").filter(|text| !text.starts_with("UNC")) {
        Some(text) => PathBuf::from(text),
        None => real.clone()
    }
}

/// Converts a path.  It is added as one element, since absolute ones lose their first slash if they are
/// parsed.
///
/// # Parameters
/// * path: Absolute path.
pub fn virtual_file(path: &Path) -> VirtualFile {
    let mut file: VirtualFile = "local://.".into();
    file.append(PathElement::Path(path.display().to_string()));
    file
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_kinds_of_files_apart() {
        let layout = Layout::new(Path::new("/p/target"), "debug", Path::new("/home/.ingot"));
        assert_eq!(layout.lock_file(), Path::new("/p/target/ingot.lock"));
        assert_eq!(layout.project_store(), Path::new("/p/target/ingot/v1"));
        assert_eq!(&layout.owner_store(Path::new("/p")), layout.project_store());
        assert_eq!(layout.owner_store(Path::new("/other")), Path::new("/other/target/ingot/v1"));
        assert!(layout.shared_store().starts_with("/home/.ingot"));
        assert!(layout.git().starts_with("/home/.ingot"));
    }

    #[test]
    fn shared_folders_have_to_be_local() -> anyhow::Result<()> {
        // virtual paths and normal ones mean the same folder
        for (location, path) in [
            ("/a/b", "/a/b"),
            ("local:///a/b", "/a/b"),
            ("../a", "../a"),
            ("local://../a", "../a"),
            ("C:\\a", "C:\\a")
        ] {
            assert_eq!(local_path(OsStr::new(location))?, Path::new(path));
        }

        for location in ["", "local://", "s3:bucket://a", "https://example.com/a", "local:x://a"] {
            assert!(local_path(OsStr::new(location)).is_err(), "{location:?} was accepted");
        }
        Ok(())
    }
}
