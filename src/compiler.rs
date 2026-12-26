use std::{env::consts, path::PathBuf};

use anyhow::Context;
use derive_more::Constructor;
use getset::{CopyGetters, Getters};
use tokio::{fs, process::Command};

use crate::{DebugInfo, Edition, Lto, OptLevel, Package, PackageType, PanicStrategy, Strip};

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
    /// Diagnostics from rustc are printed directly to the terminal.
    ///
    /// # Parameters
    /// * package: Package to compile, provides the crate name, edition and crate type.
    /// * target_path: Root source file of the crate, for example `src/main.rs`.
    /// * output_path: Directory the compiled file is saved to.
    ///
    /// # Errors
    /// * The output directory cannot be created.
    /// * rustc cannot be started.
    /// * rustc fails to compile the package.
    pub async fn compile(
        &self,
        package: &Package,
        target_path: PathBuf,
        output_path: PathBuf
    ) -> anyhow::Result<PathBuf> {
        let crate_name = package.name().replace('-', "_");
        let edition = match package.edition() {
            Edition::E2015 => "2015",
            Edition::E2018 => "2018",
            Edition::E2021 => "2021",
            Edition::E2024 => "2024"
        };

        // translate the package type to a crate type and the file name it is saved as
        let library_name = format!("{}{crate_name}{}", consts::DLL_PREFIX, consts::DLL_SUFFIX);
        let (crate_type, file_name) = match package.package_type() {
            PackageType::Bin => ("bin", format!("{}{}", package.name(), consts::EXE_SUFFIX)),
            PackageType::Lib => ("lib", format!("lib{crate_name}.rlib")),
            PackageType::Rlib => ("rlib", format!("lib{crate_name}.rlib")),
            PackageType::ProcMacro => ("proc-macro", library_name),
            PackageType::Cdylib => ("cdylib", library_name)
        };

        // make sure the output directory exists, rustc does not create it when using -o
        fs::create_dir_all(&output_path)
            .await
            .with_context(|| format!("Failed to create output directory {output_path:?}"))?;
        let output_file = output_path.join(file_name);

        // run rustc, its output is inherited so diagnostics reach the user
        let status = Command::new("rustc")
            .args(["--crate-name", &crate_name])
            .args(["--crate-type", crate_type])
            .args(["--edition", edition])
            .args(self.codegen_args())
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
