use std::{collections::BTreeMap, env, path::{Path, PathBuf}};

use serde::Deserialize;

use crate::{BuildTarget, parse_jobs, resolver::read_config};

/// Variables that decide where files are, so a file in one of these places cannot change them.
const FIXED_VARIABLES: [&str; 4] = ["CARGO_HOME", "INGOT_HOME", "RUSTUP_HOME", "RUSTUP_TOOLCHAIN"];

/// Separates the flags in `CARGO_ENCODED_RUSTFLAGS`, so they can have spaces.
pub const FLAG_SEPARATOR: char = '\u{1f}';

/// The settings of cargo's `config.toml` files that change how packages are compiled.
///
/// Fields:
/// * env_flags: Flags from the environment, these replace all others.
/// * build: The `[build]` section.
/// * target: The `[target.*]` sections, by triple or `cfg(...)`.
/// * env: Variables for rustc, build scripts and programs.
#[derive(Debug, Default)]
pub struct CargoSettings {
    env_flags: Option<Vec<String>>,
    build: BuildSection,
    target: BTreeMap<String, TargetSection>,
    env: BTreeMap<String, EnvValue>
}

/// What every rustc command of a build gets.
///
/// Fields:
/// * rustflags: Arguments for rustc.
/// * linker: Program that links, the default of rustc if there is none.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompilerFlags {
    pub rustflags: Vec<String>,
    pub linker: Option<PathBuf>
}

/// The sections of a single config file.
#[derive(Default, Deserialize)]
#[serde(default)]
struct ConfigFile {
    build: BuildSection,
    target: BTreeMap<String, TargetSection>,
    env: BTreeMap<String, EnvValue>
}

/// The `[build]` section of a config file.
///
/// Fields:
/// * rustflags: Arguments for rustc.
/// * incremental: Whether local packages are compiled incrementally, replaces the value of every profile.
/// * jobs: How many programs run at the same time, a number or `default`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct BuildSection {
    rustflags: Option<Flags>,
    incremental: Option<bool>,
    jobs: Option<toml::Value>
}

/// A `[target.*]` section of a config file.
///
/// Fields:
/// * rustflags: Arguments for rustc.
/// * linker: Program that links, a path with a slash starts at the folder of the config.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct TargetSection {
    rustflags: Option<Flags>,
    linker: Option<PathBuf>
}

/// Arguments for rustc.
///
/// Variants:
/// * Text: Separated by spaces.
/// * List: Can contain spaces.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum Flags {
    Text(String),
    List(Vec<String>)
}

/// A variable in the `[env]` section.
///
/// Variants:
/// * Text: Only used if the variable is not set.
/// * Table: `force` replaces a variable that is set, `relative` makes it a path that starts at the folder
///   of the config.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum EnvValue {
    Text(String),
    Table {
        value: String,
        #[serde(default)]
        force: bool,
        #[serde(default)]
        relative: bool
    }
}

impl Flags {
    /// Splits the flags into arguments.
    fn into_list(self) -> Vec<String> {
        match self {
            Self::Text(text) => split_flags(&text),
            Self::List(list) => list
        }
    }
}

impl CargoSettings {
    /// Loads the config files that cargo uses in a folder.
    ///
    /// Values in the file that is closest to `start` are preferred, the ones in the home folder of cargo come
    /// last.  Flags of several files are combined.
    ///
    /// # Parameters
    /// * start: Folder that ingot was started in.
    ///
    /// # Errors
    /// * A config file cannot be read or parsed.
    pub fn load(start: &Path) -> anyhow::Result<Self> {
        let home = env::var_os("CARGO_HOME")
            .filter(|path| !path.is_empty())
            .map(|path| start.join(path))
            .or_else(|| Some(env::home_dir()?.join(".cargo")));
        let mut settings = Self::load_files(start, home)?;

        // an empty variable also replaces the files
        settings.env_flags = match (env::var("CARGO_ENCODED_RUSTFLAGS"), env::var("RUSTFLAGS")) {
            (Ok(flags), _) if flags.is_empty() => Some(Vec::new()),
            (Ok(flags), _) => Some(flags.split(FLAG_SEPARATOR).map(str::to_string).collect()),
            (_, Ok(flags)) => Some(split_flags(&flags)),
            _ => None
        };
        if let Ok(jobs) = env::var("CARGO_BUILD_JOBS") { settings.build.jobs = Some(jobs.into()); }
        for name in ["CARGO_BUILD_INCREMENTAL", "CARGO_INCREMENTAL"] {
            let value = env::var(name).ok();
            settings.build.incremental = value.map(|value| ["1", "true"].contains(&value.as_str())).or(settings.build.incremental);
        }
        Ok(settings)
    }

    /// Loads the config files with a known home folder of cargo.
    fn load_files(start: &Path, home: Option<PathBuf>) -> anyhow::Result<Self> {
        let mut folders = start
            .ancestors()
            .map(|folder| folder.join(".cargo"))
            .collect::<Vec<_>>();
        if let Some(home) = home.filter(|home| !folders.contains(home)) { folders.push(home); }

        // start with the least important file
        let mut settings = Self::default();
        for folder in folders.iter().rev() {
            let file = read_config::<ConfigFile>(folder, "config")?;
            let base = folder.parent().unwrap_or(folder);
            add_flags(&mut settings.build.rustflags, file.build.rustflags);
            settings.build.incremental = file.build.incremental.or(settings.build.incremental);
            settings.build.jobs = file.build.jobs.or(settings.build.jobs.take());
            for (name, section) in file.target {
                let known = settings.target.entry(name).or_default();
                add_flags(&mut known.rustflags, section.rustflags);
                if let Some(linker) = section.linker { known.linker = Some(resolve_program(&linker, base)); }
            }
            for (name, value) in file.env {
                let value = match value {
                    EnvValue::Table { value, force, relative: true } => {
                        let value = base.join(value).display().to_string();
                        EnvValue::Table { value, force, relative: false }
                    },
                    value => value
                };
                settings.env.insert(name, value);
            }
        }
        Ok(settings)
    }

    /// Checks if the user turned incremental compiling on or off for every profile.
    pub fn incremental(&self) -> Option<bool> { self.build.incremental }

    /// Gets how many programs a build runs at the same time, one for each core if the user did not choose.
    ///
    /// # Parameters
    /// * argument: Value of the command line, replaces the one of the config.
    ///
    /// # Errors
    /// * The value is not valid, see `parse_jobs`.
    pub fn jobs(&self, argument: Option<&str>) -> anyhow::Result<usize> {
        let config = self.build.jobs.as_ref().map(|jobs| jobs.as_str().map_or_else(|| jobs.to_string(), str::to_string));
        parse_jobs(argument.or(config.as_deref()).unwrap_or("default"))
    }

    /// Lists the variables of the `[env]` section that have to be set, with their values.
    ///
    /// # Errors
    /// * A name or value cannot be used for a variable.
    pub fn environment(&self) -> anyhow::Result<Vec<(&str, &str)>> {
        let mut variables = Vec::new();
        for (name, value) in &self.env {
            let (value, force) = match value {
                EnvValue::Text(value) => (value, false),
                EnvValue::Table { value, force, .. } => (value, *force)
            };
            anyhow::ensure!(
                !name.is_empty() && !name.contains(['=', '\0']) && !value.contains('\0'),
                "The [env] section of cargo's config has the variable {name:?}, which cannot be set"
            );
            anyhow::ensure!(
                !FIXED_VARIABLES.contains(&name.as_str()),
                "{name} cannot be set in the [env] section of cargo's config, set it before you start ingot"
            );
            if force || env::var_os(name).is_none() { variables.push((name.as_str(), value.as_str())); }
        }
        Ok(variables)
    }

    /// Gets the flags and linker for a target.
    ///
    /// Like in cargo only one of these is used: the environment, the sections of the target, or `[build]`.
    ///
    /// # Parameters
    /// * target: The rustc that is used.
    ///
    /// # Errors
    /// * The `cfg(...)` of a section cannot be parsed.
    /// * Several sections with a `cfg(...)` set a linker.
    pub fn flags(&self, target: &BuildTarget) -> anyhow::Result<CompilerFlags> {
        let variable = |setting: &str| {
            let triple = target.triple().to_uppercase().replace(['-', '.'], "_");
            env::var(format!("CARGO_TARGET_{triple}_{setting}")).ok()
        };

        // the section with the name of the target comes first
        let exact = self.target.get(target.triple());
        let mut flags = exact
            .and_then(|section| section.rustflags.clone())
            .map(Flags::into_list)
            .unwrap_or_default();
        flags.extend(variable("RUSTFLAGS").iter().flat_map(|flags| split_flags(flags)));
        let mut linkers = Vec::new();
        for (name, section) in &self.target {
            if !name.starts_with("cfg(") || !target.matches(Some(name))? { continue }
            flags.extend(section.rustflags.clone().map(Flags::into_list).unwrap_or_default());
            linkers.extend(section.linker.clone().map(|linker| (name, linker)));
        }

        // a linker for exactly this target is preferred
        let mut linker = match variable("LINKER") {
            Some(linker) => Some(resolve_program(Path::new(&linker), &env::current_dir()?)),
            None => exact.and_then(|section| section.linker.clone())
        };
        if linker.is_none() {
            anyhow::ensure!(
                linkers.len() < 2,
                "Several sections of cargo's config set a linker for this target: {:?}",
                linkers.iter().map(|(name, _)| name).collect::<Vec<_>>()
            );
            linker = linkers.pop().map(|(_, linker)| linker);
        }

        if let Some(env_flags) = &self.env_flags { flags = env_flags.clone(); }
        else if flags.is_empty() {
            flags = self.build.rustflags.clone().map(Flags::into_list).unwrap_or_default();
            flags.extend(env::var("CARGO_BUILD_RUSTFLAGS").iter().flat_map(|flags| split_flags(flags)));
        }
        Ok(CompilerFlags { rustflags: flags, linker })
    }
}

/// Splits flags that are separated by spaces.
fn split_flags(flags: &str) -> Vec<String> { flags.split_whitespace().map(str::to_string).collect() }

/// Adds the flags of a more important file.
fn add_flags(known: &mut Option<Flags>, added: Option<Flags>) {
    let Some(added) = added else { return };
    let mut flags = known.take().map(Flags::into_list).unwrap_or_default();
    flags.extend(added.into_list());
    *known = Some(Flags::List(flags));
}

/// Gets the path of a program.  One without a slash is searched on the `PATH`.
fn resolve_program(program: &Path, base: &Path) -> PathBuf {
    if program.components().count() > 1 { base.join(program) } else { program.to_path_buf() }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use anyhow::Context;

    use super::*;
    use crate::resolver::test_packages::{message, test_folder};

    /// Loads the config of the folder `a` below some config files.
    fn load(root: &Path, files: &[(&str, &str)]) -> anyhow::Result<CargoSettings> {
        for (file, content) in files {
            let file = root.join(file);
            fs::create_dir_all(file.parent().context("File has no folder")?)?;
            fs::write(file, content)?;
        }
        CargoSettings::load_files(&root.join("a"), Some(root.join("home")))
    }

    #[tokio::test]
    async fn only_the_most_specific_flags_are_used() -> anyhow::Result<()> {
        let root = test_folder("config-flags")?;
        let target = BuildTarget::host().await?;
        let build = ("home/config.toml", "[build]\nrustflags = \"--cfg home\"");
        let close = ("a/.cargo/config.toml", "[build]\nrustflags = [\"--cfg\", \"close\"]");
        let mut settings = load(&root, &[build, close])?;
        assert_eq!(settings.flags(&target)?.rustflags, ["--cfg", "home", "--cfg", "close"]);

        // the number of jobs can be a text, and the command line replaces it
        assert_eq!((load(&root, &[("a/.cargo/config.toml", "[build]\njobs = 3")])?.jobs(None)?, settings.jobs(Some("2"))?), (3, 2));
        assert_eq!(load(&root, &[("a/.cargo/config.toml", "[build]\njobs = \"default\"")])?.jobs(None)?, parse_jobs("default")?);

        // sections of the target replace that, and others are ignored
        let sections = format!(
            "[target.{}]\nrustflags = [\"-Ca\"]\n[target.'cfg(all())']\nrustflags = \"-Cb\"\nlinker = \"tools/ld\"\n\
            [target.'cfg(any())']\nrustflags = \"-Cc\"\nlinker = \"other\"",
            target.triple()
        );
        settings = load(&root, &[(".cargo/config.toml", &sections)])?;
        let linker = Some(root.join("tools/ld"));
        assert_eq!(settings.flags(&target)?, CompilerFlags { rustflags: vec!["-Ca".into(), "-Cb".into()], linker });
        settings.env_flags = Some(Vec::new());
        assert!(settings.flags(&target)?.rustflags.is_empty());

        // it is not clear which of these to use
        let error = message(load(&root, &[(".cargo/config.toml", &sections.replace("cfg(any())", "cfg(not(any()))"))])?.flags(&target));
        assert!(error.contains("Several sections"), "{error}");
        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn variables_are_only_replaced_by_force() -> anyhow::Result<()> {
        let root = test_folder("config-env")?;
        let content = "[env]\nPATH = \"x\"\nHOME = { value = \"x\", force = true }\n\
            INGOT_TEST_UNSET = { value = \"data/file\", relative = true }";
        let settings = load(&root, &[(".cargo/config.toml", content), ("home/config.toml", "[env]\nHOME = \"y\"")])?;
        let path = root.join("data/file").display().to_string();
        assert_eq!(settings.environment()?, [("HOME", "x"), ("INGOT_TEST_UNSET", path.as_str())]);

        for name in ["CARGO_HOME", "\"A=B\""] {
            let settings = load(&root, &[(".cargo/config.toml", &format!("[env]\n{name} = \"x\""))])?;
            assert!(message(settings.environment()).contains("cannot be set"));
        }
        fs::remove_dir_all(&root)?;
        Ok(())
    }
}
