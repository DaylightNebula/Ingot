/// Describes who is greeted.
///
/// # Parameters
/// * name: Who is greeted.
///
/// # Errors
/// * `name` is empty.
pub fn describe(name: &str) -> anyhow::Result<String> {
    anyhow::ensure!(!name.is_empty(), "Nobody to greet");
    Ok(format!("{name} from subject"))
}
