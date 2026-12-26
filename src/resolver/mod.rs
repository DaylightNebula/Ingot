use nebfs::VirtualFile;

use crate::{Package, PackageId, PackageSource};

mod cargo;

pub struct PackageResolver {
    http_client: reqwest::Client,
    local_dep_store: VirtualFile
}

impl PackageResolver {
    pub fn new(local_dep_store: VirtualFile) -> Self {
        Self {
            http_client: reqwest::Client::new(),
            local_dep_store
        }
    }

    pub async fn resolve(&mut self, package_id: &PackageId) -> anyhow::Result<Package> {
        match package_id.source() {
            PackageSource::Cargo =>
                cargo::resolve_cargo(
                    self,
                    &package_id
                ),
            x => todo!("No resolution method for source {x:?}")
        }.await
    }
}
