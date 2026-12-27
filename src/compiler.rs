use std::{collections::BTreeMap, path::PathBuf, str::FromStr};

use anyhow::Context;
use cargo_platform::{Cfg, Platform};
use derive_more::Constructor;
use getset::{CopyGetters, Getters};
use serde::Serialize;
use tokio::process::Command;

use crate::{DebugInfo, Edition, Lto, OptLevel, Package, PackageType, PanicStrategy, Strip, Target};

/// A crate of a package, and how it is compiled.
///
/// Fields:
/// * target: Crate to compile.
/// * is_test: Whether to compile its tests or benchmarks.
/// * is_root: Whether only the user needs the file, for example a program or a test.
#[derive(Debug, Clone, Copy)]
pub struct CrateSource<'a> {
    pub target: &'a Target,
    pub is_test: bool,
    pub is_root: bool
}

/// A representation of how we are telling rustc to build a package.  Includes
/// all information the compiler may need to know like optimization info, debug
/// settings, lto, and the panic strategy.
#[derive(Constructor, Getters, CopyGetters, Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct CompilerSettings {
    #[serde(skip)]
    #[getset(get = "pub")]
    prefix: String,
    #[getset(get_copy = "pub")]
    opt_level: OptLevel,
    #[getset(get_copy = "pub")]
    debug_info: DebugInfo,
    #[getset(get_copy = "pub")]
    panic: PanicStrategy,
    #[getset(get_copy = "pub")]
    strip: Strip,
    #[getset(get_copy = "pub")]
    lto: Lto,
    #[getset(get_copy = "pub")]
    codegen_units: u32,
    #[getset(get_copy = "pub")]
    debug_assertions: bool,
    #[getset(get_copy = "pub")]
    overflow_checks: bool
}

impl CompilerSettings {
    pub fn dev() -> Self {
        Self {
            prefix: "debug".to_string(),
            opt_level: OptLevel::L0,
            debug_info: DebugInfo::Full,
            panic: PanicStrategy::Unwind,
            strip: Strip::None,
            lto: Lto::None,
            codegen_units: 1,
            debug_assertions: true,
            overflow_checks: true
        }
    }

    /// Creates the rustc command for a crate, without its dependencies and output file.
    ///
    /// Diagnostics are printed directly to the terminal.
    ///
    /// # Parameters
    /// * target: The rustc to use.
    /// * package: Package the crate belongs to.
    /// * source: Crate to compile.
    /// * metadata: Hash that makes the symbols of this crate unique.
    pub fn command(
        &self,
        target: &BuildTarget,
        package: &Package,
        source: &CrateSource,
        metadata: &str
    ) -> Command {
        let target_crate = source.target;
        let kind = match (source.is_test, target_crate.harness) {
            (false, _) => vec!["--crate-type", crate_type_name(target_crate.crate_type)],
            (true, true) => vec!["--test"],
            (true, false) => vec!["--cfg", "test"]
        };

        let mut command = Command::new(target.rustc());
        command
            .current_dir(package.root_dir())
            .args(["--crate-name", &target_crate.crate_name()])
            .args(kind)
            .args(["--edition", edition_name(package.edition())])
            .args(self.codegen_args())
            .arg(format!("-Cmetadata={metadata}"));
        for feature in package.features() {
            command.args(["--cfg", &format!("feature={feature:?}")]);
        }

        // proc macros also need the proc_macro crate that is built into rustc
        if target_crate.crate_type == PackageType::ProcMacro { command.args(["--extern", "proc_macro"]); }

        // hide the lints of published packages, their users cannot fix them
        if !package.is_local() { command.args(["--cap-lints", "allow"]); }

        command.arg(&target_crate.path);
        command
    }

    /// Translates these settings into rustc codegen arguments.
    fn codegen_args(&self) -> Vec<String> {
        let opt_level = match self.opt_level {
            OptLevel::L0 => "0",
            OptLevel::L1 => "1",
            OptLevel::L2 => "2",
            OptLevel::L3 => "3",
            OptLevel::S => "s",
            OptLevel::Z => "z"
        };
        let debug_info = match self.debug_info {
            DebugInfo::None => "none",
            DebugInfo::LineTables => "line-tables-only",
            DebugInfo::Full => "full"
        };
        let panic = match self.panic {
            PanicStrategy::Unwind => "unwind",
            PanicStrategy::Abort => "abort"
        };
        let strip = match self.strip {
            Strip::None => "none",
            Strip::DebugInfo => "debuginfo",
            Strip::Symbols => "symbols"
        };
        let lto = match self.lto {
            Lto::None => "off",
            Lto::Thin => "thin",
            Lto::Flat => "fat"
        };

        vec![
            format!("-Copt-level={opt_level}"),
            format!("-Cdebuginfo={debug_info}"),
            format!("-Cpanic={panic}"),
            format!("-Cstrip={strip}"),
            format!("-Clto={lto}"),
            format!("-Ccodegen-units={}", self.codegen_units),
            format!("-Cdebug-assertions={}", self.debug_assertions),
            format!("-Coverflow-checks={}", self.overflow_checks)
        ]
    }
}

/// Gets the name rustc and rustdoc have for an edition.
///
/// # Parameters
/// * edition: Edition of a package.
pub fn edition_name(edition: Edition) -> &'static str {
    match edition {
        Edition::E2015 => "2015",
        Edition::E2018 => "2018",
        Edition::E2021 => "2021",
        Edition::E2024 => "2024"
    }
}

/// Gets the name rustc and rustdoc have for a kind of file.
///
/// # Parameters
/// * crate_type: Kind of file.
pub fn crate_type_name(crate_type: PackageType) -> &'static str {
    match crate_type {
        PackageType::Bin => "bin",
        PackageType::Lib => "lib",
        PackageType::Rlib => "rlib",
        PackageType::ProcMacro => "proc-macro",
        PackageType::Cdylib => "cdylib"
    }
}

/// The rustc that is used and the target it builds for.
///
/// Fields:
/// * triple: Name of the target.
/// * cfgs: Every cfg that is set for the target.
/// * raw_cfgs: The same cfgs as rustc prints them.
/// * version: Full output of `rustc -vV`.
/// * sysroot: Folder of the toolchain.
pub struct BuildTarget {
    triple: String,
    cfgs: Vec<Cfg>,
    raw_cfgs: String,
    version: String,
    sysroot: PathBuf
}

impl BuildTarget {
    /// Asks rustc for the target of this machine.
    ///
    /// # Errors
    /// * rustc cannot be started or fails.
    /// * The output of rustc cannot be parsed.
    pub async fn host() -> anyhow::Result<Self> {
        let version = run_rustc(&["-vV"]).await?;
        let triple = version
            .lines()
            .find_map(|line| line.strip_prefix("host: "))
            .context("rustc did not report a host target")?
            .to_string();
        let raw_cfgs = run_rustc(&["--print", "cfg"]).await?;
        let cfgs = raw_cfgs
            .lines()
            .map(Cfg::from_str)
            .collect::<Result<_, _>>()
            .context("Failed to parse the cfgs of rustc")?;
        let sysroot = run_rustc(&["--print", "sysroot"]).await?;

        Ok(Self { triple, cfgs, raw_cfgs, version, sysroot: sysroot.trim_end().into() })
    }

    /// Gets the full output of `rustc -vV`.
    pub fn version(&self) -> &str { &self.version }

    /// Gets the real rustc.  The one on the `PATH` can be rustup, which picks another toolchain if
    /// the folder of a package contains a `rust-toolchain.toml`.
    pub fn rustc(&self) -> PathBuf { self.sysroot.join("bin/rustc") }

    /// Gets the rustdoc of the same toolchain.
    pub fn rustdoc(&self) -> PathBuf { self.sysroot.join("bin/rustdoc") }

    /// Gets the folders with the dynamic libraries of the toolchain, tests of macros need them.
    pub fn library_folders(&self) -> [PathBuf; 2] {
        let folder = if cfg!(windows) { "bin" } else { "lib" };
        [self.sysroot.join("lib/rustlib").join(&self.triple).join("lib"), self.sysroot.join(folder)]
    }

    /// Gets the cargo of the same toolchain, some build scripts run it.
    pub fn cargo(&self) -> PathBuf { self.sysroot.join("bin/cargo") }

    /// Gets the variables that describe the toolchain and target to build scripts.
    pub fn script_env(&self) -> BTreeMap<String, String> {
        // cfgs with several values are joined with commas
        let mut cfgs = BTreeMap::<String, Vec<&str>>::new();
        for cfg in self.raw_cfgs.lines() {
            let (name, value) = cfg.split_once('=').unwrap_or((cfg, ""));
            cfgs.entry(format!("CARGO_CFG_{}", name.to_uppercase()))
                .or_default()
                .push(value.trim_matches('"'));
        }
        let mut env = cfgs
            .into_iter()
            .map(|(name, values)| {
                let values = values.into_iter().filter(|value| !value.is_empty());
                (name, values.collect::<Vec<_>>().join(","))
            })
            .collect::<BTreeMap<_, _>>();

        env.extend([
            ("TARGET".to_string(), self.triple.clone()),
            ("HOST".to_string(), self.triple.clone()),
            ("RUSTC".to_string(), self.rustc().display().to_string()),
            ("RUSTDOC".to_string(), self.rustdoc().display().to_string())
        ]);
        env
    }

    /// Checks if a dependency limited to `platform` is used, `None` is used everywhere.
    ///
    /// # Parameters
    /// * platform: Target triple or `cfg(...)` to check.
    ///
    /// # Errors
    /// * `platform` cannot be parsed.
    pub fn matches(&self, platform: Option<&str>) -> anyhow::Result<bool> {
        let Some(platform) = platform else { return Ok(true) };
        let platform = Platform::from_str(platform)
            .with_context(|| format!("Failed to parse target {platform:?}"))?;
        Ok(platform.matches(&self.triple, &self.cfgs))
    }
}

/// Runs rustc and returns what it prints.
async fn run_rustc(args: &[&str]) -> anyhow::Result<String> {
    let output = Command::new("rustc")
        .args(args)
        .output()
        .await
        .context("Failed to start rustc, is it installed and on your PATH?")?;
    anyhow::ensure!(output.status.success(), "rustc {args:?} failed with {}", output.status);

    String::from_utf8(output.stdout).context("rustc printed invalid UTF-8")
}
