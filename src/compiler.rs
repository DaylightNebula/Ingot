use std::path::PathBuf;

use derive_more::Constructor;
use getset::{CopyGetters, Getters};

use crate::{DebugInfo, Lto, OptLevel, Package, PanicStrategy, Strip};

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

    pub async fn compile(
        &self,
        package: Package,
        target_path: PathBuf,
        output_path: PathBuf
    ) -> anyhow::Result<PathBuf> {
        todo!("Execute rustc compile")
    }
}
