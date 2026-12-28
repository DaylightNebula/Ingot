use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet}, env, fmt, fs, io, path::{Path, PathBuf},
    process::{Output, Stdio}, time::Duration
};

use anyhow::Context;
use tokio::{io::AsyncReadExt, process::Command, time::{sleep, timeout}};

use crate::{Dependency, FileLock, GitReference, LocalResolver, LockedCommit, Package, PackageId, PackageSource, SourcePackage, hash_bytes, hash_json, move_folder, unique_name};

/// Kinds of urls that can be used.  Git supports more, but some of those run any command.
const PROTOCOLS: [&str; 7] = ["https", "http", "ssh", "git+ssh", "ssh+git", "git", "file"];

/// How long to wait for a repository to list its branches, if the commit of the last build can be used
/// instead.  A normal answer takes well below a second.  Never includes the time to sign in.
const QUERY_TIMEOUT: Duration = Duration::from_secs(5);

/// The same if there is no such commit, so giving up would fail the build.
const FIRST_QUERY_TIMEOUT: Duration = Duration::from_secs(30);

/// How long to wait for a sign-in if there is no terminal, since probably nobody can answer.
const UNATTENDED_TIMEOUT: Duration = Duration::from_secs(30);

/// Ref that has the commit of an index, it is replaced whenever a newer one is fetched.
const INDEX_REF: &str = "refs/ingot/index";

/// How long git has to be silent before its messages are shown.  It may be waiting for the user, all
/// other messages are only shown if git fails.
const MESSAGE_DELAY: Duration = Duration::from_secs(1);

/// Parts of the messages of git, ssh and common servers if they refuse access, in lowercase.
const REFUSED_MESSAGES: [&str; 13] = [
    "authentication failed", "could not read username", "could not read password", "permission denied",
    "access denied", "host key verification failed", "too many authentication failures",
    "returned error: 401", "returned error: 403", "returned error: 407", "repository not found",
    "' not found", "don't have permission"
];

/// Variables that would make git use another repository, git sets them while it runs a hook.
const REPOSITORY_VARIABLES: [&str; 10] = [
    "GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_NAMESPACE", "GIT_PREFIX", "GIT_SHALLOW_FILE", "GIT_CONFIG"
];

/// Loads packages from git repositories with the installed `git`.
///
/// Fields:
/// * folder: Folder that repositories are saved to.
/// * locked: Commits of the last build, used until `refresh` finds a newer one.
/// * commits: Commit of every repository id and reference used so far.
/// * unchecked: Urls of those that still have the commit of the last build, there can be a newer one.
/// * requested: Those that are part of the current selection.
/// * checkouts: Files of every repository id and commit used so far.
/// * packages: Loads the packages inside of the checkouts.
pub struct GitResolver {
    folder: PathBuf,
    locked: BTreeSet<LockedCommit>,
    commits: HashMap<(String, GitReference), String>,
    unchecked: BTreeMap<(String, GitReference), String>,
    requested: HashSet<(String, GitReference)>,
    checkouts: HashMap<(String, String), Checkout>,
    packages: LocalResolver
}

/// A git repository and where it is saved.
///
/// Fields:
/// * source_url: Url from the manifest.  It can contain a password, so it is never shown or saved.
/// * url: The same without a password, used for everything else.
/// * id: The same for every way to write the url, identifies the repository.
/// * database: Bare repository with every commit that was fetched.
/// * checkouts: Folder with the files of each used commit.
/// * lock: Locked while the database is changed.
#[derive(Clone)]
struct Repository {
    source_url: String,
    url: String,
    id: String,
    database: PathBuf,
    checkouts: PathBuf,
    lock: PathBuf
}

/// The index of a registry in a git repository.  Its files are read from the database, so there is no
/// checkout.
///
/// Fields:
/// * repository: Repository of the index.
/// * commit: Commit that is used.
#[derive(Clone)]
pub struct GitIndex {
    repository: Repository,
    commit: String
}

/// The files of a commit.
///
/// Fields:
/// * root: Folder with the files.
/// * packages: Folders of every package by name, relative to `root` and starting with the best one.
struct Checkout {
    root: PathBuf,
    packages: BTreeMap<String, Vec<PathBuf>>
}

/// The branches and tags of a remote that were asked for.
///
/// Fields:
/// * commits: Hash of each one by its full name, `HEAD` is the one the remote uses by default.
/// * head: Full name of the branch that `HEAD` points to, if the remote says so.
#[derive(Debug, Default)]
struct RemoteRefs {
    commits: HashMap<String, String>,
    head: Option<String>
}

/// A remote that could not be used.  Each variant has what was tried and what git printed.
///
/// Variants:
/// * Unreachable: There was no answer, the commit of the last build may still work.
/// * Refused: The remote answered, but the user has no access or the repository does not exist.
#[derive(Debug)]
enum RemoteError {
    Unreachable(String),
    Refused(String)
}

/// Creates the error for a remote that took too long, from a message.
type TimeoutError = fn(String) -> RemoteError;

impl fmt::Display for RemoteError {
    /// Writes what went wrong.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (Self::Unreachable(message) | Self::Refused(message)) = self;
        f.write_str(message)
    }
}

impl std::error::Error for RemoteError {}

impl GitResolver {
    /// Creates a resolver that has not used any repository yet.
    ///
    /// # Parameters
    /// * folder: Folder to save repositories to, see `Layout::git`.
    /// * locked: Commits of the last build.
    pub fn new(folder: PathBuf, locked: BTreeSet<LockedCommit>) -> Self {
        Self {
            folder,
            locked,
            commits: HashMap::new(),
            unchecked: BTreeMap::new(),
            requested: HashSet::new(),
            checkouts: HashMap::new(),
            packages: LocalResolver::default()
        }
    }

    /// Loads the manifest of a package in a git repository.
    ///
    /// Uses the commit of the last build if it was fetched, call `refresh` to get the latest one.  Only
    /// asks the remote if there is none.  Every dependent with the same reference gets the same commit.
    ///
    /// The returned source has the full hash of the commit and the folder of the package.  Path
    /// dependencies of the package become dependencies on the same commit.
    ///
    /// # Parameters
    /// * name: Name the package must have.
    /// * url: Url of the repository.
    /// * reference: Which commit to use.
    /// * folder: Folder of the package in the repository, searched by name if there is none.
    ///
    /// # Errors
    /// * The url cannot be used, or git is not installed.
    /// * The repository cannot be reached, and there is no fetched commit of the last build.
    /// * The user has no access to the repository.
    /// * The commit, branch or tag does not exist.
    /// * The repository does not contain the package, or its manifest cannot be used.
    pub async fn load(
        &mut self,
        name: &str,
        url: &str,
        reference: &GitReference,
        folder: Option<&Path>
    ) -> anyhow::Result<SourcePackage> {
        let repository = self.repository(url)?;
        let commit = self.find_commit(&repository, reference).await?;
        let id = repository.id;

        // find the package, only the first dependent warns if there are several
        let checkout = self.checkouts
            .get_mut(&(id.clone(), commit.clone()))
            .with_context(|| format!("Repository {id} was not checked out"))?;
        let folder = match folder {
            Some(folder) => folder.to_path_buf(),
            None => checkout
                .choose_package(name)
                .with_context(|| format!("Failed to find package {name:?} in {id} at commit {commit}"))?
        };

        // load it like a local package
        let root = checkout.root.clone();
        let SourcePackage { mut metadata, .. } = self.packages
            .load(name, &package_root(&root, &folder), Some(&root))
            .with_context(|| format!("Failed to load package {name:?} from {id} at commit {commit}"))?;

        // like in cargo, path dependencies are searched by name if the path does not work
        for dependency in &mut metadata.deps {
            let PackageSource::Local { path } = &dependency.source else { continue };
            let folder = fs::canonicalize(path)
                .ok()
                .filter(|path| path.join("Cargo.toml").is_file())
                .and_then(|path| Some(path.strip_prefix(&root).ok()?.to_path_buf()));
            dependency.source = PackageSource::Git {
                url: url.to_string(),
                reference: GitReference::Commit(commit.clone()),
                folder
            };
        }

        let reference = GitReference::Commit(commit);
        let source = PackageSource::Git { url: id, reference, folder: Some(folder) };
        Ok(SourcePackage { source, metadata })
    }

    /// Resolves a package from a git repository into the internal `Package` representation.
    ///
    /// # Parameters
    /// * package_id: Package to resolve, must have the source that `load` returned.
    /// * features: Every enabled feature.
    /// * dependencies: Selected dependencies.
    ///
    /// # Errors
    /// * The package was not loaded.
    /// * The package has no library.
    pub fn resolve(
        &self,
        package_id: &PackageId,
        features: BTreeSet<String>,
        dependencies: Vec<Dependency>
    ) -> anyhow::Result<Package> {
        let PackageSource::Git {
            url,
            reference: GitReference::Commit(commit),
            folder: Some(folder)
        } = package_id.source() else { anyhow::bail!("Package {package_id:?} has no exact commit") };
        let checkout = self.checkouts
            .get(&(url.clone(), commit.clone()))
            .with_context(|| format!("Repository {url} was not checked out"))?;

        // the files are not tracked, so the hash has to identify them on every machine
        let root = package_root(&checkout.root, folder);
        let mut package = self.packages
            .resolve(package_id, &root, features, dependencies)
            .with_context(|| format!("Failed to use {url} at commit {commit}"))?;
        package.set_content_hash(hash_json(&(url, commit, folder))?);
        Ok(package)
    }

    /// Forgets which commits are used, must be called before every selection.
    pub fn start_selection(&mut self) { self.requested.clear(); }

    /// Lists every used source that has the commit of the last build, and was not refreshed yet.
    pub fn unchecked_sources(&self) -> BTreeSet<PackageSource> {
        self.unchecked
            .iter()
            .filter(|(key, _)| self.requested.contains(key))
            .map(|((_, reference), url)| PackageSource::Git {
                url: url.clone(),
                reference: reference.clone(),
                folder: None
            })
            .collect()
    }

    /// Asks the remotes of some sources for the latest commit, unless that already happened.
    ///
    /// Keeps the commit of the last build and shows a warning if a remote cannot be reached.  Returns
    /// whether any commit changed, packages have to be selected again in that case.
    ///
    /// # Parameters
    /// * sources: Sources as they are in the manifests, ignores those that are not from git.
    ///
    /// # Errors
    /// * The branch or tag does not exist anymore.
    /// * The user has no access to the repository.
    /// * The new commit cannot be checked out.
    pub async fn refresh(&mut self, sources: &BTreeSet<PackageSource>) -> anyhow::Result<bool> {
        let mut has_changed = false;
        for source in sources {
            let PackageSource::Git { url, reference, .. } = source else { continue };
            let repository = self.repository(url)?;
            let key = (repository.id.clone(), reference.clone());
            if self.unchecked.remove(&key).is_none() { continue }

            match self.load_commit(&repository, reference, QUERY_TIMEOUT).await {
                Ok(commit) => {
                    let old = self.commits.insert(key, commit.clone());
                    has_changed |= old != Some(commit);
                },

                // only an unreachable remote is a reason to use an older commit
                Err(error) if is_unreachable(&error) => {
                    eprintln!("warning: {error:#}");
                    eprintln!(
                        "warning: Using the commit of the last build for {} ({reference}), \
                        it may not be the latest",
                        repository.id
                    );
                },
                Err(error) => return Err(error)
            }
        }
        Ok(has_changed)
    }

    /// Shows the commit of every git source once.
    ///
    /// # Parameters
    /// * sources: Sources as they are in the manifests, ignores those that are not from git.
    ///
    /// # Errors
    /// * The url of a source cannot be used.
    pub fn show_commits(&self, sources: &BTreeSet<PackageSource>) -> anyhow::Result<()> {
        let mut shown = HashSet::new();
        for source in sources {
            let PackageSource::Git { url, reference, .. } = source else { continue };
            let key = (repository_id(url)?, reference.clone());
            let Some(commit) = self.commits.get(&key) else { continue };

            // path dependencies ask for the same commit again
            let id = key.0;
            if shown.insert((id.clone(), commit)) { eprintln!("Using {id} ({reference}) at commit {commit}"); }
        }
        Ok(())
    }

    /// Lists the commits of the last selection, for everything that is not already a full hash.
    pub fn used_commits(&self) -> BTreeSet<LockedCommit> {
        self.commits
            .iter()
            .filter(|(key, _)| self.requested.contains(key))
            .filter(|((_, reference), commit)| *reference != GitReference::Commit((*commit).clone()))
            .map(|((url, reference), commit)| LockedCommit {
                url: url.clone(),
                reference: reference.to_string(),
                commit: commit.clone()
            })
            .collect()
    }

    /// Gets the commit of the last build without looking for a newer one or fetching anything.
    ///
    /// Returns the id of the repository and the commit, which stays in the lock file.
    ///
    /// # Parameters
    /// * url: Url of the repository.
    /// * reference: Which commit to use.
    ///
    /// # Errors
    /// * The url cannot be used.
    /// * There is no commit of the last build, and `reference` is not a full hash.
    pub fn locked_commit(&mut self, url: &str, reference: &GitReference) -> anyhow::Result<(String, String)> {
        let id = repository_id(url)?;
        let key = (id.clone(), reference.clone());
        let locked = || self.locked
            .iter()
            .find(|locked| locked.url == id && locked.reference == reference.to_string())
            .map(|locked| locked.commit.clone());
        let commit = match reference {
            GitReference::Commit(hash) if is_full_hash(hash) => hash.to_ascii_lowercase(),
            _ => locked().with_context(|| format!(
                "The commit of {id} ({reference}) is not known, vendored git packages need a Cargo.lock or ingot.lock"
            ))?
        };
        self.requested.insert(key.clone());
        self.commits.insert(key, commit.clone());
        Ok((id, commit))
    }

    /// Checks a url and finds the folders of its repository.
    fn repository(&self, url: &str) -> anyhow::Result<Repository> { Repository::new(&self.folder, url) }

    /// Finds the commit of a reference and checks it out, if this did not happen yet.
    ///
    /// Uses the commit of the last build if it is available, `refresh` looks for a newer one.
    async fn find_commit(
        &mut self,
        repository: &Repository,
        reference: &GitReference
    ) -> anyhow::Result<String> {
        let key = (repository.id.clone(), reference.clone());
        self.requested.insert(key.clone());
        if let Some(commit) = self.commits.get(&key) { return Ok(commit.clone()) }

        // a full hash is never saved, since it cannot change
        let saved = self.locked
            .iter()
            .find(|locked| locked.url == repository.id && locked.reference == reference.to_string())
            .map(|locked| locked.commit.clone());
        let commit = match saved {
            Some(commit) if self.load_checkout(repository, &commit).await.is_ok() => {
                self.unchecked.insert(key.clone(), repository.source_url.clone());
                commit
            },
            _ => self.load_commit(repository, reference, FIRST_QUERY_TIMEOUT).await?
        };
        self.commits.insert(key, commit.clone());
        Ok(commit)
    }

    /// Finds the commit of a reference in the repository and checks it out.
    async fn load_commit(
        &mut self,
        repository: &Repository,
        reference: &GitReference,
        timeout: Duration
    ) -> anyhow::Result<String> {
        // a commit never changes, so the remote is only needed the first time
        let mut commit = None;
        if let GitReference::Commit(hash) = reference && is_hash(hash) {
            commit = repository.load_hash(&hash.to_ascii_lowercase()).await?;
            anyhow::ensure!(
                commit.is_some() || !is_full_hash(hash),
                "Commit {hash} does not exist in {}",
                repository.id
            );
        }

        let commit = match commit {
            Some(commit) => commit,
            None => repository.load_latest(reference, timeout).await?
        };
        self.load_checkout(repository, &commit).await?;
        Ok(commit)
    }

    /// Finds the packages of a commit, and creates its files first if there are none.
    async fn load_checkout(&mut self, repository: &Repository, commit: &str) -> anyhow::Result<()> {
        let key = (repository.id.clone(), commit.to_string());
        if self.checkouts.contains_key(&key) { return Ok(()) }

        let folder = repository.checkouts.join(commit);
        if !folder.is_dir() { repository.check_out(commit, &folder).await?; }
        let root = fs::canonicalize(&folder).with_context(|| format!("Failed to find {folder:?}"))?;
        let mut packages = BTreeMap::new();
        find_packages(&root, Path::new(""), &mut packages)?;

        // prefer packages that are not nested, the order must not depend on the file system
        for folders in packages.values_mut() {
            folders.sort_by_key(|folder: &PathBuf| (folder.components().count(), folder.clone()));
        }
        self.checkouts.insert(key, Checkout { root, packages });
        Ok(())
    }
}

impl GitIndex {
    /// Opens the index of a registry, and fetches it if necessary.
    ///
    /// # Parameters
    /// * folder: Folder that indexes are saved to.
    /// * url: Url of the repository.
    /// * needs_latest: Whether the remote has to be asked for a newer commit.  Otherwise the one that was
    ///   fetched last is used, if there is one.
    ///
    /// # Errors
    /// * The url cannot be used, or git is not installed.
    /// * The repository is empty, cannot be reached or the user has no access.
    pub async fn open(folder: &Path, url: &str, needs_latest: bool) -> anyhow::Result<Self> {
        let repository = Repository::new(folder, url)?;
        repository.create_database().await?;
        let commit = match repository.index_commit().await {
            Some(commit) if !needs_latest => commit,
            _ => repository.load_index().await?
        };
        Ok(Self { repository, commit })
    }

    /// Reads a file, `None` if it does not exist.
    ///
    /// # Parameters
    /// * path: Path of the file in the repository.
    ///
    /// # Errors
    /// * Git cannot be started.
    pub async fn read(&self, path: &str) -> anyhow::Result<Option<Vec<u8>>> {
        let output = self.repository
            .command(&self.repository.database)
            .args(["--git-dir=.", "cat-file", "blob", &format!("{}:{path}", self.commit)])
            .output()
            .await
            .map_err(start_error)?;
        Ok(output.status.success().then_some(output.stdout))
    }
}

impl Repository {
    /// Checks a url and finds the folders of its repository below `folder`.
    fn new(folder: &Path, url: &str) -> anyhow::Result<Self> {
        let id = repository_id(url)?;

        // the name is only there to help people who look into the folder
        let name = id
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .replace(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_', "_");
        let name = format!("{name}-{}", &hash_bytes(id.as_bytes())[..16]);

        Ok(Repository {
            source_url: url.to_string(),
            url: hide_credentials(url),
            id,
            database: folder.join("db").join(&name),
            checkouts: folder.join("checkouts").join(&name),
            lock: folder.join("locks").join(&name)
        })
    }

    /// Gets the commit of an index that was fetched last.
    async fn index_commit(&self) -> Option<String> {
        let output = self
            .run(&self.database, &["--git-dir=.", "rev-parse", "--verify", "--quiet", INDEX_REF])
            .await
            .ok()?;
        Some(output.trim().to_string()).filter(|commit| is_full_hash(commit))
    }

    /// Fetches the latest commit of an index, which is the one the remote uses by default.
    async fn load_index(&self) -> anyhow::Result<String> {
        let args = ["--git-dir=.", "ls-remote", "--", &self.url, "HEAD"];
        let refs = RemoteRefs::parse(&self.query(&args, FIRST_QUERY_TIMEOUT).await?);
        let latest = refs.commits
            .get("HEAD")
            .with_context(|| format!("The index {} has no commits", self.id))?;

        // another build may have fetched it already
        let _lock = FileLock::exclusive(&self.lock, &self.id).await?;
        if self.index_commit().await.as_ref() == Some(latest) { return Ok(latest.clone()) }
        eprintln!("Fetching the index {}", self.id);
        self.fetch(&[&format!("+HEAD:{INDEX_REF}")]).await?;
        self.index_commit()
            .await
            .with_context(|| format!("The index {} was not fetched", self.id))
    }

    /// Finds the full hash of a commit from a full or short one, fetches it if necessary.
    async fn load_hash(&self, hash: &str) -> anyhow::Result<Option<String>> {
        // a finished checkout needs nothing else, not even git
        if is_full_hash(hash) && self.checkouts.join(hash).is_dir() { return Ok(Some(hash.to_string())) }
        self.create_database().await?;
        let _lock = FileLock::exclusive(&self.lock, &self.id).await?;
        if let Some(commit) = self.find_hash(hash).await? { return Ok(Some(commit)) }

        // most servers can send a single commit, even if it is not part of a branch
        eprintln!("Fetching commit {hash} of {}", self.id);
        if is_full_hash(hash) {
            match self.fetch(&[&format!("+{hash}:refs/ingot/commits/{hash}")]).await {
                Ok(()) => return self.find_hash(hash).await,
                Err(error) if is_unreachable(&error) => {},
                Err(error) => return Err(error)
            }
        }

        // otherwise it can be anywhere
        self.fetch(&[
            "--prune",
            "+refs/heads/*:refs/ingot/heads/*",
            "+refs/tags/*:refs/ingot/tags/*"
        ]).await?;
        self.find_hash(hash).await
    }

    /// Asks the remote which commit a branch or tag has now, and fetches it if it is new.
    async fn load_latest(&self, reference: &GitReference, timeout: Duration) -> anyhow::Result<String> {
        self.create_database().await?;
        let names = ref_names(reference)?;
        let mut args = vec!["--git-dir=.", "ls-remote", "--symref", "--", &self.url];
        args.extend(names.iter().map(String::as_str));
        let refs = self
            .query(&args, timeout)
            .await
            .map(|output| RemoteRefs::parse(&output))?;

        // choose what to use
        let name = match reference {
            GitReference::Default => refs.default_branch(&self.id)?,
            _ => names
                .iter()
                .find(|name| refs.commits.contains_key(*name))
                .cloned()
                .with_context(|| match reference {
                    GitReference::Commit(name) =>
                        format!("No commit, tag or branch {name:?} exists in {}", self.id),
                    _ => format!("The {reference} does not exist in {}", self.id)
                })?
        };
        let commit = refs.commits
            .get(&name)
            .with_context(|| format!("{name:?} has no commit in {}", self.id))?;
        if let Some(commit) = self.find_hash(commit).await? { return Ok(commit) }

        // another build may have fetched it while this one waited
        let _lock = FileLock::exclusive(&self.lock, &self.id).await?;
        if let Some(commit) = self.find_hash(commit).await? { return Ok(commit) }

        // every commit gets a ref of its own, so git never deletes one that is still needed
        eprintln!("Fetching commit {commit} of {}", self.id);
        let remote_name = name.trim_end_matches("^{}");
        self.fetch(&[&format!("+{remote_name}:refs/ingot/commits/{commit}")]).await?;
        self.find_hash(commit)
            .await?
            .with_context(|| format!("The {reference} of {} changed while it was fetched, try again", self.id))
    }

    /// Creates the database.  Repairs an unfinished one, and does nothing if it already exists.
    async fn create_database(&self) -> anyhow::Result<()> {
        let _lock = FileLock::exclusive(&self.lock, &self.id).await?;
        fs::create_dir_all(&self.database)
            .with_context(|| format!("Failed to create {:?}", self.database))?;
        self.run(&self.database, &["init", "--quiet", "--bare", "--template="]).await?;

        // the settings of the user can depend on the url of the remote
        self.run(&self.database, &["--git-dir=.", "config", "remote.origin.url", &self.url]).await?;
        Ok(())
    }

    /// Finds the full hash of a commit in the database, `None` if there is not exactly one.
    async fn find_hash(&self, hash: &str) -> anyhow::Result<Option<String>> {
        let result = self
            .command(&self.database)
            .args(["--git-dir=.", "rev-parse", "--verify", "--quiet", &format!("{hash}^{{commit}}")])
            .output()
            .await
            .map_err(start_error)?;

        // a tag also has a hash, which leads to the one of its commit
        let commit = String::from_utf8_lossy(&result.stdout).trim().to_string();
        let is_match = is_full_hash(&commit) && (is_full_hash(hash) || commit.starts_with(hash));
        Ok((result.status.success() && is_match).then_some(commit))
    }

    /// Fetches into the database.  `args` are refspecs, which may follow options.
    async fn fetch(&self, args: &[&str]) -> anyhow::Result<()> {
        let (options, refspecs) = args.split_at(args.iter().take_while(|arg| arg.starts_with('-')).count());
        let mut command = vec!["--git-dir=.", "fetch", "--quiet", "--no-tags", "--no-write-fetch-head"];
        command.extend(options);
        command.extend(["--", &self.url]);
        command.extend(refspecs);
        let mut fetch = self.command(&self.database);
        fetch.args(command);
        self.run_remote(fetch, None).await?;
        Ok(())
    }

    /// Writes the files of a commit to a folder, which only exists once everything is there.
    async fn check_out(&self, commit: &str, folder: &Path) -> anyhow::Result<()> {
        let temp = self.checkouts.join(format!("tmp-{commit}-{}", unique_name()));
        fs::create_dir_all(&temp).with_context(|| format!("Failed to create {temp:?}"))?;

        let result = self.write_files(commit, &temp).await;
        if result.is_err() { let _ = fs::remove_dir_all(&temp); }
        result?;

        // another build may have been faster, its files are the same
        move_folder(&temp, folder)?;
        Ok(())
    }

    /// Creates a repository with the files of a commit, including its submodules.
    async fn write_files(&self, commit: &str, folder: &Path) -> anyhow::Result<()> {
        // build scripts can run git, so this has to be a repository.  It borrows the commits of the
        // database, by a relative path so the store can be moved
        self.run(folder, &["init", "--quiet", "--template="]).await?;
        let database = self.database
            .file_name()
            .context("Database has no name")?
            .to_string_lossy();
        let alternates = folder.join(".git/objects/info/alternates");
        fs::create_dir_all(folder.join(".git/objects/info")).context("Failed to create git folder")?;
        fs::write(&alternates, format!("../../../../../db/{database}/objects\n"))
            .with_context(|| format!("Failed to write {alternates:?}"))?;

        // submodules can have a url that is relative to this one
        self.run(folder, &["config", "remote.origin.url", &self.url]).await?;
        self.run(folder, &["checkout", "--quiet", "--force", "--detach", commit, "--"]).await?;
        if folder.join(".gitmodules").is_file() {
            eprintln!("Fetching submodules of {}", self.id);
            let mut command = self.command(folder);

            // git only allows this if the user chose the url, which is only the case for local ones
            if self.url.starts_with("file:") { command.args(["-c", "protocol.file.allow=always"]); }
            command.args(["submodule", "--quiet", "update", "--init", "--recursive"]);
            self.run_remote(command, None).await?;
        }
        Ok(())
    }

    /// Creates a git command that ignores settings which change the files of a checkout.
    ///
    /// Everything else comes from the user, so git signs in like it does in a terminal.
    fn command(&self, folder: &Path) -> Command {
        let mut command = Command::new("git");
        command
            .current_dir(folder)
            .args(["-c", "core.autocrlf=false", "-c", "core.hooksPath=/dev/null"])
            .args(["-c", "submodule.recurse=false", "-c", "advice.detachedHead=false"])
            // errors can only be told apart in English, this keeps the locale of other programs
            .env("LANGUAGE", "en")
            .stdin(Stdio::null())
            .kill_on_drop(true);
        for variable in REPOSITORY_VARIABLES { command.env_remove(variable); }

        // git replaces the start of the url with the one that has a password.  Variables are not saved
        // and other users cannot see them.  The second rule is for relative submodules
        if self.url.starts_with("http") && self.source_url != self.url {
            let count = env::var("GIT_CONFIG_COUNT")
                .ok()
                .and_then(|count| count.parse::<usize>().ok())
                .unwrap_or_default();
            let rules = [(&self.source_url, &self.url), (&server_url(&self.source_url), &server_url(&self.url))];
            for (index, (secret, public)) in (count..).zip(rules) {
                command
                    .env(format!("GIT_CONFIG_KEY_{index}"), format!("url.{secret}.insteadOf"))
                    .env(format!("GIT_CONFIG_VALUE_{index}"), public);
            }
            command.env("GIT_CONFIG_COUNT", (count + rules.len()).to_string());
        }
        command
    }

    /// Runs git in a folder and returns what it prints.
    async fn run(&self, folder: &Path, args: &[&str]) -> anyhow::Result<String> {
        let result = self
            .command(folder)
            .args(args)
            .output()
            .await
            .map_err(start_error)?;
        anyhow::ensure!(
            result.status.success(),
            "git failed for {}: {}",
            self.id,
            hide_credentials(String::from_utf8_lossy(&result.stderr).trim())
        );
        String::from_utf8(result.stdout).context("git printed invalid UTF-8")
    }

    /// Asks the remote something, and gives up after `limit` if there is no answer.
    ///
    /// The limit must not stop git while the user signs in, so it depends on how git connects.
    async fn query(&self, args: &[&str], limit: Duration) -> anyhow::Result<String> {
        let mut command = self.command(&self.database);

        // the settings of the user can replace the url
        let url = self.run(&self.database, &["--git-dir=.", "ls-remote", "--get-url", "--", &self.url]).await?;
        let mut timeout_error: TimeoutError = RemoteError::Refused;
        if url.starts_with("http") {
            // ask without a way to sign in first, only a server that can be reached refuses that
            let mut test = self.command(&self.database);
            test.args(["-c", "credential.helper="])
                .args(args)
                .env("GIT_ASKPASS", "")
                .env("GIT_TERMINAL_PROMPT", "0");
            match self.run_remote(test, Some((limit, RemoteError::Unreachable))).await {
                Err(error) if matches!(error.downcast_ref(), Some(RemoteError::Refused(_))) => {},
                result => return result
            }
            command
                .args(["-c", "http.lowSpeedLimit=1"])
                .args(["-c", &format!("http.lowSpeedTime={}", limit.as_secs())]);
        } else if url.starts_with("git:") || url.starts_with("file:") {
            // these never ask the user
            command.args(args);
            return self.run_remote(command, Some((limit, RemoteError::Unreachable))).await
        } else {
            // ssh has a limit of its own, which does not include any questions
            match self.ssh_command(limit).await {
                Some(ssh) => { command.env("GIT_SSH_COMMAND", ssh); },
                None => timeout_error = RemoteError::Unreachable
            }
        }

        let limit = (!has_terminal()).then_some((UNATTENDED_TIMEOUT, timeout_error));
        command.args(args);
        self.run_remote(command, limit).await
    }

    /// Adds a time limit to the ssh command of the user, `None` if that is not OpenSSH.
    async fn ssh_command(&self, limit: Duration) -> Option<String> {
        // look at the same places as git, in the same order
        let configured = match env::var("GIT_SSH_COMMAND") {
            Ok(command) => Some(command),
            Err(_) => self
                .run(&self.database, &["--git-dir=.", "config", "core.sshCommand"])
                .await
                .ok()
        };
        if configured.is_none() && env::var_os("GIT_SSH").is_some() { return None }

        let command = configured.unwrap_or_else(|| "ssh".to_string());
        let program = Path::new(command.split_whitespace().next()?).file_stem()?;
        (program == "ssh").then(|| format!("{} -o ConnectTimeout={}", command.trim(), limit.as_secs()))
    }

    /// Runs a git command that needs the remote, fails with a `RemoteError` if git does.
    ///
    /// `limit` is how long it can take, and the error if it takes longer.
    async fn run_remote(
        &self,
        command: Command,
        limit: Option<(Duration, TimeoutError)>
    ) -> anyhow::Result<String> {
        let output = run_visible(command);
        let result = match limit {
            Some((limit, error)) => timeout(limit, output)
                .await
                .map_err(|_| error(format!("Failed to reach {}, it did not answer in {limit:?}", self.id)))?,
            None => output.await
        }.map_err(start_error)?;

        if !result.status.success() {
            let message = hide_credentials(String::from_utf8_lossy(&result.stderr).trim());
            let lowercase = message.to_lowercase();
            anyhow::bail!(if REFUSED_MESSAGES.iter().any(|refused| lowercase.contains(refused)) {
                RemoteError::Refused(format!(
                    "No access to {}, or it does not exist.  Check if this works: git ls-remote {}\n{message}",
                    self.id,
                    self.url
                ))
            } else {
                RemoteError::Unreachable(format!("Failed to fetch from {}: {message}", self.id))
            });
        }
        String::from_utf8(result.stdout).context("git printed invalid UTF-8")
    }
}

impl Checkout {
    /// Finds the folder of a package by its name.
    fn choose_package(&mut self, name: &str) -> anyhow::Result<PathBuf> {
        let Some(folders) = self.packages.get_mut(name) else {
            let names = self.packages
                .keys()
                .cloned()
                .collect::<Vec<_>>();
            anyhow::bail!("The repository only has the packages {names:?}")
        };

        // forget the others, so the warning is only shown once
        if folders.len() > 1 { eprintln!("warning: Package {name:?} exists in {folders:?}, using the first"); }
        folders.truncate(1);
        folders
            .first()
            .cloned()
            .context("Package has no folder")
    }
}

impl RemoteRefs {
    /// Parses the output of `git ls-remote --symref`.
    fn parse(output: &str) -> Self {
        let mut refs = Self::default();
        for (value, name) in output.lines().filter_map(|line| line.split_once('\t')) {
            match value.strip_prefix("ref: ") {
                Some(target) if name == "HEAD" => refs.head = Some(target.to_string()),
                Some(_) => {},
                None => { refs.commits.insert(name.to_string(), value.to_string()); }
            }
        }
        refs
    }

    /// Chooses between `master` and `main`, or uses the default of the remote if both do not exist.
    fn default_branch(&self, id: &str) -> anyhow::Result<String> {
        let names = ["refs/heads/main", "refs/heads/master"]
            .into_iter()
            .filter(|name| self.commits.contains_key(*name))
            .collect::<Vec<_>>();
        let head = self.head.as_deref().unwrap_or("HEAD");
        match names.as_slice() {
            [name] => Ok(name.to_string()),
            [first, ..] => {
                // old servers do not say what HEAD points to, but its commit can only match one
                let is_head = |name: &&&str| self.commits.get(**name) == self.commits.get("HEAD");
                let matching = names.iter().filter(is_head).collect::<Vec<_>>();
                let name = names.iter().find(|name| **name == head).or(match matching.as_slice() {
                    [name] if self.head.is_none() => Some(*name),
                    _ => None
                });
                Ok(name.unwrap_or(first).to_string())
            },
            [] => {
                anyhow::ensure!(
                    self.commits.contains_key("HEAD"),
                    "{id} has no branch \"master\" or \"main\" and no default branch, set \"branch\""
                );
                eprintln!("warning: {id} has no branch \"master\" or \"main\", using its default {head:?}");
                Ok("HEAD".to_string())
            }
        }
    }
}

/// Lists the full names a reference can have on the remote, starting with the preferred one.
fn ref_names(reference: &GitReference) -> anyhow::Result<Vec<String>> {
    // git does not allow these in names, and would use some of them as a pattern
    let name = match reference {
        GitReference::Default => "",
        GitReference::Branch(name) | GitReference::Tag(name) | GitReference::Commit(name) => name
    };
    let is_invalid = |c: char| c.is_whitespace() || c.is_control() || "*?[~^:\\".contains(c);
    anyhow::ensure!(
        !name.contains(is_invalid) && !name.contains("..") && !name.starts_with('-'),
        "{name:?} is not a valid name of a branch or tag"
    );
    anyhow::ensure!(
        *reference == GitReference::Default || !name.is_empty(),
        "The name of a commit, branch or tag cannot be empty"
    );

    // the name with ^{} has the commit of a tag, the other one can be the tag itself
    Ok(match reference {
        GitReference::Default => ["HEAD", "refs/heads/main", "refs/heads/master"]
            .map(str::to_string)
            .to_vec(),
        GitReference::Branch(_) => vec![format!("refs/heads/{name}")],
        GitReference::Tag(_) => vec![format!("refs/tags/{name}^{{}}"), format!("refs/tags/{name}")],
        GitReference::Commit(_) if name.starts_with("refs/") => vec![format!("{name}^{{}}"), name.to_string()],
        GitReference::Commit(_) => vec![
            format!("refs/tags/{name}^{{}}"),
            format!("refs/tags/{name}"),
            format!("refs/heads/{name}")
        ]
    })
}

/// Checks a url and removes differences that do not matter, with the same rules as cargo.
///
/// Also accepts `user@host:path`, which git uses for ssh.  The result never has a password.
///
/// # Parameters
/// * url: Url from a manifest or a config file.
///
/// # Errors
/// * The url is not valid, or its protocol is not supported.
pub(crate) fn repository_id(url: &str) -> anyhow::Result<String> {
    let url = hide_credentials(url);
    // split it into everything before the host, the host and the path
    let (protocol, separator, rest) = match url.split_once("://") {
        Some((protocol, rest)) => (protocol.to_ascii_lowercase(), "/", rest),
        None => (String::new(), ":", url.as_str())
    };
    let host_end = if separator == ":" { rest.find("]:").map_or(0, |index| index + 1) } else { 0 };
    let (host, path) = match rest[host_end..].split_once(separator) {
        Some((host, path)) => (&rest[..host_end + host.len()], path),
        None => (rest, "")
    };
    let is_supported = if separator == ":" {
        // two colons choose a program to run, and one letter is a drive on Windows
        host.len() > 1 && !host.contains('/') && !path.is_empty() && !path.starts_with(':')
    } else { PROTOCOLS.contains(&protocol.as_str()) };
    anyhow::ensure!(
        is_supported,
        "Git url {url:?} is not supported, it has to be like git@host:path or start with one of \
        {PROTOCOLS:?} and \"://\""
    );

    anyhow::ensure!(
        !url.contains(|c: char| c.is_whitespace() || c.is_control()),
        "Git url {url:?} contains spaces, write them as %20"
    );

    // a local folder can exist with and without .git
    if protocol == "file" { return Ok(format!("file://{}", rest.trim_end_matches('/'))) }

    // the url is not shown here, these mistakes can make a password look like something else
    let (user, host) = host.rsplit_once('@').map_or(("", host), |(user, host)| (user, host));
    let port = host.rsplit_once(':').map_or("", |(_, port)| port);
    let has_password = separator == ":" && path.split('/').next().is_some_and(|start| start.contains('@'));
    anyhow::ensure!(
        !has_password && (port.ends_with(']') || port.chars().all(|c| c.is_ascii_digit())),
        "A git url has no valid host or port.  Special characters in a password have to be written like %2F"
    );
    anyhow::ensure!(
        !host.is_empty() && !host.starts_with('-') && !user.starts_with('-'),
        "Git url {url:?} has no valid host"
    );

    // only the host ignores case, except on GitHub
    let host = host.to_ascii_lowercase();
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let path = if host == "github.com" { path.to_ascii_lowercase() } else { path.to_string() };
    let user = if user.is_empty() { String::new() } else { format!("{user}@") };
    let protocol = if protocol.is_empty() { protocol } else { format!("{protocol}://") };
    Ok(format!("{protocol}{user}{host}{separator}{path}"))
}

/// Removes the user names and passwords from every url in a text.
///
/// Keeps the user name of ssh, where it is part of the address.  For others it can be a token.
///
/// # Parameters
/// * text: Text that can contain urls.
pub(crate) fn hide_credentials(text: &str) -> String {
    let mut parts = text.split("://");
    let mut result = parts.next().unwrap_or_default().to_string();
    for part in parts {
        let is_http = ["http", "https"]
            .iter()
            .any(|protocol| result.to_ascii_lowercase().ends_with(protocol));
        let end = part
            .find(|c: char| c == '/' || c.is_whitespace() || "'\"".contains(c))
            .unwrap_or(part.len());
        let (server, rest) = part.split_at(end);
        let (user, host) = server.rsplit_once('@').unwrap_or(("", server));
        let user = user.split(':').next().filter(|user| !is_http && !user.is_empty());

        result.push_str("://");
        if let Some(user) = user { result.extend([user, "@"]); }
        result.extend([host, rest]);
    }
    result
}

/// Gets the part of a url before the path.
fn server_url(url: &str) -> String {
    let start = url.find("://").map_or(0, |index| index + 3);
    let end = url[start..].find('/').map_or(url.len(), |index| start + index);
    format!("{}/", &url[..end])
}

/// Checks if an error only means that a remote did not answer.
fn is_unreachable(error: &anyhow::Error) -> bool {
    matches!(error.downcast_ref(), Some(RemoteError::Unreachable(_)))
}

/// Checks if git and ssh can ask the user something.  They do not use the standard input for that.
fn has_terminal() -> bool {
    let path = if cfg!(windows) { "CONIN$" } else { "/dev/tty" };
    fs::File::open(path).is_ok()
}

/// Runs a command and returns what it prints, also shows its messages if it waits for something.
///
/// Passwords are asked for on the terminal directly, but some programs only print what to do.
async fn run_visible(mut command: Command) -> io::Result<Output> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let missing = || io::Error::other("git has no output");
    let mut stdout = child.stdout.take().ok_or_else(missing)?;
    let mut messages = child.stderr.take().ok_or_else(missing)?;

    let done = async {
        let mut output = Vec::new();
        stdout.read_to_end(&mut output).await?;
        child.wait().await.map(|status| (status, output))
    };
    tokio::pin!(done);

    // collect the messages until git is done
    let (mut stderr, mut shown, mut is_open) = (Vec::new(), 0, true);
    let mut buffer = [0; 4096];
    let (status, stdout) = loop {
        tokio::select! {
            result = &mut done => break result?,
            count = messages.read(&mut buffer), if is_open => {
                let count = count?;
                stderr.extend_from_slice(&buffer[..count]);
                is_open = count > 0;
            },
            _ = sleep(MESSAGE_DELAY), if shown < stderr.len() => {
                eprint!("{}", hide_credentials(&String::from_utf8_lossy(&stderr[shown..])));
                shown = stderr.len();
            }
        }
    };

    // ssh can keep a connection open for later, so this may never end on its own
    while is_open && let Ok(count) = timeout(Duration::from_millis(50), messages.read(&mut buffer)).await {
        let count = count?;
        stderr.extend_from_slice(&buffer[..count]);
        is_open = count > 0;
    }
    Ok(Output { status, stdout, stderr })
}

/// Finds every package below a folder, with the same rules as cargo.
///
/// Skips manifests that cannot be read, repositories contain broken ones to test with.
fn find_packages(
    root: &Path,
    folder: &Path,
    packages: &mut BTreeMap<String, Vec<PathBuf>>
) -> anyhow::Result<()> {
    let path = root.join(folder);
    let manifest = fs::read_to_string(path.join("Cargo.toml"));
    let name = manifest
        .as_ref()
        .ok()
        .and_then(|content| toml::from_str::<toml::Table>(content).ok())
        .and_then(|manifest| Some(manifest.get("package")?.get("name")?.as_str()?.to_string()));
    if let Some(name) = name {
        packages
            .entry(name)
            .or_default()
            .push(folder.to_path_buf());
    }

    for entry in fs::read_dir(&path).with_context(|| format!("Failed to list {path:?}"))? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() { continue }

        // skip hidden folders, build outputs and submodules
        let name = entry.file_name();
        let is_output = manifest.is_ok() && name == "target";
        let is_hidden = name.to_string_lossy().starts_with('.');
        if is_output || is_hidden || entry.path().join(".git").exists() { continue }
        find_packages(root, &folder.join(name), packages)?;
    }
    Ok(())
}

/// Gets the folder of a package, without a slash at the end if it is the whole repository.
fn package_root(checkout: &Path, folder: &Path) -> PathBuf {
    if folder.as_os_str().is_empty() { checkout.to_path_buf() } else { checkout.join(folder) }
}

/// Checks if a name can be a short or full hash of a commit.
fn is_hash(name: &str) -> bool {
    (4..=64).contains(&name.len()) && name.chars().all(|c| c.is_ascii_hexdigit())
}

/// Checks if a name is a full SHA-1 or SHA-256 hash.
fn is_full_hash(name: &str) -> bool { is_hash(name) && [40, 64].contains(&name.len()) }

/// Explains why git could not be started.
fn start_error(error: io::Error) -> anyhow::Error {
    let message = if error.kind() == io::ErrorKind::NotFound {
        "Git dependencies need git, install it and make sure it is on your PATH"
    } else { "Failed to start git" };
    anyhow::Error::new(error).context(message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        BuildTarget, Builder, CompilerSettings, FeatureArgs, LockFile, PackageArgs,
        PackageResolver, Project, TargetRequest, Workspace, resolver::test_packages::{message, test_folder, test_layout, write_package}
    };

    /// Runs git in a folder without the settings of the user, and returns what it prints.
    fn git(folder: &Path, args: &[&str]) -> anyhow::Result<String> {
        let output = std::process::Command::new("git")
            .current_dir(folder)
            .args(["-c", "user.name=test", "-c", "user.email=test@localhost", "-c", "protocol.file.allow=always"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()?;
        anyhow::ensure!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        Ok(String::from_utf8(output.stdout)?.trim().to_string())
    }

    /// Commits everything in a folder and returns the hash.
    fn commit(folder: &Path) -> anyhow::Result<String> {
        git(folder, &["add", "--all"])?;
        git(folder, &["commit", "--quiet", "--allow-empty", "--message", "test"])?;
        git(folder, &["rev-parse", "HEAD"])
    }

    /// Creates the repository `remote`, which has the package `lib` with a value.
    fn create_remote(root: &Path, branch: &str, value: &str) -> anyhow::Result<PathBuf> {
        let remote = root.join("remote");
        fs::create_dir_all(&remote)?;
        git(&remote, &["init", "--quiet", "--initial-branch", branch])?;
        write_value(&remote, value)?;
        commit(&remote)?;
        Ok(remote)
    }

    /// Changes the value of the package `lib`.
    fn write_value(remote: &Path, value: &str) -> anyhow::Result<()> {
        write_package(remote, "lib", "", "lib.rs", &format!("pub const VALUE: &str = {value:?};"))
    }

    /// Creates the package `app`, which prints the value of `lib`.  `keys` has the keys after the url.
    fn write_app(root: &Path, keys: &str) -> anyhow::Result<()> {
        let url = root.join("remote").display().to_string();
        write_package(
            root,
            "app",
            &format!("[dependencies]\nlib = {{ git = \"file://{url}\"{keys} }}"),
            "main.rs",
            "fn main() { println!(\"{}\", lib::VALUE); }"
        )
    }

    /// Resolves the package `app` in a folder with the lock file of the last time.
    async fn resolve(root: &Path) -> anyhow::Result<Project> {
        resolve_chosen(root, "app", &PackageArgs::default()).await
    }

    /// Resolves packages of the workspace in a folder with the lock file of the last time.
    async fn resolve_members(root: &Path, names: &[&str]) -> anyhow::Result<Project> {
        let package = names
            .iter()
            .map(|name| name.to_string())
            .collect();
        resolve_chosen(root, "", &PackageArgs { package, workspace: false }).await
    }

    /// Resolves the chosen packages of the manifest in `folder`.
    async fn resolve_chosen(root: &Path, folder: &str, packages: &PackageArgs) -> anyhow::Result<Project> {
        let app = root.join(folder);
        let workspace = Workspace::load(&app.join("Cargo.toml"))?;
        let lock_file = root.join("target/ingot.lock");
        let lock = LockFile::load(&lock_file, &app.join("Cargo.lock"))?;
        let mut resolver = PackageResolver::new(&test_layout(root), lock);
        let mut project = Project::from_workspace(
            &workspace,
            packages,
            &FeatureArgs::default(),
            &TargetRequest::default(),
            &mut resolver
        ).await?;
        resolver.save_lock(&lock_file)?;
        project.resolve_project(&mut resolver).await?;
        Ok(project)
    }

    /// Resolves and builds the package `app` in a folder, and returns what it prints.
    async fn build(root: &Path) -> anyhow::Result<String> {
        let project = resolve(root).await?;
        let layout = test_layout(root);
        let built = Builder::new(CompilerSettings::dev(), BuildTarget::host().await?, layout)
            .build(&project)
            .await?
            .remove(0);
        let output = std::process::Command::new(&built.file).output()?;
        Ok(String::from_utf8(output.stdout)?.trim().to_string())
    }

    /// Gets the commit of every git package in a project by name.
    fn used_commits(project: &Project) -> BTreeMap<&str, &str> {
        project.packages()
            .keys()
            .filter_map(|id| match id.source() {
                PackageSource::Git { reference: GitReference::Commit(commit), .. } =>
                    Some((id.name().as_str(), commit.as_str())),
                _ => None
            })
            .collect()
    }

    #[tokio::test]
    async fn a_fixed_commit_needs_the_remote_once() -> anyhow::Result<()> {
        let root = test_folder("git-fixed")?;
        let remote = create_remote(&root, "main", "old")?;
        let old = git(&remote, &["rev-parse", "HEAD"])?;
        write_value(&remote, "new")?;
        commit(&remote)?;

        // `url` and `commit` are the same as `git` and `rev`
        write_app(&root, &format!(", rev = {old:?}, version = \"0.1\""))?;
        assert_eq!(build(&root).await?, "old");
        let manifest = fs::read_to_string(root.join("app/Cargo.toml"))?;
        let manifest = manifest.replace("git =", "url =").replace("rev =", "commit =");
        fs::write(root.join("app/Cargo.toml"), manifest)?;
        fs::rename(&remote, root.join("moved"))?;
        assert_eq!(build(&root).await?, "old");

        // a short hash is the same package
        let project = resolve(&root).await?;
        write_app(&root, &format!(", rev = {:?}", &old[..8]))?;
        let short = resolve(&root).await?;
        assert_eq!(short.packages(), project.packages());
        assert_eq!(used_commits(&short), BTreeMap::from([("lib", old.as_str())]));

        // the version stays the one of the manifest
        assert!(project.packages().keys().all(|id| id.version().to_string() == "0.1.0"));

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[tokio::test]
    async fn short_hashes_and_hidden_commits_are_fetched() -> anyhow::Result<()> {
        let root = test_folder("git-short")?;
        let remote = create_remote(&root, "main", "old")?;
        let old = git(&remote, &["rev-parse", "HEAD"])?;

        // the second commit is only part of a ref that is not a branch
        write_value(&remote, "hidden")?;
        let hidden = commit(&remote)?;
        git(&remote, &["update-ref", "refs/pull/1/head", &hidden])?;
        git(&remote, &["reset", "--quiet", "--hard", &old])?;

        write_app(&root, &format!(", rev = {:?}", &old[..7]))?;
        assert_eq!(used_commits(&resolve(&root).await?)["lib"], old);
        for rev in [hidden.as_str(), "refs/pull/1/head"] {
            write_app(&root, &format!(", rev = {rev:?}"))?;
            assert_eq!(used_commits(&resolve(&root).await?)["lib"], hidden);
        }

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[tokio::test]
    async fn a_new_commit_on_the_branch_is_used() -> anyhow::Result<()> {
        let root = test_folder("git-latest")?;
        let remote = create_remote(&root, "main", "main")?;
        git(&remote, &["switch", "--quiet", "--create", "side/a"])?;
        write_value(&remote, "first")?;
        let first = commit(&remote)?;
        write_app(&root, ", branch = \"side/a\"")?;
        assert_eq!(build(&root).await?, "first");
        assert!(fs::read_to_string(root.join("target/ingot.lock"))?.contains(&first));

        write_value(&remote, "second")?;
        let second = commit(&remote)?;
        assert_eq!(build(&root).await?, "second");
        let lock = fs::read_to_string(root.join("target/ingot.lock"))?;
        assert!(lock.contains(&second) && !lock.contains(&first), "{lock}");

        // the branch can also lose commits, or be replaced by one that needs its name as a folder
        git(&remote, &["reset", "--quiet", "--hard", &first])?;
        assert_eq!(build(&root).await?, "first");
        git(&remote, &["branch", "--quiet", "--move", "other"])?;
        git(&remote, &["branch", "side/a/b"])?;
        write_app(&root, ", branch = \"side/a/b\"")?;
        assert_eq!(build(&root).await?, "first");

        // tags work with and without a message
        git(&remote, &["tag", "light", &second])?;
        git(&remote, &["tag", "--annotate", "--message", "x", "heavy", &second])?;
        for keys in [", tag = \"light\"", ", tag = \"heavy\"", ", rev = \"heavy\""] {
            write_app(&root, keys)?;
            assert_eq!(used_commits(&resolve(&root).await?)["lib"], second);
        }

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[tokio::test]
    async fn the_default_branch_is_master_or_main() -> anyhow::Result<()> {
        let root = test_folder("git-default")?;
        let remote = create_remote(&root, "master", "master")?;
        write_app(&root, "")?;
        assert_eq!(build(&root).await?, "master");

        // the default of the remote decides between them
        git(&remote, &["switch", "--quiet", "--create", "main"])?;
        write_value(&remote, "main")?;
        commit(&remote)?;
        assert_eq!(build(&root).await?, "main");
        git(&remote, &["switch", "--quiet", "master"])?;
        assert_eq!(build(&root).await?, "master");

        // another default does not matter, unless there is nothing else
        git(&remote, &["switch", "--quiet", "--create", "develop"])?;
        write_value(&remote, "develop")?;
        commit(&remote)?;
        git(&remote, &["branch", "--quiet", "--delete", "--force", "main"])?;
        assert_eq!(build(&root).await?, "master");
        git(&remote, &["branch", "--quiet", "--delete", "--force", "master"])?;
        assert_eq!(build(&root).await?, "develop");

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn chooses_a_branch_without_help_from_the_server() -> anyhow::Result<()> {
        // old servers only send commits
        let refs = RemoteRefs::parse("b\tHEAD\na\trefs/heads/main\nb\trefs/heads/master\n");
        assert_eq!(refs.default_branch("x")?, "refs/heads/master");
        let refs = RemoteRefs::parse("c\tHEAD\na\trefs/heads/main\nb\trefs/heads/master\n");
        assert_eq!(refs.default_branch("x")?, "refs/heads/main");
        assert!(message(RemoteRefs::parse("").default_branch("x")).contains("no default branch"));
        Ok(())
    }

    #[tokio::test]
    async fn packages_in_folders_share_the_commit() -> anyhow::Result<()> {
        let root = test_folder("git-folders")?;
        let remote = create_remote(&root, "main", "unused")?;

        // `lib` is found by name, `leaf` by its path and `moved` by name since its path is wrong
        fs::remove_dir_all(remote.join("lib"))?;
        write_package(
            &remote.join("crates"),
            "lib",
            "[features]\ndefault = [\"off\"]\noff = []\n\
            [dependencies]\nleaf = { path = \"../../shared/leaf\", version = \"0.1\" }\n\
            moved = { path = \"../nowhere\" }\n\
            [dev-dependencies]\nmissing = { path = \"../missing\" }",
            "lib.rs",
            "pub const VALUE: &str = if cfg!(feature = \"off\") { \"off\" } else { leaf::VALUE };
            pub use moved::file;"
        )?;
        write_package(&remote.join("shared"), "leaf", "", "lib.rs", "pub const VALUE: &str = \"leaf\";")?;
        write_package(&remote.join("shared"), "moved", "", "lib.rs", "pub fn file() -> &'static str { file!() }")?;
        fs::create_dir_all(remote.join("broken"))?;
        fs::write(remote.join("broken/Cargo.toml"), "[package")?;
        let hash = commit(&remote)?;

        write_app(&root, ", default-features = false")?;
        fs::write(root.join("app/src/main.rs"), "fn main() { println!(\"{} {}\", lib::VALUE, lib::file()); }")?;
        assert_eq!(build(&root).await?, "leaf /ingot/moved-0.1.0/src/lib.rs");
        let project = resolve(&root).await?;
        let expected = ["leaf", "lib", "moved"].map(|name| (name, hash.as_str()));
        assert_eq!(used_commits(&project), BTreeMap::from(expected));
        assert!(project.packages().values().all(|package| !package.is_local()));

        // nothing that dependents use has a path of this machine
        let private = root.display().to_string();
        for package in expected.map(|(name, _)| root.join("shared/builds/v1/units").join(name)) {
            for unit in fs::read_dir(package)? {
                for variant in fs::read_dir(unit?.path())? {
                    for file in fs::read_dir(variant?.path())? {
                        let file = file?.path();
                        let content = String::from_utf8_lossy(&fs::read(&file)?).into_owned();
                        assert!(!content.contains(&private), "{file:?}");
                    }
                }
            }
        }

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[tokio::test]
    async fn packages_inherit_from_the_workspace_of_the_repository() -> anyhow::Result<()> {
        let root = test_folder("git-workspace")?;
        let remote = create_remote(&root, "main", "unused")?;
        write_package(
            &remote,
            "lib",
            "description.workspace = true\n[dependencies]\nleaf = { workspace = true, features = [\"b\"] }",
            "lib.rs",
            "pub const VALUE: &str = if leaf::BOTH { env!(\"CARGO_PKG_DESCRIPTION\") } else { \"\" };"
        )?;
        write_package(
            &remote.join("shared"),
            "leaf",
            "[features]\na = []\nb = []",
            "lib.rs",
            "pub const BOTH: bool = cfg!(all(feature = \"a\", feature = \"b\"));"
        )?;
        fs::write(
            remote.join("Cargo.toml"),
            "[workspace]\nmembers = [\"lib\"]\npackage.description = \"from-root\"\n\
            dependencies.leaf = { path = \"shared/leaf\", features = [\"a\"] }"
        )?;
        let hash = commit(&remote)?;
        write_app(&root, "")?;
        assert_eq!(build(&root).await?, "from-root");
        let expected = ["leaf", "lib"].map(|name| (name, hash.as_str()));
        assert_eq!(used_commits(&resolve(&root).await?), BTreeMap::from(expected));

        // a workspace around the checkout is never used, not even if the package names it
        fs::remove_file(remote.join("Cargo.toml"))?;
        commit(&remote)?;
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"app\"]\nexclude = [\"target\", \"remote\"]\npackage.description = \"outside\"\n\
            dependencies.leaf = \"1\""
        )?;
        let error = message(resolve(&root).await);
        assert!(error.contains("but the package is not in one"), "{error}");
        let manifest = fs::read_to_string(remote.join("lib/Cargo.toml"))?;
        let up = "../".repeat(6);
        fs::write(
            remote.join("lib/Cargo.toml"),
            manifest.replace("[package]", &format!("[package]\nworkspace = {up:?}"))
        )?;
        commit(&remote)?;
        let error = message(resolve(&root).await);
        assert!(error.contains("is outside of its repository"), "{error}");

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[tokio::test]
    async fn the_content_hash_depends_on_url_and_commit_only() -> anyhow::Result<()> {
        let root = test_folder("git-hash")?;
        let remote = create_remote(&root, "main", "a")?;
        let hash = |project: &Project| {
            project.packages()
                .values()
                .map(|package| package.content_hash().clone())
                .collect::<Vec<_>>()
        };
        write_app(&root, "")?;
        let first = hash(&resolve(&root).await?);
        for folder in ["target", "shared"] { fs::remove_dir_all(root.join(folder))?; }
        assert_eq!(hash(&resolve(&root).await?), first);

        // the same files at another commit or url are another package
        commit(&remote)?;
        let second = hash(&resolve(&root).await?);
        assert_ne!(second, first);
        fs::rename(&remote, root.join("other"))?;
        let manifest = fs::read_to_string(root.join("app/Cargo.toml"))?;
        fs::write(root.join("app/Cargo.toml"), manifest.replace("/remote\"", "/other\""))?;
        assert_ne!(hash(&resolve(&root).await?), second);

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[tokio::test]
    async fn submodules_are_checked_out() -> anyhow::Result<()> {
        let root = test_folder("git-submodule")?;
        let remote = create_remote(&root, "main", "unused")?;
        let sub = root.join("sub");
        fs::create_dir_all(&sub)?;
        git(&sub, &["init", "--quiet"])?;
        fs::write(sub.join("value.txt"), "sub")?;
        commit(&sub)?;

        // the url is relative to the one of the repository
        git(&remote, &["submodule", "--quiet", "add", "../sub", "lib/data"])?;
        fs::write(
            remote.join("lib/src/lib.rs"),
            "pub const VALUE: &str = include_str!(\"../data/value.txt\");"
        )?;
        commit(&remote)?;
        write_app(&root, "")?;
        assert_eq!(build(&root).await?, "sub");

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[tokio::test]
    async fn an_unreachable_remote_uses_the_last_commit() -> anyhow::Result<()> {
        let root = test_folder("git-offline")?;
        let remote = create_remote(&root, "main", "a")?;
        write_app(&root, "")?;
        assert_eq!(build(&root).await?, "a");
        fs::rename(&remote, root.join("moved"))?;
        assert_eq!(build(&root).await?, "a");

        // a new Cargo.lock replaces the versions of crates.io, but not the commit
        fs::write(root.join("app/Cargo.lock"), "version = 4\n")?;
        assert_eq!(build(&root).await?, "a");

        // the commit is only used for the same branch, and only if it was fetched
        write_app(&root, ", branch = \"other\"")?;
        assert!(message(resolve(&root).await).contains("Failed to fetch from file://"));
        write_app(&root, "")?;
        fs::remove_dir_all(root.join("shared/sources/v1/git"))?;
        assert!(message(resolve(&root).await).contains("Failed to fetch from file://"));

        // a branch that was deleted is not the same as an unreachable remote
        fs::rename(root.join("moved"), &remote)?;
        write_app(&root, ", branch = \"main\"")?;
        assert_eq!(build(&root).await?, "a");
        git(&remote, &["branch", "--quiet", "--move", "renamed"])?;
        assert!(message(resolve(&root).await).contains("The branch main does not exist"));

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    /// Creates a workspace where `app` uses `lib` from git, `user` needs `app` through the library
    /// `middle`, and `other` uses nothing.
    fn write_workspace(root: &Path, keys: &str) -> anyhow::Result<()> {
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"app\", \"middle\", \"user\", \"other\"]\nresolver = \"2\"\n"
        )?;
        write_app(root, keys)?;
        fs::rename(root.join("app/src/main.rs"), root.join("app/src/lib.rs"))?;
        write_package(
            root,
            "middle",
            "[features]\ngit = [\"dep:app\"]\n\
            [dependencies]\napp = { path = \"../app\", optional = true }",
            "lib.rs",
            ""
        )?;
        write_package(
            root,
            "user",
            "[dependencies]\nmiddle = { path = \"../middle\", features = [\"git\"] }",
            "main.rs",
            "fn main() {}"
        )?;
        write_package(root, "other", "", "main.rs", "fn main() {}")
    }

    /// Reads the commits in the lock file.
    fn locked_commits(root: &Path) -> anyhow::Result<Vec<String>> {
        let lock = LockFile::load(&root.join("target/ingot.lock"), &root.join("Cargo.lock"))?;
        Ok(lock.commits().iter().map(|locked| locked.commit.clone()).collect())
    }

    #[tokio::test]
    async fn only_used_dependencies_are_updated() -> anyhow::Result<()> {
        let root = test_folder("git-unused")?;
        let remote = create_remote(&root, "main", "a")?;
        write_workspace(&root, "")?;

        // the first build needs a commit to select the versions of the workspace
        let first = git(&remote, &["rev-parse", "HEAD"])?;
        assert!(resolve_members(&root, &["other"]).await?.packages().is_empty());
        assert_eq!(locked_commits(&root)?, std::slice::from_ref(&first));

        // later ones keep it, `middle` does not need `app` without its feature
        let second = commit(&remote)?;
        for name in ["other", "middle"] {
            resolve_members(&root, &[name]).await?;
            assert_eq!(locked_commits(&root)?, std::slice::from_ref(&first));
        }

        // everything that uses the dependency gets the new commit, also through others
        assert_eq!(used_commits(&resolve_members(&root, &["user"]).await?)["lib"], second);
        assert_eq!(locked_commits(&root)?, [second]);
        let third = commit(&remote)?;
        assert_eq!(used_commits(&resolve_members(&root, &["other", "app"]).await?)["lib"], third);
        let fourth = commit(&remote)?;
        let all = PackageArgs { workspace: true, ..Default::default() };
        assert_eq!(used_commits(&resolve_chosen(&root, "", &all).await?)["lib"], fourth);

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[tokio::test]
    async fn a_saved_commit_is_only_used_if_it_fits() -> anyhow::Result<()> {
        let root = test_folder("git-saved")?;
        let remote = create_remote(&root, "main", "a")?;
        let main = git(&remote, &["rev-parse", "HEAD"])?;
        write_workspace(&root, "")?;
        resolve_members(&root, &["other"]).await?;

        // another branch has another commit, even if nothing uses it
        git(&remote, &["switch", "--quiet", "--create", "side"])?;
        let side = commit(&remote)?;
        write_workspace(&root, ", branch = \"side\"")?;
        resolve_members(&root, &["other"]).await?;
        assert_eq!(locked_commits(&root)?, std::slice::from_ref(&side));

        // a commit that is not fetched anymore has to come from the remote
        fs::remove_dir_all(root.join("shared/sources/v1/git"))?;
        let new = commit(&remote)?;
        resolve_members(&root, &["other"]).await?;
        assert_eq!(locked_commits(&root)?, [new]);

        // so does one that is not saved, which fails without the remote
        fs::remove_file(root.join("target/ingot.lock"))?;
        fs::rename(&remote, root.join("moved"))?;
        assert!(message(resolve_members(&root, &["other"]).await).contains("Failed to fetch"));

        // a fixed commit does not, this one was fetched as a part of the branch
        write_workspace(&root, &format!(", rev = {main:?}"))?;
        assert_eq!(used_commits(&resolve_members(&root, &["app"]).await?)["lib"], main);

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[tokio::test]
    async fn a_new_commit_can_have_other_dependencies() -> anyhow::Result<()> {
        let root = test_folder("git-changed")?;
        let remote = create_remote(&root, "main", "a")?;
        write_workspace(&root, "")?;
        assert_eq!(resolve_members(&root, &["app"]).await?.packages().len(), 1);

        // the new commit needs another branch, which was never used before
        let old = git(&remote, &["rev-parse", "HEAD"])?;
        write_package(&remote, "extra", "", "lib.rs", "")?;
        let extra = commit(&remote)?;
        git(&remote, &["branch", "extra"])?;
        let url = format!("file://{}", remote.display());
        let manifest = format!("[dependencies]\nextra = {{ git = {url:?}, branch = \"extra\" }}");
        write_package(&remote, "lib", &manifest, "lib.rs", "pub const VALUE: u8 = 1;")?;
        let new = commit(&remote)?;
        let project = resolve_members(&root, &["app"]).await?;
        let expected = BTreeMap::from([("lib", new.as_str()), ("extra", extra.as_str())]);
        assert_eq!(used_commits(&project), expected);
        assert_eq!(locked_commits(&root)?.len(), 2);

        // going back removes it again
        git(&remote, &["reset", "--quiet", "--hard", &old])?;
        resolve_members(&root, &["app"]).await?;
        assert_eq!(locked_commits(&root)?, [old]);

        // a member can need a version that only the latest commit has, even if it is not chosen
        let manifest = fs::read_to_string(remote.join("lib/Cargo.toml"))?;
        fs::write(remote.join("lib/Cargo.toml"), manifest.replace("0.1.0", "0.2.0"))?;
        let newer = commit(&remote)?;
        write_workspace(&root, ", version = \"0.2\"")?;
        resolve_members(&root, &["other"]).await?;
        assert_eq!(locked_commits(&root)?, [newer]);
        write_workspace(&root, ", version = \"0.3\"")?;
        assert!(message(resolve_members(&root, &["other"]).await).contains("needs version ^0.3"));

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[tokio::test]
    async fn a_hanging_remote_is_only_asked_if_it_is_used() -> anyhow::Result<()> {
        let root = test_folder("git-hanging")?;
        let remote = create_remote(&root, "main", "a")?;
        let commit = git(&remote, &["rev-parse", "HEAD"])?;
        write_workspace(&root, "")?;
        resolve_members(&root, &["app"]).await?;

        // connections are accepted by the system, but nothing ever answers
        let server = std::net::TcpListener::bind("127.0.0.1:0")?;
        server.set_nonblocking(true)?;
        let old_url = format!("file://{}", remote.display());
        let new_url = format!("git://{}/remote", server.local_addr()?);

        // pretend that the last build used this server
        let resolver = GitResolver::new(test_layout(&root).git(), BTreeSet::new());
        let (old, new) = (resolver.repository(&old_url)?, resolver.repository(&new_url)?);
        fs::rename(&old.checkouts, &new.checkouts)?;
        for file in ["app/Cargo.toml", "target/ingot.lock"] {
            let content = fs::read_to_string(root.join(file))?;
            fs::write(root.join(file), content.replace(&old_url, &new_url))?;
        }

        // a member without the dependency does not even connect
        resolve_members(&root, &["other"]).await?;
        assert!(server.accept().is_err());
        assert_eq!(locked_commits(&root)?, std::slice::from_ref(&commit));

        // the others wait for a limited time
        let start = std::time::Instant::now();
        assert_eq!(used_commits(&resolve_members(&root, &["app"]).await?)["lib"], commit);
        assert!(server.accept().is_ok());
        assert!((QUERY_TIMEOUT..QUERY_TIMEOUT * 3).contains(&start.elapsed()));
        assert_eq!(locked_commits(&root)?, [commit]);

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    /// Runs this file again as another program, so it can have other variables.  Returns whether the
    /// package `app` in `root` could be resolved, and everything that was printed.
    fn resolve_with(root: &Path, variables: &[(&str, &str)]) -> anyhow::Result<(bool, String)> {
        let home = env::var("HOME")?;
        let rustup = env::var("RUSTUP_HOME").unwrap_or_else(|_| format!("{home}/.rustup"));
        let mut command = std::process::Command::new(env::current_exe()?);

        // never use the accounts of whoever runs the tests
        for (name, _) in env::vars_os() {
            let name = name.to_string_lossy();
            if name.starts_with("GIT_") || name.starts_with("SSH_") { command.env_remove(&*name); }
        }
        let output = command
            .args(["--exact", "resolver::git::tests::resolves_for_another_test", "--nocapture"])
            .env("INGOT_TEST_ROOT", root)
            .env("HOME", root.join("home"))
            .env("XDG_CONFIG_HOME", root.join("home"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("RUSTUP_HOME", rustup)
            .envs([("no_proxy", "127.0.0.1"), ("NO_PROXY", "127.0.0.1")])
            .envs(variables.iter().copied())
            .output()?;
        let text = [output.stdout, output.stderr].concat();
        Ok((output.status.success(), String::from_utf8_lossy(&text).into_owned()))
    }

    /// Only does something if `resolve_with` started it.
    #[tokio::test]
    async fn resolves_for_another_test() -> anyhow::Result<()> {
        let Some(root) = env::var_os("INGOT_TEST_ROOT") else { return Ok(()) };
        println!("{:?}", used_commits(&resolve(Path::new(&root)).await?));
        Ok(())
    }

    /// Writes the git settings of a user without any other way to sign in.
    fn write_settings(root: &Path, settings: &str) -> anyhow::Result<()> {
        fs::create_dir_all(root.join("home"))?;
        Ok(fs::write(root.join("home/.gitconfig"), format!("[credential]\nhelper =\n{settings}"))?)
    }

    /// Creates the package `app`, which needs `lib` from any url.
    fn write_app_with_url(root: &Path, url: &str) -> anyhow::Result<()> {
        write_package(root, "app", &format!("[dependencies]\nlib = {{ git = {url:?} }}"), "main.rs", "fn main() {}")
    }

    #[cfg(unix)]
    #[test]
    fn ssh_uses_the_command_and_agent_of_the_user() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let root = test_folder("git-ssh")?;
        let remote = create_remote(&root, "main", "a")?;
        write_app_with_url(&root, "git@private.test:owner/lib.git")?;

        // pretends to be ssh, git asks for its kind with -G
        let ssh = root.join("fake-ssh").display().to_string();
        fs::write(
            &ssh,
            "#!/bin/sh\n[ \"$1\" = -G ] && exit 1\necho \"$SSH_AUTH_SOCK $*\" >> \"$TEST_LOG\"\n\
            [ -n \"$TEST_REFUSE\" ] && echo 'git@private.test: Permission denied (publickey).' >&2 && exit 255\n\
            exec git upload-pack \"$TEST_REMOTE\"\n"
        )?;
        fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755))?;
        let (log, remote_path) = (root.join("log").display().to_string(), remote.display().to_string());
        let mut variables = vec![
            ("TEST_LOG", log.as_str()),
            ("TEST_REMOTE", remote_path.as_str()),
            ("SSH_AUTH_SOCK", "agent-of-the-user")
        ];

        // the command can be in the settings or in a variable
        write_settings(&root, &format!("[core]\nsshCommand = {ssh}"))?;
        let first = git(&remote, &["rev-parse", "HEAD"])?;
        let (is_ok, output) = resolve_with(&root, &variables)?;
        assert!(is_ok && output.contains(&first), "{output}");
        write_settings(&root, "")?;
        let second = commit(&remote)?;
        variables.push(("GIT_SSH_COMMAND", &ssh));
        let (is_ok, output) = resolve_with(&root, &variables)?;
        assert!(is_ok && output.contains(&second), "{output}");
        for line in fs::read_to_string(&log)?.lines() {
            assert!(line.starts_with("agent-of-the-user") && line.contains("git@private.test"), "{line}");
        }

        // no access is an error, even though there is a commit of the last build
        variables.push(("TEST_REFUSE", "1"));
        let (is_ok, output) = resolve_with(&root, &variables)?;
        assert!(!is_ok && output.contains("No access to git@private.test:owner/lib"), "{output}");
        assert!(output.contains("Permission denied (publickey)") && !output.contains("last build"), "{output}");

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn settings_of_the_user_can_replace_urls() -> anyhow::Result<()> {
        let root = test_folder("git-settings")?;
        let remote = create_remote(&root, "main", "a")?;
        write_app_with_url(&root, "https://private.test/remote")?;

        // only included for this url, which git has to know before it connects
        write_settings(&root, "[includeIf \"hasconfig:remote.*.url:https://private.test/**\"]\npath = other")?;
        let settings = format!("[url \"file://{}/\"]\ninsteadOf = https://private.test/", root.display());
        fs::write(root.join("home/other"), settings)?;
        let (is_ok, output) = resolve_with(&root, &[])?;
        assert!(is_ok && output.contains(&git(&remote, &["rev-parse", "HEAD"])?), "{output}");
        assert!(fs::read_to_string(root.join("target/ingot.lock"))?.contains("https://private.test/remote"));

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    /// Serves the files of a folder to everyone with the right header, returns the address.
    fn serve(root: PathBuf, authorization: &'static str) -> anyhow::Result<String> {
        use std::io::{BufRead, BufReader, Write};

        let server = std::net::TcpListener::bind("127.0.0.1:0")?;
        let address = server.local_addr()?.to_string();
        std::thread::spawn(move || {
            for stream in server.incoming() {
                let Ok(mut stream) = stream else { continue };
                let lines = BufReader::new(&stream)
                    .lines()
                    .map_while(Result::ok)
                    .take_while(|line| !line.is_empty())
                    .collect::<Vec<_>>();
                let path = lines.first().and_then(|line| line.split([' ', '?']).nth(1)).unwrap_or_default();
                let has_access = lines.iter().any(|line| *line == format!("Authorization: Basic {authorization}"));
                let (status, body) = match fs::read(root.join(path.trim_start_matches('/'))) {
                    _ if !has_access => ("401 No\r\nWWW-Authenticate: Basic realm=\"test\"", Vec::new()),
                    Ok(body) => ("200 OK", body),
                    Err(_) => ("404 Missing", Vec::new())
                };
                let head = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = stream.write_all(&[head.into_bytes(), body].concat());
            }
        });
        Ok(address)
    }

    /// Checks if any file below a folder contains some text, or has it in its name.
    fn contains_text(folder: &Path, text: &str) -> anyhow::Result<bool> {
        for entry in fs::read_dir(folder)? {
            let path = entry?.path();
            let is_match = if path.is_dir() { contains_text(&path, text)? }
                else { String::from_utf8_lossy(&fs::read(&path)?).contains(text) };
            if is_match || path.display().to_string().contains(text) { return Ok(true) }
        }
        Ok(false)
    }

    #[test]
    fn passwords_are_used_but_never_shown_or_saved() -> anyhow::Result<()> {
        let root = test_folder("git-password")?;
        let remote = create_remote(&root, "main", "unused")?;
        let sub = root.join("sub");
        fs::create_dir_all(&sub)?;
        git(&sub, &["init", "--quiet", "--initial-branch", "main"])?;
        fs::write(sub.join("value.txt"), "sub")?;
        commit(&sub)?;
        git(&remote, &["submodule", "--quiet", "add", "../sub", "lib/data"])?;
        fs::write(remote.join(".gitmodules"), "[submodule \"lib/data\"]\npath = lib/data\nurl = ../sub.git\n")?;
        let hash = commit(&remote)?;

        // user `me` with the password `hid/den`
        for name in ["remote", "sub"] {
            git(&root, &["clone", "--quiet", "--bare", name, &format!("{name}.git")])?;
            git(&root.join(format!("{name}.git")), &["update-server-info"])?;
        }
        let address = serve(root.clone(), "bWU6aGlkL2Rlbg==")?;

        // the password can come from a helper, which can use a variable
        let helper = "[credential]\nhelper = \"!f() { echo username=me; echo \\\"password=$TEST_PASSWORD\\\"; }; f\"";
        write_settings(&root, helper)?;
        write_app_with_url(&root, &format!("http://{address}/remote.git"))?;
        let (is_ok, output) = resolve_with(&root, &[("TEST_PASSWORD", "hid/den")])?;
        assert!(is_ok && output.contains(&hash), "{output}");

        // it can also be part of the url, the submodule needs it too
        write_settings(&root, "")?;
        for folder in ["target", "shared"] { fs::remove_dir_all(root.join(folder))?; }
        write_app_with_url(&root, &format!("http://me:hid%2Fden@{address}/remote.git"))?;
        let (is_ok, output) = resolve_with(&root, &[])?;
        assert!(is_ok && output.contains(&hash), "{output}");
        assert!(contains_text(&root.join("shared/sources/v1/git/checkouts"), "value.txt")?);
        for secret in ["hid%2Fden", "hid/den"] {
            assert!(!output.contains(secret) && !contains_text(&root.join("target"), secret)?, "{output}");
            assert!(!contains_text(&root.join("shared"), secret)?);
        }

        // messages about the manifest show the line with the problem
        write_app_with_url(&root, &format!("http://me:hid%2Fden@{address}/remote.git\", optional = \"x"))?;
        let manifest = root.join("app/Cargo.toml");
        fs::write(&manifest, fs::read_to_string(&manifest)?.replace("\\\"", "\""))?;
        let (is_ok, output) = resolve_with(&root, &[])?;
        assert!(!is_ok && output.contains("optional") && !output.contains("hid"), "{output}");

        // a wrong one is not the same as an unreachable server, and is not shown either
        write_app_with_url(&root, &format!("http://me:wrong-one@{address}/remote.git"))?;
        let (is_ok, output) = resolve_with(&root, &[])?;
        assert!(!is_ok && output.contains(&format!("No access to http://{address}/remote")), "{output}");
        assert!(output.contains("Authentication failed") && !output.contains("last build"), "{output}");
        assert!(!output.contains("wrong-one") && !contains_text(&root.join("shared"), "wrong-one")?, "{output}");

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn credentials_are_removed_from_text() {
        for (text, expected) in [
            ("at 'https://a:b@host/x': no", "at 'https://host/x': no"),
            ("HTTPS://token@host http://a@b@host", "HTTPS://host http://host"),
            ("ssh://git:b@host/x ssh://git@host/x", "ssh://git@host/x ssh://git@host/x"),
            ("https://host/@scope git@host:a/b", "https://host/@scope git@host:a/b")
        ] {
            assert_eq!(hide_credentials(text), expected);
        }

        // urls that are not valid must not show it either
        for url in ["https://me:hid/den@host/x", "me:hidden@host:path", "ftp://me:hidden@host/x"] {
            let error = message(repository_id(url));
            assert!(!error.is_empty() && !error.contains("hid"), "{error}");
        }
    }

    #[tokio::test]
    async fn an_unfinished_checkout_is_never_used() -> anyhow::Result<()> {
        let root = test_folder("git-unfinished")?;
        let remote = create_remote(&root, "main", "a")?;
        git(&remote, &["submodule", "--quiet", "add", "./", "nested"])?;
        fs::write(
            remote.join(".gitmodules"),
            "[submodule \"nested\"]\npath = nested\nurl = ../missing\n"
        )?;
        let hash = commit(&remote)?;

        // the files are there, but the submodule fails
        write_app(&root, &format!(", rev = {hash:?}"))?;
        assert!(message(resolve(&root).await).contains("Failed to fetch"));
        for folder in fs::read_dir(root.join("shared/sources/v1/git/checkouts"))? {
            assert_eq!(fs::read_dir(folder?.path())?.count(), 0);
        }

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[tokio::test]
    async fn unusable_repositories_are_clear_errors() -> anyhow::Result<()> {
        let root = test_folder("git-errors")?;
        let remote = create_remote(&root, "main", "a")?;
        write_package(&remote, "inherits", "description.workspace = true", "lib.rs", "")?;
        commit(&remote)?;
        let url = format!("file://{}", remote.display());
        let missing = "0123456789".repeat(4);

        for (dependency, expected) in [
            (format!("lib = {{ git = {url:?}, rev = {missing:?} }}"), "does not exist in file://"),
            (format!("lib = {{ git = {url:?}, rev = \"0123456\" }}"), "No commit, tag or branch \"0123456\""),
            (format!("lib = {{ git = {url:?}, branch = \"gone\" }}"), "The branch gone does not exist"),
            (format!("lib = {{ git = {url:?}, tag = \"gone\" }}"), "The tag gone does not exist"),
            (format!("lib = {{ git = {url:?}, branch = \"--upload-pack=x\" }}"), "not a valid name"),
            (format!("lib = {{ git = {url:?}, version = \"2\" }}"), "needs version ^2"),
            (format!("other = {{ git = {url:?} }}"), "only has the packages [\"inherits\", \"lib\"]"),
            (format!("inherits = {{ git = {url:?} }}"), "inherited from a workspace"),
            (format!("lib = {{ git = \"{url}-gone\" }}"), "Failed to fetch from"),
            ("lib = { git = \"ext::sh -c x\" }".to_string(), "is not supported"),
            ("lib = { git = \"--upload-pack=x\" }".to_string(), "is not supported"),
            ("lib = { git = \"ftp://me:hidden@host/path\" }".to_string(), "\"ftp://me@host/path\" is not supported"),
            ("lib = { git = \"ssh://-oProxyCommand=x/y\" }".to_string(), "no valid host"),
            (format!("lib = {{ git = {url:?}, rev = \"abcd\", branch = \"x\" }}"), "one of [\"rev\", \"branch\"]"),
            (format!("lib = {{ git = {url:?}, rev = \"abcd\", commit = \"abcd\" }}"), "one of [\"commit\", \"rev\"]"),
            (format!("lib = {{ git = {url:?}, path = \"../lib\" }}"), "one of [\"git\", \"path\"]"),
            (format!("lib = {{ git = {url:?}, commit = \"main\" }}"), "not a commit hash"),
            ("lib = { version = \"1\", branch = \"x\" }".to_string(), "no \"git\" url")
        ] {
            write_package(&root, "app", &format!("[dependencies]\n{dependency}"), "main.rs", "fn main() {}")?;
            let error = message(resolve(&root).await);
            assert!(error.contains(expected), "{dependency}: {error}");
        }

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn urls_that_mean_the_same_are_equal() -> anyhow::Result<()> {
        let id = repository_id("https://github.com/a/b")?;
        for url in ["https://github.com/a/b/", "https://GitHub.com/A/b.git"] {
            assert_eq!(repository_id(url)?, id);
        }
        assert_ne!(repository_id("https://host/A/b")?, repository_id("https://host/a/b")?);
        assert_eq!(repository_id("https://me:password@github.com/a/b")?, id);
        assert_eq!(repository_id("ssh://Me@Host:22/a.git")?, "ssh://Me@host:22/a");
        assert_eq!(repository_id("git@GitHub.com:A/b.git")?, "git@github.com:a/b");
        assert_eq!(repository_id("alias:a/b")?, "alias:a/b");
        assert_eq!(repository_id("git@[::1]:a")?, "git@[::1]:a");
        assert_eq!(repository_id("https://[::1]:80/a")?, "https://[::1]:80/a");
        for url in ["ext::sh", "-oProxyCommand=x:a", "C:/a", "/a/b", "../a", "./a:b"] {
            assert!(repository_id(url).is_err(), "{url}");
        }
        assert_ne!(repository_id("file:///a/b.git")?, repository_id("file:///a/b")?);
        Ok(())
    }
}
