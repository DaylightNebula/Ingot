/// Greets someone.
///
/// # Parameters
/// * name: Who to greet.
///
/// # Errors
/// * `name` is empty.
pub fn greet(name: &str) -> anyhow::Result<String> {
    Ok(format!("Hello from greeting, {}!", subject::describe(name)?))
}
