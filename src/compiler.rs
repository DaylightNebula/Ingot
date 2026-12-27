use std::{collections::HashMap, env::consts, path::{Path, PathBuf}, str::FromStr};

use anyhow::Context;
use cargo_platform::{Cfg, Platform};
use derive_more::Constructor;
use getset::{CopyGetters, Getters};
use tokio::{fs, process::Command};

use crate::{DebugInfo, DependencyKind, Edition, Lto, OptLevel, Package, PackageId, PackageType, PanicStrategy, Strip};

/// A representation of how we are telling rustc to build a package.  Includes
/// all information the compiler may need to know like optimization info, debug
/// settings, lto, and the panic strategy.
#[derive(Constructor, Getters, CopyGetters, Debug, Clone, PartialEq, Eq, Hash)]
pub struct CompilerSettings {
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

    /// Creates `output_path` if needed and returns the path of the compiled file inside of it.
    /// Diagnostics from rustc are printed directly to the terminal.  The names of libraries include
    /// their version, so several versions of one can be saved to the same directory.
    ///
    /// # Parameters
    /// * package: Package to compile, provides the crate name, edition and crate type.
    /// * target_path: Root source file of the crate, for example `src/main.rs`.
    /// * output_path: Directory the compiled file is saved to.
    /// * deps_path: Directory containing every compiled dependency, including indirect ones.
    /// * libraries: Compiled file of every dependency, by package.
    ///
    /// # Errors
    /// * A dependency of the package was not compiled yet.
    /// * The output directory cannot be created.
    /// * rustc cannot be started.
    /// * rustc fails to compile the package.
    pub async fn compile(
        &self,
        package: &Package,
        target_path: PathBuf,
        output_path: PathBuf,
        deps_path: &Path,
        libraries: &HashMap<PackageId, PathBuf>
    ) -> anyhow::Result<PathBuf> {
        let crate_name = package.name().replace('-', "_");
        let edition = match package.edition() {
            Edition::E2015 => "2015",
            Edition::E2018 => "2018",
            Edition::E2021 => "2021",
            Edition::E2024 => "2024"
        };

        // translate the package type to a crate type and the file name it is saved as
        let unique_name = format!("{crate_name}-{}", package.id().version());
        let library_name = format!("{}{unique_name}{}", consts::DLL_PREFIX, consts::DLL_SUFFIX);
        let (crate_type, file_name) = match package.package_type() {
            PackageType::Bin => ("bin", format!("{}{}", package.name(), consts::EXE_SUFFIX)),
            PackageType::Lib => ("lib", format!("lib{unique_name}.rlib")),
            PackageType::Rlib => ("rlib", format!("lib{unique_name}.rlib")),
            PackageType::ProcMacro => ("proc-macro", library_name),
            PackageType::Cdylib => ("cdylib", library_name)
        };

        // make sure the output directory exists, rustc does not create it when using -o
        fs::create_dir_all(&output_path)
            .await
            .with_context(|| format!("Failed to create output directory {output_path:?}"))?;
        let output_file = output_path.join(file_name);

        // enable the features of the package
        let feature_args = package.features()
            .iter()
            .flat_map(|feature| ["--cfg".to_string(), format!("feature={feature:?}")]);

        // link the direct dependencies, the ones of the build script are not used by the package
        let mut extern_args = Vec::new();
        for dependency in package.dependencies() {
            if dependency.kind() == DependencyKind::Build { continue }
            let library = libraries
                .get(dependency.package())
                .with_context(|| format!("Dependency {:?} is not compiled", dependency.name()))?;
            let name = dependency.name().replace('-', "_");
            extern_args.extend(["--extern".to_string(), format!("{name}={}", library.display())]);
        }

        // proc macros also need the proc_macro crate that is built into rustc
        if package.package_type() == PackageType::ProcMacro {
            extern_args.extend(["--extern".to_string(), "proc_macro".to_string()]);
        }

        // run rustc, its output is inherited so diagnostics reach the user
        let status = Command::new("rustc")
            .args(["--crate-name", &crate_name])
            .args(["--crate-type", crate_type])
            .args(["--edition", edition])
            .args(self.codegen_args())
            .args(feature_args)
            .arg(format!("-Cmetadata={unique_name}"))
            .arg("-L")
            .arg(format!("dependency={}", deps_path.display()))
            .args(extern_args)
            .arg("-o")
            .arg(&output_file)
            .arg(&target_path)
            .status()
            .await
            .context("Failed to start rustc, is it installed and on your PATH?")?;
        anyhow::ensure!(status.success(), "Failed to compile {:?}, rustc {status}", package.name());

        Ok(output_file)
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

/// The target that is being built for.
pub struct BuildTarget {
    triple: String,
    cfgs: Vec<Cfg>
}

impl BuildTarget {
    /// Asks rustc for the target of this machine.
    ///
    /// # Errors
    /// * rustc cannot be started or fails.
    /// * The output of rustc cannot be parsed.
    pub async fn host() -> anyhow::Result<Self> {
        let triple = run_rustc(&["-vV"])
            .await?
            .lines()
            .find_map(|line| line.strip_prefix("host: "))
            .context("rustc did not report a host target")?
            .to_string();
        let cfgs = run_rustc(&["--print", "cfg"])
            .await?
            .lines()
            .map(Cfg::from_str)
            .collect::<Result<_, _>>()
            .context("Failed to parse the cfgs of rustc")?;

        Ok(Self { triple, cfgs })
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
