use std::{fs, path::{Path, PathBuf}};

use anyhow::Context;

use crate::{FileLock, Layout, SHARED_TAG, SHARED_TAG_FILE};

/// Deletes the `target` folder of a project, including its lock file.  Returns whether there was one.
///
/// # Parameters
/// * target: The `target` folder of the project.
/// * layout: Folders of the project.
///
/// # Errors
/// * A build is using the folder.
/// * The folder cannot be deleted.
pub fn clean_project(target: &Path, layout: &Layout) -> anyhow::Result<bool> {
    if !target.is_dir() { return Ok(false) }

    let _lock = lock_store(layout.project_store(), target)?;
    remove_folder(target)?;
    Ok(true)
}

/// Deletes everything ingot saved in the shared folder.  Returns whether there was anything.
///
/// The user can choose any folder, so files that ingot did not create are kept, and then the folder is
/// too.
///
/// # Parameters
/// * layout: Folders of a build that uses the shared folder.
///
/// # Errors
/// * ingot never used the folder.
/// * A build is using the folder.
/// * The files cannot be deleted.
pub fn clean_shared(layout: &Layout) -> anyhow::Result<bool> {
    let shared = layout.shared();
    if !shared.is_dir() { return Ok(false) }

    // the tag proves that this is the right folder
    let tag = shared.join(SHARED_TAG_FILE);
    let is_ours = fs::read_to_string(&tag).is_ok_and(|content| content == SHARED_TAG);
    anyhow::ensure!(is_ours, "{shared:?} is not a shared folder of ingot, nothing was deleted");

    // other versions of ingot have folders of their own, only the names of formats are deleted
    let _lock = lock_store(&layout.shared_store(), shared)?;
    for kind in ["sources", "builds"] {
        let folder = shared.join(kind);
        for version in list_versions(&folder)? { remove_folder(&version)?; }
        let _ = fs::remove_dir(folder);
    }

    // the tag goes last, so this can be repeated if it fails.  A folder with other files stays
    fs::remove_file(&tag).with_context(|| format!("Failed to delete {tag:?}"))?;
    let _ = fs::remove_dir(shared);
    Ok(true)
}

/// Keeps builds out of a store while `folder` is deleted.  Fails if one is using it.
fn lock_store(store: &Path, folder: &Path) -> anyhow::Result<Option<FileLock>> {
    if !store.is_dir() { return Ok(None) }
    let lock = FileLock::try_exclusive(&store.join("in-use"))?
        .with_context(|| format!("A build is using {folder:?}, try again when it is done"))?;
    Ok(Some(lock))
}

/// Lists the folders of every format version, which are named `v1`, `v2` and so on.
fn list_versions(folder: &Path) -> anyhow::Result<Vec<PathBuf>> {
    if !folder.is_dir() { return Ok(Vec::new()) }

    let mut versions = Vec::new();
    for entry in fs::read_dir(folder).with_context(|| format!("Failed to read {folder:?}"))? {
        let entry = entry?;
        let name = entry.file_name();
        let number = name.to_str().and_then(|name| name.strip_prefix('v'));
        if number.is_some_and(|number| number.parse::<u32>().is_ok()) { versions.push(entry.path()); }
    }
    Ok(versions)
}

/// Deletes a folder with everything in it.
fn remove_folder(folder: &Path) -> anyhow::Result<()> {
    fs::remove_dir_all(folder).with_context(|| format!("Failed to delete {folder:?}"))
}
