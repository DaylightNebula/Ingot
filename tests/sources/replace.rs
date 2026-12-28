use std::fs;

use crate::common::{Registry, Sandbox, TestCrate, checksum, finish, git};

/// The dependencies of the project, from crates.io.
const DEPENDENCIES: &str = "[dependencies]\ninner = \"1\"\nouter = \"1\"\n";

/// What the project prints, the values of `inner` it and `outer` use.
const CODE: &str = "[inner::VALUE, outer::VALUE].join(\" \")";

/// Creates a project that needs two crates from crates.io, and a mirror with both.
fn create(name: &str) -> anyhow::Result<(Sandbox, Registry)> {
    let sandbox = Sandbox::new(name)?;
    let mirror = Registry::start(&sandbox, "mirror")?;
    for (name, deps, code) in [
        ("inner", &[][..], "pub const VALUE: &str = \"mirror\";"),
        ("outer", &[("inner", "1")][..], "pub use inner::VALUE;")
    ] {
        mirror.publish(TestCrate { name, version: "1.0.0", deps, code })?;
    }
    sandbox.write_app(DEPENDENCIES, CODE)?;
    Ok((sandbox, mirror))
}

/// Replaces crates.io with the source that `keys` describe.
fn replace(sandbox: &Sandbox, keys: &str) -> anyhow::Result<()> {
    sandbox.write(
        "app/.cargo/config.toml",
        &format!("[source.crates-io]\nreplace-with = \"other\"\n[source.other]\n{keys}")
    )
}

/// Writes a package like `cargo vendor` does, `package` is the checksum of its archive.
fn vendor(sandbox: &Sandbox, name: &str, manifest: &str, code: &str, package: Option<&str>) -> anyhow::Result<()> {
    let folder = format!("app/vendor/{name}");
    sandbox.write_lib(&folder, name, "1.0.0", manifest, code)?;
    let sum = |file: &str| anyhow::Ok(checksum(&fs::read(sandbox.root.join(&folder).join(file))?));
    let package = package.map_or("null".to_string(), |package| format!("{package:?}"));
    sandbox.write(
        &format!("{folder}/.cargo-checksum.json"),
        &format!(
            "{{\"files\":{{\"Cargo.toml\":{:?},\"src/lib.rs\":{:?}}},\"package\":{package}}}",
            sum("Cargo.toml")?,
            sum("src/lib.rs")?
        )
    )
}

#[test]
fn a_mirror_keeps_the_identity_of_the_registry() -> anyhow::Result<()> {
    let (sandbox, mirror) = create("mirror")?;
    replace(&sandbox, &format!("registry = {:?}", mirror.index()))?;
    assert_eq!(sandbox.run()?.0, "mirror mirror");
    let lock = sandbox.lock()?;
    assert!(lock.contains("inner") && !lock.contains("registry") && !lock.contains("127.0.0.1"), "{lock}");

    // nothing of the mirror is saved as if it came from crates.io
    let sources = sandbox.root.join("ingot-home/sources/v1");
    assert!(!sources.join("crates.io").exists());

    // locked versions need no request, and must have the same content everywhere
    mirror.take_requests();
    sandbox.run()?;
    assert!(mirror.take_requests().is_empty());
    let changed = Registry::start(&sandbox, "changed")?;
    changed.publish(TestCrate { name: "inner", version: "1.0.0", deps: &[], code: "pub const VALUE: &str = \"evil\";" })?;
    changed.publish(TestCrate { name: "outer", version: "1.0.0", deps: &[("inner", "1")], code: "pub use inner::VALUE;" })?;
    replace(&sandbox, &format!("registry = {:?}", changed.index()))?;
    let error = sandbox.fail()?;
    assert!(error.contains("does not match the lock file"), "{error}");
    sandbox.delete()
}

#[test]
fn a_local_registry_works_without_a_server() -> anyhow::Result<()> {
    let (sandbox, mirror) = create("local-registry")?;
    for name in ["inner", "outer"] {
        fs::rename(mirror.folder.join(format!("dl/{name}-1.0.0.crate")), mirror.folder.join(format!("{name}-1.0.0.crate")))?;
    }
    replace(&sandbox, "local-registry = \"../mirror\"")?;
    assert_eq!(sandbox.run()?.0, "mirror mirror");
    assert!(mirror.take_requests().is_empty());

    // a damaged archive is never used
    fs::write(mirror.folder.join("inner-1.0.0.crate"), "damaged")?;
    fs::remove_dir_all(sandbox.root.join("ingot-home"))?;
    let error = sandbox.fail()?;
    assert!(error.contains("Checksum mismatch"), "{error}");
    sandbox.delete()
}

#[test]
fn vendored_packages_are_checked_and_never_mixed_with_the_originals() -> anyhow::Result<()> {
    let (sandbox, mirror) = create("vendored")?;
    replace(&sandbox, &format!("registry = {:?}", mirror.index()))?;
    assert_eq!(sandbox.run()?.0, "mirror mirror");
    fs::rename(sandbox.root.join("app"), sandbox.root.join("original"))?;

    // a vendor folder whose content was changed together with its checksums, but not the one of the archive
    sandbox.write_app(DEPENDENCIES, CODE)?;
    let sum = checksum(&fs::read(mirror.folder.join("dl/inner-1.0.0.crate"))?);
    vendor(&sandbox, "inner", "", "pub const VALUE: &str = \"vendored\";", Some(&sum))?;
    vendor(&sandbox, "outer", "[dependencies]\ninner = \"1\"", "pub use inner::VALUE;", Some("sum"))?;
    sandbox.write("app/vendor/README.md", "This is not a package")?;
    replace(&sandbox, "directory = \"vendor\"")?;
    mirror.take_requests();
    assert_eq!(sandbox.run()?.0, "vendored vendored");
    assert!(mirror.take_requests().is_empty());

    // both projects keep their own content, in every order
    fs::remove_dir_all(sandbox.root.join("original/target"))?;
    assert_eq!(finish(&mut sandbox.ingot("original", &["run"]))?.0, "mirror mirror");
    assert_eq!(sandbox.run()?.0, "vendored vendored");

    // changed and missing files are errors, new ones are not
    sandbox.write("app/vendor/inner/new.rs", "")?;
    assert_eq!(sandbox.run()?.0, "vendored vendored");
    sandbox.write("app/vendor/inner/src/lib.rs", "pub const VALUE: &str = \"edited\";")?;
    let error = sandbox.fail()?;
    assert!(error.contains("was changed in") && error.contains("[patch]"), "{error}");
    fs::remove_file(sandbox.root.join("app/vendor/inner/src/lib.rs"))?;
    let error = sandbox.fail()?;
    assert!(error.contains("is missing in"), "{error}");
    fs::remove_dir_all(sandbox.root.join("app/vendor/outer"))?;
    let error = sandbox.fail()?;
    assert!(error.contains("There is no package \"outer\"") && error.contains("cargo vendor"), "{error}");
    sandbox.delete()
}

#[test]
fn vendored_git_packages_need_a_locked_commit() -> anyhow::Result<()> {
    let sandbox = Sandbox::new("vendored-git")?;
    sandbox.write_lib("repository/one", "one", "1.0.0", "[dependencies]\ntwo = { path = \"../two\" }", "pub use two::VALUE;")?;
    sandbox.write_lib("repository/two", "two", "1.0.0", "", "pub const VALUE: &str = \"git\";")?;
    let repository = sandbox.root.join("repository");
    git(&repository, &["init", "--quiet", "--initial-branch", "main"])?;
    git(&repository, &["add", "--all"])?;
    git(&repository, &["commit", "--quiet", "--message", "test"])?;
    let commit = git(&repository, &["rev-parse", "HEAD"])?;
    let url = format!("file://{}", repository.display());
    sandbox.write_app(&format!("[dependencies]\none = {{ git = {url:?} }}"), "one::VALUE")?;

    // nothing can be fetched from here on
    fs::remove_dir_all(&repository)?;
    vendor(&sandbox, "one", "[dependencies.two]\npath = \"../two\"", "pub use two::VALUE;", None)?;
    vendor(&sandbox, "two", "", "pub const VALUE: &str = \"vendored\";", None)?;
    sandbox.write("app/.cargo/config.toml", &format!(
        "[source.\"git+{url}\"]\ngit = {url:?}\nreplace-with = \"vendored-sources\"\n\
        [source.vendored-sources]\ndirectory = \"vendor\""
    ))?;
    let error = sandbox.fail()?;
    assert!(error.contains("need a Cargo.lock"), "{error}");

    // the commit stays locked without the lock file of cargo
    let package = |name: &str| format!("[[package]]\nname = {name:?}\nversion = \"1.0.0\"\nsource = \"git+{url}#{commit}\"\n");
    sandbox.write("app/Cargo.lock", &format!("version = 4\n{}{}", package("one"), package("two")))?;
    assert_eq!(sandbox.run()?.0, "vendored");
    fs::remove_file(sandbox.root.join("app/Cargo.lock"))?;
    assert_eq!(sandbox.run()?.0, "vendored");
    assert!(sandbox.lock()?.contains(&commit));
    sandbox.delete()
}
