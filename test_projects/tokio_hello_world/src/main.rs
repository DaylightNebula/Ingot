use anyhow::Context;
use tokio::fs;

/// Prints the contents of `print.text`, must be run from the project directory.
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let content = fs::read_to_string("print.text")
        .await
        .context("Failed to read print.text, are you in the project directory?")?;
    println!("{content}");

    Ok(())
}
