use std::{collections::BTreeMap, fs::{self, File}, path::{Path, PathBuf}, time::SystemTime};

use anyhow::Context;
use getset::{CopyGetters, Getters};
use serde::Deserialize;

use crate::{ArtifactRecord, FileLock, ScriptRecord, hash_json, is_read_only, move_folder, read_record, unique_name};

/// Length of a key in a folder name.  Windows limits how long paths can be, and the full key is always
/// checked with the record.
const KEY_LENGTH: usize = 32;

/// How many results of the same crate with the same features and settings are kept in a `target`.
const KEPT_RESULTS: usize = 5;

/// A folder with compiled crates and the output of build scripts, shared by several builds.
///
/// Finished results are never changed.  If a unit has other inputs that are only known after compiling,
/// like an environment variable, the result is saved next to the others.
///
/// ```text
/// units/<package>/<key>/<variant>/  compiled file, record.json
/// scripts/<package>/<key>/<n>/      out/, record.json
/// locks/  tmp/  in-use
/// ```
///
/// Fields:
/// * folder: Folder of the store.
/// * is_writable: Whether results can be saved, otherwise they can only be used.
/// * in_use: Keeps other builds from deleting results.
#[derive(Debug, Getters, CopyGetters)]
pub struct Store {
    #[getset(get = "pub")]
    folder: PathBuf,
    #[getset(get_copy = "pub")]
    is_writable: bool,
    in_use: Option<FileLock>
}

/// The part of every record that is needed to delete old results.
///
/// Fields:
/// * slot: Same for all results that replace each other.
#[derive(Deserialize)]
struct SlotRecord {
    slot: String
}

/// Where the output of a build script is, or where it can be written to.
///
/// Variants:
/// * Finished: The script ran, this is its record.
/// * Missing: The script has to run, the folder does not exist or is unfinished.
#[derive(Debug)]
pub enum ScriptFolder {
    Finished(PathBuf, Box<ScriptRecord>),
    Missing(PathBuf)
}

impl Store {
    /// Opens a store and creates it if necessary.  Nothing in it is deleted until it is closed.
    ///
    /// # Parameters
    /// * folder: Folder of the store, see `Layout`.
    ///
    /// # Errors
    /// * The folder cannot be created or locked, except if it is read-only.
    pub fn open(folder: &Path) -> anyhow::Result<Self> {
        let in_use = match FileLock::shared(&folder.join("in-use")) {
            Ok(lock) => Some(lock),
            Err(error) if is_read_only(&error) => None,
            Err(error) => return Err(error)
        };
        Ok(Self { folder: folder.to_path_buf(), is_writable: in_use.is_some(), in_use })
    }

    /// Waits until no other build creates the same result.
    ///
    /// # Parameters
    /// * kind: What is created, for example `unit`.
    /// * key: Key of the result.
    /// * name: Name to show while waiting.
    ///
    /// # Errors
    /// * The lock file cannot be created or locked.
    pub async fn lock(&self, kind: &str, key: &str, name: &str) -> anyhow::Result<FileLock> {
        let file = format!("{kind}-{}", short_key(key));
        FileLock::exclusive(&self.folder.join("locks").join(file), name).await
    }

    /// Creates an empty folder for unfinished files.
    ///
    /// # Errors
    /// * The folder cannot be created.
    pub fn create_temp(&self) -> anyhow::Result<PathBuf> {
        let folder = self.folder.join("tmp").join(unique_name());
        fs::create_dir_all(&folder).with_context(|| format!("Failed to create {folder:?}"))?;
        Ok(folder)
    }

    /// Finds the compiled file of a unit whose other inputs did not change.
    ///
    /// # Parameters
    /// * package: Name of the package.
    /// * key: Full key of the unit, see `BuildUnit::key`.
    /// * file_names: Names of the compiled files, the first one is returned.
    /// * root: Folder of the package.
    /// * out_dir: Output folder of its build script.
    ///
    /// # Errors
    /// * An input exists but cannot be read.
    pub fn find_unit(
        &self,
        package: &str,
        key: &str,
        file_names: &[String],
        root: &Path,
        out_dir: Option<&Path>
    ) -> anyhow::Result<Option<(PathBuf, ArtifactRecord)>> {
        for folder in list_folders(&self.unit_folder(package, key)) {
            let record_file = folder.join("record.json");
            let Some(record) = read_record::<ArtifactRecord>(&record_file) else { continue };
            if record.key != key || !has_files(&folder, file_names) || !record.observed.is_current(root, out_dir)? { continue }
            save_last_use(&record_file);
            return Ok(Some((folder.join(&file_names[0]), record)))
        }
        Ok(None)
    }

    /// Saves the finished folder of a unit, and returns the compiled file with its record.
    ///
    /// If another build saved the same unit first, that one is returned.
    ///
    /// # Parameters
    /// * temp: Folder with the compiled files and their record, deleted afterwards.
    /// * package: Name of the package.
    /// * file_names: Names of the compiled files, the first one is returned.
    /// * record: Record of the file.
    ///
    /// # Errors
    /// * The files cannot be copied or moved.
    pub fn save_unit(
        &self,
        temp: &Path,
        package: &str,
        file_names: &[String],
        record: ArtifactRecord
    ) -> anyhow::Result<(PathBuf, ArtifactRecord)> {
        // the store can be on another drive, so the files have to be there before the last step
        let mut finished = temp.to_path_buf();
        if !temp.starts_with(&self.folder) {
            finished = self.create_temp()?;
            copy_folder(temp, &finished)?;
            fs::remove_dir_all(temp).with_context(|| format!("Failed to remove {temp:?}"))?;
        }

        // a damaged folder would never be used, and would be in the way forever
        let variant = &hash_json(&record.observed)?[..16];
        let folder = self.unit_folder(package, &record.key).join(variant);
        let read_existing = || {
            read_record::<ArtifactRecord>(&folder.join("record.json"))
                .filter(|existing| existing.key == record.key && has_files(&folder, file_names))
        };
        if folder.exists() && read_existing().is_none() {
            fs::remove_dir_all(&folder).with_context(|| format!("Failed to clear {folder:?}"))?;
        }

        let is_moved = move_folder(&finished, &folder)?;
        let saved = if is_moved { None } else { read_existing() };
        Ok((folder.join(&file_names[0]), saved.unwrap_or(record)))
    }

    /// Finds the output of a build script, or the folder to run it for.
    ///
    /// Build scripts save the path of their folder, so it can never be moved.  A folder without a record
    /// is unfinished, it can only be used again while the script is locked.
    ///
    /// # Parameters
    /// * package: Name of the package.
    /// * key: Key of the script.
    /// * root: Folder of the package.
    ///
    /// # Errors
    /// * An input exists but cannot be read.
    pub fn find_script(&self, package: &str, key: &str, root: &Path) -> anyhow::Result<ScriptFolder> {
        let parent = self.folder.join("scripts").join(package).join(short_key(key));
        let mut missing = None;
        for index in 0.. {
            let folder = parent.join(index.to_string());
            let record_file = folder.join("record.json");
            let record = read_record::<ScriptRecord>(&record_file).filter(|_| folder.join("out").is_dir());
            match record {
                Some(record) if record.key == key && record.observed.is_current(root, None)? => {
                    save_last_use(&record_file);
                    return Ok(ScriptFolder::Finished(folder, Box::new(record)))
                },
                Some(_) => {},
                None if folder.exists() => { missing.get_or_insert(folder); },

                // older results are deleted, so there can be more after a gap
                None => {
                    missing.get_or_insert(folder);
                    let last = list_folders(&parent)
                        .iter()
                        .filter_map(|folder| folder.file_name()?.to_str()?.parse::<u64>().ok())
                        .max();
                    if last.is_none_or(|last| index >= last) { break }
                }
            }
        }
        missing.map(ScriptFolder::Missing).context("There is no folder left for a build script")
    }

    /// Stops using the store.  Also deletes what is not needed anymore, unless another build uses it.
    ///
    /// Problems are ignored, the next build tries again.
    ///
    /// # Parameters
    /// * is_shared: Whether every finished result is kept, since other projects may need it.
    pub fn close(mut self, is_shared: bool) {
        self.in_use = None;
        if !self.is_writable { return }
        let Ok(Some(_lock)) = FileLock::try_exclusive(&self.folder.join("in-use")) else { return };

        // these are from builds that were stopped
        for folder in list_folders(&self.folder.join("tmp")) { let _ = fs::remove_dir_all(folder); }
        if is_shared { return }
        for kind in ["units", "scripts"] {
            for package in list_folders(&self.folder.join(kind)) { delete_old_results(&package); }
        }
    }

    /// Gets the folder with every variant of a unit.
    fn unit_folder(&self, package: &str, key: &str) -> PathBuf {
        self.folder.join("units").join(package).join(short_key(key))
    }
}

/// Checks if a folder has some files.
fn has_files(folder: &Path, names: &[String]) -> bool { names.iter().all(|name| folder.join(name).exists()) }

/// Gets the part of a key that is used in names.
fn short_key(key: &str) -> &str { key.get(..KEY_LENGTH).unwrap_or(key) }

/// Deletes all but the last results of a package that replace each other, for example after every change
/// of a local package.
fn delete_old_results(package: &Path) {
    let mut slots = BTreeMap::<String, Vec<(SystemTime, PathBuf)>>::new();
    let keys = list_folders(package);
    for folder in keys.iter().flat_map(|key| list_folders(key)) {
        let file = folder.join("record.json");
        let slot = read_record::<SlotRecord>(&file).map(|record| record.slot);
        let last_use = fs::metadata(&file).and_then(|metadata| metadata.modified());
        match (slot, last_use) {
            (Some(slot), Ok(last_use)) => slots.entry(slot).or_default().push((last_use, folder)),
            _ => { let _ = fs::remove_dir_all(folder); }
        }
    }

    for mut results in slots.into_values() {
        results.sort();
        let old_count = results.len().saturating_sub(KEPT_RESULTS);
        for (_, folder) in &results[..old_count] {
            // without its record a folder is not used, even if not everything can be deleted
            let _ = fs::remove_file(folder.join("record.json"));
            let _ = fs::remove_dir_all(folder);
        }
    }

    // only works for empty folders
    for key in keys { let _ = fs::remove_dir(key); }
}

/// Remembers that a result was used now, so unused ones can be found later.
fn save_last_use(record: &Path) {
    if let Ok(file) = File::options().append(true).open(record) { let _ = file.set_modified(SystemTime::now()); }
}

/// Lists the folders in a folder by name, there are none if it does not exist.
fn list_folders(folder: &Path) -> Vec<PathBuf> {
    let mut folders = fs::read_dir(folder)
        .into_iter()
        .flatten()
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| path.is_dir())
        .collect::<Vec<_>>();
    folders.sort();
    folders
}

/// Copies everything in a folder to another one.
///
/// # Parameters
/// * from: Folder to copy.
/// * to: Where to copy it, created if it does not exist.
///
/// # Errors
/// * A file cannot be read or written.
pub fn copy_folder(from: &Path, to: &Path) -> anyhow::Result<()> {
    fs::create_dir_all(to).with_context(|| format!("Failed to create {to:?}"))?;
    for entry in fs::read_dir(from).with_context(|| format!("Failed to list {from:?}"))? {
        let entry = entry?;
        let (from, to) = (entry.path(), to.join(entry.file_name()));
        if entry.file_type()?.is_dir() { copy_folder(&from, &to)?; }
        else { fs::copy(&from, &to).with_context(|| format!("Failed to copy {from:?} to {to:?}"))?; }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ObservedInputs, resolver::test_packages::test_folder, write_record};

    /// Saves a unit that read a variable, `content` is what was compiled.
    fn save(store: &Store, variable: &str, content: &str) -> anyhow::Result<(PathBuf, ArtifactRecord)> {
        let mut observed = ObservedInputs::default();
        observed.env.insert("INGOT_TEST_UNSET".to_string(), Some(variable.to_string()));
        let record = ArtifactRecord::new("key", "slot", observed, content, true)?;
        let temp = store.create_temp()?;
        fs::write(temp.join("file"), content)?;
        write_record(&temp.join("record.json"), &record)?;
        store.save_unit(&temp, "a", &["file".to_string()], record)
    }

    #[test]
    fn the_first_result_is_kept_unless_it_is_damaged() -> anyhow::Result<()> {
        let folder = test_folder("store-first")?;
        let store = Store::open(&folder)?;
        let (file, first) = save(&store, "x", "first")?;
        let (same, second) = save(&store, "x", "second")?;
        assert_eq!((&same, &second.id), (&file, &first.id));
        assert_eq!(fs::read_to_string(&file)?, "first");

        // other inputs get their own folder
        assert_ne!(save(&store, "y", "other")?.0, file);
        fs::write(file.with_file_name("record.json"), "{")?;
        save(&store, "x", "second")?;
        assert_eq!(fs::read_to_string(&file)?, "second");

        fs::remove_dir_all(&folder)?;
        Ok(())
    }

    #[test]
    fn old_results_are_deleted_once_nothing_uses_them() -> anyhow::Result<()> {
        let folder = test_folder("store-old")?;
        let count = || list_folders(&folder.join("units/a/key")).len();
        let store = Store::open(&folder)?;
        for index in 0..KEPT_RESULTS + 3 { save(&store, &index.to_string(), "content")?; }
        store.create_temp()?;

        // another build still uses the store
        let other = Store::open(&folder)?;
        store.close(false);
        assert_eq!(count(), KEPT_RESULTS + 3);

        // shared results are only deleted by the user, but unfinished files are never needed
        other.close(true);
        assert_eq!(count(), KEPT_RESULTS + 3);
        assert!(list_folders(&folder.join("tmp")).is_empty());
        Store::open(&folder)?.close(false);
        assert_eq!(count(), KEPT_RESULTS);

        fs::remove_dir_all(&folder)?;
        Ok(())
    }

    #[test]
    fn unfinished_script_folders_are_used_again() -> anyhow::Result<()> {
        let folder = test_folder("store-script")?;
        let store = Store::open(&folder)?;
        let find = || store.find_script("a", "key", &folder);
        let ScriptFolder::Missing(first) = find()? else { anyhow::bail!("nothing ran yet") };
        fs::create_dir_all(first.join("out"))?;
        assert!(matches!(find()?, ScriptFolder::Missing(path) if path == first));

        // a finished folder with other inputs is skipped, even if there is a gap before it
        let mut observed = ObservedInputs::default();
        observed.env.insert("INGOT_TEST_UNSET".to_string(), Some("x".to_string()));
        let mut record = ScriptRecord {
            key: "key".to_string(),
            slot: "slot".to_string(),
            observed,
            digest: String::new(),
            output: Default::default()
        };
        write_record(&first.join("record.json"), &record)?;
        assert!(matches!(find()?, ScriptFolder::Missing(path) if path.ends_with("1")));
        record.observed = ObservedInputs::default();
        let last = first.with_file_name("3");
        fs::create_dir_all(last.join("out"))?;
        write_record(&last.join("record.json"), &record)?;
        assert!(matches!(find()?, ScriptFolder::Finished(path, _) if path == last));

        fs::remove_dir_all(&folder)?;
        Ok(())
    }
}
