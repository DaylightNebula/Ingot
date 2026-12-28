use std::fs;

use crate::common::{Registry, Sandbox, TestCrate, finish, git};

/// The dependencies of the project, both can use `inner`.
const DEPENDENCIES: &str =
    "[dependencies]\ninner = { version = \"1\", registry = \"my\" }\nouter = { version = \"1\", registry = \"my\" }\n";

/// What the project prints, the values of `inner` it and `outer` use.
const CODE: &str = "[inner::VALUE, outer::VALUE].join(\" \")";

/// Creates a project with a registry named `my`, which has two versions of `inner` and one of `outer`.
fn create(name: &str) -> anyhow::Result<(Sandbox, Registry)> {
    let sandbox = Sandbox::new(name)?;
    let registry = Registry::start(&sandbox, "registry")?;
    for (version, code) in [("1.0.0", "\"old\""), ("1.5.0", "\"new\"")] {
        let code = format!("pub const VALUE: &str = {code};");
        registry.publish(TestCrate { name: "inner", version, deps: &[], code: &code })?;
    }
    registry.publish(TestCrate {
        name: "outer",
        version: "1.0.0",
        deps: &[("inner", "1")],
        code: "pub use inner::VALUE;"
    })?;
    sandbox.write("cargo-home/config.toml", &format!("[registries.my]\nindex = {:?}", registry.index()))?;
    Ok((sandbox, registry))
}

/// Writes a replacement for `inner`.
fn write_inner(sandbox: &Sandbox, folder: &str, version: &str) -> anyhow::Result<()> {
    sandbox.write_lib(folder, "inner", version, "", &format!("pub const VALUE: &str = {folder:?};"))
}

#[test]
fn a_patch_replaces_the_crate_everywhere() -> anyhow::Result<()> {
    let (sandbox, registry) = create("patch-graph")?;
    sandbox.write_app(DEPENDENCIES, CODE)?;
    assert_eq!(sandbox.run()?.0, "new new");

    // the replacement is used even though it is older than the locked version, by the crate too
    write_inner(&sandbox, "fork", "1.2.0")?;
    let patched = |target: &str| format!("{DEPENDENCIES}[patch.{target}]\ninner = {{ path = \"../fork\" }}");
    for target in ["my".to_string(), format!("{:?}", registry.index())] {
        sandbox.write_app(&patched(&target), CODE)?;
        let (output, messages) = sandbox.run()?;
        assert_eq!(output, "fork fork", "{target}");
        assert!(!messages.contains("warning"), "{messages}");
        assert!(!sandbox.lock()?.contains("inner"));
    }

    // another project with the same shared folder still gets the original
    fs::rename(sandbox.root.join("app"), sandbox.root.join("first"))?;
    sandbox.write_app(DEPENDENCIES, CODE)?;
    assert_eq!(sandbox.run()?.0, "new new");
    assert_eq!(finish(&mut sandbox.ingot("first", &["run"]))?.0, "fork fork");

    // changes of the replacement are noticed
    sandbox.write("fork/src/lib.rs", "pub const VALUE: &str = \"changed\";")?;
    assert_eq!(finish(&mut sandbox.ingot("first", &["run"]))?.0, "changed changed");
    sandbox.delete()
}

#[test]
fn a_patch_is_only_used_if_its_version_matches() -> anyhow::Result<()> {
    let (sandbox, registry) = create("patch-version")?;
    write_inner(&sandbox, "fork", "2.0.0")?;
    let patch = "[patch.my]\ninner = { path = \"../fork\" }";
    sandbox.write_app(&format!("{DEPENDENCIES}{patch}"), CODE)?;
    let (output, messages) = sandbox.run()?;
    assert_eq!(output, "new new");
    assert_eq!(messages.matches("warning: Patch \"inner\" 2.0.0").count(), 1, "{messages}");

    // a crate that needs something newer decides for everything in the same range, like in cargo
    write_inner(&sandbox, "fork", "1.2.0")?;
    registry.publish(TestCrate {
        name: "newer",
        version: "1.0.0",
        deps: &[("inner", "1.3")],
        code: "pub use inner::VALUE;"
    })?;
    let dependencies = format!("{DEPENDENCIES}newer = {{ version = \"1\", registry = \"my\" }}\n");
    sandbox.write_app(&format!("{dependencies}{patch}"), "[inner::VALUE, newer::VALUE].join(\" \")")?;
    let (output, messages) = sandbox.run()?;
    assert_eq!(output, "new new");
    assert!(messages.contains("warning: Patch \"inner\" 1.2.0"), "{messages}");

    // a path dependency on the same folder does not take the place of the crate
    let dependencies = "[dependencies]\ninner = { path = \"../fork\" }\nnewer = { version = \"1\", registry = \"my\" }\n";
    sandbox.write_app(&format!("{dependencies}{patch}"), "[inner::VALUE, newer::VALUE].join(\" \")")?;
    assert_eq!(sandbox.run()?.0, "fork new");

    // like in cargo, a patch that cannot be combined with the rest is left out
    let needs = "[dependencies]\nnewer = { version = \"=9.0.0\", registry = \"my\" }";
    sandbox.write_lib("fork", "inner", "1.6.0", needs, "pub const VALUE: &str = \"fork\";")?;
    sandbox.write_app(&format!("{DEPENDENCIES}{patch}"), CODE)?;
    let (output, messages) = sandbox.run()?;
    assert_eq!(output, "new new");
    assert!(messages.contains("warning: Patch \"inner\" 1.6.0"), "{messages}");

    // one that is only needed on another target is not reported
    write_inner(&sandbox, "fork", "1.6.0")?;
    let dependencies = DEPENDENCIES.replace("[dependencies]", "[target.'cfg(any())'.dependencies]");
    sandbox.write_app(&format!("{dependencies}{patch}"), "1")?;
    let (output, messages) = sandbox.run()?;
    assert!(output == "1" && !messages.contains("warning: Patch"), "{messages}");
    sandbox.delete()
}

#[test]
fn patches_can_come_from_config_registries_and_git() -> anyhow::Result<()> {
    let (sandbox, _registry) = create("patch-kinds")?;
    write_inner(&sandbox, "fork", "1.6.0")?;
    write_inner(&sandbox, "other", "1.7.0")?;

    // the config replaces the same entry of the manifest, its paths start next to the `.cargo` folder
    sandbox.write_app(&format!("{DEPENDENCIES}[patch.my]\ninner = {{ path = \"../fork\" }}"), CODE)?;
    sandbox.write("app/.cargo/config.toml", "[patch.my]\ninner = { path = \"../other\" }")?;
    assert_eq!(sandbox.run()?.0, "other other");
    fs::remove_dir_all(sandbox.root.join("app/.cargo"))?;

    // a renamed patch from another registry, which is locked with that registry
    let second = Registry::start(&sandbox, "second")?;
    for version in ["1.8.0", "1.9.0"] {
        second.publish(TestCrate { name: "inner", version, deps: &[], code: "pub const VALUE: &str = \"second\";" })?;
    }
    let patch = |version: &str| format!(
        "{DEPENDENCIES}[patch.my]\nrenamed = {{ package = \"inner\", version = {version:?}, registry-index = {:?} }}",
        second.index()
    );
    sandbox.write_app(&patch("=1.8.0"), CODE)?;
    assert_eq!(sandbox.run()?.0, "second second");
    let lock = sandbox.lock()?;
    assert!(lock.contains(&second.index()) && lock.contains("1.8.0") && !lock.contains("1.5.0"), "{lock}");
    sandbox.write_app(&patch("^1.9"), CODE)?;
    assert_eq!(sandbox.run()?.0, "second second");

    // a git repository can be a replacement, and can be replaced
    let fork = sandbox.root.join("fork");
    git(&fork, &["init", "--quiet", "--initial-branch", "main"])?;
    git(&fork, &["add", "--all"])?;
    git(&fork, &["commit", "--quiet", "--message", "test"])?;
    let url = format!("file://{}/fork", sandbox.root.display());
    sandbox.write_app(&format!("{DEPENDENCIES}[patch.my]\ninner = {{ git = {url:?} }}"), CODE)?;
    let (output, messages) = sandbox.run()?;
    assert_eq!(output, "fork fork");
    assert!(messages.contains("Using file://") && sandbox.lock()?.contains("[[git]]"), "{messages}");
    let dependencies = format!("[dependencies]\ninner = {{ git = {url:?} }}\n");
    sandbox.write_app(&format!("{dependencies}[patch.\"{url}/\"]\ninner = {{ path = \"../other\" }}"), "inner::VALUE")?;
    assert_eq!(sandbox.run()?.0, "other");
    sandbox.delete()
}

#[test]
fn members_can_replace_published_crates() -> anyhow::Result<()> {
    let (sandbox, _registry) = create("patch-member")?;
    let member = "[dependencies]\n[patch.my]\nouter = { path = \"../outer\" }";
    sandbox.write_lib("app/inner", "inner", "1.2.0", member, "pub const VALUE: &str = \"member\";")?;
    let dependencies = DEPENDENCIES.replace("{ version = \"1\", registry = \"my\" }\nouter", "{ path = \"inner\" }\nouter");
    sandbox.write_app(
        &format!("{dependencies}[workspace]\nmembers = [\"inner\"]\n[patch.my]\ninner = {{ path = \"inner\" }}"),
        &format!("{{ fn same(_: inner::Same) {{}} same(outer::Same); {CODE} }}")
    )?;

    // both use the same package, so its types are the same too
    let code = "pub struct Same;\npub const VALUE: &str = \"member\";";
    sandbox.write("app/inner/src/lib.rs", code)?;
    sandbox.write_lib(
        "outer",
        "outer",
        "1.0.1",
        "[dependencies]\ninner = { version = \"1\", registry = \"my\" }",
        "pub use inner::*;"
    )?;
    let manifest = fs::read_to_string(sandbox.root.join("app/Cargo.toml"))?;
    sandbox.write("app/Cargo.toml", &format!("{manifest}\nouter = {{ path = \"../outer\" }}"))?;
    let (output, messages) = sandbox.run()?;
    assert_eq!(output, "member member");

    // only the root can have patches
    assert!(messages.contains("is ignored, move it to the root of the workspace"), "{messages}");
    sandbox.delete()
}

#[test]
fn unusable_patches_are_clear_errors() -> anyhow::Result<()> {
    let (sandbox, _registry) = create("patch-errors")?;
    write_inner(&sandbox, "fork", "1.2.0")?;
    for (patch, expected) in [
        ("[patch.unknown]\ninner = { path = \"../fork\" }", "not a url or the name of a registry"),
        ("[patch.my]\ninner = { path = \"../missing\" }", "does not exist"),
        ("[patch.my]\ninner = { path = \"../fork\", version = \"1.4\" }", "needs version ^1.4"),
        ("[patch.my]\nouter = { path = \"../fork\" }", "but found \"inner\""),
        ("[patch.my]\ninner = { version = \"=1.0.0\", registry = \"my\" }", "has to point to another one"),
        ("[patch.crates-io]\ninner = { version = \"1\", registry = \"my\" }", "exactly one version"),
        ("[patch.my]\ninner = { path = \"../fork\", branch = \"a\" }", "no \"git\" url"),
        ("[patch.my]\ninner = { workspace = true }", "not a valid dependency"),
        ("[patch]\nmy = 1", "is not a table")
    ] {
        sandbox.write_app(&format!("{DEPENDENCIES}{patch}"), CODE)?;
        let error = sandbox.fail()?;
        assert!(error.contains(expected), "{patch}: {error}");
    }
    sandbox.delete()
}
