use std::{collections::{BTreeMap, BTreeSet}, fs, path::PathBuf};

use anyhow::Context;
use clap::Args;
use getset::{CopyGetters, Getters};
use serde::Deserialize;

use crate::{
    CompilerSettings, DebugInfo, Lto, OptLevel, Package, PackageSource, PanicStrategy, SplitDebugInfo, Strip, Workspace,
    canonicalize, parse_toml
};

/// Names that a profile cannot have, since they mean something else in cargo or in `target`.
const RESERVED_PROFILES: [&str; 6] = ["build", "doc", "ingot", "package", "root", "tmp"];

/// Longest chain of `inherits`, more can only be a circle.
const INHERITS_LIMIT: usize = 64;

/// Selects how the packages are compiled.
///
/// Fields:
/// * release: Whether to use the release profile.
/// * profile: Name of the profile to use.
#[derive(Debug, Clone, Default, Args)]
#[command(about = None, long_about = None)]
pub struct ProfileArgs {
    #[arg(long, short, help = "Optimize the programs, the same as --profile release", conflicts_with = "profile")]
    pub release: bool,
    #[arg(long, value_name = "NAME", help = "Use this profile of the manifest")]
    pub profile: Option<String>
}

/// What a crate is compiled for, one package can be needed for several of these.
///
/// Variants:
/// * Normal: Part of a program or library of the user.
/// * Test: Part of tests or benchmarks, these always unwind.
/// * Host: Part of a build script or macro.  These only run while compiling, so they are not optimized.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Purpose {
    Normal,
    Test,
    Host
}

/// How the packages of a project are compiled.
///
/// Fields:
/// * name: Name the user chose.
/// * is_release: Whether it is based on the release profile, build scripts can ask for that.
/// * settings: Settings of the profile it is based on.
/// * section: Everything the manifest of the workspace changes.
/// * members: Folders of the members, `package."*"` leaves them out.
/// * incremental: Replaces the setting of every package, if the user chose that.
#[derive(Debug, Clone, Getters, CopyGetters)]
pub struct Profile {
    #[getset(get = "pub")]
    name: String,
    #[getset(get_copy = "pub")]
    is_release: bool,
    settings: CompilerSettings,
    section: ProfileSection,
    members: BTreeSet<PathBuf>,
    incremental: Option<bool>
}

/// A `[profile.*]` section of a manifest, after adding what it inherits.
///
/// Fields:
/// * opt_level: Number or letter of the optimization level.
/// * debug: Amount of debug information, as a name, number or boolean.
/// * split_debuginfo: Where the debug information is saved.
/// * strip: What is removed from programs, as a name or boolean.
/// * debug_assertions: Whether `debug_assert!` is checked.
/// * overflow_checks: Whether math that overflows panics.
/// * lto: Optimizations across crates, as a name or boolean.
/// * panic: Whether a panic unwinds or aborts.
/// * incremental: Whether local packages are compiled incrementally.
/// * codegen_units: How many parts a crate is split into.
/// * rpath: Whether programs save where their dynamic libraries are.
/// * package: Changes for single packages, `*` is every package that is not a member.
/// * build_override: Changes for build scripts, macros and their dependencies.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "kebab-case", default)]
struct ProfileSection {
    opt_level: Option<toml::Value>,
    debug: Option<toml::Value>,
    split_debuginfo: Option<String>,
    strip: Option<toml::Value>,
    debug_assertions: Option<bool>,
    overflow_checks: Option<bool>,
    lto: Option<toml::Value>,
    panic: Option<String>,
    incremental: Option<bool>,
    codegen_units: Option<u32>,
    rpath: Option<bool>,
    package: BTreeMap<String, ProfileSection>,
    build_override: Option<Box<ProfileSection>>
}

/// The part of a manifest that has profiles.
#[derive(Default, Deserialize)]
#[serde(default)]
struct ManifestProfiles {
    profile: toml::Table
}

impl From<CompilerSettings> for Profile {
    /// Creates a profile that no manifest changes.
    fn from(settings: CompilerSettings) -> Self {
        Self {
            name: "dev".to_string(),
            is_release: settings.opt_level() != OptLevel::L0,
            settings,
            section: ProfileSection::default(),
            members: BTreeSet::new(),
            incremental: None
        }
    }
}

impl Profile {
    /// Loads a profile with the same defaults as cargo.
    ///
    /// Only the manifest of the workspace can change profiles, those of other members are ignored with a
    /// warning.
    ///
    /// # Parameters
    /// * workspace: Workspace that is built.
    /// * name: Name of the profile, `dev`, `release`, `test` and `bench` always exist.
    ///
    /// # Errors
    /// * The profile does not exist, or its name is not allowed.
    /// * A setting of the profile is not valid.
    /// * It inherits from itself or from a profile that does not exist.
    pub fn load(workspace: &Workspace, name: &str) -> anyhow::Result<Self> {
        let read = |folder: &PathBuf| -> anyhow::Result<toml::Table> {
            let file = folder.join("Cargo.toml");
            let content = fs::read_to_string(&file).with_context(|| format!("Failed to read {file:?}"))?;
            Ok(parse_toml::<ManifestProfiles>(&content)?.profile)
        };
        let root = workspace.folder();
        for folder in workspace.members().keys().filter(|folder| *folder != root) {
            if read(folder)?.is_empty() { continue }
            eprintln!("warning: The profiles in {folder:?} are ignored, only {root:?} can have profiles");
        }

        let mut profile = Self::from_table(&read(root)?, name).with_context(|| format!("Failed to load the profile {name:?}"))?;
        profile.members = workspace
            .members()
            .keys()
            .map(|folder| canonicalize(folder))
            .collect();
        Ok(profile)
    }

    /// Creates a profile from the `[profile]` table of a manifest.
    fn from_table(profiles: &toml::Table, name: &str) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || "-_".contains(c)),
            "The name can only have letters, numbers, - and _"
        );
        anyhow::ensure!(!RESERVED_PROFILES.contains(&name), "This name is reserved, choose another one");

        // collect the profiles it inherits, down to one of the two that have their own defaults
        let mut current = if name == "debug" { "dev" } else { name }.to_string();
        let mut chain = Vec::new();
        loop {
            let table = match profiles.get(&current) {
                Some(value) => Some(value.as_table().with_context(|| format!("\"profile.{current}\" is not a table"))?),
                None => None
            };
            chain.extend(table);
            let parent = table
                .and_then(|table| table.get("inherits"))
                .map(|parent| parent.as_str().context("\"inherits\" is not the name of a profile"))
                .transpose()?;
            let is_root = ["dev", "release"].contains(&current.as_str());
            let next = match (current.as_str(), parent) {
                _ if is_root && parent.is_some() => anyhow::bail!("\"profile.{current}\" cannot inherit another profile"),
                _ if is_root => break,
                (_, Some(parent)) => parent,
                ("test", None) => "dev",
                ("bench", None) => "release",
                _ if table.is_none() => anyhow::bail!("The profile {current:?} is not defined"),
                _ => anyhow::bail!("\"profile.{current}\" needs \"inherits\", for example inherits = \"release\"")
            };
            anyhow::ensure!(chain.len() < INHERITS_LIMIT, "\"profile.{current}\" inherits from itself");
            current = next.to_string();
        }

        // values of the profile itself replace the ones it inherits
        let mut merged = toml::Table::new();
        for table in chain.into_iter().rev() { merge_tables(&mut merged, table); }
        let section: ProfileSection = merged.try_into().context("A setting is not valid")?;
        section.check()?;

        let is_release = current == "release";
        let folder = match name {
            "dev" | "test" => "debug",
            "bench" => "release",
            name => name
        };
        let settings = if is_release { CompilerSettings::release() } else { CompilerSettings::dev() };
        Ok(Self { name: name.to_string(), is_release, section, ..Self::from(settings.with_prefix(folder)) })
    }

    /// Replaces the `incremental` setting of every package, like the variable `CARGO_INCREMENTAL` does.
    ///
    /// # Parameters
    /// * incremental: New value, nothing changes if it is `None`.
    pub fn with_incremental(mut self, incremental: Option<bool>) -> Self {
        self.incremental = incremental;
        self
    }

    /// Gets the name of the folder in `target` for finished programs.
    pub fn folder(&self) -> &str { self.settings.prefix() }

    /// Gets how the crates of a package are compiled.
    ///
    /// # Parameters
    /// * package: Package to compile.
    /// * purpose: What it is compiled for.
    ///
    /// # Errors
    /// * A setting is not valid, this is already checked when a profile is loaded.
    pub fn settings(&self, package: &Package, purpose: Purpose) -> anyhow::Result<CompilerSettings> {
        let mut settings = self.settings.clone();
        let mut sections = vec![&self.section];
        self.section.apply(&mut settings)?;
        if purpose == Purpose::Host {
            settings.set_opt_level(OptLevel::L0);
            settings.set_codegen_units(None);
            sections.extend(self.section.build_override.as_deref());
        }

        // the most specific changes come last
        let is_member = matches!(package.id().source(), PackageSource::Local { path } if self.members.contains(path));
        let overrides = &self.section.package;
        sections.extend(overrides.get("*").filter(|_| !is_member));
        sections.extend(overrides.iter().filter(|(spec, _)| matches_spec(spec, package)).map(|(_, section)| section));
        for section in &sections[1..] { section.apply(&mut settings)?; }

        // like in cargo, only the standard library has debug information then
        let has_strip = sections.iter().any(|section| section.strip.is_some());
        if !has_strip && settings.debug_info() == DebugInfo::None && !self.section.has_debug_override() {
            settings.set_strip(Strip::DebugInfo);
        }

        // rustc loads macros, and tests have to catch panics
        if purpose != Purpose::Normal { settings.set_panic(PanicStrategy::Unwind); }
        if purpose == Purpose::Host { settings.set_lto(Lto::Local); }
        if let Some(incremental) = self.incremental { settings.set_incremental(incremental); }
        Ok(settings)
    }

    /// Lists the packages in the profile that none of some packages matches.
    ///
    /// # Parameters
    /// * packages: Every package of the project.
    pub fn unused_overrides(&self, packages: &[&Package]) -> Vec<&String> {
        self.section.package
            .keys()
            .filter(|spec| *spec != "*" && !packages.iter().any(|package| matches_spec(spec, package)))
            .collect()
    }

    /// Describes the profile like cargo does, for example `optimized + debuginfo`.
    pub fn description(&self) -> String {
        let mut settings = self.settings.clone();
        let _ = self.section.apply(&mut settings);
        let is_optimized = settings.opt_level() != OptLevel::L0;
        let has_debug = settings.debug_info() != DebugInfo::None;
        format!(
            "{}{}",
            if is_optimized { "optimized" } else { "unoptimized" },
            if has_debug { " + debuginfo" } else { "" }
        )
    }
}

impl ProfileSection {
    /// Changes settings to the values of this section, without its overrides.
    fn apply(&self, settings: &mut CompilerSettings) -> anyhow::Result<()> {
        if let Some(value) = &self.opt_level { settings.set_opt_level(parse_opt_level(value)?); }
        if let Some(value) = &self.debug { settings.set_debug_info(parse_debug_info(value)?); }
        if let Some(value) = &self.split_debuginfo {
            settings.set_split_debug_info(Some(match value.as_str() {
                "off" => SplitDebugInfo::Off,

                // the separate files of `unpacked` would be in a temporary folder
                "packed" | "unpacked" => SplitDebugInfo::Packed,
                _ => anyhow::bail!("\"split-debuginfo\" cannot be {value:?}, use \"off\", \"packed\" or \"unpacked\"")
            }));
        }
        if let Some(value) = &self.strip {
            settings.set_strip(match (value.as_str(), value.as_bool()) {
                (Some("none"), _) | (_, Some(false)) => Strip::None,
                (Some("debuginfo"), _) => Strip::DebugInfo,
                (Some("symbols"), _) | (_, Some(true)) => Strip::Symbols,
                _ => anyhow::bail!("\"strip\" cannot be {value}, use \"none\", \"debuginfo\" or \"symbols\"")
            });
        }
        if let Some(value) = &self.lto {
            settings.set_lto(match (value.as_str(), value.as_bool()) {
                (Some("off"), _) => Lto::None,
                (_, Some(false)) => Lto::Local,
                (Some("thin"), _) => Lto::Thin,
                (Some("fat"), _) | (_, Some(true)) => Lto::Flat,
                _ => anyhow::bail!("\"lto\" cannot be {value}, use true, false, \"thin\", \"fat\" or \"off\"")
            });
        }
        if let Some(value) = &self.panic {
            settings.set_panic(match value.as_str() {
                "unwind" => PanicStrategy::Unwind,
                "abort" => PanicStrategy::Abort,
                _ => anyhow::bail!("\"panic\" cannot be {value:?}, use \"unwind\" or \"abort\"")
            });
        }
        if let Some(value) = self.codegen_units {
            anyhow::ensure!(value > 0, "\"codegen-units\" cannot be 0");
            settings.set_codegen_units(Some(value));
        }
        if let Some(value) = self.debug_assertions { settings.set_debug_assertions(value); }
        if let Some(value) = self.overflow_checks { settings.set_overflow_checks(value); }
        if let Some(value) = self.incremental { settings.set_incremental(value); }
        if let Some(value) = self.rpath { settings.set_rpath(value); }
        Ok(())
    }

    /// Fails if a value in this section or one of its overrides is not valid.
    fn check(&self) -> anyhow::Result<()> {
        self.apply(&mut CompilerSettings::dev())?;
        let build = self.build_override.iter().map(|section| ("build-override", section.as_ref()));
        let packages = self.package.iter().map(|(name, section)| (name.as_str(), section));
        for (name, section) in build.chain(packages) {
            section
                .apply(&mut CompilerSettings::dev())
                .with_context(|| format!("The override {name:?} is not valid"))?;
            let is_global = section.panic.is_some() || section.lto.is_some() || section.rpath.is_some();
            anyhow::ensure!(!is_global, "The override {name:?} cannot change \"panic\", \"lto\" or \"rpath\"");
            let is_nested = !section.package.is_empty() || section.build_override.is_some();
            anyhow::ensure!(!is_nested, "The override {name:?} cannot have overrides");
        }
        Ok(())
    }

    /// Checks if a single package has debug information that programs should keep.
    fn has_debug_override(&self) -> bool {
        self.package
            .values()
            .filter_map(|section| section.debug.as_ref())
            .any(|value| parse_debug_info(value).is_ok_and(|debug| debug != DebugInfo::None))
    }
}

/// Checks if a package has the name and version of an override like `name@1.2`.
fn matches_spec(spec: &str, package: &Package) -> bool {
    let (name, version) = spec
        .split_once(['@', ':'])
        .unwrap_or((spec, ""));
    let found = format!("{}.", package.id().version());
    name == package.name() && (version.is_empty() || found.starts_with(&format!("{version}.")))
}

/// Parses the number or letter of an optimization level.
fn parse_opt_level(value: &toml::Value) -> anyhow::Result<OptLevel> {
    Ok(match (value.as_integer(), value.as_str()) {
        (Some(0), _) | (_, Some("0")) => OptLevel::L0,
        (Some(1), _) | (_, Some("1")) => OptLevel::L1,
        (Some(2), _) | (_, Some("2")) => OptLevel::L2,
        (Some(3), _) | (_, Some("3")) => OptLevel::L3,
        (_, Some("s")) => OptLevel::S,
        (_, Some("z")) => OptLevel::Z,
        _ => anyhow::bail!("\"opt-level\" cannot be {value}, use a number from 0 to 3, \"s\" or \"z\"")
    })
}

/// Parses an amount of debug information.
fn parse_debug_info(value: &toml::Value) -> anyhow::Result<DebugInfo> {
    Ok(match (value.as_str(), value.as_integer(), value.as_bool()) {
        (Some("none"), ..) | (_, Some(0), _) | (.., Some(false)) => DebugInfo::None,
        (Some("line-directives-only"), ..) => DebugInfo::LineDirectives,
        (Some("line-tables-only"), ..) => DebugInfo::LineTables,
        (Some("limited"), ..) | (_, Some(1), _) => DebugInfo::Limited,
        (Some("full"), ..) | (_, Some(2), _) | (.., Some(true)) => DebugInfo::Full,
        _ => anyhow::bail!("\"debug\" cannot be {value}, use true, false, \"line-tables-only\", \"limited\" or \"full\"")
    })
}

/// Adds a table to another one, its values replace the existing ones.
fn merge_tables(base: &mut toml::Table, added: &toml::Table) {
    for (key, value) in added {
        match (base.get_mut(key), value) {
            (Some(toml::Value::Table(base)), toml::Value::Table(added)) => merge_tables(base, added),
            _ => { base.insert(key.clone(), value.clone()); }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::{Edition, PackageId, PackageType, Target, TargetKind, resolver::test_packages::message};

    /// Loads a profile from the text of a manifest, `/member` is a member.
    fn load(manifest: &str, name: &str) -> anyhow::Result<Profile> {
        let mut profile = Profile::from_table(&parse_toml::<ManifestProfiles>(manifest)?.profile, name)?;
        profile.members.insert(PathBuf::from("/member"));
        Ok(profile)
    }

    /// Creates a local package, its folder has the same name.
    fn package(name: &str) -> Package {
        let root = Path::new("/").join(name);
        let id = PackageId::new(name.to_string(), semver::Version::new(1, 2, 3), PackageSource::Local { path: root.clone() });
        let library = Target::new(TargetKind::Lib, name, PackageType::Lib, root.join("lib.rs"));
        Package::new(
            id, name.to_string(), Edition::E2021, Some(library), Vec::new(), root, None, None, String::new(), Vec::new(),
            Vec::new(), BTreeMap::new()
        )
    }

    #[test]
    fn built_in_profiles_have_the_defaults_of_cargo() -> anyhow::Result<()> {
        for (name, folder, is_release, description) in [
            ("dev", "debug", false, "unoptimized + debuginfo"), ("test", "debug", false, "unoptimized + debuginfo"),
            ("release", "release", true, "optimized"), ("bench", "release", true, "optimized")
        ] {
            let profile = load("", name)?;
            assert_eq!((profile.folder(), profile.is_release()), (folder, is_release));
            assert_eq!(profile.description(), description);
        }

        let release = load("", "release")?;
        let normal = release.settings(&package("a"), Purpose::Normal)?;
        assert_eq!((normal.opt_level(), normal.strip(), normal.debug_assertions()), (OptLevel::L3, Strip::DebugInfo, false));
        assert_eq!(release.settings(&package("a"), Purpose::Host)?.opt_level(), OptLevel::L0);

        // nothing has to be compiled twice by default
        let dev = load("", "dev")?;
        for purpose in [Purpose::Host, Purpose::Test] {
            assert_eq!(dev.settings(&package("a"), purpose)?, dev.settings(&package("a"), Purpose::Normal)?);
        }
        Ok(())
    }

    #[test]
    fn custom_profiles_inherit_everything() -> anyhow::Result<()> {
        let manifest = "[profile.release]\nlto = \"thin\"\npanic = \"abort\"\n[profile.release.package.a]\nopt-level = 1\n\
            [profile.small]\ninherits = \"release\"\nopt-level = \"z\"\ndebug = 1\n[profile.small.package.a]\ncodegen-units = 2\n\
            [profile.smaller]\ninherits = \"small\"\nstrip = true";
        let profile = load(manifest, "smaller")?;
        assert_eq!((profile.folder(), profile.is_release()), ("smaller", true));
        let settings = profile.settings(&package("b"), Purpose::Normal)?;
        assert_eq!((settings.opt_level(), settings.debug_info()), (OptLevel::Z, DebugInfo::Limited));
        assert_eq!((settings.lto(), settings.panic(), settings.strip()), (Lto::Thin, PanicStrategy::Abort, Strip::Symbols));

        // overrides of both profiles are combined
        let settings = profile.settings(&package("a"), Purpose::Normal)?;
        assert_eq!((settings.opt_level(), settings.codegen_units()), (OptLevel::L1, Some(2)));
        assert_eq!(profile.settings(&package("a"), Purpose::Test)?.panic(), PanicStrategy::Unwind);
        Ok(())
    }

    #[test]
    fn the_most_specific_override_wins() -> anyhow::Result<()> {
        let manifest = "[profile.dev.build-override]\nopt-level = 1\ndebug = false\n[profile.dev.package.\"*\"]\nopt-level = 2\n\
            [profile.dev.package.\"a@1.2\"]\nopt-level = 3\n[profile.dev.package.\"b@2\"]\nopt-level = 3";
        let profile = load(manifest, "dev")?;
        let level = |name: &str, purpose| anyhow::Ok(profile.settings(&package(name), purpose)?.opt_level());
        assert_eq!(level("member", Purpose::Normal)?, OptLevel::L0);
        assert_eq!(level("member", Purpose::Host)?, OptLevel::L1);
        assert_eq!(level("b", Purpose::Host)?, OptLevel::L2);
        assert_eq!(level("a", Purpose::Normal)?, OptLevel::L3);
        assert_eq!(profile.unused_overrides(&[&package("a"), &package("b")]), ["b@2"]);
        Ok(())
    }

    #[test]
    fn programs_are_not_stripped_if_a_package_has_debug_information() -> anyhow::Result<()> {
        let profile = load("[profile.release.package.a]\ndebug = true", "release")?;
        assert_eq!(profile.settings(&package("b"), Purpose::Normal)?.strip(), Strip::None);
        Ok(())
    }

    #[test]
    fn wrong_profiles_are_clear_errors() {
        for (manifest, name, expected) in [
            ("", "fast", "\"fast\" is not defined"),
            ("", "tmp", "reserved"),
            ("", "../a", "can only have letters"),
            ("[profile.fast]", "fast", "needs \"inherits\""),
            ("[profile.a]\ninherits = \"b\"\n[profile.b]\ninherits = \"a\"", "a", "inherits from itself"),
            ("[profile.dev]\ninherits = \"release\"", "dev", "cannot inherit"),
            ("[profile.dev]\nopt-level = 4", "dev", "\"opt-level\" cannot be 4"),
            ("[profile.dev]\nlto = \"slim\"", "dev", "\"lto\" cannot be"),
            ("[profile.dev.package.a]\npanic = \"abort\"", "dev", "\"a\" cannot change \"panic\""),
            ("[profile.dev.build-override.package.a]", "dev", "cannot have overrides")
        ] {
            let error = message(load(manifest, name));
            assert!(error.contains(expected), "{error}");
        }
    }
}
