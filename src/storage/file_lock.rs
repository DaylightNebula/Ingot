use std::{
    fs::{self, File, TryLockError}, io, path::{Path, PathBuf}, process,
    sync::atomic::{AtomicU64, Ordering}, thread, time::{Duration, SystemTime, UNIX_EPOCH}
};

use anyhow::Context;

use crate::show_message;

/// How often a rename is tried on Windows, where a virus scanner can keep new files open for a moment.
const RENAME_ATTEMPTS: u32 = if cfg!(windows) { 20 } else { 1 };

/// Time between two attempts to get a lock that another build has.
const LOCK_INTERVAL: Duration = Duration::from_millis(50);

/// A lock that keeps other builds out until it is dropped.
///
/// The system also releases it if this process dies, so a crash never blocks later builds.  Lock files
/// are empty and are never deleted, since another build may be waiting for them.
///
/// Fields:
/// * file: Open file that holds the lock.
#[derive(Debug)]
pub struct FileLock {
    file: File
}

impl FileLock {
    /// Waits until nothing else has the lock, then takes it.
    ///
    /// Every step of a build can only hold one of these at a time, and must not have a slot of `Jobs` while it
    /// waits.  Otherwise two builds could wait for each other.
    ///
    /// # Parameters
    /// * path: Lock file, created if it does not exist.
    /// * name: What is locked, shown to the user while waiting.
    ///
    /// # Errors
    /// * The file cannot be created, or its file system does not support locks.
    pub async fn exclusive(path: &Path, name: &str) -> anyhow::Result<Self> {
        if let Some(lock) = Self::try_exclusive(path)? { return Ok(lock) }

        // the system can only wait with a thread for each lock, and a large build could run out of them
        show_message(&format!("Waiting for another build of {name}"));
        loop {
            tokio::time::sleep(LOCK_INTERVAL).await;
            if let Some(lock) = Self::try_exclusive(path)? { return Ok(lock) }
        }
    }

    /// Takes the lock if nothing else has it, returns `None` otherwise.
    ///
    /// # Parameters
    /// * path: Lock file, created if it does not exist.
    ///
    /// # Errors
    /// * The file cannot be created, or its file system does not support locks.
    pub fn try_exclusive(path: &Path) -> anyhow::Result<Option<Self>> {
        let file = open(path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self { file })),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(lock_error(error, path))
        }
    }

    /// Takes a lock that others can share, but that keeps `try_exclusive` from working.
    ///
    /// # Parameters
    /// * path: Lock file, created if it does not exist.
    ///
    /// # Errors
    /// * The file cannot be created, or its file system does not support locks.
    pub fn shared(path: &Path) -> anyhow::Result<Self> {
        let file = open(path)?;
        file.lock_shared().map_err(|error| lock_error(error, path))?;
        Ok(Self { file })
    }
}

impl Drop for FileLock {
    /// Releases the lock.  Only closing the file is not enough, since a program that is being started at
    /// this moment can still have it open.
    fn drop(&mut self) { let _ = self.file.unlock(); }
}

/// Opens a lock file, creates it and its folder first if necessary.
fn open(path: &Path) -> anyhow::Result<File> {
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder).with_context(|| format!("Failed to create {folder:?}"))?;
    }
    File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .with_context(|| format!("Failed to open {path:?}"))
}

/// Explains why a file could not be locked.
fn lock_error(error: io::Error, path: &Path) -> anyhow::Error {
    anyhow::Error::new(error).context(format!(
        "Failed to lock {path:?}.  Some network drives do not support this, use a folder on another drive"
    ))
}

/// Checks if an error means that a folder can be read, but not changed.
///
/// # Parameters
/// * error: Error of a file operation.
pub fn is_read_only(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|error| [io::ErrorKind::PermissionDenied, io::ErrorKind::ReadOnlyFilesystem].contains(&error.kind()))
}

/// Creates a name that no other build uses, not even one on another machine.
pub fn unique_name() -> String {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_nanos());
    format!("{}-{time:x}-{}", process::id(), COUNT.fetch_add(1, Ordering::Relaxed))
}

/// Moves a finished folder into place, unless another build was faster.  Returns whether it was moved.
///
/// The folder must be on the same drive.  It is deleted if it was not needed.
///
/// # Parameters
/// * from: Finished folder.
/// * to: Where to move it, never replaced if it exists.
///
/// # Errors
/// * The folder cannot be moved, and there is none at `to` either.
pub fn move_folder(from: &Path, to: &Path) -> anyhow::Result<bool> {
    let parent = to.parent().context("Folder has no parent")?;
    fs::create_dir_all(parent).with_context(|| format!("Failed to create {parent:?}"))?;
    if !to.exists() {
        match rename(from, to) {
            Ok(()) => return Ok(true),
            Err(error) if !to.is_dir() => return Err(error),
            Err(_) => {}
        }
    }
    fs::remove_dir_all(from).with_context(|| format!("Failed to remove {from:?}"))?;
    Ok(false)
}

/// Renames a file or folder, tries again for a moment if something on Windows still has it open.
///
/// # Parameters
/// * from: Current path.
/// * to: New path, on the same drive.
///
/// # Errors
/// * The rename still fails after the last try.
pub fn rename(from: &Path, to: &Path) -> anyhow::Result<()> {
    let mut attempt = 1;
    loop {
        match fs::rename(from, to) {
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied && attempt < RENAME_ATTEMPTS => {
                attempt += 1;
                thread::sleep(Duration::from_millis(50));
            },
            result => return result.with_context(|| format!("Failed to move {from:?} to {to:?}"))
        }
    }
}

/// Gets the folder that is used for unfinished files next to a path.
///
/// # Parameters
/// * path: Path the finished file will have.
pub fn temporary_path(path: &Path) -> PathBuf {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    path.with_file_name(format!("{name}.{}.tmp", unique_name()))
}

#[cfg(test)]
mod tests {
    use std::{env, io::{BufRead, BufReader}, process::{Command, Stdio}};

    use super::*;
    use crate::resolver::test_packages::test_folder;

    #[test]
    fn only_shared_locks_work_at_the_same_time() -> anyhow::Result<()> {
        let folder = test_folder("lock-kinds")?;
        let path = folder.join("new/lock");
        let first = FileLock::shared(&path)?;
        let second = FileLock::shared(&path)?;
        assert!(FileLock::try_exclusive(&path)?.is_none());
        drop((first, second));

        let exclusive = FileLock::try_exclusive(&path)?;
        assert!(exclusive.is_some());
        assert!(FileLock::try_exclusive(&path)?.is_none());

        fs::remove_dir_all(&folder)?;
        Ok(())
    }

    /// Only does something if `a_killed_build_releases_its_lock` started it.
    #[test]
    fn holds_a_lock_for_another_test() -> anyhow::Result<()> {
        let Some(path) = env::var_os("INGOT_TEST_LOCK") else { return Ok(()) };
        let _lock = FileLock::try_exclusive(Path::new(&path))?;
        println!("\nlocked");
        thread::sleep(Duration::from_secs(60));
        Ok(())
    }

    #[tokio::test]
    async fn a_killed_build_releases_its_lock() -> anyhow::Result<()> {
        let folder = test_folder("lock-killed")?;
        let path = folder.join("lock");
        let mut holder = Command::new(env::current_exe()?)
            .args(["--exact", "storage::file_lock::tests::holds_a_lock_for_another_test", "--nocapture"])
            .env("INGOT_TEST_LOCK", &path)
            .stdout(Stdio::piped())
            .spawn()?;
        let output = holder.stdout.take().context("The holder has no output")?;
        assert!(BufReader::new(output).lines().map_while(Result::ok).any(|line| line == "locked"));
        assert!(FileLock::try_exclusive(&path)?.is_none());

        // someone who already waits gets it too
        let waiting = tokio::spawn({
            let path = path.clone();
            async move { FileLock::exclusive(&path, "a test").await }
        });
        holder.kill()?;
        holder.wait()?;
        tokio::time::timeout(Duration::from_secs(10), waiting).await???;

        fs::remove_dir_all(&folder)?;
        Ok(())
    }

    #[test]
    fn finished_folders_are_never_replaced() -> anyhow::Result<()> {
        let folder = test_folder("lock-move")?;
        for name in ["a", "b"] {
            fs::create_dir_all(folder.join(name))?;
            fs::write(folder.join(name).join("file"), name)?;
        }
        let target = folder.join("new/target");
        assert!(move_folder(&folder.join("a"), &target)?);
        assert!(!move_folder(&folder.join("b"), &target)?);
        assert_eq!(fs::read_to_string(target.join("file"))?, "a");
        assert!(!folder.join("b").exists());

        fs::remove_dir_all(&folder)?;
        Ok(())
    }
}
