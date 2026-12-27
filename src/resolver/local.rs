use std::{collections::{BTreeSet, HashMap}, fs, path::{Path, PathBuf}};

use anyhow::Context;

use crate::{Config, Dependency, LoadedManifest, Package, PackageId, PackageSource, SourcePackage, Target, find_targets};

/// Loads packages from folders on this machine, for dependencies with a `path`.
///
/// Fields:
/// * packages: Packages loaded so far, by their folder.
#[derive(Debug, Default)]
pub struct LocalResolver {
    packages: HashMap<PathBuf, LoadedManifest>
}

impl LocalResolver {
    /// Loads the manifest of a local package, so its version, features and dependencies are known.
    ///
    /// The returned source has the real path of the folder, so a folder that is reached in several
    /// ways is still one package.  Every manifest is only read once.
    ///
    /// # Parameters
    /// * name: Name the package must have.
    /// * path: Folder of the package.
    /// * limit: Folder that the workspace of the package has to be in, if there is one.
    ///
    /// # Errors
    /// * The folder or its manifest does not exist.
    /// * The manifest cannot be parsed, or inherits something its workspace does not have.
    /// * The folder contains a package with another name.
    pub fn load(&mut self, name: &str, path: &Path, limit: Option<&Path>) -> anyhow::Result<SourcePackage> {
        let root = fs::canonicalize(path)
            .with_context(|| format!("Folder {path:?} of local package {name:?} does not exist"))?;

        // read the manifest, unless something else needed this package already
        if !self.packages.contains_key(&root) {
            let package = Config::load(&root, limit)
                .with_context(|| format!("Failed to load local package {name:?}"))?;
            self.packages.insert(root.clone(), package);
        }

        let config = &self.get(&root)?.config;
        let found = config.package().name();
        anyhow::ensure!(
            found == name,
            "Expected package {name:?} in {root:?}, but found {found:?}.  \
            Add package = {found:?} to the dependency to rename it"
        );
        let metadata = config.to_crate_metadata(&root)?;
        Ok(SourcePackage { source: PackageSource::Local { path: root }, metadata })
    }

    /// Resolves a local package into the internal `Package` representation.
    ///
    /// # Parameters
    /// * package_id: Package to resolve, must already be loaded by `load`.
    /// * root: Folder of the package, as returned by `load`.
    /// * features: Every enabled feature.
    /// * dependencies: Selected dependencies.
    ///
    /// # Errors
    /// * The package was not loaded.
    /// * The package has no library.
    pub fn resolve(
        &self,
        package_id: &PackageId,
        root: &Path,
        features: BTreeSet<String>,
        dependencies: Vec<Dependency>
    ) -> anyhow::Result<Package> {
        let package = self.create(package_id, root, features, dependencies)?;
        anyhow::ensure!(
            package.library().is_some(),
            "Local package {:?} in {root:?} cannot be a dependency, it has no library",
            package_id.name()
        );
        Ok(package)
    }

    /// Resolves a local package that the user chose, with every crate it has.
    ///
    /// # Parameters
    /// * package_id: Package to resolve, must already be loaded by `load`.
    /// * root: Folder of the package, as returned by `load`.
    /// * features: Every enabled feature.
    /// * dependencies: Selected dependencies.
    ///
    /// # Errors
    /// * The package was not loaded.
    /// * The package has no crates, or one of them is not configured correctly.
    pub fn resolve_root(
        &self,
        package_id: &PackageId,
        root: &Path,
        features: BTreeSet<String>,
        dependencies: Vec<Dependency>
    ) -> anyhow::Result<Package> {
        let mut package = self.create(package_id, root, features, dependencies)?;
        let config = &self.get(root)?.config;
        if let Some(lib) = config.lib() {
            let path = Target::library(Some(lib), package_id.name(), root).path;
            anyhow::ensure!(package.library().is_some(), "The library {path:?} does not exist");
        }

        let targets = find_targets(config, root)?;
        anyhow::ensure!(
            package.library().is_some() || !targets.is_empty(),
            "Failed to find a crate, a package needs a src/lib.rs, a src/main.rs or a [[bin]] in its manifest"
        );
        package.set_targets(targets);
        Ok(package)
    }

    /// Creates a package with its library, if that exists.
    fn create(
        &self,
        package_id: &PackageId,
        root: &Path,
        features: BTreeSet<String>,
        dependencies: Vec<Dependency>
    ) -> anyhow::Result<Package> {
        let LoadedManifest { config, content_hash } = self.get(root)?;
        let (name, version) = (package_id.name(), package_id.version());
        let manifest = config.package().manifest();
        let can_have_library = config.lib().is_some() || config.package().autolib() != Some(false);
        let library = Some(Target::library(config.lib().as_ref(), name, root))
            .filter(|library| can_have_library && library.path.is_file());

        Ok(Package::new(
            package_id.clone(),
            name.clone(),
            manifest.edition,
            library,
            Vec::new(),
            root.to_path_buf(),
            manifest.build_script(root),
            manifest.links.clone(),
            content_hash.clone(),
            dependencies,
            features.into_iter().collect(),
            manifest.cargo_env(name, version, root)
        ))
    }

    /// Finds a package that is already loaded.
    fn get(&self, root: &Path) -> anyhow::Result<&LoadedManifest> {
        self.packages
            .get(root)
            .with_context(|| format!("Local package {root:?} was not loaded"))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{
        BuildTarget, Builder, BuiltPackage, CompilerSettings, FeatureArgs, Layout, LockFile,
        PackageArgs, PackageResolver, Project, TargetRequest, Workspace
    };

    /// Creates an empty folder for a test.
    pub(crate) fn test_folder(name: &str) -> anyhow::Result<PathBuf> {
        let folder = std::env::temp_dir().join(format!("ingot-local-{name}-{}", std::process::id()));
        if folder.exists() { fs::remove_dir_all(&folder)?; }
        fs::create_dir_all(&folder)?;
        Ok(fs::canonicalize(folder)?)
    }

    /// Writes a package, `manifest` is everything after its name, version and edition.
    pub(crate) fn write_package(
        root: &Path,
        name: &str,
        manifest: &str,
        file: &str,
        code: &str
    ) -> anyhow::Result<()> {
        let folder = root.join(name);
        fs::create_dir_all(folder.join("src"))?;
        let manifest = format!(
            "[package]\nname = {name:?}\nversion = \"0.1.0\"\nedition = \"2021\"\n{manifest}"
        );
        fs::write(folder.join("Cargo.toml"), manifest)?;
        Ok(fs::write(folder.join("src").join(file), code)?)
    }

    /// Lays out a build in a folder, with a shared folder of its own.
    pub(crate) fn test_layout(root: &Path) -> Layout {
        Layout::new(&root.join("target"), "debug", &root.join("shared"))
    }

    /// Resolves the package `app` in a folder.
    async fn resolve(root: &Path) -> anyhow::Result<Project> {
        let app = root.join("app");
        let workspace = Workspace::load(&app.join("Cargo.toml"))?;
        let mut resolver = PackageResolver::new(&test_layout(root), LockFile::default());
        let mut project = Project::from_workspace(
            &workspace,
            &PackageArgs::default(),
            &FeatureArgs::default(),
            &TargetRequest::default(),
            &mut resolver
        ).await?;
        project.resolve_project(&mut resolver).await?;
        Ok(project)
    }

    /// Resolves and builds the package `app` in a folder, and returns what it prints.
    async fn build(root: &Path) -> anyhow::Result<(BuiltPackage, String)> {
        let project = resolve(root).await?;
        let layout = test_layout(root);
        let built = Builder::new(CompilerSettings::dev(), BuildTarget::host().await?, layout)
            .build(&project)
            .await?
            .remove(0);
        let output = std::process::Command::new(&built.file).output()?;
        Ok((built, String::from_utf8(output.stdout)?.trim().to_string()))
    }

    /// Finds the compiled files of a package, with the time each one was written.
    fn artifacts(root: &Path, name: &str) -> anyhow::Result<BTreeSet<(PathBuf, std::time::SystemTime)>> {
        let mut files = BTreeSet::new();
        for key in fs::read_dir(root.join(name).join("target/ingot/v1/units").join(name))? {
            for variant in fs::read_dir(key?.path())? {
                let file = variant?.path().join(format!("lib{name}.rlib"));
                files.insert((file.clone(), fs::metadata(&file)?.modified()?));
            }
        }
        Ok(files)
    }

    /// Gets the full message of an error.
    pub(crate) fn message<T>(result: anyhow::Result<T>) -> String {
        result.err().map(|error| format!("{error:#}")).unwrap_or_default()
    }

    #[tokio::test]
    async fn shares_one_package_between_routes_with_every_feature() -> anyhow::Result<()> {
        let root = test_folder("routes")?;
        write_package(
            &root,
            "app",
            "[dependencies]\n\
            left = { path = \"../left\", version = \"0.1\" }\n\
            alias = { path = \"../left/../base-lib\", package = \"base-lib\", features = [\"b\"] }",
            "main.rs",
            "fn main() { println!(\"{} {}\", left::show(), alias::show()); }"
        )?;
        write_package(
            &root,
            "left",
            "[dependencies]\n\
            base-lib = { path = \"../base-lib\", default-features = false, features = [\"a\"] }\n\
            unused = { path = \"../missing\", optional = true }\n\
            [target.'cfg(any())'.dependencies]\nother = { path = \"../missing\" }\n\
            [dev-dependencies]\napp = { path = \"../app\" }",
            "lib.rs",
            "pub fn show() -> String { base::show() }"
        )?;

        // the library has another name and location, and a feature that nothing enables
        write_package(
            &root,
            "base-lib",
            "[lib]\nname = \"base\"\npath = \"src/other.rs\"\n\
            [features]\ndefault = [\"d\"]\na = []\nb = []\nc = []\nd = []",
            "other.rs",
            "pub fn show() -> String {
                let features = [cfg!(feature = \"a\"), cfg!(feature = \"b\"), cfg!(feature = \"c\"), cfg!(feature = \"d\")];
                format!(\"{features:?}\")
            }"
        )?;

        let project = resolve(&root).await?;
        assert_eq!(project.packages().len(), 2);
        let expected = "[true, true, false, true]";
        assert_eq!(build(&root).await?.1, format!("{expected} {expected}"));

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[tokio::test]
    async fn default_features_can_be_turned_off() -> anyhow::Result<()> {
        let root = test_folder("defaults")?;
        write_package(
            &root,
            "app",
            "[dependencies]\nlib = { path = \"../lib\", default-features = false }",
            "main.rs",
            "fn main() {}"
        )?;
        write_package(&root, "lib", "[features]\ndefault = [\"x\"]\nx = []", "lib.rs", "")?;
        let project = resolve(&root).await?;
        assert!(project.packages().values().all(|package| package.features().is_empty()));

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[tokio::test]
    async fn changes_rebuild_only_what_depends_on_them() -> anyhow::Result<()> {
        let root = test_folder("changes")?;
        write_package(
            &root,
            "app",
            "[dependencies]\nmiddle = { path = \"../middle\" }\nother = { path = \"../other\" }",
            "main.rs",
            "fn main() { println!(\"{} {}\", middle::VALUE, other::VALUE); }"
        )?;
        write_package(
            &root,
            "middle",
            "[dependencies]\nleaf = { path = \"../leaf\" }",
            "lib.rs",
            "pub const VALUE: &str = leaf::VALUE;"
        )?;
        write_package(&root, "other", "", "lib.rs", "pub const VALUE: u8 = 1;")?;
        write_package(&root, "leaf", "", "lib.rs", "mod value; pub use value::VALUE;")?;
        fs::write(
            root.join("leaf/src/value.rs"),
            "pub const VALUE: &str = concat!(\"a\", env!(\"CARGO_PKG_VERSION\"));"
        )?;

        // nothing is compiled again without a change
        let (first, output) = build(&root).await?;
        assert_eq!(output, "a0.1.0 1");
        let before = ["leaf", "middle", "other"].map(|name| artifacts(&root, name).ok());
        assert_eq!(build(&root).await?.0.id, first.id);
        assert_eq!(["leaf", "middle", "other"].map(|name| artifacts(&root, name).ok()), before);

        // a source file that is not the root of the library reaches the program
        fs::write(
            root.join("leaf/src/value.rs"),
            "pub const VALUE: &str = concat!(\"b\", env!(\"CARGO_PKG_VERSION\"));"
        )?;
        assert_eq!(build(&root).await?.1, "b0.1.0 1");
        assert_ne!(artifacts(&root, "middle").ok(), before[1]);
        assert_eq!(artifacts(&root, "other").ok(), before[2]);

        // so does the manifest
        let manifest = fs::read_to_string(root.join("leaf/Cargo.toml"))?;
        fs::write(root.join("leaf/Cargo.toml"), manifest.replace("0.1.0", "0.2.0"))?;
        assert_eq!(build(&root).await?.1, "b0.2.0 1");
        assert_eq!(artifacts(&root, "other").ok(), before[2]);

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[tokio::test]
    async fn an_identical_package_in_another_folder_is_not_reused_if_it_knows_its_location() -> anyhow::Result<()> {
        let root = test_folder("moved")?;
        let manifest = "[dependencies]\nlib = { path = \"../lib\" }";
        write_package(&root, "app", manifest, "main.rs", "fn main() { println!(\"{}{}\", lib::A, lib::B); }")?;
        let code = "pub const A: &str = env!(\"CARGO_MANIFEST_DIR\"); pub const B: &str = env!(\"FROM_SCRIPT\");";
        let script = "fn main() {
            println!(\"cargo:rerun-if-changed=build.rs\");
            println!(\"cargo:rustc-env=FROM_SCRIPT={}\", std::env::current_dir().unwrap().display());
        }";
        for parent in [root.clone(), root.join("copy")] {
            write_package(&parent, "lib", "", "lib.rs", code)?;
            fs::write(parent.join("lib/build.rs"), script)?;
        }
        let expected = |folder: &str| format!("{0}{0}", root.join(folder).display());
        assert_eq!(build(&root).await?.1, expected("lib"));

        let manifest = fs::read_to_string(root.join("app/Cargo.toml"))?;
        fs::write(root.join("app/Cargo.toml"), manifest.replace("../lib", "../copy/lib"))?;
        assert_eq!(build(&root).await?.1, expected("copy/lib"));

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[tokio::test]
    async fn build_scripts_and_macros_can_be_local() -> anyhow::Result<()> {
        let root = test_folder("kinds")?;
        write_package(
            &root,
            "app",
            "[dependencies]\nnative = { path = \"../native\" }\nmacros = { path = \"../macros\" }",
            "main.rs",
            "fn main() { println!(\"{} {}\", env!(\"META\"), macros::one!()); }"
        )?;
        fs::write(
            root.join("app/build.rs"),
            "fn main() { println!(\"cargo:rustc-env=META={}\", std::env::var(\"DEP_NATIVE_KEY\").unwrap()); }"
        )?;
        write_package(
            &root,
            "native",
            "links = \"native\"\nbuild = \"src/script.rs\"\n\
            [build-dependencies]\nhelper = { path = \"../helper\" }",
            "lib.rs",
            ""
        )?;
        fs::write(
            root.join("native/src/script.rs"),
            "fn main() { println!(\"cargo:key={}\", helper::VALUE); }"
        )?;
        write_package(&root, "helper", "", "lib.rs", "pub const VALUE: &str = \"meta\";")?;
        write_package(
            &root,
            "macros",
            "[lib]\nproc-macro = true",
            "lib.rs",
            "#[proc_macro] pub fn one(_: proc_macro::TokenStream) -> proc_macro::TokenStream { \"1\".parse().unwrap() }"
        )?;
        assert_eq!(build(&root).await?.1, "meta 1");

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[tokio::test]
    async fn lints_of_local_packages_are_not_hidden() -> anyhow::Result<()> {
        let root = test_folder("lints")?;
        let manifest = "[dependencies]\nlib = { path = \"../lib\" }";
        write_package(&root, "app", manifest, "main.rs", "fn main() {}")?;
        write_package(&root, "lib", "", "lib.rs", "#![deny(dead_code)] fn unused() {}")?;
        assert!(message(build(&root).await).contains("Failed to compile \"lib\""));

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[tokio::test]
    async fn cycles_are_an_error() -> anyhow::Result<()> {
        let root = test_folder("cycle")?;
        for (name, dependency) in [("app", "a"), ("a", "b"), ("b", "app")] {
            let manifest = format!("[dependencies]\n{dependency} = {{ path = \"../{dependency}\" }}");
            write_package(&root, name, &manifest, "lib.rs", "")?;
        }
        let error = message(resolve(&root).await);
        assert!(error.contains("in a cycle: \"a\" -> \"b\" -> \"app\" -> \"a\""), "{error}");

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[tokio::test]
    async fn unusable_packages_are_clear_errors() -> anyhow::Result<()> {
        let root = test_folder("errors")?;
        fs::create_dir_all(root.join("empty"))?;
        write_package(&root, "lib", "", "lib.rs", "")?;
        write_package(&root, "program", "", "main.rs", "fn main() {}")?;
        write_package(&root, "inherits", "description.workspace = true", "lib.rs", "")?;
        write_package(
            &root,
            "inherits-dep",
            "[target.'cfg(unix)'.dependencies]\nx = { workspace = true }",
            "lib.rs",
            ""
        )?;
        write_package(&root.join("empty"), "lib", "", "lib.rs", "")?;

        for (dependencies, expected) in [
            ("gone = { path = \"../gone\" }", "gone\" of local package \"gone\" does not exist"),
            ("empty = { path = \"../empty\" }", "no readable manifest at"),
            ("other = { path = \"../lib\" }", "but found \"lib\""),
            ("lib = { path = \"../lib\", version = \"2\" }", "needs version ^2"),
            ("lib = { path = \"../lib\", features = [\"x\"] }", "Feature \"x\" does not exist"),
            ("program = { path = \"../program\" }", "cannot be a dependency"),
            ("inherits = { path = \"../inherits\" }", "\"package.description\" is inherited"),
            ("inherits-dep = { path = \"../inherits-dep\" }", "\"target.cfg(unix).dependencies.x\" is inherited"),
            (
                "lib = { path = \"../lib\" }\nx = { path = \"../empty/lib\", package = \"lib\" }",
                "exists in both"
            )
        ] {
            let manifest = format!("[dependencies]\n{dependencies}");
            write_package(&root, "app", &manifest, "main.rs", "fn main() {}")?;
            let error = message(resolve(&root).await);
            assert!(error.contains(expected), "{error}");
        }

        fs::remove_dir_all(&root)?;
        Ok(())
    }
}
