/// Prints a text that is put together by two local packages.
fn main() -> anyhow::Result<()> {
    println!("{}", greeting::greet("world")?);

    Ok(())
}
