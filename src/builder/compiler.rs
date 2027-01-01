use std::{collections::BTreeMap, path::PathBuf, str::FromStr};

use anyhow::Context;
use cargo_platform::{Cfg, Platform};
use getset::{CopyGetters, Getters, Setters};
use serde::Serialize;
use tokio::process::Command;

use crate::{CompilerFlags, DebugInfo, Edition, Lto, OptLevel, FLAG_SEPARATOR, Package, PackageType, PanicStrategy, Purpose, SplitDebugInfo, Strip, Target, TargetKind};

/// A crate of a package, and how it is compiled.
///
/// Fields:
/// * target: Crate to compile.
/// * is_test: Whether to compile its tests or benchmarks.
/// * is_root: Whether only the user needs the file, for example a program or a test.
/// * is_goal: Whether the user asked for the crate, then all of its types are compiled.
/// * purpose: What the crate is compiled for, decides its settings and which dependencies it uses.
#[derive(Debug, Clone, Copy)]
pub struct CrateSource<'a> {
    pub target: &'a Target,
    pub is_test: bool,
    pub is_root: bool,
    pub is_goal: bool,
    pub purpose: Purpose
}

impl CrateSource<'_> {
    /// Gets the kinds of files to compile.  Other crates only need the first one.
    pub fn crate_types(&self) -> &[PackageType] {
        let types = &self.target.crate_types;
        if self.is_goal && !self.is_test { types } else { &types[..1] }
    }
}

/// A representation of how we are telling rustc to build a package.  Includes
/// all information the compiler may need to know like optimization info, debug
/// settings, lto, and the panic strategy.
///
/// Fields:
/// * prefix: Folder in `target` for finished programs.
/// * opt_level: How much the code is optimized.
/// * debug_info: Amount of debug information.
/// * split_debug_info: Where the debug information is, the default of rustc if it is `None`.
/// * panic: What a panic does.
/// * strip: What is removed from finished programs.
/// * lto: Optimizations across crates.
/// * codegen_units: How many parts a crate is split into, the default of rustc if it is `None`.
/// * debug_assertions: Whether `debug_assert!` is checked.
/// * overflow_checks: Whether math that overflows panics.
/// * incremental: Whether results of the last build are used to compile faster.
/// * rpath: Whether programs save where their dynamic libraries are.
/// * prefer_dynamic: Whether the standard library is linked dynamically.
#[derive(Getters, CopyGetters, Setters, Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct CompilerSettings {
    #[serde(skip)]
    #[getset(get = "pub")]
    prefix: String,
    #[getset(get_copy = "pub", set = "pub")]
    opt_level: OptLevel,
    #[getset(get_copy = "pub", set = "pub")]
    debug_info: DebugInfo,
    #[getset(get_copy = "pub", set = "pub")]
    split_debug_info: Option<SplitDebugInfo>,
    #[getset(get_copy = "pub", set = "pub")]
    panic: PanicStrategy,
    #[getset(get_copy = "pub", set = "pub")]
    strip: Strip,
    #[getset(get_copy = "pub", set = "pub")]
    lto: Lto,
    #[getset(get_copy = "pub", set = "pub")]
    codegen_units: Option<u32>,
    #[getset(get_copy = "pub", set = "pub")]
    debug_assertions: bool,
    #[getset(get_copy = "pub", set = "pub")]
    overflow_checks: bool,
    #[getset(get_copy = "pub", set = "pub")]
    incremental: bool,
    #[getset(get_copy = "pub", set = "pub")]
    rpath: bool,
    prefer_dynamic: bool
}

impl CompilerSettings {
    /// Gets the defaults of cargo's `dev` profile.
    pub fn dev() -> Self {
        Self {
            prefix: "debug".to_string(),
            opt_level: OptLevel::L0,
            debug_info: DebugInfo::Full,
            split_debug_info: None,
            panic: PanicStrategy::Unwind,
            strip: Strip::None,
            lto: Lto::Local,
            codegen_units: None,
            debug_assertions: true,
            overflow_checks: true,
            incremental: true,
            rpath: false,
            prefer_dynamic: false
        }
    }

    /// Gets the defaults of cargo's `release` profile.
    pub fn release() -> Self {
        Self {
            prefix: "release".to_string(),
            opt_level: OptLevel::L3,
            debug_info: DebugInfo::None,
            debug_assertions: false,
            overflow_checks: false,
            incremental: false,
            ..Self::dev()
        }
    }

    /// Uses another folder in `target` for finished programs.
    ///
    /// # Parameters
    /// * prefix: Name of the folder.
    pub fn with_prefix(mut self, prefix: &str) -> Self {
        self.prefix = prefix.to_string();
        self
    }

    /// Removes everything that makes no difference for a crate, so more builds can use the same file.
    ///
    /// # Parameters
    /// * package: Package the crate belongs to.
    /// * source: Crate to compile.
    pub fn for_crate(mut self, package: &Package, source: &CrateSource) -> Self {
        let types = source.crate_types();
        let is_library = !source.is_test && types.iter().all(|kind| matches!(kind, PackageType::Lib | PackageType::Rlib));
        let can_optimize = source.is_test || types
            .iter()
            .all(|kind| matches!(kind, PackageType::Bin | PackageType::Cdylib | PackageType::Staticlib));
        if is_library {
            // only the program is linked
            self.strip = Strip::None;
            self.rpath = false;
        }
        if !can_optimize && matches!(self.lto, Lto::Thin | Lto::Flat) { self.lto = Lto::Bitcode; }

        // the linker saves the paths of its inputs and output, dependents need neither
        let is_script = source.target.kind == TargetKind::Script;
        let is_macro = source.target.crate_type == PackageType::ProcMacro;
        if is_macro && !source.is_root || is_script { self.debug_info = DebugInfo::None; }

        // a program can only use several dynamic libraries if they share the standard library
        self.prefer_dynamic = !source.is_goal && !source.is_test && types.contains(&PackageType::Dylib);

        // published packages never change, and rustc cannot combine this with optimizations across crates
        let has_lto = matches!(self.lto, Lto::Thin | Lto::Flat);
        self.incremental &= package.is_local() && !has_lto;
        self
    }

    /// Gets the optimization level like manifests and build scripts write it.
    pub fn opt_level_name(&self) -> &'static str {
        match self.opt_level {
            OptLevel::L0 => "0",
            OptLevel::L1 => "1",
            OptLevel::L2 => "2",
            OptLevel::L3 => "3",
            OptLevel::S => "s",
            OptLevel::Z => "z"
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
            (false, _) => source
                .crate_types()
                .iter()
                .flat_map(|crate_type| ["--crate-type", crate_type_name(*crate_type)])
                .collect(),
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
        let debug_info = match self.debug_info {
            DebugInfo::None => "none",
            DebugInfo::LineDirectives => "line-directives-only",
            DebugInfo::LineTables => "line-tables-only",
            DebugInfo::Limited => "limited",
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

        // without bitcode crates are smaller, only programs with `lto` need it
        let lto: &[&str] = match self.lto {
            Lto::None => &["-Clto=off", "-Cembed-bitcode=no"],
            Lto::Local => &["-Cembed-bitcode=no"],
            Lto::Bitcode => &[],
            Lto::Thin => &["-Clto=thin"],
            Lto::Flat => &["-Clto=fat"]
        };

        let mut args = vec![
            format!("-Copt-level={}", self.opt_level_name()),
            format!("-Cdebuginfo={debug_info}"),
            format!("-Cpanic={panic}"),
            format!("-Cstrip={strip}"),
            format!("-Cdebug-assertions={}", self.debug_assertions),
            format!("-Coverflow-checks={}", self.overflow_checks)
        ];
        args.extend(lto.iter().map(|arg| arg.to_string()));
        if let Some(split) = self.split_debug_info {
            let split = if split == SplitDebugInfo::Off { "off" } else { "packed" };
            args.push(format!("-Csplit-debuginfo={split}"));
        }
        if let Some(units) = self.codegen_units { args.push(format!("-Ccodegen-units={units}")); }
        if self.prefer_dynamic { args.push("-Cprefer-dynamic".to_string()); }
        if self.rpath { args.push("-Crpath=yes".to_string()); }
        args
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
        PackageType::Dylib => "dylib",
        PackageType::Cdylib => "cdylib",
        PackageType::Staticlib => "staticlib"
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
/// * flags: Settings of the user for every rustc command.
pub struct BuildTarget {
    triple: String,
    cfgs: Vec<Cfg>,
    raw_cfgs: String,
    version: String,
    sysroot: PathBuf,
    flags: CompilerFlags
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
        let cfgs = parse_cfgs(&raw_cfgs)?;
        let sysroot = run_rustc(&["--print", "sysroot"]).await?;

        Ok(Self { triple, cfgs, raw_cfgs, version, sysroot: sysroot.trim_end().into(), flags: CompilerFlags::default() })
    }

    /// Uses flags of the user, these can also change the cfgs of the target.
    ///
    /// # Parameters
    /// * flags: Flags for every rustc command.
    ///
    /// # Errors
    /// * rustc does not accept the flags.
    pub async fn with_flags(mut self, flags: CompilerFlags) -> anyhow::Result<Self> {
        if !flags.rustflags.is_empty() {
            let mut args = vec!["--print", "cfg"];
            args.extend(flags.rustflags.iter().map(String::as_str));
            self.raw_cfgs = run_rustc(&args).await.context("Failed to use the rustflags")?;
            self.cfgs = parse_cfgs(&self.raw_cfgs)?;
        }
        self.flags = flags;
        Ok(self)
    }

    /// Gets the name of the target.
    pub fn triple(&self) -> &str { &self.triple }

    /// Gets the flags of the user for every rustc command.
    pub fn flags(&self) -> &CompilerFlags { &self.flags }

    /// Gets every cfg of the target as rustc prints it.  Some flags depend on the processor of this machine,
    /// which is only visible here.
    pub fn raw_cfgs(&self) -> &str { &self.raw_cfgs }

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

        env.extend(self.flags.linker.iter().map(|linker| ("RUSTC_LINKER".to_string(), linker.display().to_string())));
        env.extend([
            ("CARGO_ENCODED_RUSTFLAGS".to_string(), self.flags.rustflags.join(&FLAG_SEPARATOR.to_string())),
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

/// Parses the cfgs that rustc prints.
fn parse_cfgs(cfgs: &str) -> anyhow::Result<Vec<Cfg>> {
    cfgs.lines()
        .map(Cfg::from_str)
        .collect::<Result<_, _>>()
        .context("Failed to parse the cfgs of rustc")
}

/// Runs rustc and returns what it prints.
async fn run_rustc(args: &[&str]) -> anyhow::Result<String> {
    let output = Command::new("rustc")
        .args(args)
        .output()
        .await
        .context("Failed to start rustc, is it installed and on your PATH?")?;
    let errors = String::from_utf8_lossy(&output.stderr);
    anyhow::ensure!(output.status.success(), "rustc {args:?} failed with {}\n{errors}", output.status);

    String::from_utf8(output.stdout).context("rustc printed invalid UTF-8")
}
