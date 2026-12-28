use std::{collections::{BTreeMap, BTreeSet}, fs, path::Path};

use anyhow::Context;
use reqwest::Url;
use semver::{Version, VersionReq};
use serde::{Deserialize, Serialize};

use crate::{GitReference, PackageSource, hash_bytes, registry_source, rename, repository_id, temporary_path};

/// Version of the lock file format, other versions are ignored and replaced.
const LOCK_VERSION: u32 = 1;

/// How crates.io is written in `Cargo.lock`.
#[cfg(test)]
const CRATES_IO: &str = "registry+https://github.com/rust-lang/crates.io-index";

/// Versions that were selected by the last build, so later ones select the same.
///
/// Fields:
/// * version: Version of the format.
/// * cargo_lock: Hash of the `Cargo.lock` this was created from, if there was one.
/// * packages: Every selected package, sorted.
/// * commits: Commits that were used of git repositories, sorted.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockFile {
    version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cargo_lock: Option<String>,
    #[serde(default, rename = "package")]
    packages: BTreeSet<LockedPackage>,
    #[serde(default, rename = "git", skip_serializing_if = "BTreeSet::is_empty")]
    commits: BTreeSet<LockedCommit>
}

/// A selected version of a package.
///
/// Fields:
/// * name: Name of the package.
/// * version: Selected version.
/// * registry: Url of the index it comes from, `None` for crates.io.
/// * checksum: SHA-256 of its `.crate` file.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct LockedPackage {
    pub name: String,
    pub version: Version,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry: Option<String>,
    pub checksum: String
}

/// The commit a branch or tag had, only used while the repository cannot be reached.
///
/// Fields:
/// * url: Url of the repository.
/// * reference: What the manifest asked for, see `GitReference`.
/// * commit: Full hash of the commit.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct LockedCommit {
    pub url: String,
    pub reference: String,
    pub commit: String
}

/// The parts of `Cargo.lock` that are used.
#[derive(Debug, Deserialize)]
struct CargoLock {
    #[serde(default)]
    package: Vec<CargoLockPackage>
}

/// A package in `Cargo.lock`, local ones have no source or checksum.
#[derive(Debug, Deserialize)]
struct CargoLockPackage {
    name: String,
    version: Version,
    source: Option<String>,
    checksum: Option<String>
}

impl LockFile {
    /// Loads the lock file of a project.
    ///
    /// Starts from `Cargo.lock` instead if there is no usable lock file, or if `Cargo.lock` changed
    /// since the lock file was created.  Its git commits replace the ones of the last build.
    ///
    /// # Parameters
    /// * path: Lock file of ingot.
    /// * cargo_lock: `Cargo.lock` of the project, does not need to exist.
    ///
    /// # Errors
    /// * `Cargo.lock` exists but cannot be parsed.
    pub fn load(path: &Path, cargo_lock: &Path) -> anyhow::Result<Self> {
        let cargo_content = fs::read_to_string(cargo_lock).ok();
        let cargo_hash = cargo_content
            .as_ref()
            .map(|content| hash_bytes(content.as_bytes()));

        // use our own lock file if it is still up to date with cargo's
        let existing = fs::read_to_string(path)
            .ok()
            .and_then(|content| toml::from_str::<Self>(&content).ok())
            .filter(|lock| lock.version == LOCK_VERSION);
        let mut commits = match existing {
            Some(lock) if cargo_hash.is_none() || lock.cargo_lock == cargo_hash => return Ok(lock),
            existing => existing.map(|lock| lock.commits).unwrap_or_default()
        };

        // otherwise take every package of a supported registry from cargo's
        let cargo: CargoLock = toml::from_str(&cargo_content.unwrap_or_default())
            .with_context(|| format!("Failed to parse {cargo_lock:?}"))?;
        for commit in cargo.package.iter().filter_map(|package| parse_git_source(package.source.as_ref()?)) {
            commits.retain(|known| (&known.url, &known.reference) != (&commit.url, &commit.reference));
            commits.insert(commit);
        }
        let packages = cargo.package
            .into_iter()
            .filter_map(|CargoLockPackage { name, version, source, checksum }| {
                let source = registry_source(&source?).ok()?;
                let registry = source.registry_url().map(str::to_string);
                Some(LockedPackage { name, version, registry, checksum: checksum? })
            })
            .collect();
        Ok(Self { version: LOCK_VERSION, cargo_lock: cargo_hash, packages, commits })
    }

    /// Finds the locked checksum of a version, `None` if that version is not locked.
    ///
    /// # Parameters
    /// * source: Registry of the package.
    /// * name: Name of the package.
    /// * version: Version of the package.
    pub fn checksum(&self, source: &PackageSource, name: &str, version: &Version) -> Option<&str> {
        self.packages
            .iter()
            .find(|package| package.is_from(source, name) && package.version == *version)
            .map(|package| package.checksum.as_str())
    }

    /// Forgets the versions of some crates, so the newest ones that can be used are selected again.
    ///
    /// # Parameters
    /// * specs: Crates to forget, as `name` or `name@version`.  Forgets every crate if there are none.
    ///
    /// # Errors
    /// * A crate is not locked.
    pub fn unlock(&mut self, specs: &[String]) -> anyhow::Result<()> {
        if specs.is_empty() { self.packages.clear(); }

        // look for every crate before changing anything, the same one can be named twice
        let mut forgotten = BTreeSet::new();
        for spec in specs {
            let matching = self.packages
                .iter()
                .filter(|package| package.matches(spec))
                .cloned()
                .collect::<Vec<_>>();
            anyhow::ensure!(
                !matching.is_empty(),
                "Crate {spec:?} is not in the lock file.  It only has crates from registries that were used \
                before, git dependencies are updated by every build"
            );
            forgotten.extend(matching);
        }
        self.packages.retain(|package| !forgotten.contains(package));
        Ok(())
    }

    /// Describes how a selection is different from the locked crates, one line for each change.
    ///
    /// # Parameters
    /// * selected: Every package that was selected.
    pub fn changes_to(&self, selected: &BTreeSet<LockedPackage>) -> Vec<String> {
        // group the versions that are only in one of them by crate
        let mut changes = BTreeMap::<_, (Vec<_>, Vec<_>)>::new();
        for package in self.packages.difference(selected) {
            changes.entry((&package.name, &package.registry)).or_default().0.push(&package.version);
        }
        for package in selected.difference(&self.packages) {
            changes.entry((&package.name, &package.registry)).or_default().1.push(&package.version);
        }

        let mut lines = Vec::new();
        for ((name, _), (removed, added)) in changes {
            if let ([old], [new]) = (&removed[..], &added[..]) {
                let action = if new < old { "Downgrading" } else { "Updating" };
                lines.push(format!("{action} {name} v{old} -> v{new}"));
                continue
            }
            lines.extend(removed.iter().map(|version| format!("Removing {name} v{version}")));
            lines.extend(added.iter().map(|version| format!("Adding {name} v{version}")));
        }
        lines
    }

    /// Gets the commits that were used of git repositories.
    pub fn commits(&self) -> &BTreeSet<LockedCommit> { &self.commits }

    /// Checks if a locked version of a package can be used for a range.
    ///
    /// # Parameters
    /// * source: Registry of the package.
    /// * name: Name of the package.
    /// * range: Range the version has to be in.
    pub fn has_match(&self, source: &PackageSource, name: &str, range: &VersionReq) -> bool {
        self.packages
            .iter()
            .any(|package| package.is_from(source, name) && range.matches(&package.version))
    }

    /// Replaces the locked packages and commits, and saves the lock file if they changed.
    ///
    /// # Parameters
    /// * path: Lock file of ingot.
    /// * packages: Every package that was selected.
    /// * commits: Every commit that was used of a git repository.
    ///
    /// # Errors
    /// * The lock file cannot be written.
    pub fn update(
        &mut self,
        path: &Path,
        packages: BTreeSet<LockedPackage>,
        commits: BTreeSet<LockedCommit>
    ) -> anyhow::Result<()> {
        self.packages = packages;
        self.commits = commits;
        let content = toml::to_string(self).context("Failed to serialize the lock file")?;
        if fs::read_to_string(path).is_ok_and(|existing| existing == content) { return Ok(()) }

        // write to a temporary file then rename, so a crash never leaves half a lock file
        let folder = path.parent().context("Lock file has no parent folder")?;
        fs::create_dir_all(folder).with_context(|| format!("Failed to create {folder:?}"))?;
        let temp = temporary_path(path);
        fs::write(&temp, content)
            .with_context(|| format!("Failed to write {temp:?}"))?;
        rename(&temp, path)
    }
}

impl LockedPackage {
    /// Checks if this is a version of a crate from a registry.
    fn is_from(&self, source: &PackageSource, name: &str) -> bool {
        self.name == name && self.registry.as_deref() == source.registry_url()
    }

    /// Checks if this is the crate the user named, as `name` or `name@version`.
    fn matches(&self, spec: &str) -> bool {
        let (name, version) = spec.split_once('@').unwrap_or((spec, ""));
        self.name == name && (version.is_empty() || format!("{}.", self.version).starts_with(&format!("{version}.")))
    }
}

/// Reads the commit of a git source in `Cargo.lock`, like `git+https://host/path?branch=name#hash`.
fn parse_git_source(source: &str) -> Option<LockedCommit> {
    let mut url = Url::parse(source.strip_prefix("git+")?).ok()?;
    let commit = url.fragment()?.to_string();
    let reference = url
        .query_pairs()
        .find_map(|(key, value)| match &*key {
            "branch" => Some(GitReference::Branch(value.into_owned())),
            "tag" => Some(GitReference::Tag(value.into_owned())),
            "rev" => Some(GitReference::Commit(value.into_owned())),
            _ => None
        })
        .unwrap_or_default();

    // a full hash never changes, so it is not saved
    if reference == GitReference::Commit(commit.clone()) { return None }
    url.set_query(None);
    url.set_fragment(None);
    Some(LockedCommit { url: repository_id(url.as_str()).ok()?, reference: reference.to_string(), commit })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    /// Creates an empty folder for a test.
    fn test_folder(name: &str) -> anyhow::Result<PathBuf> {
        let folder = std::env::temp_dir().join(format!("ingot-lock-{name}-{}", std::process::id()));
        if folder.exists() { fs::remove_dir_all(&folder)?; }
        fs::create_dir_all(&folder)?;
        Ok(folder)
    }

    /// Writes a `Cargo.lock` with a local package and one version of `a`.
    fn write_cargo_lock(path: &Path, version: &str) -> anyhow::Result<()> {
        let content = format!(
            "version = 4\n[[package]]\nname = \"root\"\nversion = \"0.1.0\"\n\
            [[package]]\nname = \"a\"\nversion = \"{version}\"\n\
            source = \"{CRATES_IO}\"\nchecksum = \"sum\"\n"
        );
        Ok(fs::write(path, content)?)
    }

    #[test]
    fn starts_from_cargo_lock_until_it_changes() -> anyhow::Result<()> {
        let folder = test_folder("seed")?;
        let (path, cargo_lock) = (folder.join("target/ingot.lock"), folder.join("Cargo.lock"));
        write_cargo_lock(&cargo_lock, "1.0.0")?;
        let mut lock = LockFile::load(&path, &cargo_lock)?;
        assert_eq!(lock.packages.len(), 1);
        assert_eq!(lock.checksum(&PackageSource::Cargo, "a", &Version::new(1, 0, 0)), Some("sum"));

        // our own lock file is used while cargo's stays the same
        let package = LockedPackage {
            name: "b".to_string(),
            version: Version::new(2, 0, 0),
            registry: None,
            checksum: "other".to_string()
        };
        lock.update(&path, BTreeSet::from([package]), BTreeSet::new())?;
        assert_eq!(LockFile::load(&path, &cargo_lock)?, lock);

        // changing it starts over, deleting it does not
        write_cargo_lock(&cargo_lock, "1.0.1")?;
        let changed = LockFile::load(&path, &cargo_lock)?;
        assert!(changed.checksum(&PackageSource::Cargo, "a", &Version::new(1, 0, 1)).is_some());
        fs::remove_file(&cargo_lock)?;
        assert_eq!(LockFile::load(&path, &cargo_lock)?, lock);

        fs::remove_dir_all(&folder)?;
        Ok(())
    }

    #[test]
    fn saves_a_new_seed_even_if_the_packages_match() -> anyhow::Result<()> {
        let folder = test_folder("reseed")?;
        let (path, cargo_lock) = (folder.join("ingot.lock"), folder.join("Cargo.lock"));
        LockFile::load(&path, &cargo_lock)?.update(&path, BTreeSet::new(), BTreeSet::new())?;
        write_cargo_lock(&cargo_lock, "1.0.0")?;

        let mut lock = LockFile::load(&path, &cargo_lock)?;
        let packages = lock.packages.clone();
        lock.update(&path, packages, BTreeSet::new())?;
        assert!(fs::read_to_string(&path)?.contains("1.0.0"));

        fs::remove_dir_all(&folder)?;
        Ok(())
    }

    #[test]
    fn git_commits_of_cargo_are_known() {
        let parse = |rest: &str| parse_git_source(&format!("git+https://github.com/A/B.git{rest}"));
        for (rest, reference) in [
            ("#abc", "default branch"),
            ("?branch=a%2Fb#abc", "branch a/b"),
            ("?tag=v1#abc", "tag v1"),
            ("?rev=ab#abc", "commit ab")
        ] {
            let expected = LockedCommit {
                url: "https://github.com/a/b".to_string(),
                reference: reference.to_string(),
                commit: "abc".to_string()
            };
            assert_eq!(parse(rest), Some(expected), "{rest}");
        }
        assert_eq!(parse("?rev=abc#abc"), None);
        assert_eq!(parse_git_source(CRATES_IO), None);
    }

    #[test]
    fn ignores_other_format_versions() -> anyhow::Result<()> {
        let folder = test_folder("format")?;
        let path = folder.join("ingot.lock");
        fs::write(&path, "version = 99\n[[package]]\nname = \"a\"\nversion = \"1.0.0\"\nchecksum = \"x\"")?;
        let lock = LockFile::load(&path, &folder.join("Cargo.lock"))?;
        assert_eq!(lock.version, LOCK_VERSION);
        assert!(lock.packages.is_empty());

        fs::remove_dir_all(&folder)?;
        Ok(())
    }

    /// Creates a lock file with versions of crates from crates.io.
    fn lock_of(packages: &[(&str, &str)]) -> anyhow::Result<LockFile> {
        let mut lock = LockFile::default();
        for (name, version) in packages {
            lock.packages.insert(LockedPackage {
                name: name.to_string(),
                version: Version::parse(version)?,
                registry: None,
                checksum: version.to_string()
            });
        }
        Ok(lock)
    }

    #[test]
    fn unlocks_only_what_the_user_named() -> anyhow::Result<()> {
        let all = [("a", "1.0.0"), ("a", "2.1.0"), ("b", "1.0.0")];
        for (specs, kept) in [
            (&[][..], &[][..]),
            (&["a"], &all[2..]),
            (&["a@2"], &[all[0], all[2]]),
            (&["a@1.0.0", "a", "b"], &[])
        ] {
            let mut lock = lock_of(&all)?;
            lock.unlock(&specs.iter().map(|spec| spec.to_string()).collect::<Vec<_>>())?;
            assert_eq!(lock, lock_of(kept)?, "{specs:?}");
        }

        // nothing is changed if one of them is wrong
        let mut lock = lock_of(&all)?;
        for wrong in ["c", "a@3", "a@2.10"] {
            assert!(lock.unlock(&["b".to_string(), wrong.to_string()]).is_err(), "{wrong}");
        }
        assert_eq!(lock, lock_of(&all)?);
        Ok(())
    }

    #[test]
    fn changes_are_described_by_crate() -> anyhow::Result<()> {
        let before = lock_of(&[("a", "1.0.0"), ("b", "2.0.0"), ("c", "1.0.0"), ("d", "1.0.0"), ("e", "1.0.0")])?;
        let after = lock_of(&[("a", "1.1.0"), ("b", "1.0.0"), ("d", "1.0.0"), ("e", "1.1.0"), ("e", "2.0.0")])?;
        assert_eq!(before.changes_to(&after.packages), [
            "Updating a v1.0.0 -> v1.1.0",
            "Downgrading b v2.0.0 -> v1.0.0",
            "Removing c v1.0.0",
            "Removing e v1.0.0",
            "Adding e v1.1.0",
            "Adding e v2.0.0"
        ]);
        assert!(after.changes_to(&after.packages).is_empty());
        Ok(())
    }

    #[test]
    fn keeps_registries_apart() -> anyhow::Result<()> {
        let folder = test_folder("registries")?;
        let (path, cargo_lock) = (folder.join("ingot.lock"), folder.join("Cargo.lock"));
        let url = "sparse+https://example.com/index/";
        let packages = [(CRATES_IO, "one"), (url, "two"), ("registry+https://example.com/git", "three")]
            .map(|(source, checksum)| format!(
                "[[package]]\nname = \"a\"\nversion = \"1.0.0\"\nsource = {source:?}\nchecksum = {checksum:?}\n"
            ));
        fs::write(&cargo_lock, format!("version = 4\n{}", packages.concat()))?;

        let mut lock = LockFile::load(&path, &cargo_lock)?;
        assert_eq!(lock.packages.len(), 3);
        let version = Version::new(1, 0, 0);
        let other = PackageSource::Remote { url: url.to_string() };
        assert_eq!(lock.checksum(&PackageSource::Cargo, "a", &version), Some("one"));
        assert_eq!(lock.checksum(&other, "a", &version), Some("two"));
        let git = registry_source("https://example.com/git.git")?;
        assert_eq!(lock.checksum(&git, "a", &version), Some("three"));
        let unknown = PackageSource::Remote { url: "sparse+https://other/".to_string() };
        assert!(!lock.has_match(&unknown, "a", &VersionReq::STAR));

        // only crates that are not from crates.io have a registry in our own lock file
        let packages = lock.packages.clone();
        lock.update(&path, packages, BTreeSet::new())?;
        assert_eq!(fs::read_to_string(&path)?.matches("registry = ").count(), 2);
        assert_eq!(LockFile::load(&path, &cargo_lock)?, lock);

        fs::remove_dir_all(&folder)?;
        Ok(())
    }
}
