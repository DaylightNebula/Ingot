use std::{fs, path::{Path, PathBuf}};

use anyhow::Context;
use clap::Args;
use semver::{BuildMetadata, Version, VersionReq};
use toml_edit::{Array, DocumentMut, InlineTable, Item, TableLike, Value};

use crate::{CRATES_IO_NAME, Config, FeatureArgs, PackageResolver, PackageSource, Workspace, hide_credentials, is_inherited, path_between, read_manifest};

/// Keys of a dependency that say where it comes from.
const SOURCE_KEYS: [&str; 8] = ["path", "git", "branch", "tag", "rev", "registry", "registry-index", "workspace"];

/// Chooses the dependencies to add and where they are written to.
///
/// Fields:
/// * crates: Crates to add, as `name` or `name@version`.  Can be empty if there is a `path`.
/// * dev: Whether they are only for tests, examples and benchmarks.
/// * build: Whether they are for the build script.
/// * optional: Whether a feature has to enable them.
/// * rename: Name to use for the crate in the package.
/// * path: Folder of a local package, starts at the current folder.
/// * git: Url of the git repository they come from.
/// * branch: Branch of the repository.
/// * tag: Tag of the repository.
/// * rev: Commit of the repository.
/// * registry: Name of the registry they come from, crates.io if there is none.
/// * dry_run: Whether to only show what would be added.
#[derive(Debug, Args)]
#[command(about = None, long_about = None)]
pub struct AddArgs {
    #[arg(required_unless_present = "path", value_name = "CRATE", help = "Crates to add, as name or name@version")]
    crates: Vec<String>,
    #[arg(long, help = "Add to the dev-dependencies", conflicts_with = "build")]
    dev: bool,
    #[arg(long, help = "Add to the build-dependencies")]
    build: bool,
    #[arg(long, help = "Only use the dependency if a feature enables it", conflicts_with = "dev")]
    optional: bool,
    #[arg(long, value_name = "NAME", help = "Use the crate with another name")]
    rename: Option<String>,
    #[arg(long, value_name = "FOLDER", help = "Add the package in this folder", conflicts_with_all = ["git", "registry"])]
    path: Option<PathBuf>,
    #[arg(long, value_name = "URL", help = "Use this git repository", conflicts_with = "registry")]
    git: Option<String>,
    #[arg(long, value_name = "NAME", help = "Branch of the git repository", requires = "git", conflicts_with_all = ["tag", "rev"])]
    branch: Option<String>,
    #[arg(long, value_name = "NAME", help = "Tag of the git repository", requires = "git", conflicts_with = "rev")]
    tag: Option<String>,
    #[arg(long, value_name = "COMMIT", help = "Commit of the git repository", requires = "git")]
    rev: Option<String>,
    #[arg(long, value_name = "NAME", help = "Use this registry instead of crates.io")]
    registry: Option<String>,
    #[arg(long, help = "Show what would be added without changing the manifest")]
    pub dry_run: bool
}

/// What to write to the manifest for one dependency.  Everything else it already has there is kept.
///
/// Fields:
/// * name: Name of the dependency in the manifest.
/// * package: Name of the crate, if the dependency has another one.
/// * version: Range to write, `None` to keep the existing one or if it is inherited.
/// * source: Keys and values that say where it comes from.  Replaces the existing ones, unless it is empty.
/// * is_inherited: Whether to write `workspace = true`.
/// * is_optional: Whether to make it optional.
/// * features: Features to add.
/// * no_default_features: Whether to turn the default features off.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct DependencyChange {
    name: String,
    package: Option<String>,
    version: Option<String>,
    source: Vec<(&'static str, String)>,
    is_inherited: bool,
    is_optional: bool,
    features: Vec<String>,
    no_default_features: bool
}

impl AddArgs {
    /// Gets the section of the manifest to write to.
    fn section(&self) -> &'static str {
        if self.dev { "dev-dependencies" }
        else if self.build { "build-dependencies" }
        else { "dependencies" }
    }

    /// Gets the keys that say where the crates come from.  Paths start at the folder of the package.
    fn source(&self, folder: &Path) -> anyhow::Result<Vec<(&'static str, String)>> {
        if let Some(path) = &self.path {
            let target = fs::canonicalize(path).with_context(|| format!("Folder {path:?} does not exist"))?;
            let relative = path_between(&fs::canonicalize(folder)?, &target);
            anyhow::ensure!(!relative.as_os_str().is_empty(), "A package cannot depend on itself");

            // manifests use the same separator on every platform
            let parts = relative
                .components()
                .map(|part| part.as_os_str().to_string_lossy())
                .collect::<Vec<_>>();
            let is_absolute = relative.is_absolute();
            return Ok(vec![("path", if is_absolute { relative.display().to_string() } else { parts.join("/") })])
        }

        let keys = [
            ("git", &self.git),
            ("branch", &self.branch),
            ("tag", &self.tag),
            ("rev", &self.rev),
            ("registry", &self.registry)
        ];
        Ok(keys
            .into_iter()
            .filter_map(|(key, value)| Some((key, value.clone()?)))
            .collect())
    }

    /// Gets the crates to add.  The package in `path` does not have to be named.
    fn specs(&self) -> anyhow::Result<Vec<String>> {
        let Some(path) = &self.path else { return Ok(self.crates.clone()) };
        anyhow::ensure!(self.crates.len() < 2, "Only one crate can be added with --path");
        let package = Config::load(path, None)?;
        let found = package.config.package().name();
        let Some(spec) = self.crates.first() else { return Ok(vec![found.to_string()]) };
        let name = spec.split('@').next().unwrap_or_default();
        anyhow::ensure!(name == found, "The package in {path:?} is {found:?} instead of {name:?}");
        Ok(vec![spec.clone()])
    }

    /// Adds the crates to the content of the manifest of a package, without writing the file.
    ///
    /// Uses the newest version of a crate if the user did not choose one, or inherits it if the workspace
    /// defines it.  A crate that is already a dependency keeps everything that is not changed.  Returns the
    /// content the manifest has now, and the new one.
    ///
    /// # Parameters
    /// * workspace: Workspace of the package.
    /// * folder: Folder of the package.
    /// * features: Features to enable on the crates.
    /// * resolver: Finds the crates.  It should have no locked versions, since those hide newer ones.
    ///
    /// # Errors
    /// * A crate, version or feature does not exist.
    /// * The dependency already exists, and comes from somewhere the change is not possible for.
    /// * The manifest cannot be read.
    pub async fn edit(
        &self,
        workspace: &Workspace,
        folder: &Path,
        features: &FeatureArgs,
        resolver: &mut PackageResolver
    ) -> anyhow::Result<(String, String)> {
        anyhow::ensure!(!features.all_features, "Dependencies have no option for all features, name them with --features");
        anyhow::ensure!(
            self.crates.len() < 2 || features.features.iter().all(|feature| feature.contains('/')),
            "Several crates are added, so write features as crate/feature"
        );

        anyhow::ensure!(self.rename.is_none() || self.crates.len() < 2, "Only one crate can be added with --rename");
        if let Some(name) = &self.rename {
            anyhow::ensure!(
                !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || "-_".contains(c)),
                "{name:?} cannot be the name of a dependency"
            );
        }

        // find what the package and workspace already have
        let manifest = read_manifest(folder)?;
        let existing = manifest.get(self.section());
        let root = if workspace.is_shared() { read_manifest(workspace.folder())? } else { toml::Table::new() };
        let shared = root
            .get("workspace")
            .and_then(|workspace| workspace.get("dependencies"));

        // choose every change before anything is written
        let mut changes = Vec::new();
        let source = self.source(folder)?;
        let specs = self.specs()?;
        let names = specs
            .iter()
            .map(|spec| spec.split('@').next().unwrap_or_default())
            .collect::<Vec<_>>();
        for (spec, name) in specs.iter().zip(&names) {
            let key = self.rename.as_deref().unwrap_or(name);
            let existing = existing.and_then(|deps| deps.get(key));
            let shared = shared.and_then(|deps| deps.get(key));
            let change = self
                .find_change(spec, &source, existing, shared, features, resolver)
                .await
                .with_context(|| format!("Failed to add {spec:?}"))?;
            changes.push(change);
        }
        for feature in &features.features {
            let is_used = feature
                .split_once('/')
                .is_none_or(|(package, _)| names.contains(&package));
            anyhow::ensure!(is_used, "Feature {feature:?} is not for one of the added crates");
        }

        let file = folder.join("Cargo.toml");
        let before = fs::read_to_string(&file).with_context(|| format!("Failed to read {file:?}"))?;
        let after = edit_manifest(&before, self.section(), &changes)
            .with_context(|| format!("Failed to change {file:?}"))?;
        for change in &changes { eprintln!("Adding {} to {}", change.describe(), self.section()); }
        Ok((before, after))
    }

    /// Chooses what to write for a crate.  `existing` is its entry in the package, `shared` in the workspace.
    async fn find_change(
        &self,
        spec: &str,
        source: &[(&'static str, String)],
        existing: Option<&toml::Value>,
        shared: Option<&toml::Value>,
        features: &FeatureArgs,
        resolver: &mut PackageResolver
    ) -> anyhow::Result<DependencyChange> {
        let (name, version) = spec
            .split_once('@')
            .map_or((spec, None), |(name, version)| (name, Some(version)));
        let key = self.rename.as_deref().unwrap_or(name);
        let mut change = DependencyChange {
            name: key.to_string(),
            package: (key != name).then(|| name.to_string()),
            version: version.map(str::to_string),
            source: source.to_vec(),
            is_inherited: false,
            is_optional: self.optional,
            features: features.features
                .iter()
                .filter_map(|feature| match feature.split_once('/') {
                    Some((package, feature)) => (package == name).then(|| feature.to_string()),
                    None => Some(feature.clone())
                })
                .collect(),
            no_default_features: features.no_default_features
        };

        // the same name can belong to another package, an inherited one has its package in the workspace
        let is_from_workspace = existing.is_some_and(is_inherited);
        let is_other = |entry: &toml::Value| {
            let package = entry
                .get("package")
                .and_then(toml::Value::as_str)
                .unwrap_or(key);
            package != name
        };
        let defined = if is_from_workspace { shared } else { existing };
        anyhow::ensure!(
            !defined.is_some_and(is_other),
            "There already is a dependency named {key:?}, but it is another package"
        );

        // these do not come from a registry that can be asked, resolving the package checks them later
        if self.path.is_some() || self.git.is_some() {
            version
                .map(VersionReq::parse)
                .transpose()
                .with_context(|| format!("{:?} is not a valid version", version.unwrap_or_default()))?;
            return Ok(change)
        }
        let has_location = existing.is_some_and(|entry| {
            ["path", "git", "registry-index"].iter().any(|key| entry.get(key).is_some())
        });
        let is_chosen = change.version.is_some() || self.registry.is_some();
        if is_from_workspace || has_location {
            anyhow::ensure!(!is_chosen, "It already is a dependency from another place, change the version or registry there");
        }
        change.is_inherited = is_from_workspace
            || existing.is_none() && !is_chosen && shared.is_some_and(|entry| !is_other(entry));
        if change.is_inherited {
            change.package = None;
            anyhow::ensure!(
                !change.no_default_features,
                "It is inherited from the workspace, turn the default features off in workspace.dependencies"
            );
        }
        if change.is_inherited || has_location { return Ok(change) }

        // find the newest version in the range of the user or of the existing dependency
        let known = |key: &str| existing.and_then(|entry| entry.get(key)).and_then(toml::Value::as_str);
        let range = version
            .or_else(|| known("version"))
            .or_else(|| existing.and_then(toml::Value::as_str));
        let req = range
            .map(VersionReq::parse)
            .transpose()
            .with_context(|| format!("{:?} is not a valid version", range.unwrap_or_default()))?
            .unwrap_or(VersionReq::STAR);
        let registry = self.registry
            .as_deref()
            .or_else(|| known("registry"))
            .unwrap_or(CRATES_IO_NAME);
        let source = PackageSource::Registry { name: registry.to_string() };
        let metadata = resolver.find_newest(name, &source, &req).await?;

        for feature in &change.features {
            let mut existing = metadata.features.keys().collect::<Vec<_>>();
            existing.sort();
            anyhow::ensure!(
                metadata.find_feature(feature).is_some(),
                "Version {} has no feature {feature:?}, only {existing:?}",
                metadata.vers
            );
        }
        if range.is_none() {
            let version = Version { build: BuildMetadata::EMPTY, ..metadata.vers };
            change.version = Some(version.to_string());
        }
        Ok(change)
    }
}

/// Writes dependencies into a section of a manifest, comments and formatting are kept.
fn edit_manifest(content: &str, section: &str, changes: &[DependencyChange]) -> anyhow::Result<String> {
    let mut document = content.parse::<DocumentMut>()?;
    let dependencies = document
        .entry(section)
        .or_insert_with(toml_edit::table)
        .as_table_like_mut()
        .with_context(|| format!("{section:?} is not a table"))?;

    // only keep the names sorted if they already are
    let is_sorted = dependencies
        .iter()
        .map(|(name, _)| name)
        .is_sorted();
    for change in changes {
        match dependencies.get_mut(&change.name) {
            Some(item) => change.apply(item)?,
            None => {
                let mut item = toml_edit::value(InlineTable::new());
                change.apply(&mut item)?;
                dependencies.insert(&change.name, item);
            }
        }
    }
    if is_sorted { dependencies.sort_values(); }
    Ok(document.to_string())
}

impl DependencyChange {
    /// Describes the dependency for the user.
    fn describe(&self) -> String {
        let mut text = self.package.as_ref().unwrap_or(&self.name).clone();
        if let Some(version) = &self.version { text += &format!(" {version}"); }
        if self.package.is_some() { text += &format!(" as {}", self.name); }
        if self.is_inherited { text += " from the workspace"; }
        if let Some((_, location)) = self.source.first() { text += &format!(" from {}", hide_credentials(location)); }
        text
    }

    /// Changes the entry of the dependency, a new one is an empty table.
    fn apply(&self, item: &mut Item) -> anyhow::Result<()> {
        // a version alone can become a table, comments around it are kept
        let decor = item.as_value().map(|value| value.decor().clone());
        if let Some(version) = item.as_str().map(str::to_string) {
            let mut table = InlineTable::new();
            table.insert("version", version.into());
            *item = toml_edit::value(table);
        }
        self.apply_table(item.as_table_like_mut().context("The dependency is neither a version nor a table")?)?;

        // write it as short as possible
        if let Some(table) = item.as_inline_table_mut() {
            table.fmt();
            let version = table.get("version").and_then(Value::as_str).map(str::to_string);
            if let Some(version) = version.filter(|_| table.len() == 1) { *item = toml_edit::value(version); }
        }
        if let (Some(value), Some(decor)) = (item.as_value_mut(), decor) { *value.decor_mut() = decor; }
        Ok(())
    }

    /// Changes the keys of the dependency.
    fn apply_table(&self, table: &mut dyn TableLike) -> anyhow::Result<()> {
        if self.is_inherited && !table.contains_key("workspace") { table.insert("workspace", toml_edit::value(true)); }

        // a package from another place has other versions, and only one place can be used
        if self.source.first().is_some_and(|(key, _)| *key != "registry") { table.remove("version"); }
        if !self.source.is_empty() {
            for key in SOURCE_KEYS { table.remove(key); }
        }
        if let Some(version) = &self.version { table.insert("version", toml_edit::value(version)); }
        for (key, value) in &self.source { table.insert(key, toml_edit::value(value)); }
        if let Some(package) = &self.package { table.insert("package", toml_edit::value(package)); }
        if self.is_optional { table.insert("optional", toml_edit::value(true)); }
        if self.no_default_features {
            table.remove("default_features");
            table.insert("default-features", toml_edit::value(false));
        }

        // features are combined with the existing ones
        if self.features.is_empty() { return Ok(()) }
        if !table.contains_key("features") { table.insert("features", toml_edit::value(Array::new())); }
        let features = table
            .get_mut("features")
            .and_then(Item::as_array_mut)
            .context("The features of the dependency are not a list")?;
        for feature in &self.features {
            if !features.iter().any(|known| known.as_str() == Some(feature)) { features.push(feature); }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Creates a change that writes a version.
    fn version(name: &str, version: &str) -> DependencyChange {
        DependencyChange { name: name.to_string(), version: Some(version.to_string()), ..Default::default() }
    }

    /// Creates a change that adds features.
    fn features(name: &str, features: &[&str]) -> DependencyChange {
        DependencyChange {
            name: name.to_string(),
            features: features.iter().map(|feature| feature.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn new_dependencies_are_written_like_in_cargo() -> anyhow::Result<()> {
        let package = "[package]\nname = \"app\" # comment\n";
        let detailed = DependencyChange {
            version: Some("1.2".to_string()),
            source: vec![("registry", "company".to_string())],
            no_default_features: true,
            ..features("b", &["x", "y"])
        };
        let inherited = DependencyChange { is_inherited: true, ..features("c", &[]) };
        assert_eq!(
            edit_manifest(package, "dependencies", &[inherited, detailed, version("a", "1.0.0")])?,
            format!(
                "{package}\n[dependencies]\na = \"1.0.0\"\n\
                b = {{ version = \"1.2\", registry = \"company\", default-features = false, features = [\"x\", \"y\"] }}\n\
                c = {{ workspace = true }}\n"
            )
        );
        Ok(())
    }

    #[test]
    fn existing_dependencies_keep_everything_else() -> anyhow::Result<()> {
        let manifest = "[dependencies]\n# about b\nb = \"1\" # why\n\n[dependencies.d]\nversion = \"1\"\noptional = true\n";
        let changes = [features("b", &["x"]), features("d", &["y"]), version("d", "2")];
        assert_eq!(
            edit_manifest(manifest, "dependencies", &changes)?,
            "[dependencies]\n# about b\nb = { version = \"1\", features = [\"x\"] } # why\n\n\
            [dependencies.d]\nversion = \"2\"\noptional = true\nfeatures = [\"y\"]\n"
        );

        // features are not repeated, and a version alone stays short
        let manifest = "[dependencies]\na = { path = \"a\", features = [\"x\"] }\nb = \"1\" # why\n";
        assert_eq!(
            edit_manifest(manifest, "dependencies", &[features("a", &["x", "y"]), version("b", "2")])?,
            "[dependencies]\na = { path = \"a\", features = [\"x\", \"y\"] }\nb = \"2\" # why\n"
        );
        Ok(())
    }

    #[test]
    fn a_new_source_replaces_the_old_one() -> anyhow::Result<()> {
        let git = |keys: &[(&'static str, &str)]| DependencyChange {
            source: keys.iter().map(|(key, value)| (*key, value.to_string())).collect(),
            ..features("a", &[])
        };
        for (old, change, new) in [
            ("\"1\"", git(&[("path", "../a")]), "{ path = \"../a\" }"),
            (
                "{ version = \"1\", registry = \"b\", features = [\"x\"] }",
                git(&[("git", "url"), ("tag", "v1")]),
                "{ features = [\"x\"], git = \"url\", tag = \"v1\" }"
            ),
            ("{ git = \"url\", branch = \"b\" }", git(&[("git", "url")]), "{ git = \"url\" }"),
            (
                "{ workspace = true, optional = true }",
                DependencyChange { version: Some("2".to_string()), ..git(&[("path", "a")]) },
                "{ optional = true, version = \"2\", path = \"a\" }"
            )
        ] {
            let manifest = format!("[dependencies]\na = {old}\n");
            assert_eq!(
                edit_manifest(&manifest, "dependencies", &[change])?,
                format!("[dependencies]\na = {new}\n")
            );
        }
        Ok(())
    }

    #[test]
    fn renamed_dependencies_name_their_package() -> anyhow::Result<()> {
        let change = DependencyChange { package: Some("b".to_string()), is_optional: true, ..version("a", "1") };
        assert_eq!(change.describe(), "b 1 as a");
        assert_eq!(
            edit_manifest("", "dependencies", &[change])?,
            "[dependencies]\na = { version = \"1\", package = \"b\", optional = true }\n"
        );
        Ok(())
    }

    #[test]
    fn unsorted_dependencies_stay_unsorted() -> anyhow::Result<()> {
        let manifest = "[dependencies]\nz = \"1\"\nb = \"1\"\n\n[features]\n";
        assert_eq!(
            edit_manifest(manifest, "dependencies", &[version("a", "1")])?,
            "[dependencies]\nz = \"1\"\nb = \"1\"\na = \"1\"\n\n[features]\n"
        );
        Ok(())
    }

    #[test]
    fn unusable_sections_are_errors() {
        for manifest in ["dependencies = 1", "[dependencies]\na = 1", "[dependencies"] {
            assert!(edit_manifest(manifest, "dependencies", &[version("a", "1")]).is_err(), "{manifest}");
        }
    }
}
