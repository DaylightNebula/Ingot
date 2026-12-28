use std::{fs, os::unix::fs::PermissionsExt, path::Path};

use crate::common::{Registry, Sandbox, TestCrate, finish};

/// Token of the private registry, nothing except its requests may contain it.
const TOKEN: &str = "hidden-value-123";

/// Creates a project that needs two crates from a private registry.
fn create(name: &str) -> anyhow::Result<(Sandbox, Registry)> {
    let sandbox = Sandbox::new(name)?;
    let registry = Registry::start(&sandbox, "registry")?;
    registry.publish(TestCrate { name: "inner", version: "1.0.0", deps: &[], code: "pub const VALUE: &str = \"private\";" })?;
    registry.publish(TestCrate {
        name: "outer",
        version: "1.0.0",
        deps: &[("inner", "1")],
        code: "pub use inner::VALUE;"
    })?;
    registry.require_token(TOKEN)?;
    sandbox.write_app("[dependencies]\nouter = { version = \"1\", registry = \"my\" }", "outer::VALUE")?;
    Ok((sandbox, registry))
}

/// Writes the config of cargo, `keys` belong to the registry and `rest` has other sections.
fn configure(sandbox: &Sandbox, registry: &Registry, keys: &str, rest: &str) -> anyhow::Result<()> {
    let index = registry.index();
    sandbox.write("cargo-home/config.toml", &format!("[registries.my]\nindex = {index:?}\n{keys}\n{rest}"))
}

/// Writes a provider that answers with `response`, and saves its arguments and requests to `log`.
fn write_provider(sandbox: &Sandbox, name: &str, response: &str) -> anyhow::Result<()> {
    let log = sandbox.root.join("log");
    sandbox.write(name, &format!(
        "#!/bin/sh\necho '{{\"v\":[1]}}'\nread -r line\necho \"$0 $@ $line\" >> {log:?}\necho '{response}'\n"
    ))?;
    Ok(fs::set_permissions(sandbox.root.join(name), fs::Permissions::from_mode(0o755))?)
}

/// Creates the response of a provider that has the token.
fn success(cache: &str) -> String {
    format!("{{\"Ok\":{{\"kind\":\"get\",\"token\":\"{TOKEN}\",\"cache\":{cache:?},\"operation_independent\":true}}}}")
}

/// Runs the project as if nothing was downloaded before.  Returns the messages and the log of the provider.
fn run(sandbox: &Sandbox) -> anyhow::Result<(String, String)> {
    for folder in ["ingot-home", "app/target"] { let _ = fs::remove_dir_all(sandbox.root.join(folder)); }
    let _ = fs::remove_file(sandbox.root.join("log"));
    let (output, messages) = sandbox.run()?;
    assert_eq!(output, "private");
    assert!(!messages.contains(TOKEN), "{messages}");
    for folder in ["ingot-home", "app/target"] { check_files(&sandbox.root.join(folder))?; }
    Ok((messages, fs::read_to_string(sandbox.root.join("log")).unwrap_or_default()))
}

/// Checks that no file in a folder contains the token.
fn check_files(folder: &Path) -> anyhow::Result<()> {
    for entry in fs::read_dir(folder)? {
        let path = entry?.path();
        if path.is_dir() { check_files(&path)?; continue }
        let has_token = fs::read(&path)?.windows(TOKEN.len()).any(|part| part == TOKEN.as_bytes());
        anyhow::ensure!(!has_token, "The token was saved to {path:?}");
    }
    Ok(())
}

#[test]
fn external_providers_use_the_protocol_of_cargo() -> anyhow::Result<()> {
    let (sandbox, registry) = create("credential-external")?;
    write_provider(&sandbox, "bin/provider", &success("session"))?;

    // paths start at the folder of the config, and the provider is only asked once
    configure(&sandbox, &registry, "credential-provider = [\"bin/provider\", \"--account\", \"me\"]", "")?;
    let (_, log) = run(&sandbox)?;
    assert_eq!(log.lines().count(), 1, "{log}");
    for part in [
        "bin/provider --cargo-plugin {\"v\":1,",
        &format!("\"index-url\":{:?},\"name\":\"my\"", registry.index()),
        "www-authenticate: Cargo login_url",
        "\"kind\":\"get\",\"operation\":\"read\",\"args\":[\"--account\",\"me\"]}"
    ] {
        assert!(log.contains(part), "{part}: {log}");
    }

    // only the first request has no token
    let requests = registry.take_requests();
    assert_eq!(requests[0].token, None);
    assert!(requests[1..].iter().all(|request| request.token.as_deref() == Some(TOKEN)), "{requests:?}");

    // one that must not be reused is asked for each of the 5 requests
    write_provider(&sandbox, "bin/provider", &success("never"))?;
    let (_, log) = run(&sandbox)?;
    let requests = registry.take_requests();
    assert_eq!((log.lines().count(), requests.len()), (5, 6), "{requests:?}");

    // nothing is asked if everything is already there
    fs::remove_file(sandbox.root.join("log"))?;
    assert_eq!(sandbox.run()?.0, "private");
    assert!(!sandbox.root.join("log").exists() && registry.take_requests().is_empty());
    sandbox.delete()
}

#[test]
fn global_providers_are_asked_until_one_has_a_token() -> anyhow::Result<()> {
    let (sandbox, registry) = create("credential-global")?;
    write_provider(&sandbox, "bin/first", &success("session"))?;
    write_provider(&sandbox, "bin/second", "{\"Err\":{\"kind\":\"url-not-supported\"}}")?;
    let shared = "[registry]\nglobal-credential-providers = [\"cargo:token\", \"named\", \"bin/second\"]\n\
        [credential-alias]\nnamed = [\"bin/first\", \"alias\"]";
    configure(&sandbox, &registry, "token = \"wrong\"", shared)?;
    let (messages, log) = run(&sandbox)?;
    let programs = log
        .lines()
        .filter_map(|line| line.split(' ').next()?.rsplit('/').next())
        .collect::<Vec<_>>();
    assert_eq!(programs, ["second", "first"]);
    assert!(log.contains("\"args\":[\"alias\"]") && !messages.contains("is ignored"), "{log}{messages}");

    // the provider of a registry replaces all of them, and its token
    let keys = "token = \"wrong\"\ncredential-provider = \"bin/first\"";
    configure(&sandbox, &registry, keys, shared)?;
    let (messages, log) = run(&sandbox)?;
    assert_eq!(log.lines().count(), 1);
    assert_eq!(messages.matches("token of registry \"my\" is ignored").count(), 1, "{messages}");
    sandbox.delete()
}

#[test]
fn a_command_can_print_the_token() -> anyhow::Result<()> {
    let (sandbox, registry) = create("credential-stdout")?;
    let log = sandbox.root.join("log");
    let script = sandbox.root.join("print");
    let write = |code: &str| -> anyhow::Result<()> {
        sandbox.write("print", &format!(
            "#!/bin/sh\necho \"$1 $CARGO_REGISTRY_INDEX_URL $CARGO_REGISTRY_NAME_OPT\" >> {log:?}\n{code}\n"
        ))?;
        Ok(fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?)
    };
    write(&format!("echo {TOKEN}"))?;
    configure(&sandbox, &registry, &format!("credential-provider = \"cargo:token-from-stdout {} arg\"", script.display()), "")?;
    assert_eq!(run(&sandbox)?.1.trim(), format!("arg {} my", registry.index()));

    // the output is not part of an error
    fs::remove_dir_all(sandbox.root.join("ingot-home"))?;
    write(&format!("echo {TOKEN}; echo {TOKEN}"))?;
    let error = sandbox.fail()?;
    assert!(error.contains("more than one line") && !error.contains(TOKEN), "{error}");

    // a variable can choose the provider too
    configure(&sandbox, &registry, "", "")?;
    let error = sandbox.fail()?;
    assert!(error.contains("cargo login --registry my"), "{error}");
    write(&format!("echo {TOKEN}"))?;
    let (output, _) = finish(sandbox.ingot("app", &["run"]).env(
        "CARGO_REGISTRIES_MY_CREDENTIAL_PROVIDER",
        format!("cargo:token-from-stdout {}", script.display())
    ))?;
    assert_eq!(output, "private");
    sandbox.delete()
}

#[test]
fn a_token_is_only_sent_to_its_registry() -> anyhow::Result<()> {
    let (sandbox, registry) = create("credential-scope")?;
    let public = Registry::start(&sandbox, "public")?;
    public.publish(TestCrate { name: "open", version: "1.0.0", deps: &[], code: "pub const VALUE: &str = \"open\";" })?;
    let private = Registry::start(&sandbox, "other")?;
    private.require_token("another-token")?;
    write_provider(&sandbox, "bin/provider", &success("session"))?;
    configure(&sandbox, &registry, "credential-provider = \"bin/provider\"", &format!(
        "[registries.public]\nindex = {:?}\n[registries.other]\nindex = {:?}",
        public.index(),
        private.index()
    ))?;
    let dependencies = "[dependencies]\nouter = { version = \"1\", registry = \"my\" }\nopen = { version = \"1\", registry = \"public\" }\n";
    sandbox.write_app(dependencies, "[outer::VALUE, open::VALUE].join(\" \")")?;
    assert_eq!(sandbox.run()?.0, "private open");
    assert!(public.take_requests().iter().all(|request| request.token.is_none()));

    // a registry without a provider does not get the token of another one
    sandbox.write_app(&format!("{dependencies}secret = {{ version = \"1\", registry = \"other\" }}"), "1")?;
    let error = sandbox.fail()?;
    assert!(error.contains("Registry \"other\" needs a token"), "{error}");
    assert!(private.take_requests().iter().all(|request| request.token.is_none()));
    sandbox.delete()
}
