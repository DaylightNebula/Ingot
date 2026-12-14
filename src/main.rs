use nebfs::{File, VirtualFile};

pub mod config;

pub use config::*;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let file: VirtualFile = "local://Cargo.toml".into();
    let content = file.read_string(None).await?;
    let config: Config = toml::from_str(&content)?;

    println!("Config\n{config:#?}");

    Ok(())
}
