use nebfs::VirtualFile;

use crate::{Config, Package};

pub fn resolve(
    config: &Config,
    metadata_file: &VirtualFile
) -> anyhow::Result<Package> {
    todo!("Resolve config")
}
