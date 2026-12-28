use std::fs;

use crate::common::{Registry, Sandbox, TestCrate, git};

/// Publishes a version of `inner`, and commits the index.
fn publish(registry: &Registry, version: &str) -> anyhow::Result<()> {
    registry.publish(TestCrate {
        name: "inner",
        version,
        deps: &[],
        code: &format!("pub const VALUE: &str = {version:?};")
    })?;
    commit(registry)
}

/// Commits everything in the index of a registry.
fn commit(registry: &Registry) -> anyhow::Result<()> {
    let index = registry.folder.join("index");
    git(&index, &["add", "--all"])?;
    git(&index, &["commit", "--quiet", "--message", "test"])?;
    Ok(())
}

/// Creates a project that needs `inner` from a registry with an index in git, returns the url of that.
fn create(name: &str) -> anyhow::Result<(Sandbox, Registry, String)> {
    let sandbox = Sandbox::new(name)?;
    let registry = Registry::start(&sandbox, "registry")?;

    // the name of the branch does not matter
    let index = registry.folder.join("index");
    git(&index, &["init", "--quiet", "--initial-branch", "something"])?;
    publish(&registry, "1.0.0")?;
    let url = format!("file://{}", index.display());
    sandbox.write("app/.cargo/config.toml", &format!("[registries.my]\nindex = {url:?}"))?;
    write_app(&sandbox, "1")?;
    Ok((sandbox, registry, url))
}

/// Writes the project with a range for `inner`.
fn write_app(sandbox: &Sandbox, range: &str) -> anyhow::Result<()> {
    sandbox.write_app(&format!("[dependencies]\ninner = {{ version = {range:?}, registry = \"my\" }}"), "inner::VALUE")
}

#[test]
fn an_index_in_git_is_only_fetched_if_it_is_needed() -> anyhow::Result<()> {
    let (sandbox, registry, url) = create("git-index")?;
    let (output, messages) = sandbox.run()?;
    assert_eq!(output, "1.0.0");
    assert!(messages.contains("Fetching the index"), "{messages}");
    assert!(sandbox.lock()?.contains(&format!("registry+{url}")));

    // a locked version works without the index, even if the crate has to be downloaded again
    publish(&registry, "1.1.0")?;
    let (index, moved) = (registry.folder.join("index"), registry.folder.join("moved"));
    fs::rename(&index, &moved)?;
    let registries = sandbox.root.join("ingot-home/sources/v1/registries");
    for folder in fs::read_dir(&registries)? {
        let _ = fs::remove_dir_all(folder?.path().join("inner-1.0.0"));
    }
    let (output, messages) = sandbox.run()?;
    assert_eq!(output, "1.0.0");
    assert!(!messages.contains("Fetching the index"), "{messages}");

    // anything else needs the latest one
    write_app(&sandbox, "1.1")?;
    let error = sandbox.fail()?;
    assert!(error.contains("Failed to load the index of registry"), "{error}");
    fs::rename(&moved, &index)?;
    assert_eq!(sandbox.run()?.0, "1.1.0");
    write_app(&sandbox, "3")?;
    let error = sandbox.fail()?;
    assert!(error.contains("No usable version of \"inner\" matches ^3"), "{error}");
    sandbox.delete()
}

#[test]
fn every_way_to_write_the_url_is_the_same_registry() -> anyhow::Result<()> {
    let (sandbox, registry, url) = create("git-index-url")?;
    sandbox.write_app(
        &format!(
            "[dependencies]\ninner = {{ version = \"1\", registry-index = \"registry+{url}/\" }}\n\
            other = {{ package = \"inner\", version = \"1\", registry = \"my\" }}"
        ),
        "[inner::VALUE, other::VALUE].join(\" \")"
    )?;
    assert_eq!(sandbox.run()?.0, "1.0.0 1.0.0");
    assert_eq!(sandbox.lock()?.matches("[[package]]").count(), 1);

    // a version from the lock file of cargo is kept, and it can be patched by its url
    let lock = sandbox.lock()?;
    let sum = lock
        .lines()
        .find_map(|line| line.strip_prefix("checksum = "))
        .unwrap_or_default();
    sandbox.write("app/Cargo.lock", &format!(
        "version = 4\n[[package]]\nname = \"inner\"\nversion = \"1.0.0\"\nsource = \"registry+{url}\"\nchecksum = {sum}\n"
    ))?;
    publish(&registry, "1.2.0")?;
    fs::remove_dir_all(sandbox.root.join("app/target"))?;
    assert_eq!(sandbox.run()?.0, "1.0.0 1.0.0");
    sandbox.write_lib("fork", "inner", "1.3.0", "", "pub const VALUE: &str = \"fork\";")?;
    let manifest = fs::read_to_string(sandbox.root.join("app/Cargo.toml"))?;
    sandbox.write("app/Cargo.toml", &format!("{manifest}\n[patch.{url:?}]\ninner = {{ path = \"../fork\" }}"))?;
    assert_eq!(sandbox.run()?.0, "fork fork");
    sandbox.delete()
}

#[test]
fn the_token_is_only_used_for_downloads() -> anyhow::Result<()> {
    let (sandbox, registry, _) = create("git-index-token")?;
    registry.require_token("secret-value")?;
    commit(&registry)?;
    let error = sandbox.fail()?;
    assert!(error.contains("needs a token"), "{error}");

    let (output, messages) = crate::common::finish(
        sandbox.ingot("app", &["run"]).env("CARGO_REGISTRIES_MY_TOKEN", "secret-value")
    )?;
    assert_eq!(output, "1.0.0");
    assert!(!messages.contains("secret-value"));
    let requests = registry.take_requests();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(requests[0].token.as_deref(), Some("secret-value"));
    sandbox.delete()
}
