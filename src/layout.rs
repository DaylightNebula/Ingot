use std::path::{Path, PathBuf};

use getset::Getters;

/// Every folder a build writes to.  This is the only place that knows where they are.
///
/// Fields:
/// * lock_file: Lock file of the project.
/// * intermediates: Build scripts, their outputs and unfinished files, never shared.
/// * artifacts: Compiled crates in one folder per build unit, will move out of `target`.
/// * outputs: Compiled root package, will move out of `target`.
#[derive(Debug, Clone, Getters)]
#[getset(get = "pub")]
pub struct Layout {
    lock_file: PathBuf,
    intermediates: PathBuf,
    artifacts: PathBuf,
    outputs: PathBuf
}

impl Layout {
    /// Lays out a build inside of a `target` folder.
    ///
    /// # Parameters
    /// * target: The `target` folder of the project.
    /// * profile: Folder name of the compiler settings, for example `debug`.
    pub fn new(target: &Path, profile: &str) -> Self {
        let outputs = target.join(profile);
        Self {
            lock_file: target.join("ingot.lock"),
            intermediates: outputs.join("build"),
            artifacts: outputs.join("deps"),
            outputs
        }
    }

    /// Gets the folder of a build unit, `<artifacts>/<package>/<key>`.
    ///
    /// This is the only way to find an artifact: hash the unit that is needed, then look for its
    /// folder.  Nothing about a unit is ever read back from a folder name.
    ///
    /// # Parameters
    /// * package: Name of the package.
    /// * key: Full key of the unit, see `BuildUnit::key`.
    pub fn unit_folder(&self, package: &str, key: &str) -> PathBuf {
        self.artifacts.join(package).join(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_kinds_of_files_apart() {
        let layout = Layout::new(Path::new("/p/target"), "debug");
        assert_eq!(layout.lock_file(), Path::new("/p/target/ingot.lock"));
        assert_ne!(layout.intermediates(), layout.artifacts());
        assert_ne!(layout.artifacts(), layout.outputs());
        assert_eq!(layout.unit_folder("a", "key"), layout.artifacts().join("a/key"));
    }
}
